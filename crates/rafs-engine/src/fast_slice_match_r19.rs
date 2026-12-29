use crate::fast_delta_r18::{check_strict_seq_slice, write_file_block_patch_wire};
use crate::fast_export_wire::{lookup_extent_sha32, FastExtLookup};
use crate::fast_large_delta::{LazyBlockRef, MAX_LARGE_OVERLAY_DELTA_BLOCKS};
use crate::tree::{BlockRef, FsNode, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{hex_to_hash, ExtentId, Hash32, RafsResult};
use std::collections::btree_map;
use std::sync::Arc;

const MIN_ANCHOR_INDEX_BLOCKS: u32 = 64;
const MAX_ANCHOR_BUCKET: usize = 4;
const MAX_CANDIDATES_PER_FILE: usize = 4;
const FIXED_ANCHOR_POS: [usize; 8] = [1, 16, 63, 256, 1023, 4096, 16384, 32768];

pub(crate) struct RawBlkDiff<'a> {
    pub blk_idx: u64,
    pub base: Option<(ExtentId, u32, Option<&'a str>)>,
    pub target: Option<(ExtentId, u32, Option<&'a str>)>,
}

pub(crate) struct CrossSliceDiff<'a> {
    pub diffs: Vec<RawBlkDiff<'a>>,
    pub excluded_base_bidxs: AHashSet<u64>,
    pub excluded_base_eids: AHashSet<ExtentId>,
    pub shared_overlay_eids: Vec<(ExtentId, Option<&'a str>)>,
}

pub(crate) struct BaseSliceIndex<'a> {
    pub exact: AHashMap<(usize, u32), (&'a Arc<FsNode>, &'a str)>,
    pub by_anchor: AHashMap<(u64, ExtentId, u32), Vec<(&'a Arc<FsNode>, &'a str)>>,
}

#[inline]
fn lazy_base_slice(lref: &LazyBlockRef) -> (usize, u32) {
    match lref {
        LazyBlockRef::Slice(off, cnt) => (*off, *cnt),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt),
    }
}

#[inline]
fn read_raw_entry(buf: &[u8], sl_off: usize, idx: usize) -> (u64, ExtentId, u32) {
    let p = sl_off + idx * 20;
    let bidx = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
    let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
    let len = u32::from_le_bytes(buf[p + 16..p + 20].try_into().unwrap());
    (bidx, eid, len)
}

#[inline]
fn sample_effective_anchor(buf: &[u8], lref: &LazyBlockRef, pos: usize) -> (u64, ExtentId, u32) {
    let (sl_off, _) = lazy_base_slice(lref);
    let (bidx, eid, len) = read_raw_entry(buf, sl_off, pos);
    if let LazyBlockRef::Overlay(ov) = lref {
        if let Some(br) = ov.delta_blocks.get(&bidx) {
            return (bidx, br.extent_id, br.len);
        }
    }
    (bidx, eid, len)
}

#[inline]
fn resolve_sha_opt(ext: &mut FastExtLookup<'_>, eid: ExtentId, sha_opt: Option<&str>) -> RafsResult<Hash32> {
    match sha_opt {
        Some(h) if h.len() == 64 => hex_to_hash(h),
        _ => lookup_extent_sha32(ext, eid),
    }
}

