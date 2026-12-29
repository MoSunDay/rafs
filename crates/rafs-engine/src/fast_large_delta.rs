use crate::bin_codec::Rbin3Header;
use crate::bin_wire::decode_blocks_slice;
use crate::branch_accounting::OwnExtentMap;
use crate::dir_hash::DirAccCache;
use crate::fast_large_write::{
    compute_large_file_content_hash, decode_lazy_blocks_for_write_range,
};
use crate::fast_quota_inspect::MAX_FAST_DIFF_EXTENTS;
use crate::tree::{replace_node_at_mut, BlockMap, BlockRef, ChunkHashCache, FsNode, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsError, RafsResult, Superblock, BLOCK_SIZE};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::sync::Arc;

pub(crate) const LARGE_OVERLAY_MIN_BLOCKS: u32 = 512;
pub(crate) const MAX_LARGE_OVERLAY_DELTA_BLOCKS: usize = 256;
const BLOCK_WIRE_SIZE: usize = 20;

/// Zero-hydration delta overlay on top of a checkpoint lazy RBIN3 block slice (`sl_cnt >= 512`).
#[derive(Clone, Debug)]
pub(crate) struct LargeFileOverlay {
    pub base_sl_off: usize,
    pub base_sl_cnt: u32,
    pub base_content_hash: String,
    pub delta_blocks: BTreeMap<u64, BlockRef>,
}

/// Lazy representation of a file block table in WAL tree-only replay.
#[derive(Clone, Debug)]
pub(crate) enum LazyBlockRef {
    Slice(usize, u32),
    Overlay(Arc<LargeFileOverlay>),
}

/// Base descriptor for O(dirty chunks) `RCH1` hashing across consecutive WAL partial writes.
pub(crate) struct LargeWriteBase {
    pub sl_off: usize,
    pub sl_cnt: u32,
    pub base_content_hash: String,
    pub prev_delta: Option<Arc<LargeFileOverlay>>,
}

#[inline]
pub(crate) fn lazy_approx_block_count(lref: &LazyBlockRef) -> usize {
    match lref {
        LazyBlockRef::Slice(_, cnt) => *cnt as usize,
        LazyBlockRef::Overlay(ov) => ov.base_sl_cnt as usize,
    }
}

#[inline]
fn read_raw_blk(slice: &[u8], idx: usize) -> (u64, u64, u32) {
    let base = idx * BLOCK_WIRE_SIZE;
    let blk_idx = u64::from_le_bytes(slice[base..base + 8].try_into().unwrap());
    let eid = u64::from_le_bytes(slice[base + 8..base + 16].try_into().unwrap());
    let len = u32::from_le_bytes(slice[base + 16..base + 20].try_into().unwrap());
    (blk_idx, eid, len)
}

pub(crate) fn bsearch_raw_blk_in_slice(
    buf: &[u8],
    sl_off: usize,
    sl_cnt: u32,
    target_blk: u64,
) -> RafsResult<Option<(ExtentId, u32)>> {
    let count = sl_cnt as usize;
    if count == 0 {
        return Ok(None);
    }
    let byte_len = count
        .checked_mul(BLOCK_WIRE_SIZE)
        .ok_or_else(|| RafsError::Corruption("rbin3 lazy block slice overflow".into()))?;
    if sl_off.saturating_add(byte_len) > buf.len() {
        return Err(RafsError::Corruption("rbin3 lazy block slice out of bounds".into()));
    }
    let slice = &buf[sl_off..sl_off + byte_len];
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (bidx, eid, len) = read_raw_blk(slice, mid);
        if bidx < target_blk {
            lo = mid + 1;
        } else if bidx > target_blk {
            hi = mid;
        } else {
            return Ok(Some((eid, len)));
        }
    }
    Ok(None)
}

