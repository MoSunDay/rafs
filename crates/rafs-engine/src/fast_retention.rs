use crate::fast_wal_cli::{commit_fast_wal_frames, load_fast_wal_ctx};
use crate::retention_gc::RetentionReport;
use crate::state::{MetaPolicyOp, WalMutation};
use rafs_core::{now_ms, AuditEvent, AuditOp, RafsResult, RetentionPolicy, SnapSeq, SnapshotMeta};
use rafs_storage::GcReclaimStats;
use std::collections::BTreeSet;
use std::path::Path;

pub fn try_fast_apply_retention(
    path: &Path,
    policy: &RetentionPolicy,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<RetentionReport>> {
    let Some(mut ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some((live_extents, live_bytes)) = ctx.tail.live_extents else {
        return Ok(None);
    };
    let gc = GcReclaimStats { reclaimed_extents: 0, reclaimed_bytes: 0, live_extents, live_bytes };
    let now = now_override_ms.unwrap_or_else(now_ms);

    let mut ordered: Vec<SnapshotMeta> = ctx
        .tail
        .snapshots
        .values()
        .map(|(m, _)| m.clone())
        .collect();
    ordered.sort_by_key(|m| m.snapshot_seq);

    let protected_ancestors: BTreeSet<SnapSeq> = ctx
        .tail
        .branches
        .values()
        .flat_map(|b| b.ancestor_snapshots.iter().copied())
        .collect();

    let mut keep_set: BTreeSet<String> = BTreeSet::new();
    let mut protected_list: Vec<String> = Vec::new();
    for meta in &ordered {
        if meta.pinned || protected_ancestors.contains(&meta.snapshot_seq) {
            keep_set.insert(meta.name.clone());
            protected_list.push(meta.name.clone());
        }
    }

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

    let mut to_delete: Vec<SnapshotMeta> = Vec::new();
    let mut kept_snapshots: Vec<String> = Vec::new();
    for meta in &ordered {
        if keep_set.contains(&meta.name) {
            kept_snapshots.push(meta.name.clone());
        } else {
            to_delete.push(meta.clone());
        }
    }

    if to_delete.is_empty() {
        return Ok(Some(RetentionReport {
            kept_snapshots,
            deleted_snapshots: Vec::new(),
            protected_pinned_or_ancestor: protected_list,
            gc,
        }));
    }

    // Fast WAL deletion is exact iff every deleted snapshot is an empty-overlay snapshot
    // with zero overlay dependents (releasing 0 extents, so GC would reclaim 0 bytes).
    for meta in &to_delete {
        if !ctx.tail.empty_overlay_snaps.contains(&meta.name) {
            return Ok(None);
        }
        let has_branch_dep = ctx
            .tail
            .branches
            .values()
            .any(|b| b.overlay_base_snap.as_deref() == Some(meta.name.as_str()));
        let has_snap_dep = ctx
            .tail
            .snapshots
            .values()
            .any(|(_, ov)| ov.as_deref() == Some(meta.name.as_str()));
        if has_branch_dep || has_snap_dep {
            return Ok(None);
        }
    }

    let mut audit_seq = ctx.tail.next_audit_seq;
    let mut frames = Vec::with_capacity(to_delete.len());
    let mut deleted_snapshots = Vec::with_capacity(to_delete.len());
    for meta in &to_delete {
        let audit = AuditEvent {
            seq: audit_seq,
            ts_ms: now,
            branch: meta.source_branch.clone(),
            agent_id: None,
            op: AuditOp::SnapshotDelete,
            path: None,
            old_hash: Some(meta.root_hash.clone()),
            new_hash: None,
            detail: format!("deleted snapshot '{}' via retention", meta.name),
        };
        audit_seq = audit_seq.saturating_add(1);
        frames.push(WalMutation::MetaPolicy {
            op: MetaPolicyOp::DeleteSnapshot {
                name: meta.name.clone(),
                force_unpin: false,
            },
            updated_at_ms: now,
            content_seq: ctx.tail.content_seq,
            audit: Some(audit),
        });
        deleted_snapshots.push(meta.name.clone());
    }

    if commit_fast_wal_frames(&mut ctx, &frames)? {
        Ok(Some(RetentionReport {
            kept_snapshots,
            deleted_snapshots,
            protected_pinned_or_ancestor: protected_list,
            gc,
        }))
    } else {
        Ok(None)
    }
}
