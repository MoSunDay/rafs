use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::{bsearch_extent_record_on_disk, replay_wal_for_fast_write_opts};
use crate::fast_quota_inspect::{
    check_rc_equals, diff_overlay_nodes_ex, resolve_extent_len, MAX_FAST_DIFF_EXTENTS,
};
use crate::ref_metrics::BinRefMetrics;
use crate::tree_reader::read_rbin3_trees_with_head;
use ahash::{AHashMap, AHashSet};
use rafs_core::{BranchMeta, ExtentId, RafsResult, SnapSeq, Superblock};
use std::fs::File;
use std::sync::Arc;

/// Exact O(|diff|) dirty-WAL inspect & quota metrics for full (non-overlay) branches
/// such as `main` after `write`, `merge`, `promote`, or `import-dir`.
pub(crate) fn has_surviving_snap_covering_root(
    state: &crate::state::VolumeState,
    ckpt_root: &Arc<crate::tree::FsNode>,
) -> bool {
    state.snapshots.values().any(|s| {
        s.overlay_base_snap.is_none() && Arc::ptr_eq(&s.tree.root, ckpt_root)
    })
}

pub(crate) fn try_fast_dirty_full_branch_metrics(
    file: &File,
    sb: &Superblock,
    branch: &str,
    ckpt_m: &BinRefMetrics,
) -> RafsResult<Option<(BranchMeta, Vec<SnapSeq>, BinRefMetrics)>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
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
    let ckpt_br = state
        .branches
        .get(branch)
        .map(|br| (Arc::clone(&br.tree.root), br.overlay_base_snap.is_none()));
    let ckpt_full_roots: Vec<Arc<crate::tree::FsNode>> = state
        .branches
        .values()
        .filter(|b| b.overlay_base_snap.is_none())
        .map(|b| Arc::clone(&b.tree.root))
        .collect();
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    if wal.rc_dec_uncertain_below_eid > 0 {
        return Ok(None);
    }
    let Some(cur_br) = state.branches.get(branch) else {
        return Ok(None);
    };
    if cur_br.overlay_base_snap.is_some() {
        return Ok(None);
    }
    let (ckpt_root, ckpt_was_full) = match ckpt_br {
        Some(pair) => pair,
        None => {
            let Some(&first_seq) = cur_br.ancestor_snapshots.first() else {
                return Ok(None);
            };
            let Some(sn) = state.snapshots.values().find(|s| {
                s.meta.snapshot_seq == first_seq
                    && s.overlay_base_snap.is_none()
                    && ckpt_full_roots.iter().any(|r| Arc::ptr_eq(&s.tree.root, r))
            }) else {
                return Ok(None);
            };
            (Arc::clone(&sn.tree.root), false)
        }
    };
    if ckpt_m.exclusive_bytes != 0 && !has_surviving_snap_covering_root(&state, &ckpt_root) {
        return Ok(None);
    }

    let (mut inode_delta, mut extra_blocks, mut extra_logical) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    let ckpt_covers = ckpt_m.unique_extents == hdr.extent_count as usize;
    if !diff_overlay_nodes_ex(
        &ckpt_root, &cur_br.tree.root, &buf, &blk_slices, init_eid, ckpt_covers,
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

    // Ensure no unchanged pre-checkpoint extent lost external refs in WAL.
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

    let mut file_blocks_delta = extra_blocks;
    let mut logical_delta = extra_logical;
    let mut uniq_ext_delta = 0i64;
    let mut uniq_bytes_delta = 0i64;
    let mut exclusive_bytes = 0u64;

    for eid in all_eids {
        let add_c = added.get(&eid).copied().unwrap_or(0);
        let rem_c = removed.get(&eid).copied().unwrap_or(0);
        let dc = add_c as i64 - rem_c as i64;
        let Some(plen) = resolve_extent_len(file, sb, &hdr, eid, &wal)? else {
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
            let Some((is_excl, _)) = check_rc_equals(file, sb, &hdr, eid, add_c, &wal)? else {
                return Ok(None);
            };
            if is_excl {
                exclusive_bytes = exclusive_bytes.saturating_add(plen as u64);
            }
            continue;
        }

        // Pre-checkpoint extent modified in this full branch:
        let wd = wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
        if rem_c > 0 && add_c == 0 {
            let held_by_added_clone = extra_blocks > 0
                && crate::fast_clone_large::added_large_clone_holds_pre_eid(
                    &ckpt_root, &cur_br.tree.root, &buf, &blk_slices, eid,
                );
            if !held_by_added_clone {
                let ckpt_single = ckpt_m.file_blocks == ckpt_m.unique_extents;
                let pigeonhole_zero = if ckpt_single {
                    true
                } else {
                    match bsearch_extent_record_on_disk(file, sb, &hdr, eid)? {
                        Some(rec) => rem_c >= if ckpt_was_full && ckpt_m.exclusive_bytes == 0 { rec.refcount.saturating_sub(1) } else { rec.refcount },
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
            // Pigeonhole #2: ckpt_root already contained every pre-ckpt extent.
            if ckpt_m.unique_extents != hdr.extent_count as usize {
                return Ok(None);
            }
            // External refs did not decrease iff global delta >= branch delta.
            if wd < dc || wal.wal_removed.contains(&eid) {
                return Ok(None);
            }
        } else if add_c > 0 && rem_c > 0 {
            if wd < dc || wal.wal_removed.contains(&eid) {
                return Ok(None);
            }
        }
    }

    let unique_bytes = (ckpt_m.unique_bytes as i64 + uniq_bytes_delta).max(0) as u64;
    if exclusive_bytes > unique_bytes {
        return Ok(None);
    }
    let metrics = BinRefMetrics {
        inode_count: (ckpt_m.inode_count as i64 + inode_delta).max(0) as u64,
        file_blocks: (ckpt_m.file_blocks as i64 + file_blocks_delta).max(0) as usize,
        unique_extents: (ckpt_m.unique_extents as i64 + uniq_ext_delta).max(0) as usize,
        logical_bytes: (ckpt_m.logical_bytes as i64 + logical_delta).max(0) as u64,
        unique_bytes,
        shared_bytes: unique_bytes - exclusive_bytes,
        exclusive_bytes,
    };
    Ok(Some((cur_br.meta.clone(), cur_br.ancestor_snapshots.clone(), metrics)))
}