pub(crate) fn lazy_exact_block_count(buf: &[u8], lref: &LazyBlockRef) -> RafsResult<usize> {
    match lref {
        LazyBlockRef::Slice(_, cnt) => Ok(*cnt as usize),
        LazyBlockRef::Overlay(ov) => {
            let mut total = ov.base_sl_cnt as usize;
            for &bidx in ov.delta_blocks.keys() {
                if bsearch_raw_blk_in_slice(buf, ov.base_sl_off, ov.base_sl_cnt, bidx)?.is_none() {
                    total += 1;
                }
            }
            Ok(total)
        }
    }
}

pub(crate) fn resolve_lazy_block_ref(
    buf: &[u8],
    lref: &LazyBlockRef,
) -> RafsResult<BTreeMap<u64, BlockRef>> {
    match lref {
        LazyBlockRef::Slice(off, cnt) => decode_blocks_slice(buf, *off, *cnt),
        LazyBlockRef::Overlay(ov) => {
            let mut m = decode_blocks_slice(buf, ov.base_sl_off, ov.base_sl_cnt)?;
            for (k, v) in &ov.delta_blocks {
                m.insert(*k, v.clone());
            }
            Ok(m)
        }
    }
}

/// Applies `WriteFileBlocks` to a large lazy file (`sl_cnt >= 512`) as an O(|delta|) `Overlay`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_apply_large_wal_write_overlay(
    root: &mut Arc<FsNode>,
    comps: &[String],
    inode_id: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    ctime_ms: u64,
    mtime_ms: u64,
    nlink: u32,
    xattrs: &BTreeMap<String, Vec<u8>>,
    size: u64,
    updated_blocks: &[(u64, BlockRef)],
    content_hash: &str,
    tree_hash: &str,
    updated_at_ms: u64,
    slices: &mut BlkSliceMap,
) -> RafsResult<bool> {
    if nlink != 1
        || updated_blocks.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS
        || !updated_blocks.iter().all(|(_, b)| b.sha256_hex.len() == 64)
    {
        return Ok(false);
    }
    let Ok(existing) = crate::posix_mut::lookup_node_ref(root, comps) else {
        return Ok(false);
    };
    if existing.nlink != 1 {
        return Ok(false);
    }
    let NodeKind::File { blocks, content_hash: old_ch, .. } = &existing.kind else {
        return Ok(false);
    };
    if !blocks.is_empty() {
        return Ok(false);
    }
    let old_ptr = existing as *const FsNode;
    let next_ov = match slices.get(&old_ptr) {
        Some(LazyBlockRef::Slice(sl_off, sl_cnt)) if *sl_cnt >= LARGE_OVERLAY_MIN_BLOCKS => {
            let mut delta_blocks = BTreeMap::new();
            for (bidx, bref) in updated_blocks {
                delta_blocks.insert(*bidx, bref.clone());
            }
            LargeFileOverlay {
                base_sl_off: *sl_off,
                base_sl_cnt: *sl_cnt,
                base_content_hash: old_ch.clone(),
                delta_blocks,
            }
        }
        Some(LazyBlockRef::Overlay(prev)) => {
            let mut delta_blocks = prev.delta_blocks.clone();
            for (bidx, bref) in updated_blocks {
                delta_blocks.insert(*bidx, bref.clone());
            }
            if delta_blocks.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS {
                return Ok(false);
            }
            LargeFileOverlay {
                base_sl_off: prev.base_sl_off,
                base_sl_cnt: prev.base_sl_cnt,
                base_content_hash: prev.base_content_hash.clone(),
                delta_blocks,
            }
        }
        _ => return Ok(false),
    };
    let new_node = Arc::new(FsNode {
        inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink,
        xattrs: xattrs.clone(),
        kind: NodeKind::File { size, blocks: BlockMap::default(), content_hash: content_hash.to_string() },
        tree_hash: tree_hash.to_string(),
        chunk_hashes: ChunkHashCache::default(),
        dir_acc: DirAccCache::default(),
    });
    let new_ptr = Arc::as_ptr(&new_node);
    replace_node_at_mut(root, comps, Some(new_node), updated_at_ms)?;
    slices.insert(new_ptr, LazyBlockRef::Overlay(Arc::new(next_ov)));
    Ok(true)
}

