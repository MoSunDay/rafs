use crate::branch::BranchForkOpts;
use crate::fast_wal_cli::{commit_fast_wal, commit_fast_wal_frames, load_fast_wal_ctx, plan_branch_auto_base_snap};
use crate::guardrail::canonical_pattern;
use crate::state::{MetaPolicyOp, WalMutation};
use glob::Pattern;
use rafs_core::{
    now_ms, validate_ref_name, AuditEvent, AuditOp, BranchLease, BranchMeta, GuardRule,
    QuotaPolicy, RafsResult, SnapshotMeta,
};
use std::collections::BTreeSet;
use std::path::Path;

pub fn try_fast_set_snapshot_pin(
    path: &Path,
    name: &str,
    pinned: bool,
) -> RafsResult<Option<SnapshotMeta>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some((sn, _)) = ctx.tail.snapshots.get(name) else {
        return Ok(None);
    };
    let mut out = sn.clone();
    out.pinned = pinned;
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetSnapshotPin { name: name.to_string(), pinned },
        updated_at_ms: now_ms(),
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? { Ok(Some(out)) } else { Ok(None) }
}

pub fn try_fast_add_guardrail(path: &Path, rule: GuardRule) -> RafsResult<Option<GuardRule>> {
    if rule.id.is_empty() || rule.pattern.is_empty() {
        return Ok(None);
    }
    if Pattern::new(&canonical_pattern(&rule.pattern)).is_err() {
        return Ok(None);
    }
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::AddGuardrail { rule: rule.clone() },
        updated_at_ms: now_ms(),
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? { Ok(Some(rule)) } else { Ok(None) }
}

pub fn try_fast_remove_guardrail(path: &Path, rule_id: &str) -> RafsResult<Option<GuardRule>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(removed) = ctx.tail.guardrails.iter().find(|r| r.id == rule_id).cloned() else {
        return Ok(None);
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::RemoveGuardrail { rule_id: rule_id.to_string() },
        updated_at_ms: now_ms(),
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? { Ok(Some(removed)) } else { Ok(None) }
}

pub fn try_fast_set_branch_quota(
    path: &Path,
    branch: &str,
    policy: QuotaPolicy,
) -> RafsResult<Option<BranchMeta>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(br) = ctx.tail.branches.get(branch) else {
        return Ok(None);
    };
    let mut meta = br.meta.clone();
    meta.quota = policy.clone();
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchQuota { branch: branch.to_string(), policy },
        updated_at_ms: now_ms(),
        content_seq: ctx.tail.content_seq,
        audit: None,
    };
    if commit_fast_wal(&ctx, &wal_mut)? { Ok(Some(meta)) } else { Ok(None) }
}

pub fn try_fast_reset_branch(path: &Path, name: &str) -> RafsResult<Option<BranchMeta>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(br) = ctx.tail.branches.get(name) else {
        return Ok(None);
    };
    let base_seq = br.meta.base_snapshot_seq;
    if base_seq == 0 {
        return Ok(None);
    }
    let old_hash = match br.root_hash.clone() {
        Some(h) => h,
        None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, name)? {
            Some(h) => h,
            None => return Ok(None),
        },
    };
    let Some((base_snap_meta, _)) = ctx.tail.snapshots.values().find(|(s, _)| s.snapshot_seq == base_seq) else {
        return Ok(None);
    };
    let ts = now_ms();
    let mut meta = br.meta.clone();
    meta.updated_at_ms = ts;
    let next_cseq = ctx.tail.content_seq.saturating_add(1);
    let audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: ts,
        branch: name.to_string(),
        agent_id: None,
        op: AuditOp::BranchReset,
        path: None,
        old_hash: Some(old_hash),
        new_hash: Some(base_snap_meta.root_hash.clone()),
        detail: format!("reset branch '{name}' to base_snap_seq={base_seq}"),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::ResetBranch {
            name: name.to_string(),
            base_snap_name: base_snap_meta.name.clone(),
        },
        updated_at_ms: ts,
        content_seq: next_cseq,
        audit: Some(audit),
    };
    if commit_fast_wal(&ctx, &wal_mut)? { Ok(Some(meta)) } else { Ok(None) }
}

pub fn try_fast_delete_branch(
    path: &Path,
    name: &str,
    force: bool,
) -> RafsResult<Option<BranchMeta>> {
    if name == "main" {
        return Ok(None);
    }
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(br) = ctx.tail.branches.get(name) else {
        return Ok(None);
    };
    if br.meta.pinned && !force {
        return Ok(None);
    }
    let old_hash = match br.root_hash.clone() {
        Some(h) => h,
        None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, name)? {
            Some(h) => h,
            None => return Ok(None),
        },
    };
    let audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: now_ms(),
        branch: name.to_string(),
        agent_id: None,
        op: AuditOp::BranchDelete,
        path: None,
        old_hash: Some(old_hash),
        new_hash: None,
        detail: format!("deleted branch '{name}'"),
    };
    let wal_mut = WalMutation::DeleteBranch {
        name: name.to_string(),
        audit: Some(audit),
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(br.meta.clone()))
    } else {
        Ok(None)
    }
}

