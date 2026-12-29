use crate::bin_codec::Rbin3Header;
use crate::bin_wire::{
    push_bytes, push_hash32, push_u32, push_u64, read_bytes, read_hash32_hex, read_string,
    read_u32, read_u64, read_u8,
};
use crate::dedup_index_disk::bsearch_extent_record_on_disk;
use crate::dir_hash::DirAccCache;
use crate::tree::{BlockMap, BlockRef, ChunkHashCache, FsNode, FsTree, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{hex_to_hash, ExtentId, Hash32, RafsError, RafsResult, Superblock};
use rafs_storage::ExtentRecord;
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

pub const TRANSFER_V3_MAGIC: &[u8; 10] = b"RAFSDELTA3";

pub(crate) struct FastExtLookup<'a> {
    pub file: &'a File,
    pub sb: &'a Superblock,
    pub hdr: &'a Rbin3Header,
    pub wal: &'a AHashMap<ExtentId, Option<ExtentRecord>>,
    pub wal_sha: &'a AHashMap<ExtentId, Hash32>,
    pub disk_cache: AHashMap<ExtentId, ExtentRecord>,
}

pub(crate) fn lookup_extent_record(
    ctx: &mut FastExtLookup<'_>,
    eid: ExtentId,
) -> RafsResult<ExtentRecord> {
    if let Some(opt) = ctx.wal.get(&eid) {
        return opt
            .clone()
            .ok_or_else(|| RafsError::NotFound(format!("extent {eid} removed")));
    }
    if let Some(rec) = ctx.disk_cache.get(&eid) {
        return Ok(rec.clone());
    }
    let rec = bsearch_extent_record_on_disk(ctx.file, ctx.sb, ctx.hdr, eid)?
        .ok_or_else(|| RafsError::NotFound(format!("extent {eid} not found")))?;
    ctx.disk_cache.insert(eid, rec.clone());
    Ok(rec)
}

pub(crate) fn lookup_extent_sha32(
    ctx: &mut FastExtLookup<'_>,
    eid: ExtentId,
) -> RafsResult<Hash32> {
    if let Some(h) = ctx.wal_sha.get(&eid) {
        return Ok(*h);
    }
    let rec = lookup_extent_record(ctx, eid)?;
    hex_to_hash(&rec.sha256_hex)
}

pub(crate) fn for_each_file_block(
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    mut f: impl FnMut(u64, ExtentId, u32, Hash32),
) -> RafsResult<()> {
    let NodeKind::File { blocks, .. } = &node.kind else {
        return Ok(());
    };
    if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
        match lref {
            crate::fast_large_delta::LazyBlockRef::Slice(sl_off, sl_cnt) => {
                let mut p = *sl_off;
                for _ in 0..*sl_cnt {
                    let blk_idx = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
                    let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
                    let len = u32::from_le_bytes(buf[p + 16..p + 20].try_into().unwrap());
                    p += 20;
                    let sha = lookup_extent_sha32(ext, eid)?;
                    f(blk_idx, eid, len, sha);
                }
            }
            crate::fast_large_delta::LazyBlockRef::Overlay(ov) => {
                crate::fast_large_delta::for_each_overlay_block_sorted(
                    buf,
                    ov,
                    |blk_idx, eid, len, sha_opt| -> RafsResult<()> {
                        let sha = match sha_opt {
                            Some(h) if h.len() == 64 => hex_to_hash(h)?,
                            _ => lookup_extent_sha32(ext, eid)?,
                        };
                        f(blk_idx, eid, len, sha);
                        Ok(())
                    },
                )?;
            }
        }
    } else {
        for (&blk_idx, bref) in blocks {
            let sha = if bref.sha256_hex.len() == 64 {
                hex_to_hash(&bref.sha256_hex)?
            } else {
                lookup_extent_sha32(ext, bref.extent_id)?
            };
            f(blk_idx, bref.extent_id, bref.len, sha);
        }
    }
    Ok(())
}

fn index_base_nodes<'a>(
    node: &'a Arc<FsNode>,
    out: &mut AHashMap<&'a str, Option<&'a Arc<FsNode>>>,
) {
    match out.get_mut(node.tree_hash.as_str()) {
        None => {
            out.insert(node.tree_hash.as_str(), Some(node));
        }
        Some(Some(prev)) if prev.inode_id != node.inode_id => {
            *out.get_mut(node.tree_hash.as_str()).unwrap() = None;
        }
        _ => {}
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for child in entries.values() {
            index_base_nodes(child, out);
        }
    }
}

fn node_exact_base_match(base_node: &Arc<FsNode>, target_node: &Arc<FsNode>) -> bool {
    Arc::ptr_eq(base_node, target_node)
        || (base_node.tree_hash == target_node.tree_hash
            && base_node.inode_id == target_node.inode_id
            && base_node.nlink == target_node.nlink
            && base_node.ctime_ms == target_node.ctime_ms
            && base_node.mtime_ms == target_node.mtime_ms)
}

