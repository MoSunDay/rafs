use crate::branch_accounting::OwnExtentMap;
use crate::dir_hash::DirAccCache;
use crate::fast_export_wire::decode_tree_v3_with_inline;
use crate::state::{
    apply_storage_delta, invalidate_all_branch_caches, BranchRecord, SnapshotRecord, StorageDelta,
    VolumeState,
};
use crate::transfer_wire::max_tree_inode;
use crate::tree::{
    compute_file_content_hash, compute_node_tree_hash_with_owner, BlockMap, BlockRef,
    ChunkHashCache, FsNode, FsTree, NodeKind,
};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    AuditEvent, BranchMeta, CommitSeq, ExtentId, RafsError, RafsResult, SnapshotMeta,
};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDelta3WalOp {
    pub import_name: String,
    pub as_branch: bool,
    pub base_snap_name: String,
    pub base_root_hash: String,
    pub tree_delta_bytes: Vec<u8>,
    pub sha_bindings: Vec<(String, ExtentId, u32)>,
    pub own_extents: Vec<(ExtentId, u64)>,
    pub branch_meta: Option<BranchMeta>,
    pub snapshot_meta: Option<SnapshotMeta>,
    pub cached_inode_count: u64,
    pub updated_at_ms: u64,
    pub content_seq: CommitSeq,
    pub audit: Option<AuditEvent>,
    pub storage_delta: Option<StorageDelta>,
}

pub(crate) fn find_full_base_snap_by_hash(state: &VolumeState, bh: &str) -> Option<(String, Arc<FsNode>)> {
    for (name, sn) in &state.snapshots {
        if sn.tree.root.tree_hash == bh && sn.overlay_base_snap.is_none() {
            return Some((name.clone(), Arc::clone(&sn.tree.root)));
        }
    }
    None
}

pub(crate) fn any_ref_has_hash(state: &VolumeState, bh: &str) -> bool {
    state.snapshots.values().any(|s| s.tree.root.tree_hash == bh)
        || state.branches.values().any(|b| b.tree.root.tree_hash == bh)
}

pub(crate) fn collect_inline_block_counts(
    node: &Arc<FsNode>,
    inline_ptrs: &AHashSet<*const FsNode>,
    out: &mut AHashMap<String, (u32, u64)>,
) -> RafsResult<()> {
    if !inline_ptrs.contains(&Arc::as_ptr(node)) {
        return Ok(());
    }
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for bref in blocks.values() {
                let ent = out.entry(bref.sha256_hex.clone()).or_insert((bref.len, 0));
                if ent.0 != bref.len {
                    return Err(RafsError::Corruption(format!("inconsistent block len for {}", bref.sha256_hex)));
                }
                ent.1 = ent.1.saturating_add(1);
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_inline_block_counts(child, inline_ptrs, out)?;
            }
        }
        NodeKind::Symlink { .. } => {}
    }
    Ok(())
}