/// Decodes ONLY blocks in `[offset, offset + data_len)` for a `Slice` or WAL-on-WAL `Overlay`.
pub(crate) fn prepare_large_write_base(
    node: &Arc<FsNode>,
    cur_content_hash: &str,
    buf: &[u8],
    slices: &BlkSliceMap,
    offset: u64,
    data_len: usize,
) -> RafsResult<Option<(BTreeMap<u64, BlockRef>, LargeWriteBase)>> {
    match slices.get(&Arc::as_ptr(node)) {
        Some(LazyBlockRef::Slice(sl_off, sl_cnt)) => {
            let blks = decode_lazy_blocks_for_write_range(buf, *sl_off, *sl_cnt, offset, data_len)?;
            Ok(Some((blks, LargeWriteBase {
                sl_off: *sl_off, sl_cnt: *sl_cnt, base_content_hash: cur_content_hash.to_string(), prev_delta: None,
            })))
        }
        Some(LazyBlockRef::Overlay(ov)) => {
            let mut blks = decode_lazy_blocks_for_write_range(buf, ov.base_sl_off, ov.base_sl_cnt, offset, data_len)?;
            if data_len > 0 {
                let end_off = offset
                    .checked_add(data_len as u64)
                    .filter(|&e| e <= i64::MAX as u64)
                    .ok_or_else(|| RafsError::FileTooLarge("write range exceeds i64::MAX".into()))?;
                let first_blk = offset / BLOCK_SIZE as u64;
                let last_blk = (end_off - 1) / BLOCK_SIZE as u64;
                for (&bidx, bref) in ov.delta_blocks.range(first_blk..=last_blk) {
                    blks.insert(bidx, bref.clone());
                }
            }
            Ok(Some((blks, LargeWriteBase {
                sl_off: ov.base_sl_off, sl_cnt: ov.base_sl_cnt,
                base_content_hash: ov.base_content_hash.clone(), prev_delta: Some(Arc::clone(ov)),
            })))
        }
        None => Ok(None),
    }
}

/// Exact `FILE2` content hash across 1..N consecutive WAL partial writes via checkpoint `RCH1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_large_file_content_hash_with_overlay(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    buf: &[u8],
    base: &LargeWriteBase,
    new_size: u64,
    updated_blocks: &[(u64, BlockRef)],
) -> RafsResult<Option<String>> {
    match &base.prev_delta {
        None => compute_large_file_content_hash(
            file, sb, hdr, buf, base.sl_off, base.sl_cnt, &base.base_content_hash, new_size, updated_blocks,
        ),
        Some(ov) => {
            let mut merged = ov.delta_blocks.clone();
            for (bidx, bref) in updated_blocks {
                merged.insert(*bidx, bref.clone());
            }
            if merged.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS {
                return Ok(None);
            }
            let flat: Vec<(u64, BlockRef)> = merged.into_iter().collect();
            compute_large_file_content_hash(
                file, sb, hdr, buf, base.sl_off, base.sl_cnt, &base.base_content_hash, new_size, &flat,
            )
        }
    }
}

