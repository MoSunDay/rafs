use crate::bin_codec::{VolumeSummary, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::{
    bsearch_extent_record_on_disk, maybe_evict_wal_dedup_on_dec, replay_wal_for_fast_write_opts,
};
use crate::fast_quota_inspect::resolve_live_refcount_bound;
use crate::ref_metrics::{read_rbin3_tail_v2, BinRefMetrics};
use crate::snapshot::SnapshotInspect;
use crate::state::VolumeState;
use crate::tree::{lookup_node, NodeKind};
use crate::tree_reader::{read_rbin3_trees_with_head, resolve_node_blocks, BlkSliceMap};
use ahash::{AHashMap, AHashSet};
use rafs_core::{now_ms, ExtentId, HealthState, RafsResult, Superblock};
use rafs_storage::{
    free_index_from_slots, free_index_insert, free_index_len, ExtentRecord, RecoveryReport,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::sync::Arc;

const MAX_FAST_CLONE_BLOCKS: usize = 256;
const MAX_TREE_DIRTY_SUMMARY_TOUCHED: usize = 1024;

fn node_block_count_fast(node: &Arc<crate::tree::FsNode>, blk_slices: &BlkSliceMap) -> Option<usize> {
    match &node.kind {
        NodeKind::File { size, blocks, .. } => {
            if let Some(lref) = blk_slices.get(&Arc::as_ptr(node)) {
                Some(crate::fast_large_delta::lazy_approx_block_count(lref))
            } else if !blocks.is_empty() || *size == 0 {
                Some(blocks.len())
            } else {
                None
            }
        }
        NodeKind::Symlink { .. } => Some(0),
        NodeKind::Dir { .. } => None,
    }
}

/// Exact WAL tracking for `MetaPolicyOp::CloneFile`.
/// Returns `Ok(Some((branch, new_own_extents)))` when overlay `own_extents` must be updated
/// after `try_replay_wal_tree_only`. Falls back conservatively on large/uncertain clones.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_clone_file_to_wal_maps(
    state: &VolumeState,
    branch: &str,
    src_path: &str,
    dst_path: &str,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    next_eid: ExtentId,
    uncertain_own_branches: &mut AHashSet<String>,
    wal_upserted: &AHashMap<ExtentId, ExtentRecord>,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    rc_dec_uncertain_below_eid: &mut ExtentId,
    live_count_uncertain: &mut bool,
    full_branch_post: &mut crate::fast_rollback_chain::FullPostMap,
    large_clones: &mut crate::fast_clone_large::LargeCloneTrack,
) -> RafsResult<Option<(String, OwnExtentMap)>> {
    if src_path == dst_path {
        return Ok(None);
    }
    let fallback = |unc: &mut AHashSet<String>,
                    inc_b: &mut ExtentId,
                    dec_b: &mut ExtentId,
                    lcu: &mut bool,
                    fb_post: &mut crate::fast_rollback_chain::FullPostMap| {
        unc.insert(branch.to_string());
        *inc_b = (*inc_b).max(next_eid);
        *dec_b = (*dec_b).max(next_eid);
        *lcu = true;
        fb_post.insert(branch.to_string(), None);
    };
    macro_rules! bail_clone { () => {{
        fallback(uncertain_own_branches, rc_inc_uncertain_below_eid, rc_dec_uncertain_below_eid, live_count_uncertain, full_branch_post);
        return Ok(None);
    }}; }
    let Some(br) = state.branches.get(branch) else { bail_clone!(); };
    if uncertain_own_branches.contains(branch) { bail_clone!(); }
    let Ok(src_node) = lookup_node(&br.tree, src_path) else { bail_clone!(); };
    let Some(src_cnt) = node_block_count_fast(&src_node, blk_slices) else { bail_clone!(); };
    let existing_dst = lookup_node(&br.tree, dst_path).ok();
    if let Some(ref d) = existing_dst {
        let Some(dc) = node_block_count_fast(d, blk_slices) else { bail_clone!(); };
        if dc > MAX_FAST_CLONE_BLOCKS { bail_clone!(); }
    }
    if src_cnt > MAX_FAST_CLONE_BLOCKS {
        if let Some(res) = crate::fast_clone_large::try_apply_large_clone_file_to_wal_maps(
            state, branch, &src_node, existing_dst.as_ref(), buf, blk_slices, init_eid,
            wal_upserted, wal_extents, wal_dedup, wal_removed, wal_rc_deltas,
            rc_inc_uncertain_below_eid, *rc_dec_uncertain_below_eid, full_branch_post, large_clones,
        )? {
            return Ok(res);
        }
        bail_clone!();
    }

    let src_blks = resolve_node_blocks(&src_node, buf, blk_slices)?;
    let mut src_eids: AHashMap<ExtentId, u64> = AHashMap::new();
    for bref in src_blks.values() {
        *src_eids.entry(bref.extent_id).or_insert(0) += 1;
    }
    let mut dst_eids: AHashMap<ExtentId, u64> = AHashMap::new();
    if let Some(ref d) = existing_dst {
        if matches!(d.kind, NodeKind::File { .. }) {
            let dblks = resolve_node_blocks(d, buf, blk_slices)?;
            for bref in dblks.values() {
                *dst_eids.entry(bref.extent_id).or_insert(0) += 1;
            }
        }
    }

    for (&eid, &cnt) in &src_eids {
        if cnt > 0 && !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
        }
    }
    if br.overlay_base_snap.is_some() {
        let mut next_own = br.own_extents.clone();
        for (&eid, &cnt) in &src_eids {
            if cnt > 0 {
                *next_own.entry(eid).or_insert(0) += cnt;
            }
        }
        for (&eid, &cnt) in &dst_eids {
            if cnt == 0 { continue; }
            if let Some(cur) = next_own.get_mut(&eid) {
                let take = (*cur).min(cnt);
                if *cur > take { *cur -= take; } else { next_own.remove(&eid); }
                if take > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) -= take as i64;
                    maybe_evict_wal_dedup_on_dec(eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, *rc_dec_uncertain_below_eid);
                }
            }
        }
        return Ok(Some((branch.to_string(), next_own)));
    }
    for (&eid, &cnt) in &dst_eids {
        if cnt > 0 && !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
            maybe_evict_wal_dedup_on_dec(eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, *rc_dec_uncertain_below_eid);
        }
    }
    if !matches!(full_branch_post.get(branch), Some(None)) {
        let post = full_branch_post.entry(branch.to_string()).or_insert_with(|| Some(OwnExtentMap::new())).as_mut().unwrap();
        for (&eid, &cnt) in &src_eids { if eid >= init_eid && cnt > 0 { *post.entry(eid).or_insert(0) += cnt; } }
        for (&eid, &cnt) in &dst_eids {
            if eid >= init_eid && cnt > 0 {
                if let Some(cur) = post.get_mut(&eid) { if *cur > cnt { *cur -= cnt; } else { post.remove(&eid); } }
            }
        }
    }
    Ok(None)
}

