use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::maybe_evict_wal_dedup_on_dec;
use crate::fast_large_delta::{bsearch_raw_blk_in_slice, LazyBlockRef};
const BLOCK_WIRE_SIZE: usize = 20;
use crate::fast_quota_inspect::MAX_FAST_DIFF_EXTENTS;
use crate::state::VolumeState;
use crate::tree::{FsNode, NodeKind};
use crate::tree_reader::{resolve_node_blocks, BlkSliceMap};
use ahash::{AHashMap, AHashSet};
use rafs_core::{ExtentId, RafsResult};
use rafs_storage::ExtentRecord;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct LargeCloneSlice {
    pub sl_cnt: u32,
    pub strict_first_eid: Option<ExtentId>,
    pub excluded_pre_eids: AHashMap<ExtentId, u64>,
}

#[derive(Default, Clone)]
pub(crate) struct LargeCloneTrack {
    pub branches: AHashMap<String, Vec<LargeCloneSlice>>,
    pub snaps: AHashMap<String, Vec<LargeCloneSlice>>,
    /// Pre-ckpt eids virtually consumed by later overlay writes on a branch with large clones.
    pub consumed_pre: AHashMap<String, AHashMap<ExtentId, u64>>,
}

impl LargeCloneTrack {
    pub(crate) fn has_branch(&self, br: &str) -> bool {
        self.branches.get(br).map(|v| !v.is_empty()).unwrap_or(false)
    }
    pub(crate) fn has_snap(&self, sn: &str) -> bool {
        self.snaps.get(sn).map(|v| !v.is_empty()).unwrap_or(false)
    }
    pub(crate) fn on_own_delta(&mut self, branch: &str, own_delta: &[(ExtentId, i64)], init_eid: ExtentId) {
        if !self.has_branch(branch) {
            return;
        }
        let ent = self.consumed_pre.entry(branch.to_string()).or_default();
        for &(eid, d) in own_delta {
            if eid < init_eid && d < 0 {
                *ent.entry(eid).or_insert(0) += (-d) as u64;
            }
        }
    }
    pub(crate) fn on_snap_create(&mut self, src_branch: &str, snap_name: &str) {
        if let Some(v) = self.branches.get(src_branch).filter(|v| !v.is_empty()) {
            self.snaps.insert(snap_name.to_string(), v.clone());
        } else {
            self.snaps.remove(snap_name);
        }
    }
    pub(crate) fn on_branch_clear(&mut self, branch: &str) {
        self.branches.remove(branch);
        self.consumed_pre.remove(branch);
    }
    pub(crate) fn on_snap_delete(&mut self, snap_name: &str) {
        self.snaps.remove(snap_name);
    }
    pub(crate) fn on_branch_fork(&mut self, src_snap: &str, new_branch: &str) {
        if let Some(v) = self.snaps.get(src_snap).filter(|v| !v.is_empty()) {
            self.branches.insert(new_branch.to_string(), v.clone());
        } else {
            self.branches.remove(new_branch);
        }
        self.consumed_pre.remove(new_branch);
    }
}

/// Detects strictly sequential unique extent IDs `[first_eid, first_eid + sl_cnt)` in an RBIN3 block slice.
pub(crate) fn probe_strict_seq_slice(buf: &[u8], sl_off: usize, sl_cnt: u32) -> Option<ExtentId> {
    if sl_cnt == 0 {
        return None;
    }
    let first_eid = u64::from_le_bytes(buf[sl_off + 8..sl_off + 16].try_into().unwrap());
    let mut p = sl_off + BLOCK_WIRE_SIZE;
    for k in 1..sl_cnt as u64 {
        let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
        if eid != first_eid + k {
            return None;
        }
        p += BLOCK_WIRE_SIZE;
    }
    Some(first_eid)
}

