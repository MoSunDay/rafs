use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::replay_wal_for_fast_write_opts;
use crate::fast_quota_inspect::{compute_dirty_overlay_metrics_for_tree, MAX_FAST_OWN_EXTENTS};
use crate::ref_metrics::BinRefMetrics;
use crate::snapshot::SnapshotInspect;
use crate::tree_reader::read_rbin3_trees_with_head;
use rafs_core::{RafsResult, Superblock};
use std::fs::File;

pub(crate) fn try_fast_inspect_dirty_snapshot(
    file: &File,
    sb: &Superblock,
    snap_name: &str,
    base_name: &str,
    base_m: &BinRefMetrics,
) -> RafsResult<Option<SnapshotInspect>> {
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
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    let Some(sn) = state.snapshots.get(snap_name) else {
        return Ok(None);
    };
    let Some(base_sn) = state.snapshots.get(base_name) else {
        return Ok(None);
    };
    if sn.overlay_base_snap.as_deref() != Some(base_name)
        || wal.uncertain_own_snaps.contains(snap_name)
        || sn.own_extents.len() > MAX_FAST_OWN_EXTENTS
    {
        return Ok(None);
    }
    let Some(m) = compute_dirty_overlay_metrics_for_tree(
        file,
        sb,
        &hdr,
        &wal,
        &base_sn.tree.root,
        &sn.tree.root,
        &sn.own_extents,
        init_eid,
        base_m,
        &buf,
        &blk_slices,
    )? else {
        return Ok(None);
    };
    Ok(Some(SnapshotInspect {
        meta: sn.meta.clone(),
        file_blocks: m.file_blocks,
        unique_extents: m.unique_extents,
        logical_bytes: m.logical_bytes,
        exclusive_bytes: m.exclusive_bytes,
    }))
}

pub(crate) fn compute_fast_overlay_exclusive_bytes(
    file: &File,
    sb: &Superblock,
    hdr: &crate::bin_codec::Rbin3Header,
    state: &crate::state::VolumeState,
    wal: &crate::dedup_index_disk::FastWriteWalReplay,
    branch: &str,
) -> RafsResult<Option<u64>> {
    let br = &state.branches[branch];
    if br.overlay_base_snap.is_none()
        || wal.uncertain_own_branches.contains(branch)
        || br.own_extents.len() > MAX_FAST_OWN_EXTENTS
        || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0
    {
        return Ok(None);
    }
    let mut cur_excl = 0u64;
    for (&eid, &own_cnt) in &br.own_extents {
        if own_cnt == 0 {
            continue;
        }
        let Some((is_excl, plen)) =
            crate::fast_quota_inspect::check_rc_equals(file, sb, hdr, eid, own_cnt, wal)?
        else {
            return Ok(None);
        };
        if is_excl {
            cur_excl = cur_excl.saturating_add(plen as u64);
        }
    }
    Ok(Some(cur_excl))
}
