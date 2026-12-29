use crate::bin_codec::{parse_rbin3_header, BinSnapshotMeta, Rbin3Header, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE, RBIN3_MAGIC};
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::{bsearch_extent_record_on_disk, maybe_evict_wal_dedup_on_dec, FastWriteWalReplay};
use crate::fast_quota_inspect::{check_rc_equals, diff_overlay_nodes_ex};
use crate::fast_summary_dirty::{apply_own_rc_vec, ExactDirtyState};
use crate::tree::FsNode;
use crate::tree_reader::BlkSliceMap;
use crate::wal_replay_r8::{MergeWalOp, PromoteWalOp};
use ahash::{AHashMap, AHashSet};
use crate::ref_metrics::BinRefMetrics;
use rafs_core::{ExtentId, RafsResult, Superblock};
use rafs_storage::read_exact_at;
use std::fs::File;
use rafs_storage::ExtentRecord;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Collects checkpoint full snapshots whose `unique_extents == hdr.extent_count`.
/// While at least one such immutable covering snapshot survives, no pre-checkpoint extent
/// (`eid < init_eid`) can ever drop to refcount 0.
pub(crate) fn collect_covering_pre_ckpt_snaps(
    snaps: &BTreeMap<String, BinSnapshotMeta>, ckpt_extent_count: u32,
) -> AHashSet<String> {
    snaps.iter().filter(|(_, s)| {
        s.overlay_base_snap.is_none()
            && s.metrics.as_ref().map(|m| m.unique_extents == ckpt_extent_count as usize).unwrap_or(false)
    }).map(|(k, _)| k.clone()).collect()
}

/// Registers a safety snapshot created from a FULL target branch into `post_ckpt_full_snaps`
/// whenever that branch's post-checkpoint extent multiset is known.
pub(crate) fn register_safety_full_snap_dirty(
    st: &mut ExactDirtyState<'_>, target_branch: &str, safety_snap_name: &str, old_ov: &Option<String>,
) {
    if old_ov.is_none() && !st.full_branch_post_unknown.contains(target_branch) {
        let post_own = st.full_branch_post_counts.get(target_branch).cloned().unwrap_or_default();
        st.post_ckpt_full_snaps.insert(safety_snap_name.to_string(), post_own);
    }
}

fn filter_post_ckpt(own: &OwnExtentMap, init_eid: ExtentId) -> OwnExtentMap {
    own.iter()
        .filter(|(&e, &c)| e >= init_eid && c > 0)
        .map(|(&e, &c)| (e, c))
        .collect()
}

/// Exact dirty-WAL step for `MetaPolicyOp::PromoteBranch`, registering both safety full snapshots
/// and promoted post-checkpoint FULL branches for paired deletion cancellation.
pub(crate) fn step_exact_dirty_promote(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    op: &PromoteWalOp,
) -> RafsResult<bool> {
    let Some((old_ov, old_own)) = br_ov.get(&op.target_branch).cloned() else {
        return Ok(false);
    };
    let Some((src_ov, src_own)) = br_ov.get(&op.source_branch).cloned() else {
        return Ok(false);
    };
    register_safety_full_snap_dirty(st, &op.target_branch, &op.safety_snap_name, &old_ov);
    sn_ov.insert(op.safety_snap_name.clone(), (old_ov.clone(), old_own));
    if old_ov.is_some() {
        st.post_ckpt_full_branches.insert(op.target_branch.clone());
    }
    let src_pre_ov = src_ov
        .as_deref()
        .map(|b| st.pre_ckpt_full_snaps.contains(b))
        .unwrap_or(false);
    let src_full_known =
        src_ov.is_none() && !st.full_branch_post_unknown.contains(&op.source_branch);
    if src_pre_ov {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
        if !apply_own_rc_vec(st, &src_own, 1)? {
            return Ok(false);
        }
        let pe = filter_post_ckpt(&src_own, st.init_eid);
        st.full_branch_post_counts.insert(op.target_branch.clone(), pe);
        st.full_branch_post_unknown.remove(&op.target_branch);
    } else if src_full_known {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
        let pe = st
            .full_branch_post_counts
            .get(&op.source_branch)
            .cloned()
            .unwrap_or_default();
        if !apply_own_rc_vec(st, &pe, 1)? {
            return Ok(false);
        }
        st.full_branch_post_counts.insert(op.target_branch.clone(), pe);
        st.full_branch_post_unknown.remove(&op.target_branch);
    } else {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
        st.full_branch_post_unknown.insert(op.target_branch.clone());
    }
    br_ov.insert(op.target_branch.clone(), (None, OwnExtentMap::new()));
    Ok(true)
}