pub fn try_fast_fork_branch_batch(
    path: &Path,
    source_ref: &str,
    names: &[String],
    opts: BranchForkOpts,
) -> RafsResult<Option<Vec<BranchMeta>>> {
    if names.is_empty() {
        return Ok(None);
    }
    let mut seen = BTreeSet::new();
    for name in names {
        if validate_ref_name(name).is_err() || !seen.insert(name.as_str()) {
            return Ok(None);
        }
    }
    let Some(mut ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    for name in names {
        if ctx.tail.branches.contains_key(name) || ctx.tail.snapshots.contains_key(name) {
            return Ok(None);
        }
    }
    let ts = now_ms();
    let mut frames: Vec<WalMutation> = Vec::with_capacity(2);
    let mut audit_seq = ctx.tail.next_audit_seq;
    let (parent_branch, base_snap_seq, ancestors, effective_source, base_tree_hash) =
        if let Some((sn, _)) = ctx.tail.snapshots.get(source_ref) {
            let mut anc: Vec<_> = ctx
                .tail
                .branches
                .get(&sn.source_branch)
                .map(|b| b.ancestor_snapshots.iter().copied().filter(|&s| s < sn.snapshot_seq).collect())
                .unwrap_or_default();
            anc.push(sn.snapshot_seq);
            (
                Some(sn.source_branch.clone()),
                sn.snapshot_seq,
                anc,
                source_ref.to_string(),
                sn.root_hash.clone(),
            )
        } else if let Some(br) = ctx.tail.branches.get(source_ref) {
            let br_hash = match br.root_hash.clone() {
                Some(h) => h,
                None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, source_ref)? {
                    Some(h) => h,
                    None => return Ok(None),
                },
            };
            let mut anc = br.ancestor_snapshots.clone();
            let (seq, sname) = if let Some((sn, _)) = ctx
                .tail
                .snapshots
                .values()
                .filter(|(s, _)| s.source_branch == source_ref && s.root_hash == br_hash)
                .max_by_key(|(s, ov_base)| (ov_base.is_none(), s.snapshot_seq))
            {
                (sn.snapshot_seq, sn.name.clone())
            } else {
                let forbidden: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
                let Some((seq, sname, snap_frame)) =
                    plan_branch_auto_base_snap(&ctx, source_ref, &br_hash, ts, &forbidden)
                else {
                    return Ok(None);
                };
                frames.push(snap_frame);
                audit_seq = audit_seq.saturating_add(1);
                (seq, sname)
            };
            if !anc.contains(&seq) {
                anc.push(seq);
            }
            (Some(source_ref.to_string()), seq, anc, sname, br_hash.clone())
        } else {
            return Ok(None);
        };
    let mut created = Vec::with_capacity(names.len());
    let mut wal_branches = Vec::with_capacity(names.len());
    for name in names {
        let lease = opts.ttl_secs.map(|ttl| BranchLease {
            expires_at_ms: ts.saturating_add(ttl.saturating_mul(1000)),
            ttl_secs: ttl,
            owner: opts.owner.clone().unwrap_or_else(|| name.clone()),
        });
        let meta = BranchMeta {
            name: name.clone(),
            parent_branch: parent_branch.clone(),
            base_snapshot_seq: base_snap_seq,
            base_tree_hash: base_tree_hash.clone(),
            created_at_ms: ts,
            updated_at_ms: ts,
            quota: opts.quota.clone(),
            lease,
            pinned: opts.pinned,
            labels: opts.labels.clone(),
        };
        let audit = AuditEvent {
            seq: audit_seq,
            ts_ms: ts,
            branch: name.clone(),
            agent_id: opts.agent_id.clone().or_else(|| Some(name.clone())),
            op: AuditOp::BranchFork,
            path: None,
            old_hash: None,
            new_hash: Some(base_tree_hash.clone()),
            detail: format!("batch forked from '{source_ref}' (overlay base '{effective_source}')"),
        };
        audit_seq = audit_seq.saturating_add(1);
        wal_branches.push((meta.clone(), ancestors.clone(), Some(audit)));
        created.push(meta);
    }
    frames.push(WalMutation::MetaPolicy {
        op: MetaPolicyOp::ForkBranchBatch {
            effective_source,
            branches: wal_branches,
        },
        updated_at_ms: ts,
        content_seq: ctx.tail.content_seq.saturating_add(1),
        audit: None,
    });
    if commit_fast_wal_frames(&mut ctx, &frames)? { Ok(Some(created)) } else { Ok(None) }
}
