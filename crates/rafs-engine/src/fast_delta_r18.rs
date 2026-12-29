use crate::bin_wire::{push_bytes, push_hash32, push_u32, push_u64};
use crate::fast_delta_patch::DELTA3_TAG_FILE_BLOCK_PATCH;
use crate::fast_export_wire::{lookup_extent_sha32, FastExtLookup};
use crate::fast_large_delta::{
    bsearch_raw_blk_in_slice, LazyBlockRef, MAX_LARGE_OVERLAY_DELTA_BLOCKS,
};
use crate::tree::{BlockRef, FsNode, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{hex_to_hash, ExtentId, Hash32, RafsResult};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[inline]
fn lazy_base_key(lref: &LazyBlockRef) -> (usize, u32) {
    match lref {
        LazyBlockRef::Slice(off, cnt) => (*off, *cnt),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt),
    }
}

#[inline]
fn lazy_delta_map(lref: &LazyBlockRef) -> Option<&BTreeMap<u64, BlockRef>> {
    match lref {
        LazyBlockRef::Slice(_, _) => None,
        LazyBlockRef::Overlay(ov) => Some(&ov.delta_blocks),
    }
}

/// Indexes base tree files that carry a `LazyBlockRef` (`Slice` or `Overlay`) by `(base_sl_off, base_sl_cnt)`.
/// Prefers `LazyBlockRef::Slice` over `Overlay` when both exist for the same base slice.
pub(crate) fn build_base_slice_node_index<'a>(
    node: &'a Arc<FsNode>,
    slices: &BlkSliceMap,
    out: &mut AHashMap<(usize, u32), &'a Arc<FsNode>>,
) {
    match &node.kind {
        NodeKind::File { .. } => {
            if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                let key = lazy_base_key(lref);
                let is_slice = matches!(lref, LazyBlockRef::Slice(_, _));
                match out.get(&key) {
                    None => { out.insert(key, node); }
                    Some(prev) if is_slice && matches!(slices.get(&Arc::as_ptr(prev)), Some(LazyBlockRef::Overlay(_))) => {
                        out.insert(key, node);
                    }
                    _ => {}
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                build_base_slice_node_index(child, slices, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

/// Indexes unique base tree `LazyBlockRef` (`Slice` or `Overlay`) nodes by `(base_sl_off, base_sl_cnt)` -> `(node, tree_hash)`.
pub(crate) fn build_base_slice_hash_index_r18<'a>(
    node: &'a Arc<FsNode>,
    base_idx: &AHashMap<&'a str, Option<&'a Arc<FsNode>>>,
    slices: &BlkSliceMap,
    out: &mut AHashMap<(usize, u32), (&'a Arc<FsNode>, &'a str)>,
) {
    match &node.kind {
        NodeKind::File { .. } => {
            if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                if base_idx.contains_key(node.tree_hash.as_str()) {
                    let key = lazy_base_key(lref);
                    let is_slice = matches!(lref, LazyBlockRef::Slice(_, _));
                    match out.get(&key) {
                        None => { out.insert(key, (node, node.tree_hash.as_str())); }
                        Some((prev, _)) if is_slice && matches!(slices.get(&Arc::as_ptr(prev)), Some(LazyBlockRef::Overlay(_))) => {
                            out.insert(key, (node, node.tree_hash.as_str()));
                        }
                        _ => {}
                    }
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                build_base_slice_hash_index_r18(child, base_idx, slices, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

fn check_strict_seq_slice(buf: &[u8], sl_off: usize, sl_cnt: usize) -> Option<ExtentId> {
    if sl_cnt == 0 { return None; }
    let first_eid = u64::from_le_bytes(buf[sl_off + 8..sl_off + 16].try_into().unwrap());
    let mut p = sl_off + 20;
    for k in 1..sl_cnt {
        if u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap()) != first_eid + k as u64 {
            return None;
        }
        p += 20;
    }
    Some(first_eid)
}

/// Generalized O(|delta_base| + |delta_target|) large-file export diff supporting:
/// - `(Slice, Overlay)`, `(Overlay, Slice)`, `(Overlay, Overlay)`, and `(Slice, Slice)` (cloned paths)
/// - Both `dedup_enabled == true` and `dedup_enabled == false`
/// - Deduplicating `skipped_pruned` across multiple target clones via `counted_slices`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_export_diff_large_file_pair_r18(
    base: &Arc<FsNode>,
    target: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    counted_slices: &mut AHashSet<(usize, u32)>,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
    candidates: &mut AHashMap<Hash32, ExtentId>,
    skipped_pruned: &mut usize,
) -> RafsResult<bool> {
    let (Some(bl), Some(tl)) = (slices.get(&Arc::as_ptr(base)), slices.get(&Arc::as_ptr(target))) else {
        return Ok(false);
    };
    let (b_off, b_cnt) = lazy_base_key(bl);
    let (t_off, t_cnt) = lazy_base_key(tl);
    if b_off != t_off || b_cnt != t_cnt {
        return Ok(false);
    }
    let bd = lazy_delta_map(bl);
    let td = lazy_delta_map(tl);

    let mut keys: BTreeSet<u64> = BTreeSet::new();
    if let Some(m) = bd { keys.extend(m.keys().copied()); }
    if let Some(m) = td { keys.extend(m.keys().copied()); }

    let mut excluded_base_bidxs: AHashSet<u64> = AHashSet::with_capacity(keys.len());
    let mut excluded_base_eids: AHashSet<ExtentId> = AHashSet::with_capacity(keys.len());
    let mut shared_delta_shas: AHashSet<Hash32> = AHashSet::new();

    for bidx in keys {
        let base_raw = bsearch_raw_blk_in_slice(buf, b_off, b_cnt, bidx)?;
        let b_eff = match bd.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len, Some(r.sha256_hex.as_str()))),
            None => base_raw.map(|(e, l)| (e, l, None)),
        };
        let t_eff = match td.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len, Some(r.sha256_hex.as_str()))),
            None => base_raw.map(|(e, l)| (e, l, None)),
        };
        if bd.and_then(|m| m.get(&bidx)).is_some() || td.and_then(|m| m.get(&bidx)).is_some() {
            if let Some((orig_eid, _)) = base_raw {
                // Exclude from raw base slice only if target no longer retains orig_eid here OR base replaced it.
                if t_eff.map(|(e, _, _)| e) != Some(orig_eid) || b_eff.map(|(e, _, _)| e) != Some(orig_eid) {
                    excluded_base_bidxs.insert(bidx);
                    excluded_base_eids.insert(orig_eid);
                }
            }
        }
        let same_blk = match (b_eff, t_eff) {
            (None, None) => true,
            (Some((be, blen, _)), Some((te, tlen, _))) => be == te && blen == tlen,
            _ => false,
        };
        if same_blk {
            if let Some((te, _, sha_opt)) = t_eff {
                if base_raw.map(|(oe, _)| oe) != Some(te) {
                    let sha = match sha_opt {
                        Some(h) if h.len() == 64 => hex_to_hash(h)?,
                        _ => lookup_extent_sha32(ext, te)?,
                    };
                    shared_delta_shas.insert(sha);
                }
            }
        } else if let Some((te, _, sha_opt)) = t_eff {
            let sha = match sha_opt {
                Some(h) if h.len() == 64 => hex_to_hash(h)?,
                _ => lookup_extent_sha32(ext, te)?,
            };
            candidates.entry(sha).or_insert(te);
        }
    }

    if !counted_slices.insert((b_off, b_cnt)) {
        return Ok(true);
    }
    let cnt = b_cnt as usize;
    if cnt > 0 {
        let strict_first = check_strict_seq_slice(buf, b_off, cnt);
        if dedup_enabled {
            if strict_first.is_some() {
                *skipped_pruned += cnt.saturating_sub(excluded_base_bidxs.len());
            } else {
                let mut uniq: AHashSet<ExtentId> = AHashSet::with_capacity(cnt);
                let mut q = b_off;
                for _ in 0..cnt {
                    let bidx = u64::from_le_bytes(buf[q..q + 8].try_into().unwrap());
                    let eid = u64::from_le_bytes(buf[q + 8..q + 16].try_into().unwrap());
                    q += 20;
                    if !excluded_base_bidxs.contains(&bidx) {
                        uniq.insert(eid);
                    }
                }
                *skipped_pruned += uniq.len();
            }
        } else if let Some(first_eid) = strict_first {
            if first_eid > 0 && (first_eid as usize) + cnt - 1 <= ext.hdr.extent_count as usize {
                excluded_run_eids.extend(excluded_base_eids);
                deferred_runs.push((Arc::clone(target), (first_eid, cnt)));
            } else {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    *skipped_pruned += shared_delta_shas.len();
    Ok(true)
}

/// Emits a compact `RAFSDELTA3` Tag 2 (`FileBlockPatch`) for any `LazyBlockRef` target (`Slice` or `Overlay`)
/// against a matching `(base_sl_off, base_sl_cnt)` base node (`Slice` or `Overlay`).
pub(crate) fn try_encode_file_block_patch_r18(
    out: &mut Vec<u8>,
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    base_slice_idx: &AHashMap<(usize, u32), (&Arc<FsNode>, &str)>,
    ext: &mut FastExtLookup<'_>,
) -> RafsResult<bool> {
    let NodeKind::File { size, content_hash, .. } = &node.kind else { return Ok(false); };
    let Some(tl) = slices.get(&Arc::as_ptr(node)) else { return Ok(false); };
    let (sl_off, sl_cnt) = lazy_base_key(tl);
    let Some(&(base_node, base_node_hash)) = base_slice_idx.get(&(sl_off, sl_cnt)) else {
        return Ok(false);
    };
    let Some(bl) = slices.get(&Arc::as_ptr(base_node)) else { return Ok(false); };
    let bd = lazy_delta_map(bl);
    let td = lazy_delta_map(tl);

    let mut keys: BTreeSet<u64> = BTreeSet::new();
    if let Some(m) = bd { keys.extend(m.keys().copied()); }
    if let Some(m) = td { keys.extend(m.keys().copied()); }
    if keys.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS {
        return Ok(false);
    }

    let mut patched: Vec<(u64, u32, Hash32)> = Vec::new();
    let mut removed: Vec<u64> = Vec::new();
    for bidx in keys {
        let base_raw = bsearch_raw_blk_in_slice(buf, sl_off, sl_cnt, bidx)?;
        let b_eff = match bd.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len)),
            None => base_raw,
        };
        let t_eff = match td.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len, Some(r.sha256_hex.as_str()))),
            None => base_raw.map(|(e, l)| (e, l, None)),
        };
        match (b_eff, t_eff) {
            (Some((be, blen)), Some((te, tlen, _))) if be == te && blen == tlen => {}
            (None, None) => {}
            (_, Some((te, tlen, sha_opt))) => {
                let sha = match sha_opt {
                    Some(h) if h.len() == 64 => hex_to_hash(h)?,
                    _ => lookup_extent_sha32(ext, te)?,
                };
                patched.push((bidx, tlen, sha));
            }
            (Some(_), None) => removed.push(bidx),
        }
    }

    out.push(DELTA3_TAG_FILE_BLOCK_PATCH);
    push_hash32(out, base_node_hash)?;
    push_hash32(out, &node.tree_hash)?;
    push_u64(out, node.inode_id);
    push_u32(out, node.mode);
    push_u32(out, node.uid);
    push_u32(out, node.gid);
    push_u64(out, node.ctime_ms);
    push_u64(out, node.mtime_ms);
    push_u32(out, node.nlink);
    push_u32(out, node.xattrs.len() as u32);
    for (k, v) in &node.xattrs {
        push_bytes(out, k.as_bytes());
        push_bytes(out, v);
    }
    push_u64(out, *size);
    push_hash32(out, content_hash)?;
    push_u32(out, patched.len() as u32);
    for (blk_idx, len, sha) in &patched {
        push_u64(out, *blk_idx);
        push_u32(out, *len);
        out.extend_from_slice(sha);
    }
    push_u32(out, removed.len() as u32);
    for blk_idx in &removed {
        push_u64(out, *blk_idx);
    }
    Ok(true)
}


