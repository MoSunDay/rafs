use crate::cli::{BranchCmd, CheckpointCmd, MergeStrategyArg, SnapshotCmd};
use crate::cmd_core::emit_output;
use rafs_core::{
    BranchMeta, CheckpointMeta, MergeStrategy, QuotaPolicy, RafsError, RafsResult, RetentionPolicy,
    SnapshotMeta,
};
use rafs_engine::{
    try_fast_create_checkpoint, try_fast_create_snapshot, try_fast_delete_branch,
    try_fast_fork_branch, try_fast_fork_branch_batch, try_fast_reset_branch,
    try_fast_apply_retention_v2, try_fast_delete_snapshot, try_fast_merge_branches, try_fast_promote_branch, try_fast_set_snapshot_pin,
    apply_retention, changed_since_checkpoint_fast, create_snapshot, create_step_checkpoint,
    delete_branch, delete_snapshot, diff_refs_fast, filter_audit_events, fork_branch,
    fork_branch_batch, inspect_branch_fast, inspect_snapshot_fast, merge_branches, open_volume_handle,
    open_volume_summary_meta_readonly,
    promote_branch, reset_branch,
    restore_step_checkpoint, rollback_branch_to_snapshot, set_snapshot_pin, AuditFilter,
    BranchForkOpts, CheckpointRequest, SnapshotCreateOpts, VolumeInner,
};
use std::path::Path;

pub fn run_snapshot(volume: &Path, action: SnapshotCmd, as_json: bool) -> RafsResult<()> {
    match action {
        SnapshotCmd::List => {
            let sum = open_volume_summary_meta_readonly(volume)?;
            let mut out: Vec<SnapshotMeta> = sum.snapshots.into_values().collect();
            out.sort_by_key(|m| m.snapshot_seq);
            emit_output(&out, as_json)
        }
        SnapshotCmd::At { ts_ms, seq } => {
            let sum = open_volume_summary_meta_readonly(volume)?;
            let meta = match (ts_ms, seq) {
                (Some(t), _) => {
                    let mut cands: Vec<SnapshotMeta> = sum
                        .snapshots
                        .into_values()
                        .filter(|m| m.created_at_ms <= t)
                        .collect();
                    cands.sort_by_key(|m| (m.created_at_ms, m.snapshot_seq));
                    cands.pop().ok_or_else(|| {
                        RafsError::NotFound(format!("no snapshot exists at or before timestamp {t}"))
                    })?
                }
                (None, Some(s)) => sum
                    .snapshots
                    .into_values()
                    .find(|m| m.snapshot_seq == s)
                    .ok_or_else(|| RafsError::NotFound(format!("snapshot seq {s} not found")))?,
                (None, None) => {
                    return Err(RafsError::InvalidArgument(
                        "specify --ts-ms or --seq".into(),
                    ))
                }
            };
            emit_output(&meta, as_json)
        }
        SnapshotCmd::Inspect { name } => {
            emit_output(&inspect_snapshot_fast(volume, &name)?, as_json)
        }
        SnapshotCmd::Create { name, branch, pin, agent } => {
            let opts = SnapshotCreateOpts {
                pinned: pin,
                agent_id: agent,
                ..Default::default()
            };
            if let Some(meta) = try_fast_create_snapshot(volume, &branch, &name, opts.clone())? {
                return emit_output(&meta, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let meta = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                create_snapshot(store, state, &branch, &name, opts)?
            };
            emit_output(&meta, as_json)
        }
        SnapshotCmd::Pin { name } => {
            if let Some(m) = try_fast_set_snapshot_pin(volume, &name, true)? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                set_snapshot_pin(store, state, &name, true)?
            };
            emit_output(&m, as_json)
        }
        SnapshotCmd::Unpin { name } => {
            if let Some(m) = try_fast_set_snapshot_pin(volume, &name, false)? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                set_snapshot_pin(store, state, &name, false)?
            };
            emit_output(&m, as_json)
        }
        SnapshotCmd::Delete { name, force } => {
            if let Some(m) = try_fast_delete_snapshot(volume, &name, force)? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                delete_snapshot(store, state, &name, force)?
            };
            emit_output(&m, as_json)
        }
        SnapshotCmd::Retention { keep_last, max_age_secs } => {
            let policy = RetentionPolicy {
                keep_last_n: keep_last,
                max_age_secs,
            };
            if let Some(rep) = try_fast_apply_retention_v2(volume, &policy, None)? {
                return emit_output(&rep, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let rep = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                apply_retention(store, state, &policy, None)?
            };
            emit_output(&rep, as_json)
        }
    }
}

