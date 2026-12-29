use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::{
    bsearch_extent_record_on_disk, replay_wal_for_fast_write_opts, FastWriteWalReplay,
};
use crate::fast_quota_inspect::{
    check_rc_equals, diff_overlay_nodes_ex, resolve_extent_len, MAX_FAST_DIFF_EXTENTS,
    MAX_FAST_OWN_EXTENTS,
};
use crate::fast_rollback_chain::{known_branch_post_extents, FullPostMap};
use crate::ref_metrics::{BinRefMetrics, FastRefView};
use crate::snapshot::SnapshotInspect;
use crate::state::VolumeState;
use crate::tree::FsNode;
use crate::tree_reader::{read_rbin3_trees_with_head, BlkSliceMap};
use ahash::{AHashMap, AHashSet};
use rafs_core::{BranchMeta, ExtentId, RafsResult, SnapSeq, Superblock};
use std::fs::File;
use std::sync::Arc;

/// Exact WAL tracking for `CreateSnapshot` / `CreateCheckpoint` on any branch.
/// For full branches with known `full_branch_post`, keeps `rc_inc_uncertain_below_eid` at `init_eid`
/// (instead of `next_eid`) and records exact post-checkpoint `+cnt` into `wal_rc_deltas`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_snap_create_to_wal_maps(
    state: &VolumeState,
    source_branch: &str,
    snap_name: &str,
    init_eid: ExtentId,
    next_eid: ExtentId,
    pre_ckpt_full_snaps: &mut AHashSet<String>,
    uncertain_own_branches: &AHashSet<String>,
    uncertain_own_snaps: &mut AHashSet<String>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    full_branch_post: &FullPostMap,
    post_ckpt_full_snaps: &mut AHashMap<String, OwnExtentMap>,
) {
    let Some(br) = state.branches.get(source_branch) else {
        uncertain_own_snaps.insert(snap_name.to_string());
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        return;
    };
    if br.overlay_base_snap.is_some() {
        if !uncertain_own_branches.contains(source_branch) {
            for (&eid, &cnt) in &br.own_extents {
                if cnt > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                }
            }
            uncertain_own_snaps.remove(snap_name);
        } else {
            uncertain_own_snaps.insert(snap_name.to_string());
            *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        }
        return;
    }
    if let Some(post_map) = known_branch_post_extents(
        state, source_branch, init_eid, pre_ckpt_full_snaps, uncertain_own_branches, full_branch_post,
    ) {
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
        for (&eid, &cnt) in &post_map {
            if cnt > 0 && !wal_removed.contains(&eid) {
                *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
            }
        }
        if post_map.is_empty() {
            pre_ckpt_full_snaps.insert(snap_name.to_string());
        }
        post_ckpt_full_snaps.insert(snap_name.to_string(), post_map);
    } else {
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
    }
}

enum CkptRefAnchor {
    Branch(String, BinRefMetrics),
    Snapshot(String, BinRefMetrics),
}