/// Exact WAL tracking for `MetaPolicyOp::ResetBranch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_reset_branch_to_wal_maps(
    state: &VolumeState,
    name: &str,
    base_snap_name: &str,
    next_eid: ExtentId,
    uncertain_own_branches: &mut AHashSet<String>,
    uncertain_own_snaps: &AHashSet<String>,
    wal_upserted: &AHashMap<ExtentId, ExtentRecord>,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    rc_dec_uncertain_below_eid: &mut ExtentId,
    live_count_uncertain: &mut bool,
    full_branch_post: &mut crate::fast_rollback_chain::FullPostMap,
    large_clones: &mut crate::fast_clone_large::LargeCloneTrack,
) {
    let old_known_ov = state.branches.get(name).map(|br| {
        br.overlay_base_snap.as_deref().map(|b| !large_clones.has_branch(name) || state.snapshots.contains_key(b)).unwrap_or(false)
            && !uncertain_own_branches.contains(name)
            && br.own_extents.keys().all(|&e| e >= *rc_dec_uncertain_below_eid)
    }).unwrap_or(false);
    let base_known = state.snapshots.get(base_snap_name).map(|sn| {
        match sn.overlay_base_snap.as_deref() {
            None => true,
            Some(rb) => state.snapshots.contains_key(rb) && !uncertain_own_snaps.contains(base_snap_name),
        }
    }).unwrap_or(false);

    if old_known_ov && base_known {
        if let Some(br) = state.branches.get(name) {
            for (&eid, &cnt) in &br.own_extents {
                if cnt > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                }
                maybe_evict_wal_dedup_on_dec(eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, *rc_dec_uncertain_below_eid);
            }
        }
        if let Some(sn) = state.snapshots.get(base_snap_name) {
            if sn.overlay_base_snap.is_some() {
                for (&eid, &cnt) in &sn.own_extents {
                    if cnt > 0 && !wal_removed.contains(&eid) {
                        *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                    }
                }
            }
        }
        large_clones.on_branch_fork(base_snap_name, name);
        uncertain_own_branches.remove(name);
        full_branch_post.remove(name);
    } else {
        uncertain_own_branches.insert(name.to_string());
        full_branch_post.insert(name.to_string(), None);
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        *rc_dec_uncertain_below_eid = (*rc_dec_uncertain_below_eid).max(next_eid);
        *live_count_uncertain = true;
    }
}

