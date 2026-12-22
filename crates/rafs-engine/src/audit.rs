use crate::state::VolumeState;
use rafs_core::{AuditEvent, AuditOp};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    pub branch: Option<String>,
    pub agent_id: Option<String>,
    pub path_prefix: Option<String>,
    pub op: Option<AuditOp>,
    pub since_seq: Option<u64>,
    pub limit: Option<usize>,
}

pub fn query_audit_log(state: &VolumeState, filter: &AuditFilter) -> Vec<AuditEvent> {
    filter_audit_events(&state.audit_log, filter)
}

pub fn filter_audit_events(events: &[AuditEvent], filter: &AuditFilter) -> Vec<AuditEvent> {
    let iter = events
        .iter()
        .filter(|e| filter.branch.as_deref().map(|b| e.branch == b).unwrap_or(true))
        .filter(|e| {
            filter
                .agent_id
                .as_deref()
                .map(|a| e.agent_id.as_deref() == Some(a))
                .unwrap_or(true)
        })
        .filter(|e| {
            filter
                .path_prefix
                .as_deref()
                .map(|p| e.path.as_deref().map(|ep| ep.starts_with(p)).unwrap_or(false))
                .unwrap_or(true)
        })
        .filter(|e| filter.op.as_ref().map(|op| &e.op == op).unwrap_or(true))
        .filter(|e| filter.since_seq.map(|s| e.seq >= s).unwrap_or(true));

    let mut out: Vec<AuditEvent> = iter.cloned().collect();
    if let Some(lim) = filter.limit {
        if out.len() > lim {
            let start = out.len() - lim;
            out = out.split_off(start);
        }
    }
    out
}

pub fn audit_summary_by_agent(state: &VolumeState) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for ev in &state.audit_log {
        let key = ev.agent_id.clone().unwrap_or_else(|| "system".to_string());
        *counts.entry(key).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::BranchForkOpts;
    use crate::checkpoint::{
        changed_since_checkpoint, create_step_checkpoint, list_checkpoints,
        restore_step_checkpoint, CheckpointRequest,
    };
    use crate::volume::{create_volume_handle, open_volume_handle, vol_fork_branch, vol_read_file};
    use crate::volume_ops::vol_write_file;
    use tempfile::tempdir;

    #[test]
    fn step_checkpoints_audit_feed_and_hallucination_rollback_persist() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("ckpt.rafs");
        let vol = create_volume_handle(&img, None, true).unwrap();

        vol_write_file(&vol, "main", "/lib.rs", 0, b"pub fn x() -> i32 { 1 }", true, Some("init".into())).unwrap();
        vol_fork_branch(&vol, "main", "agent-7", BranchForkOpts { agent_id: Some("agent-7".into()), ..Default::default() }).unwrap();

        // Step 1: good edit + checkpoint
        vol_write_file(&vol, "agent-7", "/lib.rs", 0, b"pub fn x() -> i32 { 42 }", false, Some("agent-7".into())).unwrap();
        let ck1 = {
            let mut g = vol.write();
            let crate::volume::VolumeInner { store, state, .. } = &mut *g;
            create_step_checkpoint(
                store,
                state,
                CheckpointRequest {
                    branch: "agent-7".into(),
                    agent_id: "agent-7".into(),
                    task_id: "fix-42".into(),
                    step: 1,
                    tool_name: "edit_file".into(),
                    reason: "before running risky refactor".into(),
                    pinned: false,
                },
            )
            .unwrap()
        };

        // Step 2: hallucinated bad edit
        vol_write_file(&vol, "agent-7", "/lib.rs", 0, b"BROKEN SYNTAX {{{", false, Some("agent-7".into())).unwrap();
        vol_write_file(&vol, "agent-7", "/garbage.tmp", 0, b"junk", true, Some("agent-7".into())).unwrap();

        {
            let g = vol.read();
            let d = changed_since_checkpoint(&g.state, "agent-7", &ck1.id).unwrap();
            assert_eq!(d.entries.len(), 2);
            let logs = query_audit_log(&g.state, &AuditFilter { agent_id: Some("agent-7".into()), ..Default::default() });
            assert!(logs.len() >= 4);
            assert!(audit_summary_by_agent(&g.state).get("agent-7").copied().unwrap_or(0) >= 4);
        }

        // Restore back to step 1 checkpoint
        {
            let mut g = vol.write();
            let crate::volume::VolumeInner { store, state, .. } = &mut *g;
            restore_step_checkpoint(store, state, &ck1.id, Some("agent-7".into())).unwrap();
        }
        assert_eq!(vol_read_file(&vol, "agent-7", "/lib.rs").unwrap(), b"pub fn x() -> i32 { 42 }");
        assert!(vol_read_file(&vol, "agent-7", "/garbage.tmp").is_err());

        // Reopen image and confirm checkpoints & audit log persisted
        drop(vol);
        let (vol2, _) = open_volume_handle(&img).unwrap();
        let g2 = vol2.read();
        assert_eq!(list_checkpoints(&g2.state, Some("agent-7"), Some("agent-7"), Some("fix-42")).len(), 1);
        assert!(query_audit_log(&g2.state, &AuditFilter { op: Some(AuditOp::CheckpointRestore), ..Default::default() }).len() == 1);
    }
}
