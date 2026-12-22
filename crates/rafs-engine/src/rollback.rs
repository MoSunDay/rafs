use crate::branch::inherit_snapshot_overlay;
use crate::branch_accounting::release_own_extent_map;
use crate::snapshot::{create_snapshot_in_mem, SnapshotCreateOpts};
use crate::state::{
    append_wal_mutation, ensure_writable, invalidate_all_branch_caches, push_audit,
    release_tree_extents, MetaPolicyOp, SnapshotRecord, VolumeState, WalMutation,
};
use crate::tree::{collect_tree_extents_fast, count_tree_inodes, inc_node_refs};
use rafs_core::{now_ms, AuditEvent, AuditOp, RafsError, RafsResult, SnapshotMeta};
use rafs_storage::{ExtentRecord, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReport {
    pub branch: String,
    pub target_snapshot: String,
    pub safety_snapshot: String,
    pub old_root_hash: String,
    pub new_root_hash: String,
    pub verified_extents: usize,
}

fn preflight_verify_snapshot(
    store: &StorageState,
    state: &VolumeState,
    snapshot_name: &str,
) -> RafsResult<ahash::AHashMap<rafs_core::ExtentId, u64>> {
    let snap = state
        .snapshots
        .get(snapshot_name)
        .ok_or_else(|| RafsError::NotFound(format!("rollback target '{snapshot_name}' not found")))?;
    let mut extents = ahash::AHashMap::new();
    collect_tree_extents_fast(&snap.tree.root, &mut extents);
    let mut records: Vec<&ExtentRecord> = Vec::with_capacity(extents.len());
    for &eid in extents.keys() {
        let rec = store
            .extents
            .get(&eid)
            .ok_or_else(|| RafsError::NotFound(format!("extent {eid} not found")))?;
        records.push(rec);
    }
    let bad = crate::fsck::verify_extents_coalesced_parallel(&store.file, &records);
    if let Some((eid, err)) = bad.into_iter().next() {
        return Err(RafsError::Corruption(format!("rollback preflight extent {eid} corrupt: {err}")));
    }
    Ok(extents)
}

fn apply_branch_swap_to_snapshot(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch_name: &str,
    target_snapshot: &str,
    target_extents_opt: Option<&ahash::AHashMap<rafs_core::ExtentId, u64>>,
    ts: u64,
) -> RafsResult<(String, String)> {
    let target_snap = state
        .snapshots
        .get(target_snapshot)
        .cloned()
        .ok_or_else(|| RafsError::NotFound(format!("rollback target '{target_snapshot}' not found")))?;
    let old_br = state
        .branches
        .get(branch_name)
        .cloned()
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch_name}' not found")))?;
    let old_root_hash = old_br.tree.root.tree_hash.clone();
    let new_root_hash = target_snap.tree.root.tree_hash.clone();

    if branch_name == "main" {
        if old_br.overlay_base_snap.is_some() {
            let owned_map;
            let extents_ref = match target_extents_opt {
                Some(m) => m,
                None => {
                    let mut m = ahash::AHashMap::new();
                    collect_tree_extents_fast(&target_snap.tree.root, &mut m);
                    owned_map = m;
                    &owned_map
                }
            };
            let pairs: Vec<(rafs_core::ExtentId, u64)> = extents_ref.iter().map(|(&eid, &cnt)| (eid, cnt)).collect();
            rafs_storage::inc_refs_batch(store, &pairs)?;
            release_own_extent_map(store, &old_br.own_extents)?;
        } else {
            crate::tree::apply_tree_ref_delta(store, &old_br.tree.root, &target_snap.tree.root)?;
        }
        if let Some(br) = state.branches.get_mut(branch_name) {
            br.tree = target_snap.tree;
            br.overlay_base_snap = None;
            br.own_extents.clear();
            br.usage_cache = None;
            br.meta.updated_at_ms = ts;
        }
    } else {
        let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, target_snapshot)?;
        if let Some(br) = state.branches.get_mut(branch_name) {
            br.tree = target_snap.tree;
            br.overlay_base_snap = ov_base;
            br.own_extents = ov_own;
            br.meta.base_snapshot_seq = target_snap.meta.snapshot_seq;
            if !br.ancestor_snapshots.contains(&target_snap.meta.snapshot_seq) {
                br.ancestor_snapshots.push(target_snap.meta.snapshot_seq);
            }
            br.usage_cache = None;
            br.meta.updated_at_ms = ts;
        }
        if old_br.overlay_base_snap.is_some() {
            release_own_extent_map(store, &old_br.own_extents)?;
        } else {
            release_tree_extents(store, &old_br.tree)?;
        }
    }
    invalidate_all_branch_caches(state);
    Ok((old_root_hash, new_root_hash))
}