fn collect_base_index_rec<'a>(
    node: &'a Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    filter_idx: Option<&AHashMap<&'a str, Option<&'a Arc<FsNode>>>>,
    out: &mut BaseSliceIndex<'a>,
) {
    match &node.kind {
        NodeKind::File { .. } => {
            let Some(lref) = slices.get(&Arc::as_ptr(node)) else { return; };
            if filter_idx.is_some_and(|f| !f.contains_key(node.tree_hash.as_str())) { return; }
            let key = lazy_base_slice(lref);
            let is_slice = matches!(lref, LazyBlockRef::Slice(_, _));
            let val = (node, node.tree_hash.as_str());
            match out.exact.get(&key) {
                None => { out.exact.insert(key, val); }
                Some((prev, _)) if is_slice && matches!(slices.get(&Arc::as_ptr(prev)), Some(LazyBlockRef::Overlay(_))) => {
                    out.exact.insert(key, val);
                }
                _ => {}
            }
            if key.1 >= MIN_ANCHOR_INDEX_BLOCKS {
                let c = key.1 as usize;
                for pos in FIXED_ANCHOR_POS {
                    if pos >= c { break; }
                    let bucket = out.by_anchor.entry(sample_effective_anchor(buf, lref, pos)).or_default();
                    if bucket.len() < MAX_ANCHOR_BUCKET && !bucket.iter().any(|(p, _)| Arc::ptr_eq(p, node)) {
                        bucket.push(val);
                    }
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() { collect_base_index_rec(child, buf, slices, filter_idx, out); }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub(crate) fn build_base_slice_index_r19<'a>(
    root: &'a Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    filter_idx: Option<&AHashMap<&'a str, Option<&'a Arc<FsNode>>>>,
) -> BaseSliceIndex<'a> {
    let mut out = BaseSliceIndex { exact: AHashMap::new(), by_anchor: AHashMap::new() };
    collect_base_index_rec(root, buf, slices, filter_idx, &mut out);
    out
}

pub(crate) fn find_cross_slice_base_candidates<'a>(
    idx: &BaseSliceIndex<'a>,
    buf: &[u8],
    tl: &LazyBlockRef,
) -> Vec<(&'a Arc<FsNode>, &'a str)> {
    let (_, cnt) = lazy_base_slice(tl);
    if cnt < MIN_ANCHOR_INDEX_BLOCKS || idx.by_anchor.is_empty() { return Vec::new(); }
    let c = cnt as usize;
    let mut out = Vec::new();
    for pos in FIXED_ANCHOR_POS {
        if pos >= c { break; }
        if let Some(bucket) = idx.by_anchor.get(&sample_effective_anchor(buf, tl, pos)) {
            for &entry in bucket {
                if !out.iter().any(|(p, _): &(&Arc<FsNode>, &str)| Arc::ptr_eq(p, entry.0)) {
                    out.push(entry);
                    if out.len() >= MAX_CANDIDATES_PER_FILE { return out; }
                }
            }
        }
    }
    out
}

struct LazyCursor<'a> {
    buf: &'a [u8],
    sl_off: usize,
    sl_idx: usize,
    sl_cnt: usize,
    ov_iter: Option<std::iter::Peekable<btree_map::Iter<'a, u64, BlockRef>>>,
}

fn new_cursor<'a>(buf: &'a [u8], lref: &'a LazyBlockRef) -> LazyCursor<'a> {
    match lref {
        LazyBlockRef::Slice(off, cnt) => LazyCursor { buf, sl_off: *off, sl_idx: 0, sl_cnt: *cnt as usize, ov_iter: None },
        LazyBlockRef::Overlay(ov) => LazyCursor {
            buf, sl_off: ov.base_sl_off, sl_idx: 0, sl_cnt: ov.base_sl_cnt as usize,
            ov_iter: Some(ov.delta_blocks.iter().peekable()),
        },
    }
}

fn next_cursor_blk<'a>(c: &mut LazyCursor<'a>) -> Option<(u64, ExtentId, u32, Option<&'a str>, Option<ExtentId>, bool)> {
    let sl_next = if c.sl_idx < c.sl_cnt { Some(read_raw_entry(c.buf, c.sl_off, c.sl_idx)) } else { None };
    let ov_next = c.ov_iter.as_mut().and_then(|it| it.peek().copied());
    match (sl_next, ov_next) {
        (None, None) => None,
        (Some((sb, se, sl)), None) => { c.sl_idx += 1; Some((sb, se, sl, None, Some(se), false)) }
        (None, Some((&ob, obr))) => {
            c.ov_iter.as_mut().unwrap().next();
            Some((ob, obr.extent_id, obr.len, Some(obr.sha256_hex.as_str()), None, true))
        }
        (Some((sb, se, sl)), Some((&ob, _))) if sb < ob => { c.sl_idx += 1; Some((sb, se, sl, None, Some(se), false)) }
        (Some((sb, _, _)), Some((&ob, obr))) if ob < sb => {
            c.ov_iter.as_mut().unwrap().next();
            Some((ob, obr.extent_id, obr.len, Some(obr.sha256_hex.as_str()), None, true))
        }
        (Some((_, se, _)), Some((&ob, obr))) => {
            c.sl_idx += 1; c.ov_iter.as_mut().unwrap().next();
            Some((ob, obr.extent_id, obr.len, Some(obr.sha256_hex.as_str()), Some(se), true))
        }
    }
}

