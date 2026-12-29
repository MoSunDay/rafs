use crate::bin_codec::{parse_rbin3_header, Rbin3Header, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE, RBIN3_MAGIC};
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::bsearch_extent_record_on_disk;
use crate::fast_clone_large::added_large_clone_holds_pre_eid;
use crate::fast_quota_inspect::diff_overlay_nodes_ex;
use crate::bin_codec::BinTailV2;
use crate::state::VolumeState;
use crate::tree::FsNode;
use crate::tree_reader::BlkSliceMap;
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsResult, Superblock};
use rafs_storage::read_exact_at;
use std::collections::BTreeSet;
use std::fs::File;
use std::sync::Arc;

/// Registers a safety FULL snapshot (from `MergeBranch`/`PromoteBranch`/`RollbackBranch`) into
/// `post_ckpt_full_snaps`, recording BOTH its post-checkpoint extents (`>= init_eid`) AND the exact
/// pre-checkpoint extents (`< init_eid`) dropped when transitioning `old_root -> new_root`.
/// Deleting the safety snapshot later decrements those exact extents while unchanged pre-ckpt refs cancel to 0.
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_safety_full_snap_wal_r19(
    old_is_full: bool,
    safety_snap_name: &str,
    old_tgt_post: Option<OwnExtentMap>,
    old_root: Option<&Arc<FsNode>>,
    new_root: Option<&Arc<FsNode>>,
    buf: &[u8],
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    post_ckpt_full_snaps: &mut AHashMap<String, OwnExtentMap>,
) -> RafsResult<()> {
    if !old_is_full {
        return Ok(());
    }
    let (Some(mut entry_map), Some(oroot), Some(nroot)) = (old_tgt_post, old_root, new_root) else {
        return Ok(());
    };
    let (mut inode_delta, mut eb, mut el) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    if !diff_overlay_nodes_ex(
        oroot, nroot, buf, slices, init_eid, true,
        &mut inode_delta, &mut eb, &mut el, &mut added, &mut removed,
    )? {
        return Ok(());
    }
    let mut dropped_pre = 0usize;
    for (&eid, &rem_c) in &removed {
        if eid < init_eid {
            let add_c = added.get(&eid).copied().unwrap_or(0);
            if rem_c > add_c {
                if eb > 0 && added_large_clone_holds_pre_eid(oroot, nroot, buf, slices, eid) {
                    continue;
                }
                dropped_pre += 1;
                if dropped_pre > 256 {
                    return Ok(());
                }
                *entry_map.entry(eid).or_insert(0) += rem_c - add_c;
            }
        }
    }
    post_ckpt_full_snaps.insert(safety_snap_name.to_string(), entry_map);
    Ok(())
}

/// Checks whether deleting a registered post-ckpt FULL snapshot (immutable or safety) leaves every
/// pre-checkpoint extent with a negative net WAL delta alive on disk (`disk_rc + delta - drop >= 1`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_paired_full_snap_delete_r19(
    file: &File,
    sb: &Superblock,
    init_eid: ExtentId,
    basic_ok: bool,
    has_dep: bool,
    wal_rc_deltas: &AHashMap<ExtentId, i64>,
    cand_map: Option<OwnExtentMap>,
) -> RafsResult<Option<OwnExtentMap>> {
    let Some(map) = cand_map else {
        return Ok(None);
    };
    if has_dep || !basic_ok {
        return Ok(None);
    }
    let mut pre_check: AHashMap<ExtentId, i64> = AHashMap::new();
    for (&eid, &d) in wal_rc_deltas {
        if eid < init_eid && d < 0 {
            pre_check.insert(eid, d);
        }
    }
    for (&eid, &cnt) in &map {
        if eid < init_eid && cnt > 0 {
            let cur = wal_rc_deltas.get(&eid).copied().unwrap_or(0);
            let next = cur - (cnt as i64);
            if next < 0 {
                pre_check.insert(eid, next);
            }
        }
    }
    if pre_check.is_empty() {
        return Ok(Some(map));
    }
    if pre_check.len() > 256 || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let mut hbuf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hbuf)?;
    if &hbuf[..5] != RBIN3_MAGIC {
        return Ok(None);
    }
    let hdr = parse_rbin3_header(&hbuf)?;
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    for (eid, net_d) in pre_check {
        let Some(rec) = bsearch_extent_record_on_disk(file, sb, &hdr, eid)? else {
            return Ok(None);
        };
        if (rec.refcount as i64) + net_d < 1 {
            return Ok(None);
        }
    }
    Ok(Some(map))
}

/// Computes exact post-checkpoint extent counts (`eid >= init_eid`) for deleting a WAL-created FULL
/// snapshot inside `fast_retention_tree` when a surviving covering pre-checkpoint FULL snapshot
/// (`cov_sn ∈ keep_set`) guarantees no pre-checkpoint extent can drop to `rc == 0`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_full_snap_retention_post_extents(
    state: &VolumeState,
    tail: &BinTailV2,
    hdr: &Rbin3Header,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    keep_set: &BTreeSet<String>,
    snap_name: &str,
) -> RafsResult<Option<OwnExtentMap>> {
    let Some(sn) = state.snapshots.get(snap_name) else {
        return Ok(None);
    };
    if sn.overlay_base_snap.is_some() {
        return Ok(None);
    }
    // Find a surviving pre-ckpt FULL snapshot in keep_set that covers all pre-ckpt extents.
    let cov_root = tail.snapshots.iter().find_map(|(k, ps)| {
        if keep_set.contains(k)
            && ps.overlay_base_snap.is_none()
            && ps.metrics.as_ref().map(|m| m.unique_extents == hdr.extent_count as usize).unwrap_or(false)
        {
            state.snapshots.get(k).filter(|s| s.overlay_base_snap.is_none()).map(|s| &s.tree.root)
        } else {
            None
        }
    });
    let Some(cov_root) = cov_root else {
        return Ok(None);
    };
    let (mut inode_delta, mut eb, mut el) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    if !diff_overlay_nodes_ex(
        cov_root, &sn.tree.root, buf, blk_slices, init_eid, true,
        &mut inode_delta, &mut eb, &mut el, &mut added, &mut removed,
    )? {
        return Ok(None);
    }
    let post: OwnExtentMap = added
        .into_iter()
        .filter(|&(eid, cnt)| eid >= init_eid && cnt > 0)
        .collect();
    Ok(Some(post))
}
