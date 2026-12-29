use crate::cow_io::read_file_all;
use crate::posix_ops::{readdir_entries, stat_path, DirEntryInfo, StatInfo};
use crate::state::{
    active_ancestor_snapshot_seqs, append_wal_mutation, ensure_writable,
    push_audit, release_tree_extents, SnapshotRecord, VolumeState, WalMutation,
};
use crate::branch_accounting::{inc_own_extent_map, materialize_overlay_into_full, release_own_extent_map};
use crate::state::invalidate_all_branch_caches;
use crate::tree::{collect_tree_extents_fast, count_tree_inodes, inc_node_refs};
use ahash::AHashMap;
use rafs_core::{
    now_ms, validate_ref_name, AuditOp, RafsError, RafsResult, SnapSeq, SnapshotMeta,
};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct SnapshotCreateOpts {
    pub pinned: bool,
    pub is_safety_snapshot: bool,
    pub application_consistent: bool,
    pub labels: BTreeMap<String, String>,
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInspect {
    pub meta: SnapshotMeta,
    pub file_blocks: usize,
    pub unique_extents: usize,
    pub logical_bytes: u64,
    pub exclusive_bytes: u64,
}

pub fn create_snapshot_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_branch: &str,
    name: &str,
    opts: SnapshotCreateOpts,
) -> RafsResult<(SnapshotMeta, rafs_core::AuditEvent)> {
    ensure_writable(store, state)?;
    validate_ref_name(name)?;
    if state.snapshots.contains_key(name) || state.branches.contains_key(name) {
        return Err(RafsError::AlreadyExists(format!(
            "ref '{name}' already exists"
        )));
    }
    let br = state
        .branches
        .get(source_branch)
        .ok_or_else(|| RafsError::NotFound(format!("source branch '{source_branch}' not found")))?
        .clone();
    let tree = br.tree.clone();
    let ino_cnt = br
        .usage_cache
        .as_ref()
        .map(|c| c.inode_count)
        .unwrap_or_else(|| count_tree_inodes(&tree.root));

    if br.overlay_base_snap.is_some() {
        inc_own_extent_map(store, &br.own_extents)?;
    } else {
        inc_node_refs(store, &tree.root)?;
    }

    let seq = state.next_snapshot_seq;
    state.next_snapshot_seq = state.next_snapshot_seq.saturating_add(1);
    let meta = SnapshotMeta {
        name: name.to_string(),
        snapshot_seq: seq,
        root_content_seq: state.content_seq,
        created_at_ms: now_ms(),
        source_branch: source_branch.to_string(),
        root_hash: tree.root.tree_hash.clone(),
        pinned: opts.pinned,
        is_safety_snapshot: opts.is_safety_snapshot,
        application_consistent: opts.application_consistent,
        labels: opts.labels,
    };

    let audit = push_audit(
        state,
        source_branch,
        opts.agent_id,
        AuditOp::SnapshotCreate,
        None,
        None,
        Some(meta.root_hash.clone()),
        format!("created snapshot '{}' (seq={})", meta.name, meta.snapshot_seq),
    );
    state.snapshots.insert(
        meta.name.clone(),
        SnapshotRecord {
            meta: meta.clone(),
            tree,
            overlay_base_snap: br.overlay_base_snap,
            own_extents: br.own_extents,
            cached_inode_count: ino_cnt,
        },
    );
    if let Some(src_br) = state.branches.get_mut(source_branch) {
        if let Some(ref mut c) = src_br.usage_cache {
            c.exclusive_cow_bytes = 0;
        }
    }

    Ok((meta, audit))
}

