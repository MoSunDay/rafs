use crate::branch_accounting::{apply_own_extents_delta, inc_own_extent_map, release_own_extent_map, BranchUsageCache};
use crate::bin_codec::{decode_volume_into_state_opts, encode_volume_rbin3};
pub use crate::summary_wal::open_volume_summary_readonly;
use crate::summary_wal::{apply_wal_file_blocks_mut, flush_snap_cache_refs, replay_snapshot_record, ReplaySnapCache};
use crate::tree::{
    dec_node_refs, empty_tree, inc_node_refs,
    replace_node_at_mut, validate_parent_dir_exists, BlockRef, FsNode, FsTree,
};
use rayon::prelude::*;
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use rafs_core::{
    now_ms, split_path_components, AuditEvent, AuditOp, BranchMeta, CheckpointMeta, CommitSeq,
    ExtentId, GuardRule, HealthState, InodeId, QuotaPolicy, RafsError, RafsResult, SnapSeq,
    SnapshotMeta, DEFAULT_WAL_REGION_SIZE,
};
use rafs_storage::{
    append_wal_record, create_container, recover_storage,
    recover_storage_readonly, seal_recovered_tail, write_checkpoint_blob, RecoveryReport,
    StorageDeltaRecord, StorageState,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchRecord {
    pub meta: BranchMeta,
    pub tree: FsTree,
    pub ancestor_snapshots: Vec<SnapSeq>,
    #[serde(default)]
    pub overlay_base_snap: Option<String>,
    #[serde(default, with = "crate::branch_accounting::own_extents_serde")]
    pub own_extents: crate::branch_accounting::OwnExtentMap,
    #[serde(skip)]
    pub usage_cache: Option<BranchUsageCache>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub meta: SnapshotMeta,
    pub tree: FsTree,
    #[serde(default)]
    pub overlay_base_snap: Option<String>,
    #[serde(default, with = "crate::branch_accounting::own_extents_serde")]
    pub own_extents: crate::branch_accounting::OwnExtentMap,
    #[serde(default)]
    pub cached_inode_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeState {
    pub branches: BTreeMap<String, BranchRecord>,
    pub snapshots: BTreeMap<String, SnapshotRecord>,
    pub checkpoints: Vec<CheckpointMeta>,
    pub guardrails: Vec<GuardRule>,
    pub audit_log: Vec<AuditEvent>,
    pub health: HealthState,
    pub next_snapshot_seq: SnapSeq,
    pub next_audit_seq: u64,
    pub content_seq: CommitSeq,
    pub dedup_enabled: bool,
}

pub type StorageDelta = StorageDeltaRecord;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MetaPolicyOp {
    SetSnapshotPin { name: String, pinned: bool },
    AddGuardrail { rule: GuardRule },
    RemoveGuardrail { rule_id: String },
    SetBranchQuota { branch: String, policy: QuotaPolicy },
    ResetBranch { name: String, base_snap_name: String },
    ForkBranchBatch {
        effective_source: String,
        branches: Vec<(BranchMeta, Vec<SnapSeq>, Option<AuditEvent>)>,
    },
    SetBranchLease {
        branch: String,
        lease: Option<rafs_core::BranchLease>,
    },
    DeleteSnapshot {
        name: String,
        force_unpin: bool,
    },
    RollbackBranch {
        branch: String,
        target_snapshot: String,
        safety_snap_name: String,
        safety_snap_meta: SnapshotMeta,
        safety_audit: AuditEvent,
        rollback_audit: AuditEvent,
        restore_audit: Option<AuditEvent>,
    },
    CloneFile { branch: String, src_path: String, dst_path: String },
    PromoteBranch(Box<crate::wal_replay_r8::PromoteWalOp>),
    MergeBranch(Box<crate::wal_replay_r8::MergeWalOp>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WalMutation {
    ApplyNode {
        branch: String,
        path: String,
        node: Option<Arc<FsNode>>,
        next_inode_id: InodeId,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        storage_delta: Option<StorageDelta>,
        #[serde(default)]
        own_extents_delta: Vec<(ExtentId, i64)>,
    },
    WriteFileBlocks {
        branch: String,
        path: String,
        inode_id: InodeId,
        mode: u32,
        uid: u32,
        gid: u32,
        ctime_ms: u64,
        mtime_ms: u64,
        nlink: u32,
        xattrs: BTreeMap<String, Vec<u8>>,
        size: u64,
        updated_blocks: Vec<(u64, BlockRef)>,
        content_hash: String,
        tree_hash: String,
        next_inode_id: InodeId,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        storage_delta: Option<StorageDelta>,
        #[serde(default)]
        own_extents_delta: Vec<(ExtentId, i64)>,
    },
    SetNodeMeta {
        branch: String,
        path: String,
        mode: u32,
        uid: u32,
        gid: u32,
        ctime_ms: u64,
        mtime_ms: u64,
        xattrs: BTreeMap<String, Vec<u8>>,
        tree_hash: String,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
    },
    RenamePath {
        branch: String,
        from: String,
        to: String,
        exchange: bool,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        storage_delta: Option<StorageDelta>,
        #[serde(default)]
        own_extents_delta: Vec<(ExtentId, i64)>,
    },
    Hardlink {
        branch: String,
        src: String,
        dst: String,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        storage_delta: Option<StorageDelta>,
        #[serde(default)]
        own_extents_delta: Vec<(ExtentId, i64)>,
    },
    CreateSnapshot {
        meta: SnapshotMeta,
        source_branch: String,
        audit: Option<AuditEvent>,
    },
    CreateCheckpoint {
        meta: CheckpointMeta,
        snap_meta: SnapshotMeta,
        source_branch: String,
        snap_audit: Option<AuditEvent>,
        ckpt_audit: Option<AuditEvent>,
    },
    ForkBranch {
        source_ref: String,
        meta: BranchMeta,
        ancestor_snapshots: Vec<SnapSeq>,
        audit: Option<AuditEvent>,
    },
    DeleteBranch {
        name: String,
        audit: Option<AuditEvent>,
    },
    ReflinkRange {
        src_ref: String,
        src_path: String,
        src_off: u64,
        dst_branch: String,
        dst_path: String,
        dst_off: u64,
        len: u64,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
    },
    TruncateFile {
        branch: String,
        path: String,
        new_size: u64,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        tail_block: Option<(u64, BlockRef)>,
        tail_delta: Option<StorageDelta>,
    },
    PunchHole {
        branch: String,
        path: String,
        offset: u64,
        length: u64,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
        edge_blocks: Vec<(u64, Option<BlockRef>)>,
        edge_delta: Option<StorageDelta>,
    },
    MetaPolicy {
        op: MetaPolicyOp,
        updated_at_ms: u64,
        content_seq: CommitSeq,
        audit: Option<AuditEvent>,
    },
    ImportDelta3(Box<crate::wal_replay_r12::ImportDelta3WalOp>), ImportDirBatch(Box<crate::wal_replay_r12::ImportDirBatchWalOp>),
}

pub fn initial_volume_state(dedup_enabled: bool) -> VolumeState {
    let ts = now_ms();
    let tree = empty_tree();
    let root_hash = tree.root.tree_hash.clone();
    let main_branch = BranchRecord {
        meta: BranchMeta {
            name: "main".to_string(),
            parent_branch: None,
            base_snapshot_seq: 0,
            base_tree_hash: root_hash,
            created_at_ms: ts,
            updated_at_ms: ts,
            quota: QuotaPolicy::default(),
            lease: None,
            pinned: true,
            labels: BTreeMap::new(),
        },
        tree,
        ancestor_snapshots: Vec::new(),
        overlay_base_snap: None,
        own_extents: crate::branch_accounting::OwnExtentMap::new(),
        usage_cache: None,
    };
    let mut branches = BTreeMap::new();
    branches.insert("main".to_string(), main_branch);
    VolumeState {
        branches,
        snapshots: BTreeMap::new(),
        checkpoints: Vec::new(),
        guardrails: Vec::new(),
        audit_log: Vec::new(),
        health: HealthState::Healthy,
        next_snapshot_seq: 1,
        next_audit_seq: 1,
        content_seq: 0,
        dedup_enabled,
    }
}

pub fn ensure_writable(store: &StorageState, state: &VolumeState) -> RafsResult<()> {
    if store.superblock.degraded_ro || matches!(state.health, HealthState::DegradedReadOnly { .. }) {
        return Err(RafsError::ReadOnly(
            "volume is in DegradedReadOnly health state".into(),
        ));
    }
    if store.superblock.wal_fenced {
        return Err(RafsError::WalFence("volume WAL fence active".into()));
    }
    Ok(())
}

pub fn push_audit(state: &mut VolumeState, branch: &str, agent_id: Option<String>, op: AuditOp, path: Option<String>, old_hash: Option<String>, new_hash: Option<String>, detail: impl Into<String>) -> AuditEvent {
    let ev = AuditEvent {
        seq: state.next_audit_seq,
        ts_ms: now_ms(),
        branch: branch.to_string(),
        agent_id,
        op,
        path,
        old_hash,
        new_hash,
        detail: detail.into(),
    };
    state.next_audit_seq = state.next_audit_seq.saturating_add(1);
    state.audit_log.push(ev.clone());
    ev
}

pub fn persist_full_checkpoint(store: &mut StorageState, state: &VolumeState) -> RafsResult<u64> {
    store.unwalled_extent_writes = false;
    store.tracking_delta = false;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    let bytes = encode_volume_rbin3(store, state)?;
    write_checkpoint_blob(store, &bytes, true)
}

pub fn append_wal_mutation(store: &mut StorageState, state: &VolumeState, mutation: &WalMutation) -> RafsResult<()> {
    if store.unwalled_extent_writes {
        let _ = persist_full_checkpoint(store, state)?;
        return Ok(());
    }
    let wal_used = store.wal_cursor.saturating_sub(store.superblock.wal_region_offset);
    let threshold = (store.superblock.wal_region_size * 3) / 4;
    if wal_used >= threshold {
        let _ = persist_full_checkpoint(store, state)?;
        return Ok(());
    }
    let bytes = encode_wal_mutation(mutation)?;
    match append_wal_record(store, &bytes) {
        Ok(_) => Ok(()),
        Err(RafsError::NoSpace(_)) => {
            let _ = persist_full_checkpoint(store, state)?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub fn create_volume_image(path: &Path, wal_size: Option<u64>, dedup_enabled: bool) -> RafsResult<(StorageState, VolumeState)> {
    let mut store = create_container(path, wal_size.unwrap_or(DEFAULT_WAL_REGION_SIZE))?;
    let state = initial_volume_state(dedup_enabled);
    persist_full_checkpoint(&mut store, &state)?;
    Ok((store, state))
}

pub fn open_volume_image(path: &Path) -> RafsResult<(StorageState, VolumeState, RecoveryReport)> {
    open_volume_image_with_mode(path, true)
}

pub fn open_volume_image_readonly(path: &Path) -> RafsResult<(StorageState, VolumeState, RecoveryReport)> {
    open_volume_image_with_mode(path, false)
}

fn open_volume_image_with_mode(
    path: &Path,
    writable: bool,
) -> RafsResult<(StorageState, VolumeState, RecoveryReport)> {
    let (mut store, ckpt_opt, wal_records, report) = if writable {
        recover_storage(path)?
    } else {
        recover_storage_readonly(path)?
    };
    let mut state = match ckpt_opt {
        Some(bytes) => decode_volume_into_state_opts(&mut store, &bytes, writable)?,
        None => initial_volume_state(true),
    };

    let parsed_mutations: Vec<(u64, WalMutation)> = if wal_records.len() >= 32 {
        wal_records
            .par_iter()
            .map(|rec| decode_wal_mutation(&rec.payload).map(|m| (rec.commit_seq, m)))
            .collect::<RafsResult<Vec<_>>>()?
    } else {
        wal_records
            .iter()
            .map(|rec| decode_wal_mutation(&rec.payload).map(|m| (rec.commit_seq, m)))
            .collect::<RafsResult<Vec<_>>>()?
    };

    let mut removed_by_later_wal: ahash::AHashSet<ExtentId> = ahash::AHashSet::new();
    fn get_sd(m: &WalMutation) -> Option<&StorageDelta> {
        match m {
            WalMutation::ApplyNode { storage_delta, .. }
            | WalMutation::WriteFileBlocks { storage_delta, .. }
            | WalMutation::RenamePath { storage_delta, .. }
            | WalMutation::Hardlink { storage_delta, .. } => storage_delta.as_ref(),
            WalMutation::TruncateFile { tail_delta, .. } => tail_delta.as_ref(),
            WalMutation::PunchHole { edge_delta, .. } => edge_delta.as_ref(),
            WalMutation::ImportDelta3(op) => op.storage_delta.as_ref(),
            WalMutation::ImportDirBatch(op) => op.storage_delta.as_ref(),
            _ => None,
        }
    }
    for (_, mutation) in &parsed_mutations {
        if let Some(d) = get_sd(mutation) {
            removed_by_later_wal.extend(d.removed_extents.iter().copied());
        }
    }

    // Parallel CRC32C verification of all live WAL-upserted extents; preserve earliest bad frame cutoff!
    let mut to_verify: Vec<(usize, &rafs_storage::ExtentRecord)> = Vec::new();
    for (idx, (_, mutation)) in parsed_mutations.iter().enumerate() {
        if let Some(d) = get_sd(mutation) {
            for ext in &d.upserted_extents {
                if !removed_by_later_wal.contains(&ext.id) {
                    to_verify.push((idx, ext));
                }
            }
        }
    }
    let to_verify = crate::wal_replay_r8::filter_wal_extents_to_verify(to_verify);
    let first_bad_idx: Option<usize> = if to_verify.len() >= 16 {
        to_verify
            .par_iter()
            .filter_map(|&(idx, ext)| {
                if rafs_storage::read_extent_raw_verified_crc(&store.file, ext).is_err() {
                    Some(idx)
                } else {
                    None
                }
            })
            .min()
    } else {
        to_verify
            .iter()
            .find(|&&(_, ext)| rafs_storage::read_extent_raw_verified_crc(&store.file, ext).is_err())
            .map(|&(idx, _)| idx)
    };

    let mut report = report;
    let mut replay_snap_cache: ReplaySnapCache = None;
    let mut replayed_count = 0usize;
    let mut last_good_seq = report.checkpoint_commit_seq;
    for (idx, (seq, mutation)) in parsed_mutations.into_iter().enumerate() {
        if first_bad_idx == Some(idx) {
            report.bad_tail_detected = true;
            report.bad_tail_reason = Some(format!(
                "uncommitted reordered extent at wal commit_seq={seq}"
            ));
            store.superblock.wal_fenced = true;
            break;
        }
        replay_wal_mutation(&mut store, &mut state, mutation, &mut replay_snap_cache)?;
        replayed_count += 1;
        last_good_seq = seq;
    }
    flush_snap_cache_refs(&mut store, &mut replay_snap_cache);
    if replayed_count != wal_records.len() {
        report.replayed_wal_frames = replayed_count;
        report.final_commit_seq = last_good_seq;
        store.superblock.commit_seq = last_good_seq;
    }
    if report.degraded_ro && matches!(state.health, HealthState::Healthy) {
        state.health = HealthState::DegradedReadOnly {
            reason: "superblock degraded_ro latched".into(),
            detected_at_ms: now_ms(),
        };
    }
    if writable && report.bad_tail_detected && !report.degraded_ro {
        let bytes = encode_volume_rbin3(&store, &state)?;
        let _ = seal_recovered_tail(&mut store, &bytes)?;
    }
    Ok((store, state, report))
}

pub(crate) fn apply_storage_delta(store: &mut StorageState, delta: StorageDelta) {
    for eid in delta.removed_extents {
        rafs_storage::cache_evict(&store.cache, eid);
        if let Some(rec) = store.extents.remove(&eid) {
            store.live_extent_bytes = store.live_extent_bytes.saturating_sub(rec.payload_len as u64);
            rafs_storage::dedup_index_remove(store, &rec.sha256_hex, eid);
        }
    }
    for rec in delta.upserted_extents {
        let extent_end = rec.offset.saturating_add(rec.alloc_len);
        if extent_end > store.superblock.next_write_offset {
            store.superblock.next_write_offset = extent_end;
        }
        let sha_for_dedup = if rec.refcount > 0 { Some((rec.sha256_hex.clone(), rec.id)) } else { None };
        let new_len = rec.payload_len as u64;
        if let Some(prev) = store.extents.insert(rec.id, rec) {
            store.live_extent_bytes = store.live_extent_bytes.saturating_sub(prev.payload_len as u64);
        }
        store.live_extent_bytes = store.live_extent_bytes.saturating_add(new_len);
        if let Some((sha, id)) = sha_for_dedup {
            rafs_storage::dedup_index_insert(store, sha, id);
        }
    }
    crate::dedup_index_disk::apply_refcount_deltas(store, &delta.refcount_deltas);
    if let Some(slots) = delta.free_slots {
        rafs_storage::set_free_slots(store, slots);
    }
    store.next_extent_id = store.next_extent_id.max(delta.next_extent_id);
    store.dedup_hits = delta.dedup_hits;
    store.dedup_saved_bytes = delta.dedup_saved_bytes;
}


fn replay_wal_mutation(store: &mut StorageState, state: &mut VolumeState, mutation: WalMutation, snap_cache: &mut ReplaySnapCache) -> RafsResult<()> {
    if !matches!(mutation, WalMutation::CreateSnapshot { .. } | WalMutation::CreateCheckpoint { .. }) {
        flush_snap_cache_refs(store, snap_cache);
    }
    match mutation {
        WalMutation::ApplyNode { branch, path, node, next_inode_id, updated_at_ms, content_seq, audit, storage_delta, own_extents_delta } => {
            if let Some(delta) = storage_delta {
                apply_storage_delta(store, delta);
            }
            let comps = split_path_components(&path)?;
            let br = state.branches.get_mut(&branch).ok_or_else(|| RafsError::NotFound(format!("wal replay missing branch {branch}")))?;
            let old_hl = crate::posix_mut::lookup_node_ref(&br.tree.root, &comps)
                .ok()
                .filter(|n| n.nlink > 1)
                .map(|n| (n.inode_id, n.nlink));
            let new_hl = node.as_ref().filter(|n| n.nlink > 1).cloned();
            replace_node_at_mut(&mut br.tree.root, &comps, node, updated_at_ms)?;
            crate::hardlink_sync::apply_node_hardlink_post_wal(
                &mut br.tree.root, &comps, old_hl, new_hl.as_ref(), updated_at_ms,
            )?;
            br.tree.next_inode_id = br.tree.next_inode_id.max(next_inode_id);
            br.meta.updated_at_ms = updated_at_ms;
            if !own_extents_delta.is_empty() {
                apply_own_extents_delta(&mut br.own_extents, &own_extents_delta);
            }
            br.usage_cache = None;
            state.content_seq = state.content_seq.max(content_seq);
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::WriteFileBlocks {
            branch, path, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, size,
            updated_blocks, content_hash, tree_hash, next_inode_id, updated_at_ms, content_seq,
            audit, storage_delta, own_extents_delta,
        } => {
            if let Some(delta) = storage_delta {
                apply_storage_delta(store, delta);
            }
            let comps = split_path_components(&path)?;
            let br = state.branches.get_mut(&branch).ok_or_else(|| {
                RafsError::NotFound(format!("wal replay missing branch {branch}"))
            })?;
            validate_parent_dir_exists(&br.tree.root, &comps)?;
            apply_wal_file_blocks_mut(
                &mut br.tree.root, &comps, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink,
                xattrs, size, updated_blocks, content_hash, tree_hash, updated_at_ms,
            );
            if nlink > 1 {
                if let Ok(updated_arc) = crate::tree::lookup_node(&br.tree, &path) {
                    crate::hardlink_sync::sync_hardlink_content_siblings_wal(&mut br.tree.root, &comps, &updated_arc, updated_at_ms)?;
                }
            }
            br.tree.next_inode_id = br.tree.next_inode_id.max(next_inode_id);
            br.meta.updated_at_ms = updated_at_ms;
            if !own_extents_delta.is_empty() {
                apply_own_extents_delta(&mut br.own_extents, &own_extents_delta);
            }
            br.usage_cache = None;
            state.content_seq = state.content_seq.max(content_seq);
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::SetNodeMeta {
            branch, path, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash,
            updated_at_ms, content_seq, audit,
        } => {
            let comps = split_path_components(&path)?;
            let br = state.branches.get_mut(&branch).ok_or_else(|| {
                RafsError::NotFound(format!("wal replay missing branch {branch}"))
            })?;
            crate::posix_mut::apply_wal_set_node_meta_mut(
                &mut br.tree.root, &comps, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash, updated_at_ms,
            )?;
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::RenamePath {
            branch, from, to, exchange, updated_at_ms, content_seq, audit, storage_delta, own_extents_delta,
        } => {
            if let Some(delta) = storage_delta {
                apply_storage_delta(store, delta);
            }
            let br = state.branches.get_mut(&branch).ok_or_else(|| {
                RafsError::NotFound(format!("wal replay missing branch {branch}"))
            })?;
            let _ = crate::posix_dir_mut::apply_wal_rename_mut(
                &mut br.tree, &from, &to, exchange, updated_at_ms,
            )?;
            br.meta.updated_at_ms = updated_at_ms;
            if !own_extents_delta.is_empty() {
                apply_own_extents_delta(&mut br.own_extents, &own_extents_delta);
            }
            br.usage_cache = None;
            state.content_seq = state.content_seq.max(content_seq);
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::Hardlink {
            branch, src, dst, updated_at_ms, content_seq, audit, storage_delta, own_extents_delta,
        } => {
            if let Some(delta) = storage_delta {
                apply_storage_delta(store, delta);
            }
            let br = state.branches.get_mut(&branch).ok_or_else(|| {
                RafsError::NotFound(format!("wal replay missing branch {branch}"))
            })?;
            crate::posix_dir_mut::apply_wal_hardlink_mut(&mut br.tree, &src, &dst, updated_at_ms)?;
            br.meta.updated_at_ms = updated_at_ms;
            if !own_extents_delta.is_empty() {
                apply_own_extents_delta(&mut br.own_extents, &own_extents_delta);
            }
            br.usage_cache = None;
            state.content_seq = state.content_seq.max(content_seq);
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::CreateSnapshot { meta, source_branch, audit } => {
            replay_snapshot_record(store, state, meta, &source_branch, audit, snap_cache)?;
        }
        WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit } => {
            replay_snapshot_record(store, state, snap_meta, &source_branch, snap_audit, snap_cache)?;
            state.checkpoints.push(meta);
            if let Some(ev) = ckpt_audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::ForkBranch { source_ref, meta, ancestor_snapshots, audit } => {
            // O(1) 1-level Base-Overlay replay: flatten if source_ref is itself an overlay snapshot
            let (tree, overlay_base_snap, own_extents) = if let Some(sn) = state.snapshots.get(&source_ref).cloned() {
                if let Some(root_base) = sn.overlay_base_snap {
                    if state.snapshots.contains_key(&root_base) {
                        inc_own_extent_map(store, &sn.own_extents)?;
                        (sn.tree, Some(root_base), sn.own_extents)
                    } else {
                        inc_node_refs(store, &sn.tree.root)?;
                        (sn.tree, None, crate::branch_accounting::OwnExtentMap::new())
                    }
                } else {
                    (sn.tree, Some(source_ref.clone()), crate::branch_accounting::OwnExtentMap::new())
                }
            } else {
                let tree = resolve_ref_tree(state, &source_ref)?.clone();
                inc_node_refs(store, &tree.root)?;
                (tree, None, crate::branch_accounting::OwnExtentMap::new())
            };
            state.branches.insert(meta.name.clone(), BranchRecord {
                meta,
                tree,
                ancestor_snapshots,
                overlay_base_snap,
                own_extents,
                usage_cache: None,
            });
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::DeleteBranch { name, audit } => {
            if let Some(removed) = state.branches.remove(&name) {
                if removed.overlay_base_snap.is_some() {
                    release_own_extent_map(store, &removed.own_extents)?;
                } else {
                    release_tree_extents(store, &removed.tree)?;
                }
            }
            if let Some(ev) = audit {
                state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                state.audit_log.push(ev);
            }
        }
        WalMutation::ReflinkRange {
            src_ref, src_path, src_off, dst_branch, dst_path, dst_off, len,
            updated_at_ms, content_seq, audit,
        } => {
            crate::wal_replay_r8::replay_reflink_range(
                store, state, &src_ref, &src_path, src_off, &dst_branch, &dst_path,
                dst_off, len, updated_at_ms, content_seq, audit,
            )?;
        }
        WalMutation::TruncateFile {
            branch, path, new_size, updated_at_ms, content_seq, audit, tail_block, tail_delta,
        } => {
            crate::wal_replay_r8::replay_truncate_file(
                store, state, &branch, &path, new_size, updated_at_ms, content_seq,
                audit, tail_block, tail_delta,
            )?;
        }
        WalMutation::PunchHole {
            branch, path, offset, length, updated_at_ms, content_seq, audit, edge_blocks, edge_delta,
        } => {
            crate::wal_replay_r8::replay_punch_hole(
                store, state, &branch, &path, offset, length, updated_at_ms, content_seq,
                audit, &edge_blocks, edge_delta,
            )?;
        }
        WalMutation::MetaPolicy { op, updated_at_ms, content_seq, audit } => {
            crate::wal_replay_r8::replay_meta_policy(store, state, op, updated_at_ms, content_seq, audit)?;
        }
        WalMutation::ImportDelta3(op) => crate::wal_replay_r12::replay_import_delta3(store, state, *op)?,
        WalMutation::ImportDirBatch(op) => crate::wal_replay_r12::replay_import_dir_batch(store, state, *op)?,
    }
    Ok(())
}

pub fn resolve_ref_tree<'a>(state: &'a VolumeState, name: &str) -> RafsResult<&'a FsTree> {
    if let Some(br) = state.branches.get(name) {
        return Ok(&br.tree);
    }
    if let Some(sn) = state.snapshots.get(name) {
        return Ok(&sn.tree);
    }
    Err(RafsError::NotFound(format!("ref '{name}' not found in branches or snapshots")))
}

pub fn collect_all_reachable_extents(state: &VolumeState) -> BTreeMap<ExtentId, u64> {
    let mut fast: ahash::AHashMap<ExtentId, u64> = ahash::AHashMap::new();
    let mut root_mult: ahash::AHashMap<*const FsNode, (&FsNode, u64)> = ahash::AHashMap::new();
    for br in state.branches.values() {
        if br.overlay_base_snap.is_some() {
            for (&eid, &cnt) in &br.own_extents {
                *fast.entry(eid).or_insert(0) += cnt;
            }
        } else {
            let ptr = Arc::as_ptr(&br.tree.root);
            root_mult.entry(ptr).or_insert((Arc::as_ref(&br.tree.root), 0)).1 += 1;
        }
    }
    for sn in state.snapshots.values() {
        if sn.overlay_base_snap.is_some() {
            for (&eid, &cnt) in &sn.own_extents {
                *fast.entry(eid).or_insert(0) += cnt;
            }
        } else {
            let ptr = Arc::as_ptr(&sn.tree.root);
            root_mult.entry(ptr).or_insert((Arc::as_ref(&sn.tree.root), 0)).1 += 1;
        }
    }
    for (_, (root, mult)) in root_mult {
        let mut local = ahash::AHashMap::new();
        crate::tree::collect_tree_extents_fast(root, &mut local);
        for (eid, cnt) in local {
            *fast.entry(eid).or_insert(0) += cnt * mult;
        }
    }
    fast.into_iter().collect()
}

pub fn active_ancestor_snapshot_seqs(state: &VolumeState) -> BTreeSet<SnapSeq> {
    let mut seqs = BTreeSet::new();
    for br in state.branches.values() {
        if br.meta.base_snapshot_seq > 0 {
            seqs.insert(br.meta.base_snapshot_seq);
        }
        for &s in &br.ancestor_snapshots {
            seqs.insert(s);
        }
        if let Some(ref bname) = br.overlay_base_snap {
            if let Some(sn) = state.snapshots.get(bname) {
                seqs.insert(sn.meta.snapshot_seq);
            }
        }
    }
    for sn in state.snapshots.values() {
        if let Some(ref bname) = sn.overlay_base_snap {
            if let Some(base) = state.snapshots.get(bname) {
                seqs.insert(base.meta.snapshot_seq);
            }
        }
    }
    seqs
}

pub fn invalidate_all_branch_caches(state: &mut VolumeState) {
    for br in state.branches.values_mut() {
        br.usage_cache = None;
    }
}

pub fn release_tree_extents(store: &mut StorageState, tree: &FsTree) -> RafsResult<()> {
    dec_node_refs(store, &tree.root)
}