/// O(|delta|) unique extent count for an unchanged `LazyBlockRef::Overlay` file pruned during diff export.
#[allow(clippy::too_many_arguments)]
pub(crate) fn count_unchanged_overlay_extents_r18(
    node: &Arc<FsNode>,
    ov: &crate::fast_large_delta::LargeFileOverlay,
    buf: &[u8],
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
) -> RafsResult<usize> {
    let (b_off, b_cnt) = (ov.base_sl_off, ov.base_sl_cnt);
    let cnt = b_cnt as usize;
    let strict_first = check_strict_seq_slice(buf, b_off, cnt);
    if dedup_enabled {
        if let Some(first_eid) = strict_first {
            let last_eid = first_eid + (cnt as u64) - 1;
            let mut replaced_base: AHashSet<ExtentId> = AHashSet::new();
            let mut extra_eids: AHashSet<ExtentId> = AHashSet::new();
            for (&bidx, bref) in &ov.delta_blocks {
                if let Some((be, _)) = bsearch_raw_blk_in_slice(buf, b_off, b_cnt, bidx)? {
                    replaced_base.insert(be);
                }
                if bref.extent_id < first_eid || bref.extent_id > last_eid || replaced_base.contains(&bref.extent_id) {
                    extra_eids.insert(bref.extent_id);
                }
            }
            for &be in &replaced_base {
                if ov.delta_blocks.values().any(|r| r.extent_id == be) {
                    extra_eids.insert(be);
                }
            }
            return Ok(cnt.saturating_sub(replaced_base.len()) + extra_eids.len());
        }
        let mut uniq: AHashSet<ExtentId> = AHashSet::with_capacity(cnt + ov.delta_blocks.len());
        let mut q = b_off;
        for _ in 0..cnt {
            let bidx = u64::from_le_bytes(buf[q..q + 8].try_into().unwrap());
            let eid = u64::from_le_bytes(buf[q + 8..q + 16].try_into().unwrap());
            q += 20;
            if !ov.delta_blocks.contains_key(&bidx) {
                uniq.insert(eid);
            }
        }
        for bref in ov.delta_blocks.values() {
            uniq.insert(bref.extent_id);
        }
        return Ok(uniq.len());
    }
    if let Some(first_eid) = strict_first {
        if first_eid > 0 && (first_eid as usize) + cnt - 1 <= ext.hdr.extent_count as usize {
            let mut delta_shas: AHashSet<Hash32> = AHashSet::new();
            for (&bidx, bref) in &ov.delta_blocks {
                if let Some((be, _)) = bsearch_raw_blk_in_slice(buf, b_off, b_cnt, bidx)? {
                    excluded_run_eids.insert(be);
                }
                let sha = if bref.sha256_hex.len() == 64 {
                    hex_to_hash(&bref.sha256_hex)?
                } else {
                    lookup_extent_sha32(ext, bref.extent_id)?
                };
                delta_shas.insert(sha);
            }
            deferred_runs.push((Arc::clone(node), (first_eid, cnt)));
            return Ok(delta_shas.len());
        }
    }
    let mut uniq: AHashSet<Hash32> = AHashSet::with_capacity(cnt);
    let mut q = b_off;
    for _ in 0..cnt {
        let bidx = u64::from_le_bytes(buf[q..q + 8].try_into().unwrap());
        let eid = u64::from_le_bytes(buf[q + 8..q + 16].try_into().unwrap());
        q += 20;
        if !ov.delta_blocks.contains_key(&bidx) {
            uniq.insert(lookup_extent_sha32(ext, eid)?);
        }
    }
    for bref in ov.delta_blocks.values() {
        let sha = if bref.sha256_hex.len() == 64 {
            hex_to_hash(&bref.sha256_hex)?
        } else {
            lookup_extent_sha32(ext, bref.extent_id)?
        };
        uniq.insert(sha);
    }
    Ok(uniq.len())
}