/// Exact dirty-WAL step for `MetaPolicyOp::MergeBranch`, registering safety full snapshots
/// and exact post-ckpt counts whenever one merge side is an unmodified pre-checkpoint overlay.
pub(crate) fn step_exact_dirty_merge(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    op: &MergeWalOp,
) -> RafsResult<bool> {
    let Some((old_ov, old_own)) = br_ov.get(&op.target_branch).cloned() else {
        return Ok(false);
    };
    let Some((src_ov, src_own)) = br_ov.get(&op.source_branch).cloned() else {
        return Ok(false);
    };
    register_safety_full_snap_dirty(st, &op.target_branch, &op.safety_snap_name, &old_ov);
    sn_ov.insert(op.safety_snap_name.clone(), (old_ov.clone(), old_own.clone()));
    if old_ov.is_some() {
        st.post_ckpt_full_branches.insert(op.target_branch.clone());
    }
    let src_pre_ov = src_ov
        .as_deref()
        .map(|b| st.pre_ckpt_full_snaps.contains(b))
        .unwrap_or(false);
    let src_full_known =
        src_ov.is_none() && !st.full_branch_post_unknown.contains(&op.source_branch);
    let tgt_pre_ov = old_ov
        .as_deref()
        .map(|b| st.pre_ckpt_full_snaps.contains(b))
        .unwrap_or(false);
    let tgt_full_known =
        old_ov.is_none() && !st.full_branch_post_unknown.contains(&op.target_branch);

    if let Some(ok) = crate::fast_snap_dirty_r18::try_step_exact_dirty_merge_fast_forward(st, br_ov, op, &old_ov, &src_ov, &src_own, tgt_full_known)? { return Ok(ok); }
    if tgt_pre_ov && old_own.is_empty() && (src_pre_ov || src_full_known) {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
        let pe = if src_pre_ov {
            if !apply_own_rc_vec(st, &src_own, 1)? {
                return Ok(false);
            }
            filter_post_ckpt(&src_own, st.init_eid)
        } else {
            let p = st
                .full_branch_post_counts
                .get(&op.source_branch)
                .cloned()
                .unwrap_or_default();
            if !apply_own_rc_vec(st, &p, 1)? {
                return Ok(false);
            }
            p
        };
        st.full_branch_post_counts.insert(op.target_branch.clone(), pe);
        st.full_branch_post_unknown.remove(&op.target_branch);
    } else if src_pre_ov && src_own.is_empty() && (tgt_pre_ov || tgt_full_known) {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
        let pe = if tgt_pre_ov {
            if !apply_own_rc_vec(st, &old_own, 1)? {
                return Ok(false);
            }
            filter_post_ckpt(&old_own, st.init_eid)
        } else {
            let p = st
                .full_branch_post_counts
                .get(&op.target_branch)
                .cloned()
                .unwrap_or_default();
            if !apply_own_rc_vec(st, &p, 1)? {
                return Ok(false);
            }
            p
        };
        st.full_branch_post_counts.insert(op.target_branch.clone(), pe);
        st.full_branch_post_unknown.remove(&op.target_branch);
    } else if (src_pre_ov || src_full_known) && (tgt_pre_ov || tgt_full_known) {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
        let mut post: AHashSet<ExtentId> = AHashSet::new();
        for &e in src_own.keys().chain(old_own.keys()) {
            if e >= st.init_eid {
                post.insert(e);
            }
        }
        if let Some(pe) = st.full_branch_post_counts.get(&op.source_branch) {
            post.extend(pe.keys().copied());
        }
        if let Some(pe) = st.full_branch_post_counts.get(&op.target_branch) {
            post.extend(pe.keys().copied());
        }
        st.rc_inc_uncertain_eids.extend(post.iter().copied());
        st.full_branch_post_unknown.insert(op.target_branch.clone());
    } else {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
        st.full_branch_post_unknown.insert(op.target_branch.clone());
    }
    br_ov.insert(op.target_branch.clone(), (None, OwnExtentMap::new()));
    Ok(true)
}