pub(crate) fn rebind_delta3_inline_tree(
    node: &Arc<FsNode>,
    inline_ptrs: &AHashSet<*const FsNode>,
    bindings: &AHashMap<String, (ExtentId, u32)>,
    verify_merkle: bool,
) -> RafsResult<Arc<FsNode>> {
    if !inline_ptrs.contains(&Arc::as_ptr(node)) {
        return Ok(Arc::clone(node));
    }
    let new_kind = match &node.kind {
        NodeKind::File { size, blocks, content_hash } => {
            let mut rebound = BTreeMap::new();
            for (&blk_idx, bref) in blocks {
                let &(eid, elen) = bindings.get(&bref.sha256_hex).ok_or_else(|| {
                    RafsError::NotFound(format!("delta3 missing binding for {}", bref.sha256_hex))
                })?;
                if elen != bref.len {
                    return Err(RafsError::Corruption(format!(
                        "delta3 block len mismatch: expected {}, got {elen}", bref.len
                    )));
                }
                rebound.insert(blk_idx, BlockRef { extent_id: eid, len: elen, sha256_hex: bref.sha256_hex.clone() });
            }
            if verify_merkle {
                let actual_ch = compute_file_content_hash(*size, &rebound);
                if actual_ch != *content_hash {
                    return Err(RafsError::Corruption(format!(
                        "delta3 inline content_hash mismatch: expected {content_hash}, got {actual_ch}"
                    )));
                }
            }
            NodeKind::File { size: *size, blocks: BlockMap::from(rebound), content_hash: content_hash.clone() }
        }
        NodeKind::Dir { entries } => {
            let mut new_entries = BTreeMap::new();
            for (name, child) in entries {
                new_entries.insert(name.clone(), rebind_delta3_inline_tree(child, inline_ptrs, bindings, verify_merkle)?);
            }
            NodeKind::Dir { entries: new_entries }
        }
        NodeKind::Symlink { target } => NodeKind::Symlink { target: target.clone() },
    };
    if verify_merkle {
        let actual_th = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &new_kind);
        if actual_th != node.tree_hash {
            return Err(RafsError::Corruption(format!(
                "delta3 inline tree_hash mismatch: expected {}, got {actual_th}", node.tree_hash
            )));
        }
    }
    Ok(Arc::new(FsNode {
        inode_id: node.inode_id, mode: node.mode, uid: node.uid, gid: node.gid,
        ctime_ms: node.ctime_ms, mtime_ms: node.mtime_ms, nlink: node.nlink,
        xattrs: node.xattrs.clone(), kind: new_kind, tree_hash: node.tree_hash.clone(),
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    }))
}

fn decode_and_rebind_op(state: &VolumeState, op: &ImportDelta3WalOp) -> RafsResult<FsTree> {
    let base_snap = state.snapshots.get(&op.base_snap_name).ok_or_else(|| {
        RafsError::NotFound(format!("wal replay ImportDelta3 missing base '{}'", op.base_snap_name))
    })?;
    if base_snap.tree.root.tree_hash != op.base_root_hash {
        return Err(RafsError::Corruption(format!(
            "wal replay ImportDelta3 base root_hash mismatch for '{}'", op.base_snap_name
        )));
    }
    let mut pos = 0usize;
    let (tree, inline_ptrs) = decode_tree_v3_with_inline(&op.tree_delta_bytes, &mut pos, &base_snap.tree.root)?;
    let mut bindings: AHashMap<String, (ExtentId, u32)> = AHashMap::with_capacity(op.sha_bindings.len());
    for (sha, eid, len) in &op.sha_bindings {
        bindings.insert(sha.clone(), (*eid, *len));
    }
    let root = rebind_delta3_inline_tree(&tree.root, &inline_ptrs, &bindings, false)?;
    let safe_next = tree.next_inode_id.max(max_tree_inode(&root).saturating_add(1));
    Ok(FsTree { root, next_inode_id: safe_next })
}

fn insert_imported_ref(state: &mut VolumeState, op: ImportDelta3WalOp, tree: FsTree) -> RafsResult<()> {
    let mut own: OwnExtentMap = AHashMap::with_capacity(op.own_extents.len());
    for (eid, cnt) in op.own_extents {
        if cnt > 0 { own.insert(eid, cnt); }
    }
    if op.as_branch {
        let meta = op.branch_meta.ok_or_else(|| RafsError::Corruption("ImportDelta3 missing branch_meta".into()))?;
        state.branches.insert(op.import_name, BranchRecord {
            meta, tree, ancestor_snapshots: Vec::new(),
            overlay_base_snap: Some(op.base_snap_name), own_extents: own, usage_cache: None,
        });
    } else {
        let meta = op.snapshot_meta.ok_or_else(|| RafsError::Corruption("ImportDelta3 missing snapshot_meta".into()))?;
        state.next_snapshot_seq = state.next_snapshot_seq.max(meta.snapshot_seq + 1);
        state.snapshots.insert(op.import_name, SnapshotRecord {
            meta, cached_inode_count: op.cached_inode_count, tree,
            overlay_base_snap: Some(op.base_snap_name), own_extents: own,
        });
    }
    state.content_seq = state.content_seq.max(op.content_seq);
    if let Some(ev) = op.audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    invalidate_all_branch_caches(state);
    Ok(())
}

