use crate::bin_codec::Rbin3Header;
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::FastWriteWalReplay;
use crate::fast_quota_inspect::{diff_overlay_nodes_ex, resolve_extent_len};
use crate::fast_summary_dirty::{apply_own_rc_vec, ExactDirtyState};
use crate::ref_metrics::BinRefMetrics;
use crate::state::VolumeState;
use crate::tree_reader::BlkSliceMap;
use crate::wal_replay_r8::MergeWalOp;
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsResult, Superblock};
use std::fs::File;

fn filter_post_ckpt_r18(own: &OwnExtentMap, init_eid: ExtentId) -> OwnExtentMap {
    own.iter()
        .filter(|(&e, &c)| e >= init_eid && c > 0)
        .map(|(&e, &c)| (e, c))
        .collect()
}

/// Exact fast-forward merge tracking in `step_exact_dirty_merge` when a pre-checkpoint overlay
/// source branch merges into a clean FULL target branch whose pre-merge `root_hash`
/// (`op.safety_snap_meta.root_hash`) equals the source branch's `overlay_base_snap` root hash.
/// Mathematically guarantees `merged == source`, avoiding `full_branch_post_unknown` pollution.
pub(crate) fn try_step_exact_dirty_merge_fast_forward(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    op: &MergeWalOp,
    old_ov: &Option<String>,
    src_ov: &Option<String>,
    src_own: &OwnExtentMap,
    tgt_full_known: bool,
) -> RafsResult<Option<bool>> {
    if old_ov.is_some() || !tgt_full_known {
        return Ok(None);
    }
    let Some(base_snap) = src_ov.as_deref() else {
        return Ok(None);
    };
    let Some(base_hash) = st.pre_ckpt_full_snap_hashes.get(base_snap) else {
        return Ok(None);
    };
    if base_hash != &op.safety_snap_meta.root_hash {
        return Ok(None);
    }
    st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
    if !apply_own_rc_vec(st, src_own, 1)? {
        return Ok(Some(false));
    }
    let pe = filter_post_ckpt_r18(src_own, st.init_eid);
    st.full_branch_post_counts.insert(op.target_branch.clone(), pe);
    st.full_branch_post_unknown.remove(&op.target_branch);
    br_ov.insert(op.target_branch.clone(), (None, OwnExtentMap::new()));
    Ok(Some(true))
}

/// Exact O(|refs| * |diff|) `exclusive_bytes` for a covering pre-checkpoint FULL snapshot
/// (`ckpt_m.exclusive_bytes == 0`, `file_blocks == unique_extents == hdr.extent_count`)
/// even when `wal.rc_inc_uncertain_below_eid > 0` (e.g. after `main` partial write + `snapshot create`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_dirty_full_snap_exclusive_bytes_exact(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    state: &VolumeState,
    snap_name: &str,
    ckpt_m: &BinRefMetrics,
    init_eid: ExtentId,
    wal: &FastWriteWalReplay,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
) -> RafsResult<Option<u64>> {
    if wal.rc_dec_uncertain_below_eid > 0
        || wal.wal_removed.iter().any(|&e| e < init_eid)
        || ckpt_m.file_blocks != ckpt_m.unique_extents
        || ckpt_m.unique_extents != hdr.extent_count as usize
    {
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
    if pre_decs.len() > 256 {
        return Ok(None);
    }
    let Some(target_sn) = state.snapshots.get(snap_name) else {
        return Ok(None);
    };
    if target_sn.overlay_base_snap.is_some() {
        return Ok(None);
    }
    let base_root = &target_sn.tree.root;
    // Start with s_base's own reference count of 1 for every pre_dec extent.
    let mut total_rc: AHashMap<ExtentId, u64> = pre_decs.iter().map(|&e| (e, 1u64)).collect();

    for (bname, br) in &state.branches {
        if br.overlay_base_snap.is_some() {
            if wal.uncertain_own_branches.contains(bname) || wal.large_clones.has_branch(bname) {
                return Ok(None);
            }
            for &eid in &pre_decs {
                if let Some(&cnt) = br.own_extents.get(&eid) {
                    *total_rc.get_mut(&eid).unwrap() += cnt;
                }
            }
            continue;
        }
        let (mut ino_d, mut eb, mut el) = (0i64, 0i64, 0i64);
        let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
        let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
        if !diff_overlay_nodes_ex(
            base_root, &br.tree.root, buf, blk_slices, init_eid, true,
            &mut ino_d, &mut eb, &mut el, &mut added, &mut removed,
        )? || eb > 0 {
            return Ok(None);
        }
        for &eid in &pre_decs {
            let add_c = added.get(&eid).copied().unwrap_or(0) as i64;
            let rem_c = removed.get(&eid).copied().unwrap_or(0) as i64;
            let contrib = (1i64 + add_c - rem_c).max(0) as u64;
            *total_rc.get_mut(&eid).unwrap() += contrib;
        }
    }

    for (sname, sn) in &state.snapshots {
        if sname == snap_name {
            continue;
        }
        if sn.overlay_base_snap.is_some() {
            if wal.uncertain_own_snaps.contains(sname) || wal.large_clones.has_snap(sname) {
                return Ok(None);
            }
            for &eid in &pre_decs {
                if let Some(&cnt) = sn.own_extents.get(&eid) {
                    *total_rc.get_mut(&eid).unwrap() += cnt;
                }
            }
            continue;
        }
        let (mut ino_d, mut eb, mut el) = (0i64, 0i64, 0i64);
        let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
        let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
        if !diff_overlay_nodes_ex(
            base_root, &sn.tree.root, buf, blk_slices, init_eid, true,
            &mut ino_d, &mut eb, &mut el, &mut added, &mut removed,
        )? || eb > 0 {
            return Ok(None);
        }
        for &eid in &pre_decs {
            let add_c = added.get(&eid).copied().unwrap_or(0) as i64;
            let rem_c = removed.get(&eid).copied().unwrap_or(0) as i64;
            let contrib = (1i64 + add_c - rem_c).max(0) as u64;
            *total_rc.get_mut(&eid).unwrap() += contrib;
        }
    }

    let mut excl = 0u64;
    for &eid in &pre_decs {
        if total_rc[&eid] == 1 {
            let Some(plen) = resolve_extent_len(file, sb, hdr, eid, wal)? else {
                return Ok(None);
            };
            excl = excl.saturating_add(plen as u64);
        }
    }
    Ok(Some(excl))
}