/// Exact `(block_count, logical_bytes)` of a lazy checkpoint `Slice` or `Overlay` in O(sl_cnt) sequential scan.
pub(crate) fn lazy_block_and_byte_totals(
    buf: &[u8],
    lref: &LazyBlockRef,
    init_eid: ExtentId,
) -> RafsResult<(usize, u64, Vec<(ExtentId, u32)>)> {
    let (sl_off, sl_cnt, delta_opt) = match lref {
        LazyBlockRef::Slice(o, c) => (*o, *c, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    };
    let cnt = sl_cnt as usize;
    let mut blocks = cnt;
    let mut bytes = 0u64;
    let mut p = sl_off;
    for _ in 0..cnt {
        bytes += u32::from_le_bytes(buf[p + 16..p + 20].try_into().unwrap()) as u64;
        p += BLOCK_WIRE_SIZE;
    }
    let mut post_blocks: Vec<(ExtentId, u32)> = Vec::new();
    if let Some(delta) = delta_opt {
        for (&bidx, bref) in delta {
            if let Some((_, old_len)) = bsearch_raw_blk_in_slice(buf, sl_off, sl_cnt, bidx)? {
                bytes = bytes.saturating_sub(old_len as u64);
                blocks = blocks.saturating_sub(1);
            }
            if bref.extent_id >= init_eid {
                post_blocks.push((bref.extent_id, bref.len));
            } else {
                blocks += 1;
                bytes += bref.len as u64;
            }
        }
    }
    Ok((blocks, bytes, post_blocks))
}

/// Exact O(|delta| log N) WAL tracking for `CloneFile` when `src` is a large `LazyBlockRef`.
/// Returns `Ok(Some(opt_own_upd))` when handled, or `Ok(None)` to let caller fall back conservatively.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_apply_large_clone_file_to_wal_maps(
    state: &VolumeState,
    branch: &str,
    src_node: &Arc<FsNode>,
    existing_dst: Option<&Arc<FsNode>>,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    wal_upserted: &AHashMap<ExtentId, ExtentRecord>,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    rc_dec_uncertain_below_eid: ExtentId,
    full_branch_post: &mut crate::fast_rollback_chain::FullPostMap,
    large_clones: &mut LargeCloneTrack,
) -> RafsResult<Option<Option<(String, OwnExtentMap)>>> {
    let Some(br) = state.branches.get(branch) else { return Ok(None); };
    let Some(lref) = blk_slices.get(&Arc::as_ptr(src_node)) else { return Ok(None); };
    let (sl_off, sl_cnt, delta_opt) = match lref {
        LazyBlockRef::Slice(o, c) => (*o, *c, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    };
    let mut src_post: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut excluded_pre_eids: AHashMap<ExtentId, u64> = AHashMap::new();
    if let Some(delta) = delta_opt {
        for (&bidx, bref) in delta {
            if let Some((old_eid, _)) = bsearch_raw_blk_in_slice(buf, sl_off, sl_cnt, bidx)? {
                *excluded_pre_eids.entry(old_eid).or_insert(0) += 1;
            }
            if bref.extent_id >= init_eid {
                *src_post.entry(bref.extent_id).or_insert(0) += 1;
            } else {
                // Pre-ckpt block overwritten by another pre-ckpt block inside overlay: track via excluded delta.
                if let Some(cur) = excluded_pre_eids.get_mut(&bref.extent_id) {
                    if *cur > 1 { *cur -= 1; } else { excluded_pre_eids.remove(&bref.extent_id); }
                } else {
                    // Rare pre-ckpt dedup overwrite into overlay: fall back conservatively.
                    return Ok(None);
                }
            }
        }
    }
    let mut dst_eids: AHashMap<ExtentId, u64> = AHashMap::new();
    if let Some(d) = existing_dst {
        if matches!(d.kind, NodeKind::File { .. }) {
            let dblks = resolve_node_blocks(d, buf, blk_slices)?;
            for bref in dblks.values() {
                *dst_eids.entry(bref.extent_id).or_insert(0) += 1;
            }
        }
    }

    *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
    for (&eid, &cnt) in &src_post {
        if cnt > 0 && !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
        }
    }
    let strict_first_eid = probe_strict_seq_slice(buf, sl_off, sl_cnt);
    large_clones.branches.entry(branch.to_string()).or_default().push(LargeCloneSlice {
        sl_cnt,
        strict_first_eid,
        excluded_pre_eids,
    });

    if br.overlay_base_snap.is_some() {
        let mut next_own = br.own_extents.clone();
        for (&eid, &cnt) in &src_post {
            if cnt > 0 { *next_own.entry(eid).or_insert(0) += cnt; }
        }
        for (&eid, &cnt) in &dst_eids {
            if cnt == 0 { continue; }
            if let Some(cur) = next_own.get_mut(&eid) {
                let take = (*cur).min(cnt);
                if *cur > take { *cur -= take; } else { next_own.remove(&eid); }
                if take > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) -= take as i64;
                    maybe_evict_wal_dedup_on_dec(eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, rc_dec_uncertain_below_eid);
                }
            }
        }
        return Ok(Some(Some((branch.to_string(), next_own))));
    }
    for (&eid, &cnt) in &dst_eids {
        if cnt > 0 && !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
            maybe_evict_wal_dedup_on_dec(eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, rc_dec_uncertain_below_eid);
        }
    }
    if !matches!(full_branch_post.get(branch), Some(None)) {
        let post = full_branch_post.entry(branch.to_string()).or_insert_with(|| Some(OwnExtentMap::new())).as_mut().unwrap();
        for (&eid, &cnt) in &src_post { if cnt > 0 { *post.entry(eid).or_insert(0) += cnt; } }
        for (&eid, &cnt) in &dst_eids {
            if eid >= init_eid && cnt > 0 {
                if let Some(cur) = post.get_mut(&eid) { if *cur > cnt { *cur -= cnt; } else { post.remove(&eid); } }
            }
        }
    }
    Ok(Some(None))
}

