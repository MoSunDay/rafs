use crate::dir_hash::DirAccCache;
use crate::bin_wire::{
    push_bytes, push_hash32, push_u32, push_u64, read_bytes, read_hash32_hex, read_string, read_u8,
    read_u32, read_u64,
};
use crate::tree::{ChunkHashCache,
    compute_file_content_hash, compute_node_tree_hash_with_owner, BlockRef, FsNode, FsTree, NodeKind,
};
use ahash::AHashMap;
use rafs_core::{ExtentId, InodeId, RafsError, RafsResult};
use rafs_storage::{inc_ref, StorageState};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;

pub fn collect_sha_to_extent_fast(node: &FsNode, out: &mut AHashMap<String, ExtentId>) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                out.entry(blk.sha256_hex.clone()).or_insert(blk.extent_id);
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_sha_to_extent_fast(child, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

fn collect_postorder<'a>(
    node: &'a Arc<FsNode>,
    seen: &mut AHashMap<*const FsNode, u32>,
    ordered: &mut Vec<(&'a FsNode, Vec<(&'a str, u32)>)>,
) -> u32 {
    let ptr = Arc::as_ptr(node);
    if let Some(&idx) = seen.get(&ptr) {
        return idx;
    }
    let children = match &node.kind {
        NodeKind::Dir { entries } => entries
            .iter()
            .map(|(k, c)| (k.as_str(), collect_postorder(c, seen, ordered)))
            .collect(),
        _ => Vec::new(),
    };
    let idx = ordered.len() as u32;
    ordered.push((node.as_ref(), children));
    seen.insert(ptr, idx);
    idx
}

pub fn encode_tree_v2(out: &mut Vec<u8>, tree: &FsTree) -> RafsResult<()> {
    let mut seen = AHashMap::new();
    let mut ordered = Vec::new();
    let root_idx = collect_postorder(&tree.root, &mut seen, &mut ordered);
    push_u64(out, tree.next_inode_id);
    push_u32(out, root_idx);
    push_u32(out, ordered.len() as u32);
    for (node, children) in &ordered {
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
                push_u32(out, blocks.len() as u32);
                for (&blk_idx, bref) in blocks {
                    push_u64(out, blk_idx);
                    push_u32(out, bref.len);
                    push_hash32(out, &bref.sha256_hex)?;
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
    Ok(())
}

pub fn decode_tree_v2(buf: &[u8], pos: &mut usize) -> RafsResult<FsTree> {
    let next_inode_id = read_u64(buf, pos)?;
    let root_idx = read_u32(buf, pos)? as usize;
    let count = read_u32(buf, pos)? as usize;
    let mut nodes: Vec<Arc<FsNode>> = Vec::with_capacity(count);
    for _ in 0..count {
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
                NodeKind::File { size, blocks: crate::tree::BlockMap::from(blocks), content_hash }
            }
            1 => {
                let ecnt = read_u32(buf, pos)? as usize;
                let mut entries = BTreeMap::new();
                for _ in 0..ecnt {
                    let name = read_string(buf, pos)?;
                    let cidx = read_u32(buf, pos)? as usize;
                    let child = nodes
                        .get(cidx)
                        .ok_or_else(|| RafsError::Corruption("delta2 child idx oob".into()))?;
                    entries.insert(name, Arc::clone(child));
                }
                NodeKind::Dir { entries }
            }
            2 => NodeKind::Symlink { target: read_string(buf, pos)? },
            other => return Err(RafsError::Corruption(format!("unknown delta2 kind {other}"))),
        };
        nodes.push(Arc::new(FsNode {
            inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash, chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
        }));
    }
    let root = nodes
        .get(root_idx)
        .ok_or_else(|| RafsError::Corruption("delta2 root idx oob".into()))?;
    Ok(FsTree { root: Arc::clone(root), next_inode_id })
}

