use crate::diff::{diff_refs, TreeDiff};
use crate::rollback::{rollback_branch_to_snapshot_in_mem_detailed, RollbackReport};
use crate::snapshot::{create_snapshot_in_mem, SnapshotCreateOpts};
use crate::state::{append_wal_mutation, ensure_writable, push_audit, MetaPolicyOp, VolumeState, WalMutation};
use rafs_core::{now_ms, AuditOp, CheckpointMeta, RafsError, RafsResult};
use rafs_storage::StorageState;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct CheckpointRequest {
    pub branch: String,
    pub agent_id: String,
    pub task_id: String,
    pub step: u64,
    pub tool_name: String,
    pub reason: String,
    pub pinned: bool,
}

pub fn create_step_checkpoint(
    store: &mut StorageState,
    state: &mut VolumeState,
    req: CheckpointRequest,
) -> RafsResult<CheckpointMeta> {
    ensure_writable(store, state)?;
    if !state.branches.contains_key(&req.branch) {
        return Err(RafsError::NotFound(format!(
            "branch '{}' not found for checkpoint",
            req.branch
        )));
    }
    let seq = state.next_snapshot_seq;
    let snap_name = format!("ckpt-{}-s{}-{}", req.branch, req.step, seq);
    let ckpt_id = format!("ck-{seq:06}");
    let labels = BTreeMap::from([
        ("checkpoint_id".into(), ckpt_id.clone()),
        ("agent_id".into(), req.agent_id.clone()),
        ("task_id".into(), req.task_id.clone()),
        ("step".into(), req.step.to_string()),
        ("tool_name".into(), req.tool_name.clone()),
    ]);
    let (snap, snap_audit) = create_snapshot_in_mem(
        store,
        state,
        &req.branch,
        &snap_name,
        SnapshotCreateOpts {
            pinned: req.pinned,
            is_safety_snapshot: false,
            application_consistent: true,
            labels,
            agent_id: Some(req.agent_id.clone()),
        },
    )?;

    let meta = CheckpointMeta {
        id: ckpt_id,
        snapshot_name: snap.name.clone(),
        branch: req.branch.clone(),
        agent_id: req.agent_id.clone(),
        task_id: req.task_id,
        step: req.step,
        tool_name: req.tool_name,
        reason: req.reason,
        created_at_ms: now_ms(),
        tree_hash: snap.root_hash.clone(),
    };
    state.checkpoints.push(meta.clone());
    let ckpt_audit = push_audit(
        state,
        &req.branch,
        Some(req.agent_id),
        AuditOp::CheckpointCreate,
        None,
        None,
        Some(meta.tree_hash.clone()),
        format!(
            "checkpoint '{}' step={} tool='{}' reason='{}'",
            meta.id, meta.step, meta.tool_name, meta.reason
        ),
    );
    let wal_mut = WalMutation::CreateCheckpoint {
        meta: meta.clone(),
        snap_meta: snap,
        source_branch: req.branch,
        snap_audit: Some(snap_audit),
        ckpt_audit: Some(ckpt_audit),
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn list_checkpoints(
    state: &VolumeState,
    branch: Option<&str>,
    agent_id: Option<&str>,
    task_id: Option<&str>,
) -> Vec<CheckpointMeta> {
    state
        .checkpoints
        .iter()
        .filter(|c| branch.map(|b| c.branch == b).unwrap_or(true))
        .filter(|c| agent_id.map(|a| c.agent_id == a).unwrap_or(true))
        .filter(|c| task_id.map(|t| c.task_id == t).unwrap_or(true))
        .cloned()
        .collect()
}

pub fn find_checkpoint<'a>(state: &'a VolumeState, id_or_snap: &str) -> RafsResult<&'a CheckpointMeta> {
    state
        .checkpoints
        .iter()
        .find(|c| c.id == id_or_snap || c.snapshot_name == id_or_snap)
        .ok_or_else(|| RafsError::NotFound(format!("checkpoint '{id_or_snap}' not found")))
}

pub fn restore_step_checkpoint(
    store: &mut StorageState,
    state: &mut VolumeState,
    ckpt_id: &str,
    agent_id: Option<String>,
) -> RafsResult<RollbackReport> {
    let ckpt = find_checkpoint(state, ckpt_id)?.clone();
    let (report, safety_snap_meta, safety_audit, rollback_audit) =
        rollback_branch_to_snapshot_in_mem_detailed(
            store,
            state,
            &ckpt.branch,
            &ckpt.snapshot_name,
            agent_id.clone(),
        )?;
    let restore_audit = push_audit(
        state,
        &ckpt.branch,
        agent_id,
        AuditOp::CheckpointRestore,
        None,
        Some(report.old_root_hash.clone()),
        Some(report.new_root_hash.clone()),
        format!("restored branch '{}' to checkpoint '{}'", ckpt.branch, ckpt.id),
    );
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::RollbackBranch {
            branch: ckpt.branch,
            target_snapshot: ckpt.snapshot_name,
            safety_snap_name: report.safety_snapshot.clone(),
            safety_snap_meta,
            safety_audit,
            rollback_audit,
            restore_audit: Some(restore_audit.clone()),
        },
        updated_at_ms: restore_audit.ts_ms,
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(report)
}

pub fn changed_since_checkpoint(
    state: &VolumeState,
    branch: &str,
    ckpt_id: &str,
) -> RafsResult<TreeDiff> {
    let ckpt = find_checkpoint(state, ckpt_id)?;
    diff_refs(state, &ckpt.snapshot_name, branch)
}