fn slice_parts(lref: &LazyBlockRef) -> (usize, u32, Option<&BTreeMap<u64, BlockRef>>) {
    match lref {
        LazyBlockRef::Slice(off, cnt) => (*off, *cnt, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    }
}

/// O(|delta| * log N) exact block diff when `base` and `cur` share `(base_sl_off, base_sl_cnt)`.
pub(crate) fn try_diff_large_file_pair(
    base: &Arc<FsNode>,
    cur: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    added: &mut AHashMap<ExtentId, u64>,
    removed: &mut AHashMap<ExtentId, u64>,
) -> RafsResult<Option<bool>> {
    if !matches!(base.kind, NodeKind::File { .. }) || !matches!(cur.kind, NodeKind::File { .. }) {
        return Ok(None);
    }
    let (Some(bl), Some(cl)) = (slices.get(&Arc::as_ptr(base)), slices.get(&Arc::as_ptr(cur))) else {
        return Ok(None);
    };
    let (bo, bc, bd) = slice_parts(bl);
    let (co, cc, cd) = slice_parts(cl);
    if bo != co || bc != cc {
        return Ok(None);
    }
    let mut keys: BTreeSet<u64> = BTreeSet::new();
    if let Some(m) = bd { keys.extend(m.keys().copied()); }
    if let Some(m) = cd { keys.extend(m.keys().copied()); }
    for bidx in keys {
        let old_eid = match bd.and_then(|m| m.get(&bidx)) {
            Some(r) => Some(r.extent_id),
            None => bsearch_raw_blk_in_slice(buf, bo, bc, bidx)?.map(|(e, _)| e),
        };
        let new_eid = match cd.and_then(|m| m.get(&bidx)) {
            Some(r) => Some(r.extent_id),
            None => bsearch_raw_blk_in_slice(buf, co, cc, bidx)?.map(|(e, _)| e),
        };
        if old_eid != new_eid {
            if let Some(oe) = old_eid {
                *removed.entry(oe).or_insert(0) += 1;
                if removed.len() > MAX_FAST_DIFF_EXTENTS { return Ok(Some(false)); }
            }
            if let Some(ne) = new_eid {
                *added.entry(ne).or_insert(0) += 1;
                if added.len() > MAX_FAST_DIFF_EXTENTS { return Ok(Some(false)); }
            }
        }
    }
    Ok(Some(true))
}

/// O(|delta|) post-checkpoint extent collection for lazy large files.
pub(crate) fn try_collect_large_overlay_post_ckpt(
    node: &Arc<FsNode>,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    out: &mut OwnExtentMap,
) -> bool {
    match slices.get(&Arc::as_ptr(node)) {
        Some(LazyBlockRef::Slice(_, _)) => true,
        Some(LazyBlockRef::Overlay(ov)) => {
            for bref in ov.delta_blocks.values() {
                if bref.extent_id >= init_eid {
                    *out.entry(bref.extent_id).or_insert(0) += 1;
                }
            }
            true
        }
        None => false,
    }
}

/// Iterates all logical blocks of a `LargeFileOverlay` in ascending `blk_idx` order.
pub(crate) fn for_each_overlay_block_sorted<E>(
    buf: &[u8],
    ov: &LargeFileOverlay,
    mut cb: impl FnMut(u64, ExtentId, u32, Option<&str>) -> Result<(), E>,
) -> Result<(), E> {
    let cnt = ov.base_sl_cnt as usize;
    let slice = &buf[ov.base_sl_off..ov.base_sl_off + cnt * BLOCK_WIRE_SIZE];
    let mut i = 0usize;
    let mut d_iter = ov.delta_blocks.iter().peekable();
    while i < cnt {
        let (bidx, eid, len) = read_raw_blk(slice, i);
        while let Some(&(&dk, dv)) = d_iter.peek() {
            if dk < bidx {
                cb(dk, dv.extent_id, dv.len, Some(dv.sha256_hex.as_str()))?;
                d_iter.next();
            } else {
                break;
            }
        }
        if let Some(&(&dk, dv)) = d_iter.peek() {
            if dk == bidx {
                cb(dk, dv.extent_id, dv.len, Some(dv.sha256_hex.as_str()))?;
                d_iter.next();
                i += 1;
                continue;
            }
        }
        cb(bidx, eid, len, None)?;
        i += 1;
    }
    for (&dk, dv) in d_iter {
        cb(dk, dv.extent_id, dv.len, Some(dv.sha256_hex.as_str()))?;
    }
    Ok(())
}