/// Applies replaced-extent refcount/own_extents decrements in `fast_write_dedup.rs`,
/// accounting for virtual pre-checkpoint clone references on overlay branches.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_replaced_extents_with_clones(
    is_overlay: bool,
    branch: &str,
    init_eid: ExtentId,
    replaced_extents: &[ExtentId],
    local_own: &mut OwnExtentMap,
    own_delta_map: &mut BTreeMap<ExtentId, i64>,
    refcount_delta_map: &mut BTreeMap<ExtentId, i64>,
    large_clones: &LargeCloneTrack,
) -> Option<()> {
    let mut local_consumed: AHashMap<ExtentId, u64> = large_clones
        .consumed_pre
        .get(branch)
        .cloned()
        .unwrap_or_default();
    for &old_eid in replaced_extents {
        let should_dec = if is_overlay {
            if let Some(cur) = local_own.get_mut(&old_eid) {
                if *cur <= 1 { local_own.remove(&old_eid); } else { *cur -= 1; }
                *own_delta_map.entry(old_eid).or_insert(0) -= 1;
                true
            } else if old_eid < init_eid && large_clones.has_branch(branch) {
                let slices = &large_clones.branches[branch];
                let mut total_virt = 0u64;
                for sl in slices {
                    let f = sl.strict_first_eid?;
                    if old_eid >= f && old_eid < f.saturating_add(sl.sl_cnt as u64) {
                        let excl = sl.excluded_pre_eids.get(&old_eid).copied().unwrap_or(0);
                        total_virt = total_virt.saturating_add(1u64.saturating_sub(excl));
                    }
                }
                let used = local_consumed.get(&old_eid).copied().unwrap_or(0);
                if total_virt > used {
                    *local_consumed.entry(old_eid).or_insert(0) += 1;
                    *own_delta_map.entry(old_eid).or_insert(0) -= 1;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            true
        };
        if should_dec {
            *refcount_delta_map.entry(old_eid).or_insert(0) -= 1;
        }
    }
    Some(())
}

/// Tree-assisted subtree diff for `added` (`sign == 1`) large cloned `LazyBlockRef` files
/// when `base_covers_all_pre == true` (all pre-ckpt extents already exist in base -> 0 unique delta).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_collect_added_large_clone_diff(
    node: &Arc<FsNode>,
    sign: i64,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    base_covers_all_pre: bool,
    extra_blocks: &mut i64,
    extra_logical: &mut i64,
    ext_map: &mut AHashMap<ExtentId, u64>,
) -> RafsResult<bool> {
    if sign != 1 || !base_covers_all_pre {
        return Ok(false);
    }
    let Some(lref) = blk_slices.get(&Arc::as_ptr(node)) else {
        return Ok(false);
    };
    let (pre_blocks, pre_bytes, post_blocks) = lazy_block_and_byte_totals(buf, lref, init_eid)?;
    *extra_blocks += pre_blocks as i64;
    *extra_logical += pre_bytes as i64;
    for (eid, _) in post_blocks {
        *ext_map.entry(eid).or_insert(0) += 1;
        if ext_map.len() > MAX_FAST_DIFF_EXTENTS {
            return Ok(false);
        }
    }
    Ok(true)
}


fn lazy_ref_contains_eid(
    buf: &[u8],
    lref: &LazyBlockRef,
    target_eid: ExtentId,
) -> bool {
    let (sl_off, sl_cnt, delta) = match lref {
        LazyBlockRef::Slice(o, c) => (*o, *c, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    };
    if let Some(m) = delta {
        if m.values().any(|r| r.extent_id == target_eid) {
            return true;
        }
    }
    if sl_cnt == 0 {
        return false;
    }
    let mut p = sl_off;
    for _ in 0..sl_cnt {
        let bidx = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
        let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
        p += 20;
        if eid == target_eid && delta.map(|m| !m.contains_key(&bidx)).unwrap_or(true) {
            return true;
        }
    }
    false
}

/// Checks whether any newly added large cloned `LazyBlockRef` file in `target_root` (not present in `base_root`)
/// still references pre-checkpoint `target_eid`, preventing false `unique_extents` decrements when `extra_blocks > 0`.
pub(crate) fn added_large_clone_holds_pre_eid(
    base: &Arc<FsNode>,
    target: &Arc<FsNode>,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    target_eid: ExtentId,
) -> bool {
    fn scan_added_subtree(
        node: &Arc<FsNode>,
        buf: &[u8],
        blk_slices: &BlkSliceMap,
        target_eid: ExtentId,
    ) -> bool {
        match &node.kind {
            NodeKind::File { .. } => blk_slices
                .get(&Arc::as_ptr(node))
                .map(|lr| lazy_ref_contains_eid(buf, lr, target_eid))
                .unwrap_or(false),
            NodeKind::Dir { entries } => entries
                .values()
                .any(|c| scan_added_subtree(c, buf, blk_slices, target_eid)),
            NodeKind::Symlink { .. } => false,
        }
    }
    if Arc::ptr_eq(base, target) || base.tree_hash == target.tree_hash {
        return false;
    }
    match (&base.kind, &target.kind) {
        (NodeKind::Dir { entries: be }, NodeKind::Dir { entries: te }) => {
            for (name, tchild) in te {
                match be.get(name) {
                    Some(bchild) => {
                        if added_large_clone_holds_pre_eid(bchild, tchild, buf, blk_slices, target_eid) {
                            return true;
                        }
                    }
                    None => {
                        if scan_added_subtree(tchild, buf, blk_slices, target_eid) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}