/// Fast inspect for a full (pre-checkpoint) snapshot whose `ckpt_m.exclusive_bytes == 0`
/// when WAL contains tree-dependent ops like `CloneFile` that freed zero pre-checkpoint extents.
pub(crate) fn try_fast_inspect_dirty_full_snapshot(
    file: &File,
    sb: &Superblock,
    snap_name: &str,
    ckpt_m: &BinRefMetrics,
) -> RafsResult<Option<SnapshotInspect>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 || ckpt_m.exclusive_bytes != 0 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else {
        return Ok(None);
    };
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    let exclusive_bytes = match crate::fast_full_cancel::compute_dirty_full_snap_exclusive_bytes(file, sb, &hdr, ckpt_m, init_eid, &wal)? {
        Some(v) => v,
        None => match crate::fast_snap_dirty_r18::compute_dirty_full_snap_exclusive_bytes_exact(file, sb, &hdr, &state, snap_name, ckpt_m, init_eid, &wal, &buf, &blk_slices)? {
            Some(v) => v,
            None => return Ok(None),
        },
    };
    let Some(sn) = state.snapshots.get(snap_name) else {
        return Ok(None);
    };
    Ok(Some(SnapshotInspect {
        meta: sn.meta.clone(),
        file_blocks: ckpt_m.file_blocks,
        unique_extents: ckpt_m.unique_extents,
        logical_bytes: ckpt_m.logical_bytes,
        exclusive_bytes,
    }))
}