pub fn create_snapshot(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_branch: &str,
    name: &str,
    opts: SnapshotCreateOpts,
) -> RafsResult<SnapshotMeta> {
    let (meta, audit) = create_snapshot_in_mem(store, state, source_branch, name, opts)?;
    let wal_mut = WalMutation::CreateSnapshot {
        meta: meta.clone(),
        source_branch: source_branch.to_string(),
        audit: Some(audit),
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn list_snapshots(state: &VolumeState) -> Vec<SnapshotMeta> {
    let mut out: Vec<SnapshotMeta> = state.snapshots.values().map(|s| s.meta.clone()).collect();
    out.sort_by_key(|m| m.snapshot_seq);
    out
}

pub fn inspect_snapshot(
    store: &StorageState,
    state: &VolumeState,
    name: &str,
) -> RafsResult<SnapshotInspect> {
    let rec = state
        .snapshots
        .get(name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{name}' not found")))?;
    let mut snap_extents = AHashMap::new();
    collect_tree_extents_fast(&rec.tree.root, &mut snap_extents);

    let mut logical_bytes = 0u64;
    let mut file_blocks = 0usize;
    let mut full_exclusive_bytes = 0u64;
    for (eid, cnt) in &snap_extents {
        file_blocks += *cnt as usize;
        if let Some(ext) = store.extents.get(eid) {
            logical_bytes += ext.payload_len as u64 * cnt;
            if ext.refcount == *cnt {
                full_exclusive_bytes += ext.payload_len as u64;
            }
        }
    }
    let exclusive_bytes = if rec.overlay_base_snap.is_some() {
        crate::branch_accounting::compute_overlay_exclusive_bytes(store, &rec.own_extents)
    } else {
        full_exclusive_bytes
    };
    Ok(SnapshotInspect {
        meta: rec.meta.clone(),
        file_blocks,
        unique_extents: snap_extents.len(),
        logical_bytes,
        exclusive_bytes,
    })
}

pub fn snapshot_at_time(state: &VolumeState, target_ts_ms: u64) -> RafsResult<SnapshotMeta> {
    let mut candidates: Vec<&SnapshotMeta> = state
        .snapshots
        .values()
        .map(|r| &r.meta)
        .filter(|m| m.created_at_ms <= target_ts_ms)
        .collect();
    candidates.sort_by_key(|m| (m.created_at_ms, m.snapshot_seq));
    candidates
        .last()
        .map(|m| (*m).clone())
        .ok_or_else(|| {
            RafsError::NotFound(format!(
                "no snapshot exists at or before timestamp {target_ts_ms}"
            ))
        })
}

pub fn snapshot_at_seq(state: &VolumeState, seq: SnapSeq) -> RafsResult<SnapshotMeta> {
    state
        .snapshots
        .values()
        .find(|r| r.meta.snapshot_seq == seq)
        .map(|r| r.meta.clone())
        .ok_or_else(|| RafsError::NotFound(format!("snapshot seq {seq} not found")))
}

pub fn set_snapshot_pin(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    pinned: bool,
) -> RafsResult<SnapshotMeta> {
    ensure_writable(store, state)?;
    let rec = state
        .snapshots
        .get_mut(name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{name}' not found")))?;
    rec.meta.pinned = pinned;
    let out = rec.meta.clone();
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::SetSnapshotPin { name: name.to_string(), pinned },
        updated_at_ms: now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(out)
}

pub(crate) fn materialize_overlay_dependents(
    store: &mut StorageState,
    state: &mut VolumeState,
    base_snap_name: &str,
) -> RafsResult<()> {
    for br in state.branches.values_mut() {
        if br.overlay_base_snap.as_deref() == Some(base_snap_name) {
            materialize_overlay_into_full(store, &br.tree, &mut br.own_extents)?;
            br.overlay_base_snap = None;
            br.usage_cache = None;
        }
    }
    for (sn_name, sn) in state.snapshots.iter_mut() {
        if sn_name != base_snap_name && sn.overlay_base_snap.as_deref() == Some(base_snap_name) {
            materialize_overlay_into_full(store, &sn.tree, &mut sn.own_extents)?;
            sn.overlay_base_snap = None;
        }
    }
    Ok(())
}

pub(crate) fn delete_snapshot_core(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    force_unpin: bool,
    emit_audit: bool,
) -> RafsResult<SnapshotMeta> {
    ensure_writable(store, state)?;
    let rec = state
        .snapshots
        .get(name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{name}' not found")))?;
    if rec.meta.pinned && !force_unpin {
        return Err(RafsError::Pinned(format!(
            "snapshot '{name}' is pinned; unpin before delete"
        )));
    }
    let protected_seqs = active_ancestor_snapshot_seqs(state);
    if protected_seqs.contains(&rec.meta.snapshot_seq) && !force_unpin {
        return Err(RafsError::Busy(format!(
            "snapshot '{name}' (seq={}) is referenced as active branch ancestor",
            rec.meta.snapshot_seq
        )));
    }
    // R3-BUG-01: Materialize all overlay dependents BEFORE freeing base snapshot extents!
    materialize_overlay_dependents(store, state, name)?;
    let removed = state.snapshots.remove(name).unwrap();
    if removed.overlay_base_snap.is_some() {
        release_own_extent_map(store, &removed.own_extents)?;
    } else {
        release_tree_extents(store, &removed.tree)?;
    }
    // R3-BUG-06: Remove stale checkpoint metadata pointing to deleted snapshot
    state.checkpoints.retain(|c| c.snapshot_name != name);
    invalidate_all_branch_caches(state);
    if emit_audit {
        push_audit(
            state,
            &removed.meta.source_branch,
            None,
            AuditOp::SnapshotDelete,
            None,
            Some(removed.meta.root_hash.clone()),
            None,
            format!("deleted snapshot '{}'", removed.meta.name),
        );
    }
    Ok(removed.meta)
}

pub fn delete_snapshot_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    force_unpin: bool,
) -> RafsResult<SnapshotMeta> {
    delete_snapshot_core(store, state, name, force_unpin, true)
}

pub fn delete_snapshot(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    force_unpin: bool,
) -> RafsResult<SnapshotMeta> {
    let meta = delete_snapshot_in_mem(store, state, name, force_unpin)?;
    let audit = state.audit_log.last().cloned();
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::DeleteSnapshot { name: name.to_string(), force_unpin },
        updated_at_ms: now_ms(),
        content_seq: state.content_seq,
        audit,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn read_snapshot_file(
    store: &StorageState,
    state: &VolumeState,
    snapshot_name: &str,
    path: &str,
) -> RafsResult<Vec<u8>> {
    let rec = state
        .snapshots
        .get(snapshot_name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{snapshot_name}' not found")))?;
    read_file_all(&rec.tree, store, path)
}

pub fn stat_snapshot_path(
    state: &VolumeState,
    snapshot_name: &str,
    path: &str,
) -> RafsResult<StatInfo> {
    let rec = state
        .snapshots
        .get(snapshot_name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{snapshot_name}' not found")))?;
    stat_path(&rec.tree, path)
}

pub fn readdir_snapshot(
    state: &VolumeState,
    snapshot_name: &str,
    path: &str,
) -> RafsResult<Vec<DirEntryInfo>> {
    let rec = state
        .snapshots
        .get(snapshot_name)
        .ok_or_else(|| RafsError::NotFound(format!("snapshot '{snapshot_name}' not found")))?;
    readdir_entries(&rec.tree, path)
}
