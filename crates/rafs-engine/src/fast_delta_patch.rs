use crate::bin_codec::Rbin3Header;
use crate::bin_wire::{read_bytes, read_hash32_hex, read_string, read_u32, read_u64};
use crate::dir_hash::DirAccCache;
use crate::fast_large_delta::{LargeFileOverlay, LazyBlockRef, MAX_LARGE_OVERLAY_DELTA_BLOCKS};
use crate::fast_large_write::compute_large_file_content_hash;
use crate::tree::{
    compute_file_content_hash, compute_node_tree_hash_with_owner, BlockMap, BlockRef,
    ChunkHashCache, FsNode, NodeKind,
};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{ExtentId, RafsError, RafsResult, Superblock};
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

pub(crate) const DELTA3_TAG_FILE_BLOCK_PATCH: u8 = 2;

/// Decoded metadata for a `RAFSDELTA3` Tag 2 (`FileBlockPatch`) entry.
pub(crate) struct PatchedFileInfo {
    pub base_node: Arc<FsNode>,
    pub patched_blocks: BTreeMap<u64, BlockRef>,
    pub removed_blocks: Vec<u64>,
}

pub(crate) type PatchedFileMap = AHashMap<*const FsNode, PatchedFileInfo>;

/// Decodes a `RAFSDELTA3` Tag 2 (`FileBlockPatch`) entry.
pub(crate) fn decode_file_block_patch(
    buf: &[u8], pos: &mut usize, base_by_hash: &AHashMap<String, Arc<FsNode>>,
    hydrate_from_base: bool, patched_map: &mut PatchedFileMap,
) -> RafsResult<Arc<FsNode>> {
    let base_node_hash = read_hash32_hex(buf, pos)?;
    let base_arc = base_by_hash.get(&base_node_hash).ok_or_else(|| {
        RafsError::Corruption(format!("delta3 patch missing base file hash '{base_node_hash}'"))
    })?;
    let NodeKind::File { blocks: base_blocks, .. } = &base_arc.kind else {
        return Err(RafsError::Corruption("delta3 patch base node is not a regular file".into()));
    };
    let tree_hash = read_hash32_hex(buf, pos)?;
    let inode_id = read_u64(buf, pos)?;
    let mode = read_u32(buf, pos)?;
    let uid = read_u32(buf, pos)?;
    let gid = read_u32(buf, pos)?;
    let ctime_ms = read_u64(buf, pos)?;
    let mtime_ms = read_u64(buf, pos)?;
    let nlink = read_u32(buf, pos)?;
    let xcnt = read_u32(buf, pos)? as usize;
    let mut xattrs = BTreeMap::new();
    for _ in 0..xcnt {
        let k = read_string(buf, pos)?;
        let v = read_bytes(buf, pos)?.to_vec();
        xattrs.insert(k, v);
    }
    let size = read_u64(buf, pos)?;
    let content_hash = read_hash32_hex(buf, pos)?;
    let pcnt = read_u32(buf, pos)? as usize;
    let mut patched_blocks = BTreeMap::new();
    for _ in 0..pcnt {
        let blk_idx = read_u64(buf, pos)?;
        let len = read_u32(buf, pos)?;
        let sha256_hex = read_hash32_hex(buf, pos)?;
        patched_blocks.insert(blk_idx, BlockRef { extent_id: 0, len, sha256_hex });
    }
    let rcnt = read_u32(buf, pos)? as usize;
    let mut removed_blocks = Vec::with_capacity(rcnt);
    for _ in 0..rcnt {
        removed_blocks.push(read_u64(buf, pos)?);
    }
    let blocks_map = if hydrate_from_base {
        let mut merged = base_blocks.inner.as_ref().clone();
        for ridx in &removed_blocks { merged.remove(ridx); }
        for (&bidx, bref) in &patched_blocks { merged.insert(bidx, bref.clone()); }
        BlockMap::from(merged)
    } else {
        BlockMap::default()
    };
    let arc = Arc::new(FsNode {
        inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs,
        kind: NodeKind::File { size, blocks: blocks_map, content_hash },
        tree_hash, chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    });
    patched_map.insert(
        Arc::as_ptr(&arc),
        PatchedFileInfo { base_node: Arc::clone(base_arc), patched_blocks, removed_blocks },
    );
    Ok(arc)
}