/// Tree-assisted exact dirty `VolumeSummary` fallback for WAL ops such as `CloneFile`
/// that require looking up file blocks to determine exact refcount deltas.
pub(crate) fn try_open_volume_summary_tree_dirty(
    file: &File,
    sb: &Superblock,
    mut report: RecoveryReport,
) -> RafsResult<Option<VolumeSummary>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some(tail) = read_rbin3_tail_v2(file, sb)? else {
        return Ok(None);
    };
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else {
        return Ok(None);
    };
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    if wal.live_count_uncertain
        || wal.rc_dec_uncertain_below_eid > 0
        || !wal.wal_removed.is_empty()
        || wal.has_free_slots_delta
    {
        return Ok(None);
    }

    let mut touched: AHashSet<ExtentId> = AHashSet::new();
    touched.extend(wal.wal_upserted.keys().copied());
    touched.extend(wal.wal_rc_deltas.keys().copied());
    if touched.len() > MAX_TREE_DIRTY_SUMMARY_TOUCHED {
        return Ok(None);
    }

    let mut live_extents = hdr.extent_count as i64;
    let mut live_bytes = hdr.live_extent_bytes as i64;
    let mut free_index = free_index_from_slots(&tail.free_slots);
    for eid in touched {
        let disk_rec = if eid < init_eid {
            bsearch_extent_record_on_disk(file, sb, &hdr, eid)?
        } else {
            None
        };
        let was_live = disk_rec.is_some();
        let Some((rc_lb, is_exact, cur_plen)) =
            resolve_live_refcount_bound(file, sb, &hdr, eid, &wal)?
        else {
            return Ok(None);
        };
        if rc_lb == 0 && !is_exact {
            return Ok(None);
        }
        let overlaps_other_upsert = |off: u64, len: u64, self_eid: ExtentId| -> bool {
            let end = off.saturating_add(len);
            wal.wal_upserted.iter().any(|(&oe, r)| oe != self_eid && r.offset < end && r.offset.saturating_add(r.alloc_len) > off)
        };
        if was_live && rc_lb == 0 {
            let dr = disk_rec.unwrap();
            if overlaps_other_upsert(dr.offset, dr.alloc_len, eid) { return Ok(None); }
            live_extents -= 1;
            live_bytes -= dr.payload_len as i64;
            free_index_insert(&mut free_index, dr.offset, dr.alloc_len);
        } else if !was_live && rc_lb > 0 {
            live_extents += 1;
            live_bytes += cur_plen as i64;
        } else if !was_live && rc_lb == 0 {
            if let Some(up) = wal.wal_upserted.get(&eid) {
                if overlaps_other_upsert(up.offset, up.alloc_len, eid) { return Ok(None); }
                free_index_insert(&mut free_index, up.offset, up.alloc_len);
            }
        }
    }

    let health = if report.degraded_ro && matches!(state.health, HealthState::Healthy) {
        HealthState::DegradedReadOnly {
            reason: "superblock degraded_ro latched".into(),
            detected_at_ms: now_ms(),
        }
    } else {
        state.health
    };
    let mut branches = BTreeMap::new();
    let mut empty_overlay_branches = BTreeSet::new();
    let mut full_branches = BTreeSet::new();
    for (k, b) in state.branches {
        if b.overlay_base_snap.is_none() { full_branches.insert(k.clone()); }
        else if b.own_extents.is_empty() && !wal.large_clones.has_branch(&k) { empty_overlay_branches.insert(k.clone()); }
        branches.insert(k, b.meta);
    }
    let mut snapshots = BTreeMap::new();
    let mut empty_overlay_snapshots = BTreeSet::new();
    let mut full_snapshots = BTreeSet::new();
    for (k, s) in state.snapshots {
        if s.overlay_base_snap.is_none() { full_snapshots.insert(k.clone()); }
        else if s.own_extents.is_empty() && !wal.large_clones.has_snap(&k) { empty_overlay_snapshots.insert(k.clone()); }
        snapshots.insert(k, s.meta);
    }
    let mut sb_out = sb.clone();
    sb_out.commit_seq = wal.last_seq;
    report.replayed_wal_frames = wal.n_frames;
    report.final_commit_seq = wal.last_seq;
    Ok(Some(VolumeSummary {
        superblock: sb_out,
        recovery: report,
        health,
        branches,
        snapshots,
        checkpoints: state.checkpoints,
        guardrails: state.guardrails,
        audit_log: state.audit_log,
        live_extents: live_extents.max(0) as usize,
        live_extent_bytes: live_bytes.max(0) as u64,
        free_slots_count: free_index_len(&free_index),
        dedup_enabled: state.dedup_enabled,
        dedup_hits: wal.dedup_hits,
        dedup_saved_bytes: wal.dedup_saved,
        empty_overlay_branches,
        full_branches,
        full_snapshots,
        empty_overlay_snapshots,
    }))
}
