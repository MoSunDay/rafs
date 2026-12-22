use crate::fast_wal_cli::{commit_fast_wal, load_fast_wal_ctx};
use crate::state::{MetaPolicyOp, WalMutation};
use rafs_core::{now_ms, AuditEvent, AuditOp, BranchLease, RafsResult, SnapSeq, SnapshotMeta};
use std::collections::BTreeSet;
use std::path::Path;

pub fn try_fast_set_branch_lease(
    path: &Path,
    branch: &str,
    ttl_secs: u64,
    owner: String,
) -> RafsResult<Option<BranchLease>> {
    if branch == "main" {
        return Ok(None);
    }
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    if !ctx.tail.branches.contains_key(branch) {
        return Ok(None);
    }
    let ts = now_ms();
    let lease = BranchLease {
        expires_at_ms: ts.saturating_add(ttl_secs.saturating_mul(1000)),
        ttl_secs,
        owner,
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchLease {
            branch: branch.to_string(),
            lease: Some(lease.clone()),
        },
        updated_at_ms: ts,
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(lease))
    } else {
        Ok(None)
    }
}

pub fn try_fast_renew_branch_lease(
    path: &Path,
    branch: &str,
    ttl_secs: Option<u64>,
) -> RafsResult<Option<BranchLease>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(br) = ctx.tail.branches.get(branch) else {
        return Ok(None);
    };
    let Some(current) = br.meta.lease.as_ref() else {
        return Ok(None);
    };
    let eff_ttl = ttl_secs.unwrap_or(current.ttl_secs);
    let ts = now_ms();
    let renewed = BranchLease {
        expires_at_ms: ts.saturating_add(eff_ttl.saturating_mul(1000)),
        ttl_secs: eff_ttl,
        owner: current.owner.clone(),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchLease {
            branch: branch.to_string(),
            lease: Some(renewed.clone()),
        },
        updated_at_ms: ts,
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(renewed))
    } else {
        Ok(None)
    }
}

pub fn try_fast_delete_snapshot(
    path: &Path,
    name: &str,
    force_unpin: bool,
) -> RafsResult<Option<SnapshotMeta>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some((meta, _)) = ctx.tail.snapshots.get(name) else {
        return Ok(None);
    };
    if meta.pinned && !force_unpin {
        return Ok(None);
    }
    let protected: BTreeSet<SnapSeq> = ctx
        .tail
        .branches
        .values()
        .flat_map(|b| b.ancestor_snapshots.iter().copied())
        .collect();
    if protected.contains(&meta.snapshot_seq) && !force_unpin {
        return Ok(None);
    }
    let ts = now_ms();
    let audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: ts,
        branch: meta.source_branch.clone(),
        agent_id: None,
        op: AuditOp::SnapshotDelete,
        path: None,
        old_hash: Some(meta.root_hash.clone()),
        new_hash: None,
        detail: format!("deleted snapshot '{}'", meta.name),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::DeleteSnapshot {
            name: name.to_string(),
            force_unpin,
        },
        updated_at_ms: ts,
        content_seq: ctx.tail.content_seq,
        audit: Some(audit),
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(meta.clone()))
    } else {
        Ok(None)
    }
}