enum DeltaNode<'a> {
    BaseRef(&'a str),
    Inline(&'a Arc<FsNode>, Vec<(&'a str, u32)>),
}

fn collect_postorder_v3<'a>(
    node: &'a Arc<FsNode>,
    base_idx: &AHashMap<&'a str, Option<&'a Arc<FsNode>>>,
    seen: &mut AHashMap<*const FsNode, u32>,
    ordered: &mut Vec<DeltaNode<'a>>,
) -> u32 {
    let ptr = Arc::as_ptr(node);
    if let Some(&idx) = seen.get(&ptr) {
        return idx;
    }
    if let Some(Some(bn)) = base_idx.get(node.tree_hash.as_str()) {
        if node_exact_base_match(bn, node) {
            let idx = ordered.len() as u32;
            ordered.push(DeltaNode::BaseRef(node.tree_hash.as_str()));
            seen.insert(ptr, idx);
            return idx;
        }
    }
    let children = match &node.kind {
        NodeKind::Dir { entries } => entries
            .iter()
            .map(|(k, c)| (k.as_str(), collect_postorder_v3(c, base_idx, seen, ordered)))
            .collect(),
        _ => Vec::new(),
    };
    let idx = ordered.len() as u32;
    ordered.push(DeltaNode::Inline(node, children));
    seen.insert(ptr, idx);
    idx
}

pub(crate) fn encode_tree_v3_delta(
    out: &mut Vec<u8>,
    target_tree: &FsTree,
    base_tree: &FsTree,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
) -> RafsResult<()> {
    let mut base_idx: AHashMap<&str, Option<&Arc<FsNode>>> = AHashMap::new();
    index_base_nodes(&base_tree.root, &mut base_idx);
    let base_slice_idx = crate::fast_slice_match_r19::build_base_slice_index_r19(&base_tree.root, buf, slices, Some(&base_idx));
    let mut seen = AHashMap::new();
    let mut ordered = Vec::new();
    let root_idx = collect_postorder_v3(&target_tree.root, &base_idx, &mut seen, &mut ordered);
    push_u64(out, target_tree.next_inode_id);
    push_u32(out, root_idx);
    push_u32(out, ordered.len() as u32);
    for item in &ordered {
        match item {
            DeltaNode::BaseRef(h) => {
                out.push(1);
                push_hash32(out, h)?;
            }
            DeltaNode::Inline(node, children) => {
                if crate::fast_delta_r18::try_encode_file_block_patch_r18(
                    out, node, buf, slices, &base_slice_idx.exact, ext,
                )? || crate::fast_slice_match_r19::try_encode_cross_slice_patch_r19(
                    out, node, buf, slices, &base_slice_idx, ext,
                )? {
                    continue;
                }
                out.push(0);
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
                match &node.kind {
                    NodeKind::File { size, blocks, content_hash } => {
                        out.push(0);
                        push_u64(out, *size);
                        push_hash32(out, content_hash)?;
                        if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                            let cnt = crate::fast_large_delta::lazy_exact_block_count(buf, lref)? as u32;
                            push_u32(out, cnt);
                            match lref {
                                crate::fast_large_delta::LazyBlockRef::Slice(sl_off, sl_cnt) => {
                                    let mut p = *sl_off;
                                    for _ in 0..*sl_cnt {
                                        let blk_idx = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
                                        let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
                                        let len = u32::from_le_bytes(buf[p + 16..p + 20].try_into().unwrap());
                                        p += 20;
                                        let sha = lookup_extent_sha32(ext, eid)?;
                                        push_u64(out, blk_idx);
                                        push_u32(out, len);
                                        out.extend_from_slice(&sha);
                                    }
                                }
                                crate::fast_large_delta::LazyBlockRef::Overlay(ov) => {
                                    crate::fast_large_delta::for_each_overlay_block_sorted(
                                        buf,
                                        ov,
                                        |blk_idx, eid, len, sha_opt| -> RafsResult<()> {
                                            let sha = match sha_opt {
                                                Some(h) if h.len() == 64 => hex_to_hash(h)?,
                                                _ => lookup_extent_sha32(ext, eid)?,
                                            };
                                            push_u64(out, blk_idx);
                                            push_u32(out, len);
                                            out.extend_from_slice(&sha);
                                            Ok(())
                                        },
                                    )?;
                                }
                            }
                        } else {
                            push_u32(out, blocks.len() as u32);
                            for (&blk_idx, bref) in blocks {
                                push_u64(out, blk_idx);
                                push_u32(out, bref.len);
                                let sha = if bref.sha256_hex.len() == 64 {
                                    hex_to_hash(&bref.sha256_hex)?
                                } else {
                                    lookup_extent_sha32(ext, bref.extent_id)?
                                };
                                out.extend_from_slice(&sha);
                            }
                        }
                    }
                    NodeKind::Dir { .. } => {
                        out.push(1);
                        push_u32(out, children.len() as u32);
                        for &(name, cidx) in children {
                            push_bytes(out, name.as_bytes());
                            push_u32(out, cidx);
                        }
                    }
                    NodeKind::Symlink { target } => {
                        out.push(2);
                        push_bytes(out, target.as_bytes());
                    }
                }
            }
        }
    }
    Ok(())
}

