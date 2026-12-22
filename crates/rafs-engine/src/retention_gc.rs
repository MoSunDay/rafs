use crate::snapshot::{list_snapshots, materialize_overlay_dependents};
use crate::state::{
    active_ancestor_snapshot_seqs, collect_all_reachable_extents, ensure_writable,
    invalidate_all_branch_caches, persist_full_checkpoint, push_audit, VolumeState,
};
use rafs_core::{now_ms, AuditOp, RafsResult, RetentionPolicy};
use rafs_storage::{reclaim_unreferenced, GcReclaimStats, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub kept_snapshots: Vec<String>,
    pub deleted_snapshots: Vec<String>,
    pub protected_pinned_or_ancestor: Vec<String>,
    pub gc: GcReclaimStats,
}

pub fn apply_retention(
    store: &mut StorageState,
    state: &mut VolumeState,
    policy: &RetentionPolicy,
    now_override_ms: Option<u64>,
) -> RafsResult<RetentionReport> {
    ensure_writable(store, state)?;
    let now = now_override_ms.unwrap_or_else(now_ms);
    let ordered = list_snapshots(state);
    let protected_ancestors = active_ancestor_snapshot_seqs(state);

    let mut keep_set: BTreeSet<String> = BTreeSet::new();
    let mut protected_list: Vec<String> = Vec::new();

    for meta in &ordered {
        if meta.pinned || protected_ancestors.contains(&meta.snapshot_seq) {
            keep_set.insert(meta.name.clone());
            protected_list.push(meta.name.clone());
        }
    }

    // Union semantics per plans/004: keep if covered by keep_last_n OR max_age_secs
    if let Some(n) = policy.keep_last_n {
        for meta in ordered.iter().rev().take(n) {
            keep_set.insert(meta.name.clone());
        }
    }
    if let Some(max_age_secs) = policy.max_age_secs {
        let cutoff = now.saturating_sub(max_age_secs.saturating_mul(1000));
        for meta in &ordered {
            if meta.created_at_ms >= cutoff {
                keep_set.insert(meta.name.clone());
            }
        }
    }

    let mut deleted = Vec::new();
    for meta in &ordered {
        if !keep_set.contains(&meta.name) {
            materialize_overlay_dependents(store, state, &meta.name)?;
            if let Some(removed) = state.snapshots.remove(&meta.name) {
                state.checkpoints.retain(|c| c.snapshot_name != meta.name);
                push_audit(
                    state,
                    &removed.meta.source_branch,
                    None,
                    AuditOp::SnapshotDelete,
                    None,
                    Some(removed.meta.root_hash.clone()),
                    None,
                    format!("deleted snapshot '{}' via retention", removed.meta.name),
                );
                deleted.push(meta.name.clone());
            }
        }
    }
    if !deleted.is_empty() {
        invalidate_all_branch_caches(state);
    }

    // Single exact refcount recompute + reclaim + checkpoint for the entire batch!
    let gc = run_gc(store, state)?;
    let kept: Vec<String> = list_snapshots(state).into_iter().map(|m| m.name).collect();
    Ok(RetentionReport {
        kept_snapshots: kept,
        deleted_snapshots: deleted,
        protected_pinned_or_ancestor: protected_list,
        gc,
    })
}

pub fn run_gc(store: &mut StorageState, state: &VolumeState) -> RafsResult<GcReclaimStats> {
    ensure_writable(store, state)?;
    let reachable = collect_all_reachable_extents(state);
    let stats = reclaim_unreferenced(store, &reachable);
    persist_full_checkpoint(store, state)?;
    Ok(stats)
}
