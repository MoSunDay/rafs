use crate::dedup_index_disk::FastWriteWalReplay;
use crate::fast_delta_patch::PatchedFileMap;
use crate::fast_large_delta::LazyBlockRef;
use crate::state::{SnapshotRecord, VolumeState};
use crate::tree::{FsNode, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{ExtentId, RafsResult};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Finds a snapshot matching `bh` for fast `RAFSDELTA3` import:
/// prefers FULL snapshots (`overlay_base_snap.is_none()`), and falls back to a surviving
/// overlay snapshot whose root FULL base snapshot exists and whose `own_extents` are exact.
pub(crate) fn find_base_snap_for_fast_import(
    state: &VolumeState,
    wal: &FastWriteWalReplay,
    bh: &str,
) -> Option<(String, Arc<FsNode>, bool)> {
    for (name, sn) in &state.snapshots {
        if sn.tree.root.tree_hash == bh && sn.overlay_base_snap.is_none() {
            return Some((name.clone(), Arc::clone(&sn.tree.root), false));
        }
    }
    for (name, sn) in &state.snapshots {
        if sn.tree.root.tree_hash == bh {
            if let Some(root_base) = sn.overlay_base_snap.as_deref() {
                if !wal.uncertain_own_snaps.contains(name)
                    && state
                        .snapshots
                        .get(root_base)
                        .map(|r| r.overlay_base_snap.is_none())
                        .unwrap_or(false)
                {
                    return Some((name.clone(), Arc::clone(&sn.tree.root), true));
                }
            }
        }
    }
    None
}

fn dec_carried(carried: &mut AHashMap<ExtentId, u64>, eid: ExtentId) {
    if let Some(c) = carried.get_mut(&eid) {
        if *c <= 1 {
            carried.remove(&eid);
        } else {
            *c -= 1;
        }
    }
}

fn remove_base_subtree_carried(
    node: &Arc<FsNode>,
    slices: &BlkSliceMap,
    has_pre_carried: bool,
    carried: &mut AHashMap<ExtentId, u64>,
) -> bool {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                if !remove_base_subtree_carried(child, slices, has_pre_carried, carried) {
                    return false;
                }
            }
            true
        }
        NodeKind::File { blocks, .. } => {
            if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                if has_pre_carried {
                    return false;
                }
                if let LazyBlockRef::Overlay(ov) = lref {
                    for bref in ov.delta_blocks.values() {
                        dec_carried(carried, bref.extent_id);
                    }
                }
                return true;
            }
            for bref in blocks.values() {
                dec_carried(carried, bref.extent_id);
            }
            true
        }
        NodeKind::Symlink { .. } => true,
    }
}