fn tally_blocks<'a>(
    iter: impl Iterator<Item = &'a BlockRef>,
    out: &mut AHashMap<String, (u32, u64)>,
) -> RafsResult<()> {
    for bref in iter {
        let ent = out.entry(bref.sha256_hex.clone()).or_insert((bref.len, 0));
        if ent.0 != bref.len {
            return Err(RafsError::Corruption(format!("inconsistent block len for {}", bref.sha256_hex)));
        }
        ent.1 = ent.1.saturating_add(1);
    }
    Ok(())
}

/// Counts block SHAs for inline + patched nodes (for patched nodes, ONLY counts `patched_blocks`).
pub(crate) fn collect_inline_or_patched_block_counts(
    node: &Arc<FsNode>, inline_ptrs: &AHashSet<*const FsNode>,
    patched_map: &PatchedFileMap, out: &mut AHashMap<String, (u32, u64)>,
) -> RafsResult<()> {
    let ptr = Arc::as_ptr(node);
    if !inline_ptrs.contains(&ptr) { return Ok(()); }
    if let Some(info) = patched_map.get(&ptr) {
        return tally_blocks(info.patched_blocks.values(), out);
    }
    match &node.kind {
        NodeKind::File { blocks, .. } => tally_blocks(blocks.values(), out),
        NodeKind::Dir { entries } => {
            for c in entries.values() {
                collect_inline_or_patched_block_counts(c, inline_ptrs, patched_map, out)?;
            }
            Ok(())
        }
        NodeKind::Symlink { .. } => Ok(()),
    }
}

fn rebind_bref(bref: &BlockRef, bindings: &AHashMap<String, (ExtentId, u32)>, check_len: bool) -> RafsResult<BlockRef> {
    let &(eid, elen) = bindings.get(&bref.sha256_hex).ok_or_else(|| {
        RafsError::NotFound(format!("delta3 missing binding for {}", bref.sha256_hex))
    })?;
    if check_len && elen != bref.len {
        return Err(RafsError::Corruption(format!("delta3 block len mismatch: expected {}, got {elen}", bref.len)));
    }
    Ok(BlockRef { extent_id: eid, len: elen, sha256_hex: bref.sha256_hex.clone() })
}