pub(crate) fn replay_import_delta3(
    store: &mut StorageState,
    state: &mut VolumeState,
    mut op: ImportDelta3WalOp,
) -> RafsResult<()> {
    if let Some(delta) = op.storage_delta.take() {
        apply_storage_delta(store, delta);
    }
    let tree = decode_and_rebind_op(state, &op)?;
    insert_imported_ref(state, op, tree)
}

pub(crate) fn replay_import_delta3_tree_only(
    state: &mut VolumeState,
    op: ImportDelta3WalOp,
) -> RafsResult<bool> {
    let Ok(tree) = decode_and_rebind_op(state, &op) else {
        return Ok(false);
    };
    insert_imported_ref(state, op, tree)?;
    Ok(true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDirFileEntry {
    pub comps: Vec<String>,
    pub inode_id: rafs_core::InodeId,
    pub mode: u32,
    pub size: u64,
    pub blocks: Vec<(u64, BlockRef)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDirBatchWalOp {
    pub branch: String,
    pub dirs: Vec<(Vec<String>, Option<u32>, Option<rafs_core::InodeId>)>,
    pub files: Vec<ImportDirFileEntry>,
    pub symlinks: Vec<(Vec<String>, String, rafs_core::InodeId)>,
    pub next_inode_id: rafs_core::InodeId,
    pub updated_at_ms: u64,
    pub content_seq: CommitSeq,
    pub storage_delta: Option<StorageDelta>,
    pub own_extents_delta: Vec<(ExtentId, i64)>,
}

enum FastStage {
    Dir(Option<u32>, Option<rafs_core::InodeId>, BTreeMap<String, FastStage>),
    Leaf(Arc<FsNode>),
}

fn stage_dir_mut(
    root: &mut BTreeMap<String, FastStage>,
    comps: &[String],
    mode: Option<u32>,
    ino: Option<rafs_core::InodeId>,
) {
    let mut cur = root;
    for (i, seg) in comps.iter().enumerate() {
        let e = cur.entry(seg.clone()).or_insert_with(|| FastStage::Dir(None, None, BTreeMap::new()));
        if !matches!(e, FastStage::Dir(..)) {
            *e = FastStage::Dir(None, None, BTreeMap::new());
        }
        let FastStage::Dir(dm, di, next) = e else { unreachable!() };
        if i + 1 == comps.len() {
            if mode.is_some() { *dm = mode; }
            if ino.is_some() { *di = ino; }
        }
        cur = next;
    }
}

fn stage_leaf_mut(root: &mut BTreeMap<String, FastStage>, comps: &[String], leaf: Arc<FsNode>) {
    if comps.is_empty() { return; }
    let mut cur = root;
    for seg in &comps[..comps.len() - 1] {
        let e = cur.entry(seg.clone()).or_insert_with(|| FastStage::Dir(None, None, BTreeMap::new()));
        if !matches!(e, FastStage::Dir(..)) {
            *e = FastStage::Dir(None, None, BTreeMap::new());
        }
        let FastStage::Dir(_, _, next) = e else { unreachable!() };
        cur = next;
    }
    cur.insert(comps[comps.len() - 1].clone(), FastStage::Leaf(leaf));
}

fn merge_fast_stage(
    existing: Option<&Arc<FsNode>>,
    stage_mode: Option<u32>,
    stage_ino: Option<rafs_core::InodeId>,
    stage: BTreeMap<String, FastStage>,
    next_ino: &mut rafs_core::InodeId,
    ts: u64,
) -> Arc<FsNode> {
    let (inode_id, mode, uid, gid, mut entries, xattrs) = match existing {
        Some(n) => match &n.kind {
            NodeKind::Dir { entries } => (n.inode_id, stage_mode.unwrap_or(n.mode), n.uid, n.gid, entries.clone(), n.xattrs.clone()),
            _ => {
                let id = stage_ino.unwrap_or_else(|| { let x = *next_ino; *next_ino += 1; x });
                (id, stage_mode.unwrap_or(0o755), 0, 0, BTreeMap::new(), BTreeMap::new())
            }
        },
        None => {
            let id = stage_ino.unwrap_or_else(|| { let x = *next_ino; *next_ino += 1; x });
            (id, stage_mode.unwrap_or(0o755), 0, 0, BTreeMap::new(), BTreeMap::new())
        }
    };
    for (name, item) in stage {
        match item {
            FastStage::Dir(dm, di, sub) => {
                let merged = merge_fast_stage(entries.get(&name), dm, di, sub, next_ino, ts);
                entries.insert(name, merged);
            }
            FastStage::Leaf(leaf) => {
                entries.insert(name, leaf);
            }
        }
    }
    let kind = NodeKind::Dir { entries };
    let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind);
    Arc::new(FsNode {
        inode_id, mode, uid, gid, ctime_ms: ts, mtime_ms: ts, nlink: 2, xattrs, kind, tree_hash,
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    })
}

fn apply_import_dir_to_branch(br: &mut BranchRecord, op: &ImportDirBatchWalOp) {
    let mut stage: BTreeMap<String, FastStage> = BTreeMap::new();
    for (comps, dm, di) in &op.dirs {
        stage_dir_mut(&mut stage, comps, *dm, *di);
    }
    for f in &op.files {
        let mut blks = BTreeMap::new();
        for (idx, bref) in &f.blocks {
            blks.insert(*idx, bref.clone());
        }
        let node = crate::tree::build_file_node(f.inode_id, f.mode, f.size, blks, BTreeMap::new(), op.updated_at_ms);
        stage_leaf_mut(&mut stage, &f.comps, node);
    }
    for (comps, target, ino) in &op.symlinks {
        let node = crate::tree::build_symlink_node(*ino, target.clone(), BTreeMap::new(), op.updated_at_ms);
        stage_leaf_mut(&mut stage, comps, node);
    }
    if !stage.is_empty() {
        let mut next_ino = br.tree.next_inode_id;
        br.tree.root = merge_fast_stage(Some(&br.tree.root), None, None, stage, &mut next_ino, op.updated_at_ms);
        br.tree.next_inode_id = next_ino.max(op.next_inode_id);
    }
    br.meta.updated_at_ms = op.updated_at_ms;
    br.usage_cache = None;
}

pub(crate) fn replay_import_dir_batch(
    store: &mut StorageState,
    state: &mut VolumeState,
    mut op: ImportDirBatchWalOp,
) -> RafsResult<()> {
    if let Some(delta) = op.storage_delta.take() {
        apply_storage_delta(store, delta);
    }
    let br = state.branches.get_mut(&op.branch).ok_or_else(|| {
        RafsError::NotFound(format!("wal replay ImportDirBatch missing branch '{}'", op.branch))
    })?;
    apply_import_dir_to_branch(br, &op);
    if br.overlay_base_snap.is_some() {
        for &(eid, d) in &op.own_extents_delta {
            if d > 0 {
                *br.own_extents.entry(eid).or_insert(0) += d as u64;
            } else if d < 0 {
                let sub = (-d) as u64;
                if let Some(cur) = br.own_extents.get_mut(&eid) {
                    if *cur <= sub { br.own_extents.remove(&eid); } else { *cur -= sub; }
                }
            }
        }
    }
    state.content_seq = state.content_seq.max(op.content_seq);
    invalidate_all_branch_caches(state);
    Ok(())
}

pub(crate) fn replay_import_dir_batch_tree_only(
    state: &mut VolumeState,
    op: ImportDirBatchWalOp,
) -> RafsResult<bool> {
    let Some(br) = state.branches.get_mut(&op.branch) else {
        return Ok(false);
    };
    apply_import_dir_to_branch(br, &op);
    state.content_seq = state.content_seq.max(op.content_seq);
    Ok(true)
}