fn add_new_patched_overlay_carried(
    node: &Arc<FsNode>,
    base_own: &AHashMap<ExtentId, u64>,
    patched_map: &PatchedFileMap,
    slices: &BlkSliceMap,
    carried: &mut AHashMap<ExtentId, u64>,
) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                add_new_patched_overlay_carried(child, base_own, patched_map, slices, carried);
            }
        }
        NodeKind::File { .. } => {
            if let Some(info) = patched_map.get(&Arc::as_ptr(node)) {
                if let Some(LazyBlockRef::Overlay(ov)) = slices.get(&Arc::as_ptr(&info.base_node)) {
                    for (&bidx, bref) in &ov.delta_blocks {
                        if !info.patched_blocks.contains_key(&bidx)
                            && !info.removed_blocks.contains(&bidx)
                            && base_own.contains_key(&bref.extent_id)
                        {
                            *carried.entry(bref.extent_id).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_overlay_import_diff(
    base: &Arc<FsNode>,
    target_decoded: &Arc<FsNode>,
    base_own: &AHashMap<ExtentId, u64>,
    patched_map: &PatchedFileMap,
    slices: &BlkSliceMap,
    has_pre_carried: bool,
    carried: &mut AHashMap<ExtentId, u64>,
) -> bool {
    if Arc::ptr_eq(base, target_decoded) || base.tree_hash == target_decoded.tree_hash {
        return true;
    }
    match (&base.kind, &target_decoded.kind) {
        (NodeKind::Dir { entries: be }, NodeKind::Dir { entries: te }) => {
            for (name, bchild) in be {
                match te.get(name) {
                    Some(tchild) => {
                        if !walk_overlay_import_diff(
                            bchild, tchild, base_own, patched_map, slices, has_pre_carried, carried,
                        ) {
                            return false;
                        }
                    }
                    None => {
                        if !remove_base_subtree_carried(bchild, slices, has_pre_carried, carried) {
                            return false;
                        }
                    }
                }
            }
            for (name, tchild) in te {
                if !be.contains_key(name) {
                    add_new_patched_overlay_carried(tchild, base_own, patched_map, slices, carried);
                }
            }
            true
        }
        (NodeKind::File { .. }, NodeKind::File { .. }) => {
            if let Some(info) = patched_map.get(&Arc::as_ptr(target_decoded)) {
                if Arc::ptr_eq(base, &info.base_node) || base.tree_hash == info.base_node.tree_hash {
                    if let Some(lref) = slices.get(&Arc::as_ptr(base)) {
                        if has_pre_carried {
                            return false;
                        }
                        if let LazyBlockRef::Overlay(ov) = lref {
                            for bidx in info.patched_blocks.keys().chain(info.removed_blocks.iter()) {
                                if let Some(old_bref) = ov.delta_blocks.get(bidx) {
                                    dec_carried(carried, old_bref.extent_id);
                                }
                            }
                        }
                        return true;
                    }
                    if let NodeKind::File { blocks, .. } = &base.kind {
                        for bidx in info.patched_blocks.keys().chain(info.removed_blocks.iter()) {
                            if let Some(old_bref) = blocks.get(bidx) {
                                dec_carried(carried, old_bref.extent_id);
                            }
                        }
                        return true;
                    }
                }
                if !remove_base_subtree_carried(base, slices, has_pre_carried, carried) {
                    return false;
                }
                add_new_patched_overlay_carried(target_decoded, base_own, patched_map, slices, carried);
                return true;
            }
            remove_base_subtree_carried(base, slices, has_pre_carried, carried)
        }
        _ => {
            if !remove_base_subtree_carried(base, slices, has_pre_carried, carried) {
                return false;
            }
            add_new_patched_overlay_carried(target_decoded, base_own, patched_map, slices, carried);
            true
        }
    }
}

/// Computes exact inherited `own_extents` & `refcount_deltas` when fast-importing a `RAFSDELTA3`
/// archive on top of an existing overlay snapshot (`base_sn.overlay_base_snap.is_some()`).
/// Note: `target_decoded` is the pre-rebind decoded root (matching `patched_map` pointer keys).
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_inherited_overlay_own_extents(
    base_sn: &SnapshotRecord,
    target_decoded: &Arc<FsNode>,
    patched_map: &PatchedFileMap,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    wal: &FastWriteWalReplay,
    own_extents: &mut BTreeMap<ExtentId, u64>,
    refcount_delta_map: &mut BTreeMap<ExtentId, i64>,
) -> RafsResult<bool> {
    if base_sn.own_extents.is_empty() {
        return Ok(true);
    }
    let has_pre_carried = base_sn.own_extents.iter().any(|(&e, &c)| c > 0 && e < init_eid);
    let mut carried: AHashMap<ExtentId, u64> = base_sn
        .own_extents
        .iter()
        .filter(|&(_, &c)| c > 0)
        .map(|(&e, &c)| (e, c))
        .collect();
    if !walk_overlay_import_diff(
        &base_sn.tree.root,
        target_decoded,
        &base_sn.own_extents,
        patched_map,
        slices,
        has_pre_carried,
        &mut carried,
    ) {
        return Ok(false);
    }
    let removed_set: &AHashSet<ExtentId> = &wal.wal_removed;
    for (eid, cnt) in carried {
        if cnt == 0 {
            continue;
        }
        if removed_set.contains(&eid) {
            return Ok(false);
        }
        *own_extents.entry(eid).or_insert(0) += cnt;
        *refcount_delta_map.entry(eid).or_insert(0) += cnt as i64;
    }
    Ok(true)
}