pub fn rebind_with_map(
    node: &FsNode,
    store: &mut StorageState,
    sha_to_eid: &AHashMap<String, (ExtentId, u32)>,
    base_sha_to_eid: Option<&AHashMap<String, (ExtentId, u32)>>,
    acquired: &mut Vec<ExtentId>,
    reused_cnt: &mut usize,
) -> RafsResult<Arc<FsNode>> {
    let kind = match &node.kind {
        NodeKind::File { size, blocks, content_hash } => {
            let mut new_blocks = BTreeMap::new();
            for (&idx, bref) in blocks {
                let new_eid = if let Some(&(eid, plen)) = sha_to_eid.get(&bref.sha256_hex) {
                    if plen != bref.len {
                        return Err(RafsError::Corruption("extent len mismatch on import".into()));
                    }
                    inc_ref(store, eid)?;
                    eid
                } else if let Some(&eid) = store.dedup_index.get(&bref.sha256_hex).filter(|id| {
                    store.extents.get(id).map(|r| r.refcount > 0 && r.payload_len == bref.len).unwrap_or(false)
                }) {
                    inc_ref(store, eid)?;
                    *reused_cnt += 1;
                    eid
                } else if let Some(&(eid, plen)) = base_sha_to_eid.and_then(|m| m.get(&bref.sha256_hex)) {
                    if plen != bref.len || store.extents.get(&eid).map(|r| r.refcount == 0).unwrap_or(true) {
                        return Err(RafsError::Corruption("base extent mismatch on incremental import".into()));
                    }
                    inc_ref(store, eid)?;
                    *reused_cnt += 1;
                    eid
                } else {
                    return Err(RafsError::Corruption(format!(
                        "broken incremental chain: missing extent sha256={}",
                        bref.sha256_hex
                    )));
                };
                acquired.push(new_eid);
                new_blocks.insert(idx, BlockRef {
                    extent_id: new_eid,
                    len: bref.len,
                    sha256_hex: bref.sha256_hex.clone(),
                });
            }
            NodeKind::File { size: *size, blocks: crate::tree::BlockMap::from(new_blocks), content_hash: content_hash.clone() }
        }
        NodeKind::Dir { entries } => {
            let mut new_entries = BTreeMap::new();
            for (name, child) in entries {
                new_entries.insert(name.clone(), rebind_with_map(child, store, sha_to_eid, base_sha_to_eid, acquired, reused_cnt)?);
            }
            NodeKind::Dir { entries: new_entries }
        }
        NodeKind::Symlink { target } => NodeKind::Symlink { target: target.clone() },
    };
    Ok(Arc::new(FsNode {
        inode_id: node.inode_id,
        mode: node.mode,
        uid: node.uid,
        gid: node.gid,
        ctime_ms: node.ctime_ms,
        mtime_ms: node.mtime_ms,
        nlink: node.nlink,
        xattrs: node.xattrs.clone(),
        kind,
        tree_hash: node.tree_hash.clone(),
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    }))
}

pub fn verify_tree_parallel(root: &Arc<FsNode>) -> Vec<String> {
    let mut nodes: Vec<&FsNode> = Vec::new();
    fn walk<'a>(n: &'a FsNode, out: &mut Vec<&'a FsNode>) {
        if let NodeKind::Dir { entries } = &n.kind {
            for c in entries.values() {
                walk(Arc::as_ref(c), out);
            }
        }
        out.push(n);
    }
    walk(Arc::as_ref(root), &mut nodes);
    nodes
        .par_iter()
        .flat_map_iter(|node| {
            let mut errs = Vec::new();
            if let NodeKind::File { size, blocks, content_hash } = &node.kind {
                if &compute_file_content_hash(*size, blocks) != content_hash {
                    errs.push("content_hash mismatch".to_string());
                }
            }
            if compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &node.kind) != node.tree_hash {
                errs.push("tree_hash mismatch".to_string());
            }
            errs
        })
        .collect()
}

pub fn max_tree_inode(node: &FsNode) -> InodeId {
    let mut m = node.inode_id;
    if let NodeKind::Dir { entries } = &node.kind {
        for c in entries.values() {
            m = m.max(max_tree_inode(c));
        }
    }
    m
}