/// Exact dirty-WAL deletion for overlay or paired post-ckpt FULL snapshots.
pub(crate) fn try_cancel_delete_full_snap_dirty(
    st: &mut ExactDirtyState<'_>,
    br_ov: &AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    name: &str,
) -> RafsResult<bool> {
    let has_dep = br_ov.values().any(|(b, _)| b.as_deref() == Some(name))
        || sn_ov.values().any(|(b, _)| b.as_deref() == Some(name));
    if has_dep {
        return Ok(false);
    }
    st.pre_ckpt_full_snaps.remove(name);
    st.covering_pre_ckpt_snaps.remove(name);
    let paired_post = st.post_ckpt_full_snaps.remove(name);
    match sn_ov.remove(name) {
        Some((Some(_), own)) => apply_own_rc_vec(st, &own, -1),
        Some((None, _))
            if st.rc_dec_uncertain_below == 0
                && (!st.pre_ckpt_rc_dec_seen || !st.covering_pre_ckpt_snaps.is_empty()) =>
        {
            let Some(post_own) = paired_post else { return Ok(false); };
            apply_own_rc_vec(st, &post_own, -1)
        }
        _ => Ok(false),
    }
}

/// Exact dirty-WAL deletion for overlay branches or paired post-ckpt FULL branches.
pub(crate) fn try_cancel_delete_full_branch_dirty(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    name: &str,
) -> RafsResult<bool> {
    let was_post_full = st.post_ckpt_full_branches.remove(name);
    let was_unknown = st.full_branch_post_unknown.remove(name);
    let post_own = st.full_branch_post_counts.remove(name).unwrap_or_default();
    match br_ov.remove(name) {
        Some((Some(_), own)) => apply_own_rc_vec(st, &own, -1),
        Some((None, _))
            if was_post_full
                && !was_unknown
                && st.rc_dec_uncertain_below == 0
                && (!st.pre_ckpt_rc_dec_seen || !st.covering_pre_ckpt_snaps.is_empty()) =>
        {
            apply_own_rc_vec(st, &post_own, -1)
        }
        _ => Ok(false),
    }
}

/// Merkle-pruned O(|diff|) check whether `new_root` dropped any pre-checkpoint extent (`< init_eid`)
/// compared to `old_root`. Returns `Ok(true)` conservatively if diff exceeds `MAX_FAST_DIFF_EXTENTS`.
pub(crate) fn tree_diff_removes_pre_ckpt(
    old_root: &Arc<FsNode>,
    new_root: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    init_eid: ExtentId,
) -> RafsResult<bool> {
    let (mut inode_delta, mut eb, mut el) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    if !diff_overlay_nodes_ex(old_root, new_root, buf, slices, init_eid, true, &mut inode_delta, &mut eb, &mut el, &mut added, &mut removed)? {
        return Ok(true);
    }
    for (&eid, &rem_c) in &removed {
        if eid < init_eid && rem_c > added.get(&eid).copied().unwrap_or(0) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Registers a safety snapshot created from a FULL branch into `post_ckpt_full_snaps` for
/// `dedup_index_disk::replay_wal_for_fast_write_opts` when `new_root` dropped zero pre-ckpt extents.
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_safety_full_snap_wal(
    old_is_full: bool, safety_snap_name: &str, old_tgt_post: Option<OwnExtentMap>,
    old_root: Option<&Arc<FsNode>>, new_root: Option<&Arc<FsNode>>, buf: &[u8],
    slices: &BlkSliceMap, init_eid: ExtentId, post_ckpt_full_snaps: &mut AHashMap<String, OwnExtentMap>,
) -> RafsResult<()> {
    if !old_is_full {
        return Ok(());
    }
    let (Some(post_map), Some(oroot), Some(nroot)) = (old_tgt_post, old_root, new_root) else {
        return Ok(());
    };
    if !tree_diff_removes_pre_ckpt(oroot, nroot, buf, slices, init_eid)? {
        post_ckpt_full_snaps.insert(safety_snap_name.to_string(), post_map);
    }
    Ok(())
}

/// Paired deletion cancellation for a post-ckpt FULL branch in `dedup_index_disk.rs`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_cancel_delete_full_branch_wal(
    name: &str, post_ckpt_full_branches: &mut AHashSet<String>,
    full_branch_post: &mut crate::fast_rollback_chain::FullPostMap, no_pre_dec: bool,
    wal_removed: &AHashSet<ExtentId>, wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    wal_upserted: &AHashMap<ExtentId, ExtentRecord>, wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>, rc_dec_uncertain_below_eid: ExtentId,
) -> bool {
    let was_post_full = post_ckpt_full_branches.remove(name);
    let post_entry = full_branch_post.remove(name);
    if !was_post_full || !no_pre_dec {
        return false;
    }
    let Some(Some(post_map)) = post_entry else {
        return false;
    };
    for (&eid, &cnt) in &post_map {
        if cnt > 0 && !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
        }
        maybe_evict_wal_dedup_on_dec(
            eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, rc_dec_uncertain_below_eid,
        );
    }
    true
}

