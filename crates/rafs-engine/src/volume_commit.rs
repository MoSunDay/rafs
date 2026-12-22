use crate::branch_accounting::compute_overlay_exclusive_bytes;
use crate::cow_io::FileWriteDelta;
use crate::state::{persist_full_checkpoint, push_audit, VolumeState, WalMutation};
use crate::tree::{FsNode, FsTree};
use crate::wal_codec::encode_wal_mutation;
use crate::wal_group::{
    group_commit_drain, group_commit_enqueue, group_commit_wait, WalGroupCommitter,
};
use rafs_core::{AuditOp, CommitSeq, ExtentId, RafsError, RafsResult};
use rafs_storage::{prepare_wal_frame, take_delta_tracking, StorageState};
use std::fs::File;
use std::sync::Arc;

pub(crate) type PendingSync = Option<(Arc<File>, Arc<WalGroupCommitter>, CommitSeq)>;
pub(crate) fn finish_pending_sync(pending: PendingSync) -> RafsResult<()> {
    if let Some((file, gc, seq)) = pending {
        group_commit_wait(&gc, &file, seq)?;
    }
    Ok(())
}

pub(crate) fn branch_tree_clone(state: &VolumeState, branch: &str) -> RafsResult<FsTree> {
    state
        .branches
        .get(branch)
        .map(|b| b.tree.clone())
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))
}

