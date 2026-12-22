use crate::dir_hash::DirAccCache;
use crate::state::{BranchRecord, SnapshotRecord, VolumeState};
use crate::tree::{ChunkHashCache, BlockRef, FsNode, FsTree, NodeKind};
use rafs_core::{
    AuditEvent, BranchMeta, CheckpointMeta, CommitSeq, ExtentId, GuardRule, HealthState, InodeId, RafsError,
    RafsResult, SnapSeq, SnapshotMeta,
};
use rafs_storage::{export_storage_catalog, StorageCatalog, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PackedKind {
    File {
        size: u64,
        blocks: BTreeMap<u64, BlockRef>,
        content_hash: String,
    },
    Dir {
        entries: BTreeMap<String, String>, // child name -> child tree_hash
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedNode {
    pub inode_id: InodeId,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ctime_ms: u64,
    pub mtime_ms: u64,
    pub nlink: u32,
    pub xattrs: BTreeMap<String, Vec<u8>>,
    pub kind: PackedKind,
    pub tree_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedBranch {
    pub meta: BranchMeta,
    pub root_hash: String,
    pub next_inode_id: InodeId,
    pub ancestor_snapshots: Vec<SnapSeq>,
    #[serde(default)]
    pub overlay_base_snap: Option<String>,
    #[serde(default)]
    pub own_extents: BTreeMap<ExtentId, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedSnapshot {
    pub meta: SnapshotMeta,
    pub root_hash: String,
    pub next_inode_id: InodeId,
    #[serde(default)]
    pub overlay_base_snap: Option<String>,
    #[serde(default)]
    pub own_extents: BTreeMap<ExtentId, u64>,
    #[serde(default)]
    pub cached_inode_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedVolumePayload {
    pub storage: StorageCatalog,
    pub nodes: BTreeMap<String, PackedNode>,
    pub branches: BTreeMap<String, PackedBranch>,
    pub snapshots: BTreeMap<String, PackedSnapshot>,
    pub checkpoints: Vec<CheckpointMeta>,
    pub guardrails: Vec<GuardRule>,
    pub audit_log: Vec<AuditEvent>,
    pub health: HealthState,
    pub next_snapshot_seq: SnapSeq,
    pub next_audit_seq: u64,
    pub content_seq: CommitSeq,
    pub dedup_enabled: bool,
}

fn pack_node_recursive(
    node: &Arc<FsNode>,
    seen: &mut BTreeMap<usize, String>,
    table: &mut BTreeMap<String, PackedNode>,
) -> String {
    let ptr = Arc::as_ptr(node) as usize;
    if let Some(key) = seen.get(&ptr) {
        return key.clone();
    }
    let kind = match &node.kind {
        NodeKind::File {
            size,
            blocks,
            content_hash,
        } => PackedKind::File {
            size: *size,
            blocks: (**blocks).clone(),
            content_hash: content_hash.clone(),
        },
        NodeKind::Dir { entries } => {
            let mut refs = BTreeMap::new();
            for (name, child) in entries {
                let child_key = pack_node_recursive(child, seen, table);
                refs.insert(name.clone(), child_key);
            }
            PackedKind::Dir { entries: refs }
        }
        NodeKind::Symlink { target } => PackedKind::Symlink {
            target: target.clone(),
        },
    };
    let key = format!("n{:08x}", seen.len());
    seen.insert(ptr, key.clone());
    table.insert(
        key.clone(),
        PackedNode {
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
        },
    );
    key
}

fn unpack_node_recursive(
    hash: &str,
    table: &BTreeMap<String, PackedNode>,
    memo: &mut BTreeMap<String, Arc<FsNode>>,
) -> RafsResult<Arc<FsNode>> {
    if let Some(existing) = memo.get(hash) {
        return Ok(Arc::clone(existing));
    }
    let packed = table
        .get(hash)
        .ok_or_else(|| RafsError::Corruption(format!("missing packed node '{hash}'")))?;
    let kind = match &packed.kind {
        PackedKind::File {
            size,
            blocks,
            content_hash,
        } => NodeKind::File {
            size: *size,
            blocks: crate::tree::BlockMap::from(blocks.clone()),
            content_hash: content_hash.clone(),
        },
        PackedKind::Dir { entries } => {
            let mut children = BTreeMap::new();
            for (name, child_hash) in entries {
                let child = unpack_node_recursive(child_hash, table, memo)?;
                children.insert(name.clone(), child);
            }
            NodeKind::Dir { entries: children }
        }
        PackedKind::Symlink { target } => NodeKind::Symlink {
            target: target.clone(),
        },
    };
    let arc = Arc::new(FsNode {
        inode_id: packed.inode_id,
        mode: packed.mode,
        uid: packed.uid,
        gid: packed.gid,
        ctime_ms: packed.ctime_ms,
        mtime_ms: packed.mtime_ms,
        nlink: packed.nlink,
        xattrs: packed.xattrs.clone(),
        kind,
        tree_hash: packed.tree_hash.clone(),
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    });
    memo.insert(hash.to_string(), Arc::clone(&arc));
    Ok(arc)
}

pub fn pack_volume_payload(store: &StorageState, state: &VolumeState) -> PackedVolumePayload {
    let mut seen = BTreeMap::new();
    let mut nodes = BTreeMap::new();
    let mut branches = BTreeMap::new();
    for (name, br) in &state.branches {
        let root_key = pack_node_recursive(&br.tree.root, &mut seen, &mut nodes);
        branches.insert(
            name.clone(),
            PackedBranch {
                meta: br.meta.clone(),
                root_hash: root_key,
                next_inode_id: br.tree.next_inode_id,
                ancestor_snapshots: br.ancestor_snapshots.clone(),
                overlay_base_snap: br.overlay_base_snap.clone(),
                own_extents: br.own_extents.iter().map(|(&k, &v)| (k, v)).collect(),
            },
        );
    }
    let mut snapshots = BTreeMap::new();
    for (name, sn) in &state.snapshots {
        let root_key = pack_node_recursive(&sn.tree.root, &mut seen, &mut nodes);
        snapshots.insert(
            name.clone(),
            PackedSnapshot {
                meta: sn.meta.clone(),
                root_hash: root_key,
                next_inode_id: sn.tree.next_inode_id,
                overlay_base_snap: sn.overlay_base_snap.clone(),
                own_extents: sn.own_extents.iter().map(|(&k, &v)| (k, v)).collect(),
                cached_inode_count: sn.cached_inode_count,
            },
        );
    }
    PackedVolumePayload {
        storage: export_storage_catalog(store),
        nodes,
        branches,
        snapshots,
        checkpoints: state.checkpoints.clone(),
        guardrails: state.guardrails.clone(),
        audit_log: state.audit_log.clone(),
        health: state.health.clone(),
        next_snapshot_seq: state.next_snapshot_seq,
        next_audit_seq: state.next_audit_seq,
        content_seq: state.content_seq,
        dedup_enabled: state.dedup_enabled,
    }
}

pub fn unpack_volume_payload(
    packed: PackedVolumePayload,
) -> RafsResult<(StorageCatalog, VolumeState)> {
    let mut memo = BTreeMap::new();
    let mut branches = BTreeMap::new();
    for (name, pb) in packed.branches {
        let root = unpack_node_recursive(&pb.root_hash, &packed.nodes, &mut memo)?;
        branches.insert(
            name,
            BranchRecord {
                meta: pb.meta,
                tree: FsTree {
                    root,
                    next_inode_id: pb.next_inode_id,
                },
                ancestor_snapshots: pb.ancestor_snapshots,
                overlay_base_snap: pb.overlay_base_snap,
                own_extents: pb.own_extents.into_iter().collect(),
                usage_cache: None,
            },
        );
    }
    let mut snapshots = BTreeMap::new();
    for (name, ps) in packed.snapshots {
        let root = unpack_node_recursive(&ps.root_hash, &packed.nodes, &mut memo)?;
        snapshots.insert(
            name,
            SnapshotRecord {
                meta: ps.meta,
                tree: FsTree {
                    root,
                    next_inode_id: ps.next_inode_id,
                },
                overlay_base_snap: ps.overlay_base_snap,
                own_extents: ps.own_extents.into_iter().collect(),
                cached_inode_count: ps.cached_inode_count,
            },
        );
    }
    let state = VolumeState {
        branches,
        snapshots,
        checkpoints: packed.checkpoints,
        guardrails: packed.guardrails,
        audit_log: packed.audit_log,
        health: packed.health,
        next_snapshot_seq: packed.next_snapshot_seq,
        next_audit_seq: packed.next_audit_seq,
        content_seq: packed.content_seq,
        dedup_enabled: packed.dedup_enabled,
    };
    Ok((packed.storage, state))
}