fn collect_base_owned_index(node: &Arc<FsNode>, out: &mut AHashMap<String, Arc<FsNode>>) {
    out.entry(node.tree_hash.clone()).or_insert_with(|| Arc::clone(node));
    if let NodeKind::Dir { entries } = &node.kind {
        for child in entries.values() {
            collect_base_owned_index(child, out);
        }
    }
}

pub(crate) fn decode_tree_v3(
    buf: &[u8],
    pos: &mut usize,
    base_root: &Arc<FsNode>,
) -> RafsResult<FsTree> {
    Ok(decode_tree_v3_with_patches(buf, pos, base_root, true)?.0)
}

pub(crate) fn decode_tree_v3_with_patches(
    buf: &[u8],
    pos: &mut usize,
    base_root: &Arc<FsNode>,
    hydrate_from_base: bool,
) -> RafsResult<(FsTree, AHashSet<*const FsNode>, crate::fast_delta_patch::PatchedFileMap)> {
    let mut base_by_hash: AHashMap<String, Arc<FsNode>> = AHashMap::new();
    collect_base_owned_index(base_root, &mut base_by_hash);
    let next_inode_id = read_u64(buf, pos)?;
    let root_idx = read_u32(buf, pos)? as usize;
    let count = read_u32(buf, pos)? as usize;
    let mut nodes: Vec<Arc<FsNode>> = Vec::with_capacity(count);
    let mut inline_ptrs: AHashSet<*const FsNode> = AHashSet::new();
    let mut patched_map = crate::fast_delta_patch::PatchedFileMap::new();
    for _ in 0..count {
        match read_u8(buf, pos)? {
            1 => {
                let ref_hash = read_hash32_hex(buf, pos)?;
                let base_arc = base_by_hash.get(&ref_hash).ok_or_else(|| {
                    RafsError::Corruption(format!("delta3 missing base node hash '{ref_hash}'"))
                })?;
                nodes.push(Arc::clone(base_arc));
            }
            0 => {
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
                let kind = match read_u8(buf, pos)? {
                    0 => {
                        let size = read_u64(buf, pos)?;
                        let content_hash = read_hash32_hex(buf, pos)?;
                        let bcnt = read_u32(buf, pos)? as usize;
                        let mut blocks = BTreeMap::new();
                        for _ in 0..bcnt {
                            let blk_idx = read_u64(buf, pos)?;
                            let len = read_u32(buf, pos)?;
                            let sha256_hex = read_hash32_hex(buf, pos)?;
                            blocks.insert(blk_idx, BlockRef { extent_id: 0, len, sha256_hex });
                        }
                        NodeKind::File { size, blocks: BlockMap::from(blocks), content_hash }
                    }
                    1 => {
                        let ecnt = read_u32(buf, pos)? as usize;
                        let mut entries = BTreeMap::new();
                        for _ in 0..ecnt {
                            let name = read_string(buf, pos)?;
                            let cidx = read_u32(buf, pos)? as usize;
                            let child = nodes.get(cidx).ok_or_else(|| {
                                RafsError::Corruption(format!("delta3 child idx {cidx} out of bounds"))
                            })?;
                            entries.insert(name, Arc::clone(child));
                        }
                        NodeKind::Dir { entries }
                    }
                    2 => NodeKind::Symlink { target: read_string(buf, pos)? },
                    x => return Err(RafsError::Corruption(format!("unknown delta3 node kind {x}"))),
                };
                let arc = Arc::new(FsNode {
                    inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash,
                    chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
                });
                inline_ptrs.insert(Arc::as_ptr(&arc));
                nodes.push(arc);
            }
            crate::fast_delta_patch::DELTA3_TAG_FILE_BLOCK_PATCH => {
                let arc = crate::fast_delta_patch::decode_file_block_patch(
                    buf, pos, &base_by_hash, hydrate_from_base, &mut patched_map,
                )?;
                inline_ptrs.insert(Arc::as_ptr(&arc));
                nodes.push(arc);
            }
            x => return Err(RafsError::Corruption(format!("unknown delta3 entry tag {x}"))),
        }
    }
    let root = nodes
        .get(root_idx)
        .ok_or_else(|| RafsError::Corruption("delta3 root_idx out of bounds".into()))?;
    Ok((FsTree { root: Arc::clone(root), next_inode_id }, inline_ptrs, patched_map))
}