pub(crate) fn stage_wal_mutation(
    store: &mut StorageState,
    state: &VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    mutation: &WalMutation,
) -> RafsResult<PendingSync> {
    let wal_used = store.wal_cursor.saturating_sub(store.superblock.wal_region_offset);
    let threshold = (store.superblock.wal_region_size * 3) / 4;
    if wal_used >= threshold {
        group_commit_drain(wal_group, &store.file)?;
        let _ = persist_full_checkpoint(store, state)?;
        return Ok(None);
    }
    let bytes = encode_wal_mutation(mutation)?;
    match prepare_wal_frame(store, &bytes) {
        Ok(frame) => {
            let seq = group_commit_enqueue(wal_group, frame);
            Ok(Some((Arc::clone(&store.file), Arc::clone(wal_group), seq)))
        }
        Err(RafsError::NoSpace(_)) => {
            group_commit_drain(wal_group, &store.file)?;
            let _ = persist_full_checkpoint(store, state)?;
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn commit_file_blocks_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path: String,
    delta: FileWriteDelta,
    next_inode: u64,
    inode_delta: i64,
    audit_spec: (Option<String>, AuditOp, Option<String>, Option<String>, String),
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let (aid, op, old_h, new_h, detail) = audit_spec;
    let audit = Some(push_audit(state, branch, aid, op, Some(path.clone()), old_h, new_h, detail));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.inode_count = (cache.inode_count as i64 + inode_delta).max(1) as u64;
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    if durable {
        let storage_delta = take_delta_tracking(store);
        let wal_mut = WalMutation::WriteFileBlocks {
            branch: branch.to_string(),
            path,
            inode_id: delta.inode_id,
            mode: delta.mode,
            uid: delta.uid,
            gid: delta.gid,
            ctime_ms: delta.ctime_ms,
            mtime_ms: delta.mtime_ms,
            nlink: delta.nlink,
            xattrs: delta.xattrs,
            size: delta.size,
            updated_blocks: delta.updated_blocks,
            content_hash: delta.content_hash,
            tree_hash: delta.tree_hash,
            next_inode_id: next_inode,
            updated_at_ms: ts,
            content_seq: cseq,
            audit,
            storage_delta,
            own_extents_delta: delta.own_extents_delta,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

pub(crate) fn commit_in_place_node_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path: String,
    updated_node: Option<Arc<FsNode>>,
    next_inode: u64,
    capture_storage_delta: bool,
    bump_content_seq: bool,
    own_delta: Vec<(ExtentId, i64)>,
    inode_delta: i64,
    audit_spec: Option<(Option<String>, AuditOp, Option<String>, Option<String>, String)>,
    ts: u64,
) -> RafsResult<PendingSync> {
    if bump_content_seq {
        state.content_seq = state.content_seq.saturating_add(1);
    }
    let cseq = state.content_seq;
    let audit = audit_spec.map(|(aid, op, old_h, new_h, detail)| {
        push_audit(state, branch, aid, op, Some(path.clone()), old_h, new_h, detail)
    });
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() && capture_storage_delta {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.inode_count = (cache.inode_count as i64 + inode_delta).max(1) as u64;
            if br.overlay_base_snap.is_some() {
                cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            }
            cache.valid_content_seq = cseq;
        }
    }
    if durable {
        let storage_delta = if capture_storage_delta { take_delta_tracking(store) } else { None };
        let wal_mut = WalMutation::ApplyNode {
            branch: branch.to_string(),
            path,
            node: updated_node,
            next_inode_id: next_inode,
            updated_at_ms: ts,
            content_seq: cseq,
            audit,
            storage_delta,
            own_extents_delta: own_delta,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

pub(crate) fn commit_node_meta_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path: String,
    snap: crate::posix_mut::NodeMetaSnapshot,
    audit_spec: (Option<String>, AuditOp, String),
    ts: u64,
) -> RafsResult<PendingSync> {
    let cseq = state.content_seq;
    let (aid, op, detail) = audit_spec;
    let audit = Some(push_audit(
        state, branch, aid, op, Some(path.clone()), None, Some(snap.tree_hash.clone()), detail,
    ));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
    }
    if durable {
        let wal_mut = WalMutation::SetNodeMeta {
            branch: branch.to_string(),
            path,
            mode: snap.mode,
            uid: snap.uid,
            gid: snap.gid,
            ctime_ms: snap.ctime_ms,
            mtime_ms: snap.mtime_ms,
            xattrs: snap.xattrs,
            tree_hash: snap.tree_hash,
            updated_at_ms: ts,
            content_seq: cseq,
            audit,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

pub(crate) fn commit_rename_or_hardlink_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path_a: String,
    path_b: String,
    is_hardlink: bool,
    exchange: bool,
    own_delta: Vec<(ExtentId, i64)>,
    inode_delta: i64,
    agent_id: Option<String>,
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let (op, detail) = if is_hardlink {
        (AuditOp::Hardlink, "hardlink".to_string())
    } else {
        (AuditOp::Rename, "rename2".to_string())
    };
    let audit = Some(push_audit(
        state, branch, agent_id, op, Some(format!("{path_a} -> {path_b}")), None, None, detail,
    ));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.inode_count = (cache.inode_count as i64 + inode_delta).max(1) as u64;
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    if durable {
        let storage_delta = take_delta_tracking(store);
        let wal_mut = if is_hardlink {
            WalMutation::Hardlink {
                branch: branch.to_string(),
                src: path_a,
                dst: path_b,
                updated_at_ms: ts,
                content_seq: cseq,
                audit,
                storage_delta,
                own_extents_delta: own_delta,
            }
        } else {
            WalMutation::RenamePath {
                branch: branch.to_string(),
                from: path_a,
                to: path_b,
                exchange,
                updated_at_ms: ts,
                content_seq: cseq,
                audit,
                storage_delta,
                own_extents_delta: own_delta,
            }
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_reflink_range_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    src_ref: String,
    src_path: String,
    src_off: u64,
    dst_branch: &str,
    dst_path: String,
    dst_off: u64,
    len: u64,
    inode_delta: i64,
    new_hash: Option<String>,
    agent_id: Option<String>,
    detail: String,
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let audit = Some(push_audit(
        state, dst_branch, agent_id, AuditOp::Reflink, Some(dst_path.clone()), None, new_hash, detail,
    ));
    if let Some(br) = state.branches.get_mut(dst_branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.inode_count = (cache.inode_count as i64 + inode_delta).max(1) as u64;
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    store.tracking_delta = false;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    if durable {
        let wal_mut = WalMutation::ReflinkRange {
            src_ref, src_path, src_off, dst_branch: dst_branch.to_string(), dst_path, dst_off, len,
            updated_at_ms: ts, content_seq: cseq, audit,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_truncate_file_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path: String,
    new_size: u64,
    tail_block: Option<(u64, crate::tree::BlockRef)>,
    tail_delta: Option<rafs_storage::StorageDeltaRecord>,
    new_hash: Option<String>,
    agent_id: Option<String>,
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let audit = Some(push_audit(
        state, branch, agent_id, AuditOp::Truncate, Some(path.clone()), None, new_hash, format!("truncate to {new_size}"),
    ));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    store.tracking_delta = false;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    if durable {
        let wal_mut = WalMutation::TruncateFile {
            branch: branch.to_string(), path, new_size, updated_at_ms: ts, content_seq: cseq,
            audit, tail_block, tail_delta,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_punch_hole_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    path: String,
    offset: u64,
    length: u64,
    edge_blocks: Vec<(u64, Option<crate::tree::BlockRef>)>,
    edge_delta: Option<rafs_storage::StorageDeltaRecord>,
    new_hash: Option<String>,
    agent_id: Option<String>,
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let audit = Some(push_audit(
        state, branch, agent_id, AuditOp::Truncate, Some(path.clone()), None, new_hash,
        format!("punch_hole off={offset} len={length}"),
    ));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    store.tracking_delta = false;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    if durable {
        let wal_mut = WalMutation::PunchHole {
            branch: branch.to_string(), path, offset, length, updated_at_ms: ts,
            content_seq: cseq, audit, edge_blocks, edge_delta,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}


#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_clone_file_change(
    store: &mut StorageState,
    state: &mut VolumeState,
    wal_group: &Arc<WalGroupCommitter>,
    durable: bool,
    dirty_since_checkpoint: &mut bool,
    branch: &str,
    src_path: String,
    dst_path: String,
    inode_delta: i64,
    new_hash: Option<String>,
    agent_id: Option<String>,
    detail: String,
    ts: u64,
) -> RafsResult<PendingSync> {
    state.content_seq = state.content_seq.saturating_add(1);
    let cseq = state.content_seq;
    let audit = Some(push_audit(
        state, branch, agent_id, AuditOp::Reflink, Some(dst_path.clone()), None, new_hash, detail,
    ));
    if let Some(br) = state.branches.get_mut(branch) {
        br.meta.updated_at_ms = ts;
        if br.overlay_base_snap.is_none() {
            br.usage_cache = None;
        } else if let Some(ref mut cache) = br.usage_cache {
            cache.inode_count = (cache.inode_count as i64 + inode_delta).max(1) as u64;
            cache.exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &br.own_extents);
            cache.valid_content_seq = cseq;
        }
    }
    if durable {
        let wal_mut = WalMutation::MetaPolicy {
            op: crate::state::MetaPolicyOp::CloneFile { branch: branch.to_string(), src_path, dst_path },
            updated_at_ms: ts,
            content_seq: cseq,
            audit,
        };
        return stage_wal_mutation(store, state, wal_group, &wal_mut);
    }
    *dirty_since_checkpoint = true;
    Ok(None)
}