fn pick_ckpt_ref_anchor(view: &FastRefView, prefer_branch: Option<&str>) -> Option<CkptRefAnchor> {
    if let Some(bname) = prefer_branch {
        if let Some(m) = view.branches.get(bname).and_then(|b| b.ckpt_metrics.as_ref()) {
            if m.exclusive_bytes == 0 {
                return Some(CkptRefAnchor::Branch(bname.to_string(), m.clone()));
            }
        }
    }
    if let Some(m) = view.branches.get("main").and_then(|b| b.ckpt_metrics.as_ref()) {
        if m.exclusive_bytes == 0 {
            return Some(CkptRefAnchor::Branch("main".to_string(), m.clone()));
        }
    }
    for (sname, s) in &view.snapshots {
        if s.overlay_base_snap.is_none() {
            if let Some(m) = s.metrics.as_ref() {
                if m.exclusive_bytes == 0 {
                    return Some(CkptRefAnchor::Snapshot(sname.clone(), m.clone()));
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn compute_diff_metrics_against_ckpt_ref(
    file: &File,
    sb: &Superblock,
    hdr: &crate::bin_codec::Rbin3Header,
    ckpt_root: &Arc<FsNode>,
    ckpt_m: &BinRefMetrics,
    ckpt_was_full: bool,
    target_root: &Arc<FsNode>,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    wal: &FastWriteWalReplay,
    override_exclusive: Option<u64>,
) -> RafsResult<Option<BinRefMetrics>> {
    if override_exclusive.is_none() && wal.rc_dec_uncertain_below_eid > 0 {
        return Ok(None);
    }
    let (mut inode_delta, mut extra_blocks, mut extra_logical) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    let ckpt_covers = ckpt_m.unique_extents == hdr.extent_count as usize;
    if !diff_overlay_nodes_ex(
        ckpt_root, target_root, buf, blk_slices, init_eid, ckpt_covers,
        &mut inode_delta, &mut extra_blocks, &mut extra_logical, &mut added, &mut removed,
    )? {
        return Ok(None);
    }
    let mut all_eids: AHashSet<ExtentId> = AHashSet::with_capacity(added.len() + removed.len());
    all_eids.extend(added.keys().copied());
    all_eids.extend(removed.keys().copied());
    if all_eids.len() > MAX_FAST_DIFF_EXTENTS {
        return Ok(None);
    }
    if override_exclusive.is_none() {
        for (&eid, &delta) in &wal.wal_rc_deltas {
            if eid < init_eid && delta < 0 && !all_eids.contains(&eid) {
                return Ok(None);
            }
        }
        for &eid in &wal.wal_removed {
            if eid < init_eid && !all_eids.contains(&eid) {
                return Ok(None);
            }
        }
    }

    let mut file_blocks_delta = extra_blocks;
    let mut logical_delta = extra_logical;
    let mut uniq_ext_delta = 0i64;
    let mut uniq_bytes_delta = 0i64;
    let mut exclusive_bytes = override_exclusive.unwrap_or(0);

    for eid in all_eids {
        let add_c = added.get(&eid).copied().unwrap_or(0);
        let rem_c = removed.get(&eid).copied().unwrap_or(0);
        let dc = add_c as i64 - rem_c as i64;
        let Some(plen) = resolve_extent_len(file, sb, hdr, eid, wal)? else {
            return Ok(None);
        };
        file_blocks_delta += dc;
        logical_delta += dc * (plen as i64);

        if eid >= init_eid {
            if rem_c != 0 || add_c == 0 {
                return Ok(None);
            }
            uniq_ext_delta += 1;
            uniq_bytes_delta += plen as i64;
            if override_exclusive.is_none() {
                let Some((is_excl, _)) = check_rc_equals(file, sb, hdr, eid, add_c, wal)? else {
                    return Ok(None);
                };
                if is_excl {
                    exclusive_bytes = exclusive_bytes.saturating_add(plen as u64);
                }
            }
            continue;
        }

        let wd = wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
        if rem_c > 0 && add_c == 0 {
            let held_by_added_clone = extra_blocks > 0
                && crate::fast_clone_large::added_large_clone_holds_pre_eid(
                    ckpt_root, target_root, buf, blk_slices, eid,
                );
            if !held_by_added_clone {
                let ckpt_single = ckpt_m.file_blocks == ckpt_m.unique_extents;
                let pigeonhole_zero = if ckpt_single {
                    true
                } else {
                    match bsearch_extent_record_on_disk(file, sb, hdr, eid)? {
                        Some(rec) => rem_c >= if ckpt_was_full { rec.refcount.saturating_sub(1) } else { rec.refcount },
                        None => return Ok(None),
                    }
                };
                if !pigeonhole_zero {
                    return Ok(None);
                }
                uniq_ext_delta -= 1;
                uniq_bytes_delta -= plen as i64;
            }
        } else if add_c > 0 && rem_c == 0 {
            if ckpt_m.unique_extents != hdr.extent_count as usize {
                return Ok(None);
            }
            if override_exclusive.is_none() && (wd < 0 || wal.wal_removed.contains(&eid)) {
                return Ok(None);
            }
        } else if add_c > 0 && rem_c > 0 {
            if override_exclusive.is_none() && (wd < 0 || wal.wal_removed.contains(&eid)) {
                return Ok(None);
            }
        }
    }

    let unique_bytes = (ckpt_m.unique_bytes as i64 + uniq_bytes_delta).max(0) as u64;
    if exclusive_bytes > unique_bytes {
        return Ok(None);
    }
    Ok(Some(BinRefMetrics {
        inode_count: (ckpt_m.inode_count as i64 + inode_delta).max(0) as u64,
        file_blocks: (ckpt_m.file_blocks as i64 + file_blocks_delta).max(0) as usize,
        unique_extents: (ckpt_m.unique_extents as i64 + uniq_ext_delta).max(0) as usize,
        logical_bytes: (ckpt_m.logical_bytes as i64 + logical_delta).max(0) as u64,
        unique_bytes,
        shared_bytes: unique_bytes - exclusive_bytes,
        exclusive_bytes,
    }))
}

fn compute_overlay_exclusive_fast(
    file: &File,
    sb: &Superblock,
    hdr: &crate::bin_codec::Rbin3Header,
    own: &OwnExtentMap,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<u64>> {
    if own.len() > MAX_FAST_OWN_EXTENTS {
        return Ok(None);
    }
    let mut excl = 0u64;
    for (&eid, &cnt) in own {
        if cnt == 0 {
            continue;
        }
        let Some((is_excl, plen)) = check_rc_equals(file, sb, hdr, eid, cnt, wal)? else {
            return Ok(None);
        };
        if is_excl {
            excl = excl.saturating_add(plen as u64);
        }
    }
    Ok(Some(excl))
}

fn extract_ckpt_root(state: &VolumeState, anchor: &CkptRefAnchor) -> Option<(Arc<FsNode>, BinRefMetrics, bool)> {
    match anchor {
        CkptRefAnchor::Branch(b, m) => state
            .branches
            .get(b)
            .map(|br| (Arc::clone(&br.tree.root), m.clone(), br.overlay_base_snap.is_none())),
        CkptRefAnchor::Snapshot(s, m) => state
            .snapshots
            .get(s)
            .map(|sn| (Arc::clone(&sn.tree.root), m.clone(), sn.overlay_base_snap.is_none())),
    }
}

/// Fast O(|diff|) inspect for post-checkpoint FULL snapshots (`s_main_new`, ckpt snaps,
/// `safety-rollback-main`, `safety-merge-main`, `safety-promote-main`) and overlay snapshots
/// whose base is a post-checkpoint full snapshot.
pub(crate) fn try_fast_inspect_post_ckpt_snapshot(
    file: &File,
    sb: &Superblock,
    view: &FastRefView,
    snap_name: &str,
) -> RafsResult<Option<SnapshotInspect>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some(sn_v) = view.snapshots.get(snap_name) else { return Ok(None); };
    let prefer_br = Some(sn_v.meta.source_branch.as_str());
    let Some(anchor) = pick_ckpt_ref_anchor(view, prefer_br) else { return Ok(None); };

    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else {
        return Ok(None);
    };
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 { return Ok(None); }
    let Some((ckpt_root, ckpt_m, ckpt_was_full)) = extract_ckpt_root(&state, &anchor) else {
        return Ok(None);
    };
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    let Some(cur_sn) = state.snapshots.get(snap_name) else { return Ok(None); };
    let override_excl = if cur_sn.overlay_base_snap.is_some() {
        if wal.uncertain_own_snaps.contains(snap_name) {
            return Ok(None);
        }
        let Some(e) = compute_overlay_exclusive_fast(file, sb, &hdr, &cur_sn.own_extents, &wal)? else {
            return Ok(None);
        };
        Some(e)
    } else {
        None
    };
    let Some(m) = compute_diff_metrics_against_ckpt_ref(
        file, sb, &hdr, &ckpt_root, &ckpt_m, ckpt_was_full, &cur_sn.tree.root,
        &buf, &blk_slices, init_eid, &wal, override_excl,
    )? else {
        return Ok(None);
    };
    Ok(Some(SnapshotInspect {
        meta: cur_sn.meta.clone(),
        file_blocks: m.file_blocks,
        unique_extents: m.unique_extents,
        logical_bytes: m.logical_bytes,
        exclusive_bytes: m.exclusive_bytes,
    }))
}

/// Fast O(|diff|) inspect & quota metrics for overlay branches whose `overlay_base_snap`
/// is a post-checkpoint full snapshot (e.g. `br_from_m` forked from `s_main_new`).
pub(crate) fn try_fast_overlay_on_post_full_snap_metrics(
    file: &File,
    sb: &Superblock,
    view: &FastRefView,
    branch: &str,
) -> RafsResult<Option<(BranchMeta, Vec<SnapSeq>, BinRefMetrics)>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some(br_v) = view.branches.get(branch) else { return Ok(None); };
    let Some(base_name) = br_v.overlay_base_snap.as_deref() else { return Ok(None); };
    let prefer_br = view.snapshots.get(base_name).map(|s| s.meta.source_branch.as_str());
    let Some(anchor) = pick_ckpt_ref_anchor(view, prefer_br) else { return Ok(None); };

    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else {
        return Ok(None);
    };
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 { return Ok(None); }
    let Some((ckpt_root, ckpt_m, ckpt_was_full)) = extract_ckpt_root(&state, &anchor) else {
        return Ok(None);
    };
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    let Some(cur_br) = state.branches.get(branch) else { return Ok(None); };
    if cur_br.overlay_base_snap.is_none() || wal.uncertain_own_branches.contains(branch) {
        return Ok(None);
    }
    let Some(excl) = compute_overlay_exclusive_fast(file, sb, &hdr, &cur_br.own_extents, &wal)? else {
        return Ok(None);
    };
    let Some(m) = compute_diff_metrics_against_ckpt_ref(
        file, sb, &hdr, &ckpt_root, &ckpt_m, ckpt_was_full, &cur_br.tree.root,
        &buf, &blk_slices, init_eid, &wal, Some(excl),
    )? else {
        return Ok(None);
    };
    Ok(Some((cur_br.meta.clone(), cur_br.ancestor_snapshots.clone(), m)))
}