/// Verifies every pre-checkpoint extent with a negative WAL refcount delta still has
/// `disk_rc + delta >= 1`, guaranteeing paired immutable-snapshot deletion cannot drop it to 0.
pub(crate) fn pre_ckpt_decs_survive_on_disk(
    file: &File,
    sb: &Superblock,
    init_eid: ExtentId,
    wal_rc_deltas: &AHashMap<ExtentId, i64>,
) -> RafsResult<bool> {
    let decs: Vec<(ExtentId, i64)> = wal_rc_deltas
        .iter()
        .filter(|&(&e, &d)| e < init_eid && d < 0)
        .map(|(&e, &d)| (e, d))
        .collect();
    if decs.is_empty() {
        return Ok(true);
    }
    if decs.len() > 256 || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(false);
    }
    let mut hbuf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hbuf)?;
    if &hbuf[..5] != RBIN3_MAGIC {
        return Ok(false);
    }
    let hdr = parse_rbin3_header(&hbuf)?;
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(false);
    }
    for (eid, d) in decs {
        let Some(rec) = bsearch_extent_record_on_disk(file, sb, &hdr, eid)? else {
            return Ok(false);
        };
        if (rec.refcount as i64) + d < 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Exact O(|pre_dec|) exclusive bytes for a covering pre-ckpt snapshot (`ckpt_m.exclusive_bytes == 0`)
/// after pre-checkpoint extents were overwritten/decremented and any immutable post-ckpt snaps cancelled.
pub(crate) fn compute_dirty_full_snap_exclusive_bytes(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    ckpt_m: &BinRefMetrics,
    init_eid: ExtentId,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<u64>> {
    if wal.rc_dec_uncertain_below_eid > 0 || wal.wal_removed.iter().any(|&e| e < init_eid) {
        return Ok(None);
    }
    let pre_decs: Vec<ExtentId> = wal
        .wal_rc_deltas
        .iter()
        .filter(|&(&e, &d)| e < init_eid && d < 0)
        .map(|(&e, _)| e)
        .collect();
    if pre_decs.is_empty() {
        return Ok(Some(0));
    }
    if pre_decs.len() > 256
        || wal.rc_inc_uncertain_below_eid > 0
        || ckpt_m.file_blocks != ckpt_m.unique_extents
        || ckpt_m.unique_extents != hdr.extent_count as usize
    {
        return Ok(None);
    }
    let mut excl = 0u64;
    for eid in pre_decs {
        let Some((is_excl, plen)) = check_rc_equals(file, sb, hdr, eid, 1, wal)? else {
            return Ok(None);
        };
        if is_excl {
            excl = excl.saturating_add(plen as u64);
        }
    }
    Ok(Some(excl))
}