/// Single-pass zero-allocation bounded linear diff of two `LazyBlockRef`s across different slice offsets.
pub(crate) fn diff_two_lazy_refs_bounded<'a>(
    buf: &'a [u8],
    bl: &'a LazyBlockRef,
    tl: &'a LazyBlockRef,
    max_diffs: usize,
) -> Option<CrossSliceDiff<'a>> {
    let (mut diffs, mut ex_bidxs, mut ex_eids, mut shared_ov) = (Vec::new(), AHashSet::new(), AHashSet::new(), Vec::new());

    if let (LazyBlockRef::Slice(bo, bc), LazyBlockRef::Slice(to, tc)) = (bl, tl) {
        let (bo, bc, to, tc) = (*bo, *bc as usize, *to, *tc as usize);
        let (mut bi, mut ti) = (0usize, 0usize);
        while bi < bc && ti < tc {
            if buf[bo + bi * 20..bo + bi * 20 + 20] == buf[to + ti * 20..to + ti * 20 + 20] { bi += 1; ti += 1; continue; }
            let ((bb, be, blen), (tb, te, tlen)) = (read_raw_entry(buf, bo, bi), read_raw_entry(buf, to, ti));
            if bb == tb {
                diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, None)), target: Some((te, tlen, None)) });
                ex_bidxs.insert(bb); ex_eids.insert(be); bi += 1; ti += 1;
            } else if bb < tb {
                diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, None)), target: None });
                ex_bidxs.insert(bb); ex_eids.insert(be); bi += 1;
            } else {
                diffs.push(RawBlkDiff { blk_idx: tb, base: None, target: Some((te, tlen, None)) });
                ti += 1;
            }
            if diffs.len() > max_diffs { return None; }
        }
        while bi < bc {
            let (bb, be, blen) = read_raw_entry(buf, bo, bi);
            diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, None)), target: None });
            ex_bidxs.insert(bb); ex_eids.insert(be); bi += 1;
            if diffs.len() > max_diffs { return None; }
        }
        while ti < tc {
            let (tb, te, tlen) = read_raw_entry(buf, to, ti);
            diffs.push(RawBlkDiff { blk_idx: tb, base: None, target: Some((te, tlen, None)) });
            ti += 1;
            if diffs.len() > max_diffs { return None; }
        }
        return Some(CrossSliceDiff { diffs, excluded_base_bidxs: ex_bidxs, excluded_base_eids: ex_eids, shared_overlay_eids: shared_ov });
    }

    let (mut cb, mut ct) = (new_cursor(buf, bl), new_cursor(buf, tl));
    let (mut cur_b, mut cur_t) = (next_cursor_blk(&mut cb), next_cursor_blk(&mut ct));
    loop {
        match (cur_b, cur_t) {
            (None, None) => break,
            (Some((bb, be, blen, bsha, borig, _)), None) => {
                diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, bsha)), target: None });
                if let Some(oe) = borig { ex_bidxs.insert(bb); ex_eids.insert(oe); }
                cur_b = next_cursor_blk(&mut cb);
            }
            (None, Some((tb, te, tlen, tsha, _, _))) => {
                diffs.push(RawBlkDiff { blk_idx: tb, base: None, target: Some((te, tlen, tsha)) });
                cur_t = next_cursor_blk(&mut ct);
            }
            (Some((bb, be, blen, bsha, borig, bov)), Some((tb, te, tlen, tsha, _, _))) if bb == tb => {
                if be == te && blen == tlen {
                    if bov && borig != Some(be) {
                        if let Some(oe) = borig { ex_bidxs.insert(bb); ex_eids.insert(oe); }
                        shared_ov.push((te, tsha));
                    }
                } else {
                    diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, bsha)), target: Some((te, tlen, tsha)) });
                    if let Some(oe) = borig { ex_bidxs.insert(bb); ex_eids.insert(oe); }
                }
                cur_b = next_cursor_blk(&mut cb); cur_t = next_cursor_blk(&mut ct);
            }
            (Some((bb, be, blen, bsha, borig, _)), Some((tb, _, _, _, _, _))) if bb < tb => {
                diffs.push(RawBlkDiff { blk_idx: bb, base: Some((be, blen, bsha)), target: None });
                if let Some(oe) = borig { ex_bidxs.insert(bb); ex_eids.insert(oe); }
                cur_b = next_cursor_blk(&mut cb);
            }
            (Some(_), Some((tb, te, tlen, tsha, _, _))) => {
                diffs.push(RawBlkDiff { blk_idx: tb, base: None, target: Some((te, tlen, tsha)) });
                cur_t = next_cursor_blk(&mut ct);
            }
        }
        if diffs.len() > max_diffs { return None; }
    }
    Some(CrossSliceDiff { diffs, excluded_base_bidxs: ex_bidxs, excluded_base_eids: ex_eids, shared_overlay_eids: shared_ov })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_export_diff_cross_slice_r19(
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
    let (b_off, b_cnt) = lazy_base_slice(bl);
    let cnt = b_cnt as usize;
    let strict_first = check_strict_seq_slice(buf, b_off, cnt);
    if !dedup_enabled && !counted_slices.contains(&(b_off, b_cnt)) && cnt > 0 {
        let ok_run = strict_first.is_some_and(|fe| fe > 0 && (fe as usize) + cnt - 1 <= ext.hdr.extent_count as usize);
        if !ok_run { return Ok(false); }
    }
    let Some(cdiff) = diff_two_lazy_refs_bounded(buf, bl, tl, MAX_LARGE_OVERLAY_DELTA_BLOCKS) else {
        return Ok(false);
    };

    let mut shared_delta_shas: AHashSet<Hash32> = AHashSet::new();
    for (eid, sha_opt) in cdiff.shared_overlay_eids {
        shared_delta_shas.insert(resolve_sha_opt(ext, eid, sha_opt)?);
    }
    for d in &cdiff.diffs {
        if let Some((te, _, tsha_opt)) = d.target {
            let t_sha = resolve_sha_opt(ext, te, tsha_opt)?;
            let same_sha = if !dedup_enabled {
                if let Some((be, _, bsha_opt)) = d.base { resolve_sha_opt(ext, be, bsha_opt)? == t_sha } else { false }
            } else { false };
            if same_sha { shared_delta_shas.insert(t_sha); } else { candidates.entry(t_sha).or_insert(te); }
        }
    }

    if counted_slices.insert((b_off, b_cnt)) && cnt > 0 {
        if dedup_enabled {
            if strict_first.is_some() {
                *skipped_pruned += cnt.saturating_sub(cdiff.excluded_base_bidxs.len());
            } else {
                let mut uniq: AHashSet<ExtentId> = AHashSet::with_capacity(cnt);
                for i in 0..cnt {
                    let (bidx, eid, _) = read_raw_entry(buf, b_off, i);
                    if !cdiff.excluded_base_bidxs.contains(&bidx) { uniq.insert(eid); }
                }
                *skipped_pruned += uniq.len();
            }
        } else if let Some(first_eid) = strict_first {
            excluded_run_eids.extend(cdiff.excluded_base_eids);
            deferred_runs.push((Arc::clone(target), (first_eid, cnt)));
        }
    }
    *skipped_pruned += shared_delta_shas.len();
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_export_added_file_cross_slice_r19(
    target: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    idx: &BaseSliceIndex<'_>,
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    counted_slices: &mut AHashSet<(usize, u32)>,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
    candidates: &mut AHashMap<Hash32, ExtentId>,
    skipped_pruned: &mut usize,
) -> RafsResult<bool> {
    let Some(tl) = slices.get(&Arc::as_ptr(target)) else { return Ok(false); };
    if let Some(&(base_file, _)) = idx.exact.get(&lazy_base_slice(tl)) {
        if crate::fast_delta_r18::try_export_diff_large_file_pair_r18(
            base_file, target, buf, slices, ext, dedup_enabled, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned,
        )? {
            return Ok(true);
        }
    }
    for (base_file, _) in find_cross_slice_base_candidates(idx, buf, tl) {
        if try_export_diff_cross_slice_r19(
            base_file, target, buf, slices, ext, dedup_enabled, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn try_encode_cross_slice_patch_r19(
    out: &mut Vec<u8>,
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    idx: &BaseSliceIndex<'_>,
    ext: &mut FastExtLookup<'_>,
) -> RafsResult<bool> {
    let NodeKind::File { size, content_hash, .. } = &node.kind else { return Ok(false); };
    let Some(tl) = slices.get(&Arc::as_ptr(node)) else { return Ok(false); };
    for (base_node, base_node_hash) in find_cross_slice_base_candidates(idx, buf, tl) {
        let Some(bl) = slices.get(&Arc::as_ptr(base_node)) else { continue; };
        let Some(cdiff) = diff_two_lazy_refs_bounded(buf, bl, tl, MAX_LARGE_OVERLAY_DELTA_BLOCKS) else {
            continue;
        };
        let mut patched: Vec<(u64, u32, Hash32)> = Vec::with_capacity(cdiff.diffs.len());
        let mut removed: Vec<u64> = Vec::new();
        for d in cdiff.diffs {
            match d.target {
                Some((te, tlen, tsha_opt)) => patched.push((d.blk_idx, tlen, resolve_sha_opt(ext, te, tsha_opt)?)),
                None => removed.push(d.blk_idx),
            }
        }
        write_file_block_patch_wire(out, base_node_hash, node, *size, content_hash, &patched, &removed)?;
        return Ok(true);
    }
    Ok(false)
}