pub(crate) fn rollback_branch_to_snapshot_in_mem_detailed(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch_name: &str,
    target_snapshot: &str,
    agent_id: Option<String>,
) -> RafsResult<(RollbackReport, SnapshotMeta, AuditEvent, AuditEvent)> {
    ensure_writable(store, state)?;
    if !state.branches.contains_key(branch_name) {
        return Err(RafsError::NotFound(format!("branch '{branch_name}' not found")));
    }
    let target_extents = preflight_verify_snapshot(store, state, target_snapshot)?;
    let verified_extents = target_extents.len();

    let safety_name = format!("safety-rb-{}-{}", branch_name, state.next_snapshot_seq);
    let (safety_meta, safety_audit) = create_snapshot_in_mem(
        store,
        state,
        branch_name,
        &safety_name,
        SnapshotCreateOpts {
            pinned: true,
            is_safety_snapshot: true,
            application_consistent: false,
            labels: BTreeMap::from([
                ("purpose".into(), "pre-rollback-safety".into()),
                ("target_snapshot".into(), target_snapshot.into()),
            ]),
            agent_id: agent_id.clone(),
        },
    )?;

    let ts = now_ms();
    let (old_root_hash, new_root_hash) = apply_branch_swap_to_snapshot(
        store,
        state,
        branch_name,
        target_snapshot,
        Some(&target_extents),
        ts,
    )?;
    state.content_seq = state.content_seq.saturating_add(1);

    let rollback_audit = push_audit(
        state,
        branch_name,
        agent_id,
        AuditOp::Rollback,
        None,
        Some(old_root_hash.clone()),
        Some(new_root_hash.clone()),
        format!(
            "rolled back branch '{branch_name}' to snapshot '{target_snapshot}' (safety='{safety_name}')"
        ),
    );
    let report = RollbackReport {
        branch: branch_name.to_string(),
        target_snapshot: target_snapshot.to_string(),
        safety_snapshot: safety_meta.name.clone(),
        old_root_hash,
        new_root_hash,
        verified_extents,
    };
    Ok((report, safety_meta, safety_audit, rollback_audit))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_rollback_branch_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch_name: &str,
    target_snapshot: &str,
    safety_snap_name: String,
    safety_snap_meta: SnapshotMeta,
    safety_audit: AuditEvent,
    rollback_audit: AuditEvent,
    restore_audit: Option<AuditEvent>,
    updated_at_ms: u64,
) -> RafsResult<()> {
    let br = state
        .branches
        .get(branch_name)
        .cloned()
        .ok_or_else(|| RafsError::NotFound(format!("wal replay rollback branch '{branch_name}' not found")))?;
    let ino_cnt = br
        .usage_cache
        .as_ref()
        .map(|c| c.inode_count)
        .unwrap_or_else(|| count_tree_inodes(&br.tree.root));
    if br.overlay_base_snap.is_some() {
        crate::branch_accounting::inc_own_extent_map(store, &br.own_extents)?;
    } else {
        inc_node_refs(store, &br.tree.root)?;
    }
    state.next_snapshot_seq = state.next_snapshot_seq.max(safety_snap_meta.snapshot_seq + 1);
    state.snapshots.insert(
        safety_snap_name,
        SnapshotRecord {
            meta: safety_snap_meta,
            tree: br.tree,
            overlay_base_snap: br.overlay_base_snap,
            own_extents: br.own_extents,
            cached_inode_count: ino_cnt,
        },
    );
    let _ = apply_branch_swap_to_snapshot(store, state, branch_name, target_snapshot, None, updated_at_ms)?;
    for ev in [Some(safety_audit), Some(rollback_audit), restore_audit].into_iter().flatten() {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

pub fn rollback_branch_to_snapshot(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch_name: &str,
    target_snapshot: &str,
    agent_id: Option<String>,
) -> RafsResult<RollbackReport> {
    let (report, safety_snap_meta, safety_audit, rollback_audit) =
        rollback_branch_to_snapshot_in_mem_detailed(store, state, branch_name, target_snapshot, agent_id)?;
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::RollbackBranch {
            branch: branch_name.to_string(),
            target_snapshot: target_snapshot.to_string(),
            safety_snap_name: report.safety_snapshot.clone(),
            safety_snap_meta,
            safety_audit,
            rollback_audit: rollback_audit.clone(),
            restore_audit: None,
        },
        updated_at_ms: rollback_audit.ts_ms,
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(report)
}

pub fn rollback_volume_offline(
    store: &mut StorageState,
    state: &mut VolumeState,
    target_snapshot: &str,
) -> RafsResult<RollbackReport> {
    rollback_branch_to_snapshot(store, state, "main", target_snapshot, None)
}
