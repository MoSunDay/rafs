use crate::dir_hash::DirAccCache;
use crate::state::{
    ensure_writable, persist_full_checkpoint, push_audit, resolve_ref_tree, BranchRecord,
    SnapshotRecord, VolumeState,
};
use crate::tree::{ChunkHashCache, BlockRef, FsNode, FsTree, NodeKind};
use rafs_core::{
    compute_crc32c, compute_sha256, hash_to_hex, now_ms, validate_ref_name, AuditOp, BranchMeta,
    ExtentId, QuotaPolicy, RafsError, RafsResult, SnapshotMeta,
};
use rafs_storage::{dec_ref, get_extent, inc_ref, put_extent, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

pub const TRANSFER_MAGIC: &[u8; 10] = b"RAFSDELTA1";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TransferExtentEntry {
    sha256_hex: String,
    payload_len: u32,
    crc32c: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TransferManifest {
    source_ref: String,
    target_root_hash: String,
    base_root_hash: Option<String>,
    is_incremental: bool,
    tree: FsTree,
    extents: Vec<TransferExtentEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReport {
    pub source_ref: String,
    pub base_ref: Option<String>,
    pub is_incremental: bool,
    pub exported_extents: usize,
    pub skipped_base_extents: usize,
    pub archive_bytes: u64,
    pub archive_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub imported_name: String,
    pub as_branch: bool,
    pub is_incremental: bool,
    pub root_hash: String,
    pub imported_extents: usize,
    pub reused_extents: usize,
}

fn collect_sha_to_extent(node: &FsNode, out: &mut BTreeMap<String, ExtentId>) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                out.entry(blk.sha256_hex.clone()).or_insert(blk.extent_id);
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_sha_to_extent(child, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub fn export_stream(store: &StorageState, state: &mut VolumeState, target_ref: &str, base_ref: Option<&str>, out_path: &Path) -> RafsResult<ExportReport> {
    crate::transfer_v2::export_stream_v2(store, state, target_ref, base_ref, out_path)
}

#[allow(dead_code)]
pub fn export_stream_v1(store: &StorageState, state: &mut VolumeState, target_ref: &str, base_ref: Option<&str>, out_path: &Path) -> RafsResult<ExportReport> {
    let target_tree = resolve_ref_tree(state, target_ref)?.clone();
    let mut target_shas = BTreeMap::new();
    collect_sha_to_extent(&target_tree.root, &mut target_shas);

    let (base_root_hash, base_shas): (Option<String>, BTreeSet<String>) = match base_ref {
        Some(bname) => {
            let btree = resolve_ref_tree(state, bname)?;
            let mut bmap = BTreeMap::new();
            collect_sha_to_extent(&btree.root, &mut bmap);
            (
                Some(btree.root.tree_hash.clone()),
                bmap.into_keys().collect(),
            )
        }
        None => (None, BTreeSet::new()),
    };

    let mut entries = Vec::new();
    let mut payload_chunks: Vec<Vec<u8>> = Vec::new();
    let mut skipped_base = 0usize;

    for (sha_hex, eid) in target_shas {
        if base_shas.contains(&sha_hex) {
            skipped_base += 1;
            continue;
        }
        let data = get_extent(store, eid)?;
        let crc = compute_crc32c(&data);
        entries.push(TransferExtentEntry {
            sha256_hex: sha_hex,
            payload_len: data.len() as u32,
            crc32c: crc,
        });
        payload_chunks.push(data);
    }

    let manifest = TransferManifest {
        source_ref: target_ref.to_string(),
        target_root_hash: target_tree.root.tree_hash.clone(),
        base_root_hash,
        is_incremental: base_ref.is_some(),
        tree: target_tree,
        extents: entries,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let mut stream = Vec::with_capacity(
        TRANSFER_MAGIC.len() + 4 + manifest_bytes.len() + payload_chunks.iter().map(|c| c.len()).sum::<usize>() + 32,
    );
    stream.extend_from_slice(TRANSFER_MAGIC);
    stream.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    stream.extend_from_slice(&manifest_bytes);
    for chunk in &payload_chunks {
        stream.extend_from_slice(chunk);
    }
    let digest = compute_sha256(&stream);
    let digest_hex = hash_to_hex(&digest);
    stream.extend_from_slice(&digest);

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &stream)?;
    push_audit(
        state,
        target_ref,
        None,
        AuditOp::Export,
        Some(out_path.display().to_string()),
        None,
        Some(manifest.target_root_hash),
        format!(
            "exported {} extents (incremental={}, skipped_base={})",
            manifest.extents.len(),
            manifest.is_incremental,
            skipped_base
        ),
    );
    Ok(ExportReport {
        source_ref: target_ref.to_string(),
        base_ref: base_ref.map(|s| s.to_string()),
        is_incremental: manifest.is_incremental,
        exported_extents: manifest.extents.len(),
        skipped_base_extents: skipped_base,
        archive_bytes: stream.len() as u64,
        archive_sha256: digest_hex,
    })
}

fn has_root_hash(state: &VolumeState, want: &str) -> bool {
    state.branches.values().any(|b| b.tree.root.tree_hash == want)
        || state.snapshots.values().any(|s| s.tree.root.tree_hash == want)
}

fn rebind_tree_node(node: &FsNode, store: &mut StorageState, incoming: &BTreeMap<String, Vec<u8>>, acquired: &mut Vec<ExtentId>, imported_cnt: &mut usize, reused_cnt: &mut usize) -> RafsResult<Arc<FsNode>> {
    let kind = match &node.kind {
        NodeKind::File {
            size,
            blocks,
            content_hash,
        } => {
            let mut new_blocks = BTreeMap::new();
            for (&idx, bref) in blocks {
                let dedup_match = store.dedup_index.get(&bref.sha256_hex).copied().filter(|id| {
                    store
                        .extents
                        .get(id)
                        .map(|r| r.refcount > 0 && r.payload_len == bref.len)
                        .unwrap_or(false)
                });
                let new_eid = if let Some(existing_id) = dedup_match {
                    inc_ref(store, existing_id)?;
                    *reused_cnt += 1;
                    existing_id
                } else if let Some(payload) = incoming.get(&bref.sha256_hex) {
                    let (eid, hit) = put_extent(store, payload, true)?;
                    if hit {
                        *reused_cnt += 1;
                    } else {
                        *imported_cnt += 1;
                    }
                    eid
                } else {
                    return Err(RafsError::Corruption(format!(
                        "broken incremental chain: missing extent sha256={}",
                        bref.sha256_hex
                    )));
                };
                acquired.push(new_eid);
                new_blocks.insert(
                    idx,
                    BlockRef {
                        extent_id: new_eid,
                        len: bref.len,
                        sha256_hex: bref.sha256_hex.clone(),
                    },
                );
            }
            NodeKind::File {
                size: *size,
                blocks: crate::tree::BlockMap::from(new_blocks),
                content_hash: content_hash.clone(),
            }
        }
        NodeKind::Dir { entries } => {
            let mut new_entries = BTreeMap::new();
            for (name, child) in entries {
                let rebound = rebind_tree_node(child, store, incoming, acquired, imported_cnt, reused_cnt)?;
                new_entries.insert(name.clone(), rebound);
            }
            NodeKind::Dir {
                entries: new_entries,
            }
        }
        NodeKind::Symlink { target } => NodeKind::Symlink {
            target: target.clone(),
        },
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

pub fn import_stream(store: &mut StorageState, state: &mut VolumeState, in_path: &Path, import_as_name: &str, as_branch: bool) -> RafsResult<ImportReport> {
    ensure_writable(store, state)?;
    validate_ref_name(import_as_name)?;
    if state.branches.contains_key(import_as_name) || state.snapshots.contains_key(import_as_name) {
        return Err(RafsError::AlreadyExists(format!(
            "ref '{import_as_name}' already exists"
        )));
    }
    let raw = std::fs::read(in_path)?;
    if raw.len() >= 10
        && (&raw[0..10] == crate::transfer_v2::TRANSFER_V2_MAGIC
            || &raw[0..10] == crate::fast_export_wire::TRANSFER_V3_MAGIC)
    {
        return crate::transfer_v2::import_stream_v2(store, state, &raw, in_path, import_as_name, as_branch);
    }
    if raw.len() < TRANSFER_MAGIC.len() + 4 + 32 || &raw[0..10] != TRANSFER_MAGIC {
        return Err(RafsError::Corruption("invalid RAFS transfer archive header".into()));
    }
    let body = &raw[..raw.len() - 32];
    let stored_digest = &raw[raw.len() - 32..];
    let actual_digest = compute_sha256(body);
    if stored_digest != actual_digest {
        return Err(RafsError::Corruption(
            "transfer archive end-to-end SHA-256 verification failed".into(),
        ));
    }
    let hdr_len = u32::from_le_bytes(body[10..14].try_into().unwrap()) as usize;
    if 14 + hdr_len > body.len() {
        return Err(RafsError::Corruption("truncated transfer manifest".into()));
    }
    let manifest: TransferManifest = serde_json::from_slice(&body[14..14 + hdr_len])?;
    if manifest.is_incremental {
        let base_hash = manifest.base_root_hash.as_deref().ok_or_else(|| {
            RafsError::Corruption("incremental archive missing base_root_hash".into())
        })?;
        if !has_root_hash(state, base_hash) {
            return Err(RafsError::Conflict(format!(
                "broken incremental chain: required base root_hash '{base_hash}' not found on destination volume"
            )));
        }
    }

    let mut cursor = 14 + hdr_len;
    let mut incoming: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in &manifest.extents {
        let end = cursor + entry.payload_len as usize;
        if end > body.len() {
            return Err(RafsError::Corruption("truncated extent payload in archive".into()));
        }
        let slice = &body[cursor..end];
        if compute_crc32c(slice) != entry.crc32c
            || hash_to_hex(&compute_sha256(slice)) != entry.sha256_hex
        {
            return Err(RafsError::Corruption(format!(
                "corrupted extent '{}' inside transfer archive",
                entry.sha256_hex
            )));
        }
        incoming.insert(entry.sha256_hex.clone(), slice.to_vec());
        cursor = end;
    }
    if cursor != body.len() {
        return Err(RafsError::Corruption(format!(
            "unexpected trailing bytes in transfer archive: cursor={} body_len={}",
            cursor,
            body.len()
        )));
    }

    let mut acquired = Vec::new();
    let mut imported_cnt = 0usize;
    let mut reused_cnt = 0usize;
    let new_root = match rebind_tree_node(&manifest.tree.root, store, &incoming, &mut acquired, &mut imported_cnt, &mut reused_cnt) {
        Ok(r) => r,
        Err(e) => {
            for eid in acquired {
                let _ = dec_ref(store, eid);
            }
            return Err(e);
        }
    };
    fn max_tree_inode(node: &FsNode) -> rafs_core::InodeId {
        let mut m = node.inode_id;
        if let NodeKind::Dir { entries } = &node.kind {
            for child in entries.values() {
                m = m.max(max_tree_inode(child));
            }
        }
        m
    }
    let safe_next_ino = manifest.tree.next_inode_id.max(max_tree_inode(&new_root).saturating_add(1));
    let rebound_tree = FsTree {
        root: new_root,
        next_inode_id: safe_next_ino,
    };
    let mut hash_errs = Vec::new();
    crate::fsck::verify_tree_hashes(&rebound_tree.root, "import", "/", &mut hash_errs);
    if !hash_errs.is_empty() || rebound_tree.root.tree_hash != manifest.target_root_hash {
        for eid in acquired {
            let _ = dec_ref(store, eid);
        }
        return Err(RafsError::Corruption(format!(
            "imported tree failed Merkle integrity check: target={} actual={} errs={:?}",
            manifest.target_root_hash, rebound_tree.root.tree_hash, hash_errs
        )));
    }
    let root_hash = rebound_tree.root.tree_hash.clone();
    let ts = now_ms();

    if as_branch {
        state.branches.insert(
            import_as_name.to_string(),
            BranchRecord {
                meta: BranchMeta {
                    name: import_as_name.to_string(),
                    parent_branch: None,
                    base_snapshot_seq: 0,
                    base_tree_hash: root_hash.clone(),
                    created_at_ms: ts,
                    updated_at_ms: ts,
                    quota: QuotaPolicy::default(),
                    lease: None,
                    pinned: false,
                    labels: BTreeMap::from([("imported_from".into(), manifest.source_ref)]),
                },
                tree: rebound_tree,
                ancestor_snapshots: Vec::new(),
                overlay_base_snap: None,
                own_extents: crate::branch_accounting::OwnExtentMap::new(),
                usage_cache: None,
            },
        );
    } else {
        let seq = state.next_snapshot_seq;
        state.next_snapshot_seq = state.next_snapshot_seq.saturating_add(1);
        state.snapshots.insert(
            import_as_name.to_string(),
            SnapshotRecord {
                meta: SnapshotMeta {
                    name: import_as_name.to_string(),
                    snapshot_seq: seq,
                    root_content_seq: state.content_seq,
                    created_at_ms: ts,
                    source_branch: manifest.source_ref,
                    root_hash: root_hash.clone(),
                    pinned: false,
                    is_safety_snapshot: false,
                    application_consistent: false,
                    labels: BTreeMap::from([("imported".into(), "true".into())]),
                },
                cached_inode_count: crate::tree::count_tree_inodes(&rebound_tree.root),
                tree: rebound_tree,
                overlay_base_snap: None,
                own_extents: crate::branch_accounting::OwnExtentMap::new(),
            },
        );
    }

    push_audit(
        state,
        import_as_name,
        None,
        AuditOp::Import,
        Some(in_path.display().to_string()),
        None,
        Some(root_hash.clone()),
        format!(
            "imported '{}' (as_branch={}, incremental={}, new_extents={}, reused={})",
            import_as_name, as_branch, manifest.is_incremental, imported_cnt, reused_cnt
        ),
    );
    persist_full_checkpoint(store, state)?;
    Ok(ImportReport {
        imported_name: import_as_name.to_string(),
        as_branch,
        is_incremental: manifest.is_incremental,
        root_hash,
        imported_extents: imported_cnt,
        reused_extents: reused_cnt,
    })
}
