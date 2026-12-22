use crate::dir_hash::{
    compute_dir_acc_full, compute_dir_tree_hash_from_acc, compute_dir_tree_hash_from_acc_with_owner,
    dir_acc_add, dir_acc_sub, dir_entry_lt_hash, DirAccCache,
};
use ahash::AHashMap;
use rayon::prelude::*;
use rafs_core::{
    hash_to_hex, now_ms, split_path_components, ExtentId, Hash32, InodeId, RafsError, RafsResult,
};
use rafs_storage::{dec_refs_batch, inc_refs_batch, StorageState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const CONTENT_CHUNK_BLOCKS: u64 = 64;

#[derive(Debug, Clone, Default)]
pub struct ChunkHashCache(pub Option<Arc<BTreeMap<u64, Hash32>>>);

impl PartialEq for ChunkHashCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ChunkHashCache {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRef {
    pub extent_id: ExtentId,
    pub len: u32,
    pub sha256_hex: String,
}

#[derive(Debug, Clone, Default)]
pub struct BlockMap {
    pub inner: Arc<BTreeMap<u64, BlockRef>>,
    pub extent_counts: Arc<std::sync::OnceLock<Vec<(ExtentId, u64)>>>,
    pub chunk_hashes: Arc<std::sync::OnceLock<BTreeMap<u64, Hash32>>>,
}

impl BlockMap {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn from_map(map: BTreeMap<u64, BlockRef>) -> Self {
        Self { inner: Arc::new(map), extent_counts: Arc::new(std::sync::OnceLock::new()), chunk_hashes: Arc::new(std::sync::OnceLock::new()) }
    }
    pub fn extent_counts_cached(&self) -> &[(ExtentId, u64)] {
        self.extent_counts.get_or_init(|| {
            let mut counts: AHashMap<ExtentId, u64> = AHashMap::new();
            for bref in self.inner.values() {
                *counts.entry(bref.extent_id).or_insert(0) += 1;
            }
            counts.into_iter().collect()
        })
    }
    pub fn make_mut(&mut self) -> &mut BTreeMap<u64, BlockRef> {
        self.extent_counts = Arc::new(std::sync::OnceLock::new());
        self.chunk_hashes = Arc::new(std::sync::OnceLock::new());
        Arc::make_mut(&mut self.inner)
    }
    pub fn chunk_hashes_cached(&self) -> &BTreeMap<u64, Hash32> {
        self.chunk_hashes.get_or_init(|| compute_all_chunk_hashes(&self.inner))
    }
    pub fn clear_fast(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl PartialEq for BlockMap {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner) || *self.inner == *other.inner
    }
}

impl Eq for BlockMap {}

impl std::ops::Deref for BlockMap {
    type Target = BTreeMap<u64, BlockRef>;
    fn deref(&self) -> &Self::Target {
        self.inner.as_ref()
    }
}

impl<'a> IntoIterator for &'a BlockMap {
    type Item = (&'a u64, &'a BlockRef);
    type IntoIter = std::collections::btree_map::Iter<'a, u64, BlockRef>;
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter()
    }
}

impl From<BTreeMap<u64, BlockRef>> for BlockMap {
    fn from(map: BTreeMap<u64, BlockRef>) -> Self {
        Self::from_map(map)
    }
}

impl Serialize for BlockMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.inner.as_ref().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BlockMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        BTreeMap::<u64, BlockRef>::deserialize(deserializer).map(Self::from_map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    File {
        size: u64,
        blocks: BlockMap,
        content_hash: String,
    },
    Dir {
        entries: BTreeMap<String, Arc<FsNode>>,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsNode {
    pub inode_id: InodeId,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ctime_ms: u64,
    pub mtime_ms: u64,
    pub nlink: u32,
    pub xattrs: BTreeMap<String, Vec<u8>>,
    pub kind: NodeKind,
    pub tree_hash: String,
    #[serde(skip)]
    pub chunk_hashes: ChunkHashCache,
    #[serde(skip)]
    pub dir_acc: DirAccCache,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsTree {
    pub root: Arc<FsNode>,
    pub next_inode_id: InodeId,
}

pub fn compute_block_chunk_hash(
    chunk_id: u64,
    blocks: &BTreeMap<u64, BlockRef>,
) -> Option<Hash32> {
    let start = chunk_id.saturating_mul(CONTENT_CHUNK_BLOCKS);
    let end = start.saturating_add(CONTENT_CHUNK_BLOCKS);
    let mut hasher = Sha256::new();
    let mut any = false;
    for (&idx, blk) in blocks.range(start..end) {
        if !any {
            hasher.update(b"CH:");
            hasher.update(chunk_id.to_le_bytes());
            any = true;
        }
        hasher.update(idx.to_le_bytes());
        hasher.update(blk.len.to_le_bytes());
        hasher.update(blk.sha256_hex.as_bytes());
    }
    if !any {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    Some(out)
}

pub fn compute_all_chunk_hashes(blocks: &BTreeMap<u64, BlockRef>) -> BTreeMap<u64, Hash32> {
    if blocks.len() >= 512 {
        let mut buckets: Vec<(u64, Vec<(u64, &BlockRef)>)> = Vec::with_capacity(blocks.len() / (CONTENT_CHUNK_BLOCKS as usize) + 2);
        for (&idx, blk) in blocks {
            let cid = idx / CONTENT_CHUNK_BLOCKS;
            if buckets.last().map(|b| b.0 == cid).unwrap_or(false) {
                buckets.last_mut().unwrap().1.push((idx, blk));
            } else {
                let mut v = Vec::with_capacity(CONTENT_CHUNK_BLOCKS as usize);
                v.push((idx, blk));
                buckets.push((cid, v));
            }
        }
        let hashed: Vec<(u64, Hash32)> = buckets
            .into_par_iter()
            .map(|(cid, items)| {
                let mut hasher = Sha256::new();
                hasher.update(b"CH:");
                hasher.update(cid.to_le_bytes());
                for (idx, blk) in items {
                    hasher.update(idx.to_le_bytes());
                    hasher.update(blk.len.to_le_bytes());
                    hasher.update(blk.sha256_hex.as_bytes());
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(&hasher.finalize());
                (cid, out)
            })
            .collect();
        return hashed.into_iter().collect();
    }
    let mut chunks = BTreeMap::new();
    let mut cur_cid: Option<u64> = None;
    let mut hasher = Sha256::new();
    for (&idx, blk) in blocks {
        let cid = idx / CONTENT_CHUNK_BLOCKS;
        if cur_cid != Some(cid) {
            if let Some(prev) = cur_cid {
                let mut out = [0u8; 32];
                out.copy_from_slice(&hasher.finalize_reset());
                chunks.insert(prev, out);
            }
            cur_cid = Some(cid);
            hasher.update(b"CH:");
            hasher.update(cid.to_le_bytes());
        }
        hasher.update(idx.to_le_bytes());
        hasher.update(blk.len.to_le_bytes());
        hasher.update(blk.sha256_hex.as_bytes());
    }
    if let Some(prev) = cur_cid {
        let mut out = [0u8; 32];
        out.copy_from_slice(&hasher.finalize());
        chunks.insert(prev, out);
    }
    chunks
}

pub fn compute_content_hash_from_chunks(size: u64, chunks: &BTreeMap<u64, Hash32>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"FILE2:");
    hasher.update(size.to_le_bytes());
    for (&cid, h) in chunks {
        hasher.update(cid.to_le_bytes());
        hasher.update(h);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    hash_to_hex(&out)
}

pub fn compute_file_content_hash(size: u64, blocks: &BTreeMap<u64, BlockRef>) -> String {
    let chunks = compute_all_chunk_hashes(blocks);
    compute_content_hash_from_chunks(size, &chunks)
}

pub fn compute_node_tree_hash_with_owner(
    mode: u32,
    uid: u32,
    gid: u32,
    xattrs: &BTreeMap<String, Vec<u8>>,
    kind: &NodeKind,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(mode.to_le_bytes());
    if uid != 0 || gid != 0 {
        hasher.update(b"UG:");
        hasher.update(uid.to_le_bytes());
        hasher.update(gid.to_le_bytes());
    }
    for (k, v) in xattrs {
        hasher.update(b"X:");
        hasher.update((k.len() as u32).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u32).to_le_bytes());
        hasher.update(v);
    }
    match kind {
        NodeKind::File {
            size,
            content_hash,
            ..
        } => {
            hasher.update(b"F:");
            hasher.update(size.to_le_bytes());
            hasher.update(content_hash.as_bytes());
        }
        NodeKind::Dir { entries } => {
            let acc = compute_dir_acc_full(entries);
            return compute_dir_tree_hash_from_acc_with_owner(mode, uid, gid, xattrs, entries.len() as u64, &acc);
        }
        NodeKind::Symlink { target } => {
            hasher.update(b"L:");
            hasher.update(target.as_bytes());
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    hash_to_hex(&out)
}

pub fn compute_node_tree_hash(
    mode: u32,
    xattrs: &BTreeMap<String, Vec<u8>>,
    kind: &NodeKind,
) -> String {
    compute_node_tree_hash_with_owner(mode, 0, 0, xattrs, kind)
}

pub fn build_file_node(
    inode_id: InodeId,
    mode: u32,
    size: u64,
    blocks: BTreeMap<u64, BlockRef>,
    xattrs: BTreeMap<String, Vec<u8>>,
    now: u64,
) -> Arc<FsNode> {
    let chunks = compute_all_chunk_hashes(&blocks);
    let content_hash = compute_content_hash_from_chunks(size, &chunks);
    let kind = NodeKind::File {
        size,
        blocks: BlockMap::from(blocks),
        content_hash,
    };
    let tree_hash = compute_node_tree_hash(mode, &xattrs, &kind);
    Arc::new(FsNode {
        inode_id,
        mode,
        uid: 0,
        gid: 0,
        ctime_ms: now,
        mtime_ms: now,
        nlink: 1,
        xattrs,
        kind,
        tree_hash,
        chunk_hashes: ChunkHashCache(Some(Arc::new(chunks))),
        dir_acc: DirAccCache::default(),
    })
}

pub fn build_dir_node(
    inode_id: InodeId,
    mode: u32,
    entries: BTreeMap<String, Arc<FsNode>>,
    xattrs: BTreeMap<String, Vec<u8>>,
    now: u64,
) -> Arc<FsNode> {
    let acc = compute_dir_acc_full(&entries);
    let tree_hash = compute_dir_tree_hash_from_acc(mode, &xattrs, entries.len() as u64, &acc);
    let kind = NodeKind::Dir { entries };
    Arc::new(FsNode {
        inode_id,
        mode,
        uid: 0,
        gid: 0,
        ctime_ms: now,
        mtime_ms: now,
        nlink: 2,
        xattrs,
        kind,
        tree_hash,
        chunk_hashes: ChunkHashCache::default(),
        dir_acc: DirAccCache(Some(acc)),
    })
}

pub fn build_symlink_node(
    inode_id: InodeId,
    target: String,
    xattrs: BTreeMap<String, Vec<u8>>,
    now: u64,
) -> Arc<FsNode> {
    let mode = 0o777;
    let kind = NodeKind::Symlink { target };
    let tree_hash = compute_node_tree_hash(mode, &xattrs, &kind);
    Arc::new(FsNode {
        inode_id,
        mode,
        uid: 0,
        gid: 0,
        ctime_ms: now,
        mtime_ms: now,
        nlink: 1,
        xattrs,
        kind,
        tree_hash,
        chunk_hashes: ChunkHashCache::default(),
        dir_acc: DirAccCache::default(),
    })
}

pub fn empty_tree() -> FsTree {
    let ts = now_ms();
    FsTree {
        root: build_dir_node(1, 0o755, BTreeMap::new(), BTreeMap::new(), ts),
        next_inode_id: 2,
    }
}

pub fn lookup_node(tree: &FsTree, path: &str) -> RafsResult<Arc<FsNode>> {
    let comps = split_path_components(path)?;
    let mut cur = Arc::clone(&tree.root);
    for seg in comps {
        match &cur.kind {
            NodeKind::Dir { entries } => {
                cur = Arc::clone(entries.get(&seg).ok_or_else(|| {
                    RafsError::NotFound(format!("path '{path}' missing segment '{seg}'"))
                })?);
            }
            _ => {
                return Err(RafsError::NotADirectory(format!(
                    "non-directory component while traversing '{path}'"
                )));
            }
        }
    }
    Ok(cur)
}

pub fn replace_node_at(
    dir: &Arc<FsNode>,
    comps: &[String],
    replacement: Option<Arc<FsNode>>,
    now: u64,
) -> RafsResult<Arc<FsNode>> {
    if comps.is_empty() {
        return replacement
            .ok_or_else(|| RafsError::InvalidArgument("cannot delete root directory".into()));
    }
    let NodeKind::Dir { entries } = &dir.kind else {
        return Err(RafsError::NotADirectory(
            "expected directory along path".into(),
        ));
    };
    let head = &comps[0];
    let old_child_hash = entries.get(head).map(|c| c.tree_hash.clone());
    let mut new_entries = entries.clone();
    let new_child_hash = if comps.len() == 1 {
        match replacement {
            Some(node) => {
                let nh = node.tree_hash.clone();
                new_entries.insert(head.clone(), node);
                Some(nh)
            }
            None => {
                if new_entries.remove(head).is_none() {
                    return Err(RafsError::NotFound(format!("entry '{head}' not found")));
                }
                None
            }
        }
    } else {
        let child = entries.get(head).ok_or_else(|| {
            RafsError::NotFound(format!("parent directory segment '{head}' not found"))
        })?;
        let updated_child = replace_node_at(child, &comps[1..], replacement, now)?;
        let nh = updated_child.tree_hash.clone();
        new_entries.insert(head.clone(), updated_child);
        Some(nh)
    };
    let acc = match dir.dir_acc.0 {
        Some(mut a) => {
            if let Some(ref oh) = old_child_hash {
                dir_acc_sub(&mut a, &dir_entry_lt_hash(head, oh));
            }
            if let Some(ref nh) = new_child_hash {
                dir_acc_add(&mut a, &dir_entry_lt_hash(head, nh));
            }
            a
        }
        None => compute_dir_acc_full(&new_entries),
    };
    let tree_hash =
        compute_dir_tree_hash_from_acc_with_owner(dir.mode, dir.uid, dir.gid, &dir.xattrs, new_entries.len() as u64, &acc);
    let kind = NodeKind::Dir { entries: new_entries };
    Ok(Arc::new(FsNode {
        inode_id: dir.inode_id,
        mode: dir.mode,
        uid: dir.uid,
        gid: dir.gid,
        ctime_ms: dir.ctime_ms,
        mtime_ms: now,
        nlink: dir.nlink,
        xattrs: dir.xattrs.clone(),
        kind,
        tree_hash,
        chunk_hashes: ChunkHashCache::default(),
        dir_acc: DirAccCache(Some(acc)),
    }))
}

pub fn validate_parent_dir_exists(root: &FsNode, comps: &[String]) -> RafsResult<()> {
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot target root /".into()));
    }
    let mut cur = root;
    for seg in &comps[..comps.len() - 1] {
        match &cur.kind {
            NodeKind::Dir { entries } => {
                cur = entries.get(seg).ok_or_else(|| {
                    RafsError::NotFound(format!("parent directory segment {seg} not found"))
                })?;
            }
            _ => return Err(RafsError::NotADirectory("expected directory along path".into())),
        }
    }
    if !matches!(cur.kind, NodeKind::Dir { .. }) {
        return Err(RafsError::NotADirectory("expected directory along path".into()));
    }
    Ok(())
}

pub fn replace_node_at_mut(
    dir: &mut Arc<FsNode>,
    comps: &[String],
    replacement: Option<Arc<FsNode>>,
    now: u64,
) -> RafsResult<()> {
    if comps.is_empty() {
        *dir = replacement
            .ok_or_else(|| RafsError::InvalidArgument("cannot delete root directory".into()))?;
        return Ok(());
    }
    validate_parent_dir_exists(dir, comps)?;
    if replacement.is_none() {
        let mut cur: &FsNode = dir;
        for seg in &comps[..comps.len() - 1] {
            if let NodeKind::Dir { entries } = &cur.kind {
                cur = entries.get(seg).unwrap();
            }
        }
        if let NodeKind::Dir { entries } = &cur.kind {
            if !entries.contains_key(comps.last().unwrap()) {
                return Err(RafsError::NotFound(format!("entry {} not found", comps.last().unwrap())));
            }
        }
    }
    replace_node_at_mut_inner(dir, comps, replacement, now);
    Ok(())
}

pub fn refresh_dir_hash_delta(
    dir_mut: &mut FsNode,
    entry_name: &str,
    old_child_hash: Option<&str>,
    new_child_hash: Option<&str>,
    now: u64,
) {
    let NodeKind::Dir { ref entries } = dir_mut.kind else {
        return;
    };
    let acc = match dir_mut.dir_acc.0 {
        Some(mut a) => {
            if let Some(oh) = old_child_hash {
                dir_acc_sub(&mut a, &dir_entry_lt_hash(entry_name, oh));
            }
            if let Some(nh) = new_child_hash {
                dir_acc_add(&mut a, &dir_entry_lt_hash(entry_name, nh));
            }
            a
        }
        None => compute_dir_acc_full(entries),
    };
    dir_mut.dir_acc = DirAccCache(Some(acc));
    dir_mut.mtime_ms = now;
    dir_mut.tree_hash =
        compute_dir_tree_hash_from_acc_with_owner(dir_mut.mode, dir_mut.uid, dir_mut.gid, &dir_mut.xattrs, entries.len() as u64, &acc);
}

fn replace_node_at_mut_inner(
    dir: &mut Arc<FsNode>,
    comps: &[String],
    replacement: Option<Arc<FsNode>>,
    now: u64,
) {
    let dir_mut = Arc::make_mut(dir);
    let head = &comps[0];
    let (old_hash, new_hash) = if let NodeKind::Dir { entries } = &mut dir_mut.kind {
        let oh = entries.get(head).map(|c| c.tree_hash.clone());
        let nh = if comps.len() == 1 {
            match replacement {
                Some(node) => {
                    let h = node.tree_hash.clone();
                    entries.insert(head.clone(), node);
                    Some(h)
                }
                None => {
                    entries.remove(head);
                    None
                }
            }
        } else if let Some(child) = entries.get_mut(head) {
            replace_node_at_mut_inner(child, &comps[1..], replacement, now);
            Some(child.tree_hash.clone())
        } else {
            None
        };
        (oh, nh)
    } else {
        (None, None)
    };
    refresh_dir_hash_delta(dir_mut, head, old_hash.as_deref(), new_hash.as_deref(), now);
}

pub fn collect_tree_extents(node: &FsNode, out: &mut BTreeMap<ExtentId, u64>) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                *out.entry(blk.extent_id).or_insert(0) += 1;
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_tree_extents(child, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub fn collect_tree_extents_fast(node: &FsNode, out: &mut AHashMap<ExtentId, u64>) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                *out.entry(blk.extent_id).or_insert(0) += 1;
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_tree_extents_fast(child, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub fn inc_node_refs(store: &mut StorageState, node: &FsNode) -> RafsResult<()> {
    let mut counts = AHashMap::new();
    collect_tree_extents_fast(node, &mut counts);
    let pairs: Vec<(ExtentId, u64)> = counts.into_iter().collect();
    inc_refs_batch(store, &pairs)
}

pub fn dec_node_refs(store: &mut StorageState, node: &FsNode) -> RafsResult<()> {
    let mut counts = AHashMap::new();
    collect_tree_extents_fast(node, &mut counts);
    let pairs: Vec<(ExtentId, u64)> = counts.into_iter().collect();
    let _ = dec_refs_batch(store, &pairs)?;
    Ok(())
}

fn collect_diff_extents(
    old: &Arc<FsNode>,
    new: &Arc<FsNode>,
    added: &mut AHashMap<ExtentId, u64>,
    removed: &mut AHashMap<ExtentId, u64>,
) {
    if Arc::ptr_eq(old, new) {
        return;
    }
    match (&old.kind, &new.kind) {
        (NodeKind::Dir { entries: oe }, NodeKind::Dir { entries: ne }) => {
            for (name, oc) in oe {
                match ne.get(name) {
                    Some(nc) => collect_diff_extents(oc, nc, added, removed),
                    None => collect_tree_extents_fast(oc, removed),
                }
            }
            for (name, nc) in ne {
                if !oe.contains_key(name) {
                    collect_tree_extents_fast(nc, added);
                }
            }
        }
        _ => {
            collect_tree_extents_fast(old, removed);
            collect_tree_extents_fast(new, added);
        }
    }
}

pub fn apply_tree_ref_delta(
    store: &mut StorageState,
    old_root: &Arc<FsNode>,
    new_root: &Arc<FsNode>,
) -> RafsResult<()> {
    let mut added = AHashMap::new();
    let mut removed = AHashMap::new();
    collect_diff_extents(old_root, new_root, &mut added, &mut removed);
    let mut inc_pairs = Vec::new();
    let mut dec_pairs = Vec::new();
    for (&eid, &acnt) in &added {
        let rcnt = removed.get(&eid).copied().unwrap_or(0);
        if acnt > rcnt {
            inc_pairs.push((eid, acnt - rcnt));
        } else if rcnt > acnt {
            dec_pairs.push((eid, rcnt - acnt));
        }
    }
    for (&eid, &rcnt) in &removed {
        if !added.contains_key(&eid) && rcnt > 0 {
            dec_pairs.push((eid, rcnt));
        }
    }
    if !inc_pairs.is_empty() {
        inc_refs_batch(store, &inc_pairs)?;
    }
    if !dec_pairs.is_empty() {
        let _ = dec_refs_batch(store, &dec_pairs)?;
    }
    Ok(())
}

pub fn count_tree_inodes(node: &FsNode) -> u64 {
    match &node.kind {
        NodeKind::Dir { entries } => {
            1 + entries.values().map(|c| count_tree_inodes(c)).sum::<u64>()
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_sharing_preserves_sibling_arcs_and_updates_merkle_hash() {
        let t0 = empty_tree();
        let dir_a = build_dir_node(2, 0o755, BTreeMap::new(), BTreeMap::new(), 10);
        let dir_b = build_dir_node(3, 0o755, BTreeMap::new(), BTreeMap::new(), 10);
        let r1 = replace_node_at(&t0.root, &["a".into()], Some(dir_a), 11).unwrap();
        let r2 = replace_node_at(&r1, &["b".into()], Some(dir_b), 12).unwrap();
        let f = build_file_node(4, 0o644, 0, BTreeMap::new(), BTreeMap::new(), 13);
        let r3 = replace_node_at(&r2, &["a".into(), "x.txt".into()], Some(f), 14).unwrap();

        assert_ne!(r2.tree_hash, r3.tree_hash);
        let NodeKind::Dir { entries: e2 } = &r2.kind else { panic!() };
        let NodeKind::Dir { entries: e3 } = &r3.kind else { panic!() };
        assert!(Arc::ptr_eq(&e2["b"], &e3["b"]));
        assert!(!Arc::ptr_eq(&e2["a"], &e3["a"]));
    }
}