pub fn run_branch(volume: &Path, action: BranchCmd, as_json: bool) -> RafsResult<()> {
    match action {
        BranchCmd::List => {
            let sum = open_volume_summary_meta_readonly(volume)?;
            let list: Vec<BranchMeta> = sum.branches.into_values().collect();
            emit_output(&list, as_json)
        }
        BranchCmd::Inspect { name } => {
            emit_output(&inspect_branch_fast(volume, &name)?, as_json)
        }
        BranchCmd::Fork { source, name, max_bytes, max_inodes, ttl_secs, agent } => {
            let opts = BranchForkOpts {
                quota: QuotaPolicy { max_exclusive_bytes: max_bytes, max_inodes },
                ttl_secs,
                owner: agent.clone(),
                agent_id: agent,
                ..Default::default()
            };
            if let Some(m) = try_fast_fork_branch(volume, &source, &name, opts.clone())? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                fork_branch(store, state, &source, &name, opts)?
            };
            emit_output(&m, as_json)
        }
        BranchCmd::ForkBatch {
            source,
            prefix,
            count,
            width,
            max_bytes,
            max_inodes,
            ttl_secs,
            agent,
        } => {
            let pad = width.unwrap_or_else(|| if count <= 100 { 2 } else { 4 });
            let names: Vec<String> = (0..count).map(|i| format!("{prefix}{i:0pad$}")).collect();
            let opts = BranchForkOpts {
                quota: QuotaPolicy { max_exclusive_bytes: max_bytes, max_inodes },
                ttl_secs,
                owner: agent.clone(),
                agent_id: agent,
                ..Default::default()
            };
            let list = if let Some(fast) = try_fast_fork_branch_batch(volume, &source, &names, opts.clone())? {
                fast
            } else {
                let (vol, _) = open_volume_handle(volume)?;
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                fork_branch_batch(store, state, &source, &names, opts)?
            };
            emit_output(
                &serde_json::json!({
                    "ok": true,
                    "source": source,
                    "count": list.len(),
                    "branches": list.iter().map(|b| &b.name).collect::<Vec<_>>(),
                }),
                as_json,
            )
        }
        BranchCmd::Delete { name, force } => {
            if let Some(m) = try_fast_delete_branch(volume, &name, force)? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                delete_branch(store, state, &name, force)?
            };
            emit_output(&m, as_json)
        }
        BranchCmd::Reset { name } => {
            if let Some(m) = try_fast_reset_branch(volume, &name)? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                reset_branch(store, state, &name)?
            };
            emit_output(&m, as_json)
        }
        BranchCmd::Promote { source, into, agent } => {
            let safety = if let Some(s) = try_fast_promote_branch(volume, &source, &into, agent.clone())? {
                s
            } else {
                let (vol, _) = open_volume_handle(volume)?;
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                promote_branch(store, state, &source, &into, agent)?
            };
            emit_output(
                &serde_json::json!({ "ok": true, "source": source, "into": into, "safety_snapshot": safety }),
                as_json,
            )
        }
    }
}

pub fn run_diff(volume: &Path, from_ref: &str, to_ref: &str, as_json: bool) -> RafsResult<()> {
    let d = diff_refs_fast(volume, from_ref, to_ref)?;
    emit_output(&d, as_json)
}

pub fn run_merge(
    volume: &Path,
    source: &str,
    into: &str,
    strategy: MergeStrategyArg,
    agent: Option<String>,
    as_json: bool,
) -> RafsResult<bool> {
    let strat = match strategy {
        MergeStrategyArg::Abort => MergeStrategy::Abort,
        MergeStrategyArg::Ours => MergeStrategy::Ours,
        MergeStrategyArg::Theirs => MergeStrategy::Theirs,
    };
    let rep = if let Some(r) = try_fast_merge_branches(volume, source, into, strat, agent.clone())? {
        r
    } else {
        let (vol, _) = open_volume_handle(volume)?;
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        merge_branches(store, state, source, into, strat, agent)?
    };
    emit_output(&rep, as_json)?;
    Ok(rep.committed)
}

pub fn run_rollback(
    volume: &Path,
    target: &str,
    branch: &str,
    agent: Option<String>,
    as_json: bool,
) -> RafsResult<()> {
    let (vol, _) = open_volume_handle(volume)?;
    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rollback_branch_to_snapshot(store, state, branch, target, agent)?
    };
    emit_output(&rep, as_json)
}

pub fn run_checkpoint(volume: &Path, action: CheckpointCmd, as_json: bool) -> RafsResult<()> {
    match action {
        CheckpointCmd::List { branch, agent, task } => {
            let sum = open_volume_summary_meta_readonly(volume)?;
            let list: Vec<CheckpointMeta> = sum
                .checkpoints
                .into_iter()
                .filter(|c| branch.as_deref().map(|b| c.branch == b).unwrap_or(true))
                .filter(|c| agent.as_deref().map(|a| c.agent_id == a).unwrap_or(true))
                .filter(|c| task.as_deref().map(|t| c.task_id == t).unwrap_or(true))
                .collect();
            emit_output(&list, as_json)
        }
        CheckpointCmd::ChangedSince { branch, id } => {
            let d = changed_since_checkpoint_fast(volume, &branch, &id)?;
            emit_output(&d, as_json)
        }
        CheckpointCmd::Create { branch, agent, task, step, tool, reason, pin } => {
            let req = CheckpointRequest {
                branch,
                agent_id: agent,
                task_id: task,
                step,
                tool_name: tool,
                reason,
                pinned: pin,
            };
            if let Some(meta) = try_fast_create_checkpoint(volume, &req)? {
                return emit_output(&meta, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let meta = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                create_step_checkpoint(store, state, req)?
            };
            emit_output(&meta, as_json)
        }
        CheckpointCmd::Restore { id, agent } => {
            let (vol, _) = open_volume_handle(volume)?;
            let rep = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                restore_step_checkpoint(store, state, &id, agent)?
            };
            emit_output(&rep, as_json)
        }
    }
}

pub fn run_log(
    volume: &Path,
    branch: Option<String>,
    agent: Option<String>,
    path_prefix: Option<String>,
    limit: usize,
    as_json: bool,
) -> RafsResult<()> {
    let sum = open_volume_summary_meta_readonly(volume)?;
    let events = filter_audit_events(
        &sum.audit_log,
        &AuditFilter {
            branch,
            agent_id: agent,
            path_prefix,
            op: None,
            since_seq: None,
            limit: Some(limit),
        },
    );
    emit_output(&events, as_json)
}