enum RebindMode<'a> {
    FastVerify { file: &'a File, sb: &'a Superblock, hdr: &'a Rbin3Header, buf: &'a [u8], slices: &'a BlkSliceMap },
    WalLazy { out_slices: &'a mut BlkSliceMap },
    WalHydrated,
}

fn rebind_delta3_tree_impl(
    node: &Arc<FsNode>, inline_ptrs: &AHashSet<*const FsNode>, patched_map: &PatchedFileMap,
    bindings: &AHashMap<String, (ExtentId, u32)>, mode: &mut RebindMode<'_>,
) -> RafsResult<Option<Arc<FsNode>>> {
    let ptr = Arc::as_ptr(node);
    if !inline_ptrs.contains(&ptr) { return Ok(Some(Arc::clone(node))); }
    let verify = matches!(mode, RebindMode::FastVerify { .. });
    let mut reg_overlay: Option<LargeFileOverlay> = None;

    let new_kind = if let Some(info) = patched_map.get(&ptr) {
        let NodeKind::File { size, blocks, content_hash } = &node.kind else { return Ok(None); };
        match mode {
            RebindMode::FastVerify { file, sb, hdr, buf, slices } => {
                let NodeKind::File { content_hash: base_ch, .. } = &info.base_node.kind else { return Ok(None); };
                if !info.removed_blocks.is_empty() { return Ok(None); }
                let Some(base_lref) = slices.get(&Arc::as_ptr(&info.base_node)) else { return Ok(None); };
                let mut rebound_vec = Vec::with_capacity(info.patched_blocks.len());
                for (&bidx, bref) in &info.patched_blocks {
                    rebound_vec.push((bidx, rebind_bref(bref, bindings, true)?));
                }
                let Some(actual_ch) = verify_patched_against_lazy_base(
                    base_lref, base_ch, *size, &rebound_vec, file, sb, hdr, buf,
                )? else { return Ok(None); };
                if actual_ch != *content_hash {
                    return Err(RafsError::Corruption(format!("delta3 patched content_hash mismatch: expected {content_hash}, got {actual_ch}")));
                }
                NodeKind::File { size: *size, blocks: BlockMap::default(), content_hash: content_hash.clone() }
            }
            RebindMode::WalLazy { out_slices } => {
                let NodeKind::File { content_hash: base_ch, .. } = &info.base_node.kind else { return Ok(None); };
                if !info.removed_blocks.is_empty() || info.patched_blocks.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS { return Ok(None); }
                let Some(base_lref) = out_slices.get(&Arc::as_ptr(&info.base_node)) else { return Ok(None); };
                let mut delta_blocks = BTreeMap::new();
                for (&bidx, bref) in &info.patched_blocks {
                    delta_blocks.insert(bidx, rebind_bref(bref, bindings, false)?);
                }
                let Some(ov) = build_wal_lazy_overlay(base_lref, base_ch, delta_blocks) else { return Ok(None); };
                reg_overlay = Some(ov);
                NodeKind::File { size: *size, blocks: BlockMap::default(), content_hash: content_hash.clone() }
            }
            RebindMode::WalHydrated => {
                let mut rebound = blocks.inner.as_ref().clone();
                for (&bidx, bref) in &info.patched_blocks {
                    rebound.insert(bidx, rebind_bref(bref, bindings, false)?);
                }
                NodeKind::File { size: *size, blocks: BlockMap::from(rebound), content_hash: content_hash.clone() }
            }
        }
    } else {
        match &node.kind {
            NodeKind::File { size, blocks, content_hash } => {
                let mut rebound = BTreeMap::new();
                for (&bidx, bref) in blocks {
                    rebound.insert(bidx, rebind_bref(bref, bindings, verify)?);
                }
                if verify {
                    let actual_ch = compute_file_content_hash(*size, &rebound);
                    if actual_ch != *content_hash {
                        return Err(RafsError::Corruption(format!("delta3 inline content_hash mismatch: expected {content_hash}, got {actual_ch}")));
                    }
                }
                NodeKind::File { size: *size, blocks: BlockMap::from(rebound), content_hash: content_hash.clone() }
            }
            NodeKind::Dir { entries } => {
                let mut new_entries = BTreeMap::new();
                for (name, child) in entries {
                    let Some(c) = rebind_delta3_tree_impl(child, inline_ptrs, patched_map, bindings, mode)? else { return Ok(None); };
                    new_entries.insert(name.clone(), c);
                }
                NodeKind::Dir { entries: new_entries }
            }
            NodeKind::Symlink { target } => NodeKind::Symlink { target: target.clone() },
        }
    };
    if verify {
        let actual_th = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &new_kind);
        if actual_th != node.tree_hash {
            return Err(RafsError::Corruption(format!("delta3 tree_hash mismatch: expected {}, got {actual_th}", node.tree_hash)));
        }
    }
    let arc = Arc::new(FsNode {
        inode_id: node.inode_id, mode: node.mode, uid: node.uid, gid: node.gid,
        ctime_ms: node.ctime_ms, mtime_ms: node.mtime_ms, nlink: node.nlink,
        xattrs: node.xattrs.clone(), kind: new_kind, tree_hash: node.tree_hash.clone(),
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    });
    if let (Some(ov), RebindMode::WalLazy { out_slices }) = (reg_overlay, mode) {
        out_slices.insert(Arc::as_ptr(&arc), LazyBlockRef::Overlay(Arc::new(ov)));
    }
    Ok(Some(arc))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rebind_and_verify_delta3_fast(
    node: &Arc<FsNode>, inline_ptrs: &AHashSet<*const FsNode>, patched_map: &PatchedFileMap,
    bindings: &AHashMap<String, (ExtentId, u32)>, file: &File, sb: &Superblock,
    hdr: &Rbin3Header, buf: &[u8], slices: &BlkSliceMap,
) -> RafsResult<Option<Arc<FsNode>>> {
    let mut mode = RebindMode::FastVerify { file, sb, hdr, buf, slices };
    rebind_delta3_tree_impl(node, inline_ptrs, patched_map, bindings, &mut mode)
}

pub(crate) fn rebind_delta3_for_wal_replay(
    node: &Arc<FsNode>, inline_ptrs: &AHashSet<*const FsNode>, patched_map: &PatchedFileMap,
    bindings: &AHashMap<String, (ExtentId, u32)>, out_slices: Option<&mut BlkSliceMap>,
) -> RafsResult<Option<Arc<FsNode>>> {
    let mut mode = match out_slices {
        Some(out_slices) => RebindMode::WalLazy { out_slices },
        None => RebindMode::WalHydrated,
    };
    rebind_delta3_tree_impl(node, inline_ptrs, patched_map, bindings, &mut mode)
}

/// Computes exact `FILE2` content_hash and resulting `LargeFileOverlay` when rebinding a Tag 2 patch
/// whose `base_node` is EITHER a `LazyBlockRef::Slice` OR a `LazyBlockRef::Overlay`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_patched_against_lazy_base(
    base_lref: &LazyBlockRef,
    base_ch: &str,
    size: u64,
    rebound_vec: &[(u64, BlockRef)],
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    buf: &[u8],
) -> RafsResult<Option<String>> {
    match base_lref {
        LazyBlockRef::Slice(sl_off, sl_cnt) => {
            compute_large_file_content_hash(file, sb, hdr, buf, *sl_off, *sl_cnt, base_ch, size, rebound_vec)
        }
        LazyBlockRef::Overlay(ov) => {
            let mut merged = ov.delta_blocks.clone();
            for (bidx, bref) in rebound_vec {
                merged.insert(*bidx, bref.clone());
            }
            if merged.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS {
                return Ok(None);
            }
            let merged_vec: Vec<(u64, BlockRef)> = merged.into_iter().collect();
            compute_large_file_content_hash(
                file, sb, hdr, buf, ov.base_sl_off, ov.base_sl_cnt, &ov.base_content_hash, size, &merged_vec,
            )
        }
    }
}

/// Builds a merged `LargeFileOverlay` for `WalLazy` replay from either a `Slice` or `Overlay` base.
pub(crate) fn build_wal_lazy_overlay(
    base_lref: &LazyBlockRef,
    base_ch: &str,
    rebound_blocks: BTreeMap<u64, BlockRef>,
) -> Option<LargeFileOverlay> {
    match base_lref {
        LazyBlockRef::Slice(sl_off, sl_cnt) => Some(LargeFileOverlay {
            base_sl_off: *sl_off,
            base_sl_cnt: *sl_cnt,
            base_content_hash: base_ch.to_string(),
            delta_blocks: rebound_blocks,
        }),
        LazyBlockRef::Overlay(ov) => {
            let mut merged = ov.delta_blocks.clone();
            for (bidx, bref) in rebound_blocks {
                merged.insert(bidx, bref);
            }
            if merged.len() > MAX_LARGE_OVERLAY_DELTA_BLOCKS {
                return None;
            }
            Some(LargeFileOverlay {
                base_sl_off: ov.base_sl_off,
                base_sl_cnt: ov.base_sl_cnt,
                base_content_hash: ov.base_content_hash.clone(),
                delta_blocks: merged,
            })
        }
    }
}
