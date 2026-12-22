use crate::diff::{diff_trees, DiffKind};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::snapshot::{create_snapshot, create_snapshot_in_mem, SnapshotCreateOpts};
use crate::state::{
    append_wal_mutation, ensure_writable, persist_full_checkpoint, push_audit,
    release_tree_extents, BranchRecord, VolumeState, WalMutation,
};
use crate::branch_accounting::{compute_overlay_exclusive_bytes, inc_own_extent_map, release_own_extent_map, BranchUsageCache};
use crate::state::invalidate_all_branch_caches;
use crate::tree::{apply_tree_ref_delta, collect_tree_extents_fast, count_tree_inodes, inc_node_refs};
use ahash::AHashMap;
use rafs_core::{
    now_ms, validate_ref_name, AuditOp, BranchLease, BranchMeta, QuotaPolicy, RafsError,
    RafsResult, SnapSeq,
};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct BranchForkOpts {
    pub quota: QuotaPolicy,
    pub ttl_secs: Option<u64>,
    pub owner: Option<String>,
    pub pinned: bool,
    pub labels: BTreeMap<String, String>,
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInspect {
    pub meta: BranchMeta,
    pub inode_count: u64,
    pub logical_bytes: u64,
    pub shared_bytes: u64,
    pub exclusive_cow_bytes: u64,
    pub unique_extents: usize,
    pub ancestor_snapshots: Vec<SnapSeq>,
}

fn find_or_create_base_snapshot(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_branch: &str,
) -> RafsResult<(SnapSeq, String)> {
    let br_hash = state.branches[source_branch].tree.root.tree_hash.clone();
    if let Some(existing) = state
        .snapshots
        .values()
        .filter(|s| s.meta.source_branch == source_branch && s.meta.root_hash == br_hash)
        .max_by_key(|s| (s.overlay_base_snap.is_none(), s.meta.snapshot_seq))
    {
        return Ok((existing.meta.snapshot_seq, existing.meta.name.clone()));
    }
    let snap_name = format!("base-{}-{}", source_branch, state.next_snapshot_seq);
    let meta = create_snapshot(
        store,
        state,
        source_branch,
        &snap_name,
        SnapshotCreateOpts {
            pinned: false,
            is_safety_snapshot: false,
            application_consistent: false,
            labels: BTreeMap::from([("auto_base".into(), "true".into())]),
            agent_id: None,
        },
    )?;
    Ok((meta.snapshot_seq, meta.name))
}

pub(crate) fn inherit_snapshot_overlay(
    store: &mut StorageState,
    state: &VolumeState,
    snap_name: &str,
) -> RafsResult<(Option<String>, crate::branch_accounting::OwnExtentMap)> {
    let sn = state
        .snapshots
        .get(snap_name)
        .ok_or_else(|| RafsError::NotFound(format!("base snapshot '{snap_name}' not found")))?;
    if let Some(ref root_base) = sn.overlay_base_snap {
        if state.snapshots.contains_key(root_base) {
            inc_own_extent_map(store, &sn.own_extents)?;
            return Ok((Some(root_base.clone()), sn.own_extents.clone()));
        }
        inc_node_refs(store, &sn.tree.root)?;
        return Ok((None, crate::branch_accounting::OwnExtentMap::new()));
    }
    Ok((Some(snap_name.to_string()), crate::branch_accounting::OwnExtentMap::new()))
}

pub fn fork_branch(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_ref: &str,
    new_name: &str,
    opts: BranchForkOpts,
) -> RafsResult<BranchMeta> {
    ensure_writable(store, state)?;
    validate_ref_name(new_name)?;
    if state.branches.contains_key(new_name) || state.snapshots.contains_key(new_name) {
        return Err(RafsError::AlreadyExists(format!(
            "ref '{new_name}' already exists"
        )));
    }

    let (parent_branch, base_snap_seq, ancestors, effective_source) =
        if let Some(br) = state.branches.get(source_ref) {
            let mut anc = br.ancestor_snapshots.clone();
            let (base_seq, snap_name) = find_or_create_base_snapshot(store, state, source_ref)?;
            if !anc.contains(&base_seq) {
                anc.push(base_seq);
            }
            (Some(source_ref.to_string()), base_seq, anc, snap_name)
        } else if let Some(sn) = state.snapshots.get(source_ref) {
            let mut anc = state
                .branches
                .get(&sn.meta.source_branch)
                .map(|b| {
                    b.ancestor_snapshots
                        .iter()
                        .copied()
                        .filter(|&s| s < sn.meta.snapshot_seq)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            anc.push(sn.meta.snapshot_seq);
            (
                Some(sn.meta.source_branch.clone()),
                sn.meta.snapshot_seq,
                anc,
                source_ref.to_string(),
            )
        } else {
            return Err(RafsError::NotFound(format!(
                "fork source '{source_ref}' not found"
            )));
        };

    // O(1) Base-Overlay Fork: base snapshot already owns baseline extent refcounts!
    let base_snap_rec = state.snapshots.get(&effective_source).ok_or_else(|| {
        RafsError::NotFound(format!("base snapshot '{effective_source}' not found"))
    })?;
    let tree = base_snap_rec.tree.clone();
    let base_inodes = if base_snap_rec.cached_inode_count > 0 {
        base_snap_rec.cached_inode_count
    } else {
        count_tree_inodes(&tree.root)
    };

    let ts = now_ms();
    let lease = opts.ttl_secs.map(|ttl| BranchLease {
        expires_at_ms: ts.saturating_add(ttl.saturating_mul(1000)),
        ttl_secs: ttl,
        owner: opts
            .owner
            .clone()
            .or_else(|| opts.agent_id.clone())
            .unwrap_or_else(|| "anonymous".to_string()),
    });

    let meta = BranchMeta {
        name: new_name.to_string(),
        parent_branch,
        base_snapshot_seq: base_snap_seq,
        base_tree_hash: tree.root.tree_hash.clone(),
        created_at_ms: ts,
        updated_at_ms: ts,
        quota: opts.quota,
        lease,
        pinned: opts.pinned,
        labels: opts.labels,
    };

    let audit = push_audit(
        state,
        new_name,
        opts.agent_id,
        AuditOp::BranchFork,
        None,
        None,
        Some(meta.base_tree_hash.clone()),
        format!(
            "forked branch '{new_name}' from '{source_ref}' (base_snap_seq={base_snap_seq})"
        ),
    );
    state.branches.insert(
        new_name.to_string(),
        {
            let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, &effective_source)?;
            let excl = if ov_base.is_some() {
                compute_overlay_exclusive_bytes(store, &ov_own)
            } else {
                0
            };
            BranchRecord {
                meta: meta.clone(),
                tree,
                ancestor_snapshots: ancestors.clone(),
                overlay_base_snap: ov_base,
                own_extents: ov_own,
                usage_cache: Some(BranchUsageCache {
                    inode_count: base_inodes,
                    exclusive_cow_bytes: excl,
                    valid_content_seq: state.content_seq,
                }),
            }
        },
    );

    let wal_mut = WalMutation::ForkBranch {
        source_ref: effective_source,
        meta: meta.clone(),
        ancestor_snapshots: ancestors,
        audit: Some(audit),
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn list_branches(state: &VolumeState) -> Vec<BranchMeta> {
    state.branches.values().map(|b| b.meta.clone()).collect()
}

pub fn inspect_branch(
    store: &StorageState,
    state: &VolumeState,
    name: &str,
) -> RafsResult<BranchInspect> {
    let rec = state
        .branches
        .get(name)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{name}' not found")))?;
    let mut local_extents = AHashMap::new();
    collect_tree_extents_fast(&rec.tree.root, &mut local_extents);

    let mut logical_bytes = 0u64;
    let mut exclusive_cow_bytes = 0u64;
    let mut shared_bytes = 0u64;
    if rec.overlay_base_snap.is_some() {
        exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &rec.own_extents);
        for (eid, cnt) in &local_extents {
            if let Some(ext) = store.extents.get(eid) {
                logical_bytes += ext.payload_len as u64 * cnt;
                let own_cnt = rec.own_extents.get(eid).copied().unwrap_or(0);
                if !(own_cnt > 0 && ext.refcount == own_cnt) {
                    shared_bytes += ext.payload_len as u64;
                }
            }
        }
    } else {
        for (eid, cnt) in &local_extents {
            if let Some(ext) = store.extents.get(eid) {
                logical_bytes += ext.payload_len as u64 * cnt;
                if ext.refcount == *cnt {
                    exclusive_cow_bytes += ext.payload_len as u64;
                } else {
                    shared_bytes += ext.payload_len as u64;
                }
            }
        }
    }
    Ok(BranchInspect {
        meta: rec.meta.clone(),
        inode_count: count_tree_inodes(&rec.tree.root),
        logical_bytes,
        shared_bytes,
        exclusive_cow_bytes,
        unique_extents: local_extents.len(),
        ancestor_snapshots: rec.ancestor_snapshots.clone(),
    })
}

pub fn delete_branch_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    force: bool,
) -> RafsResult<(BranchMeta, rafs_core::AuditEvent)> {
    ensure_writable(store, state)?;
    if name == "main" {
        return Err(RafsError::Busy("cannot delete primary branch 'main'".into()));
    }
    let rec = state
        .branches
        .get(name)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{name}' not found")))?;
    if rec.meta.pinned && !force {
        return Err(RafsError::Pinned(format!(
            "branch '{name}' is pinned; pass force or unpin first"
        )));
    }
    let removed = state.branches.remove(name).unwrap();
    if removed.overlay_base_snap.is_some() {
        release_own_extent_map(store, &removed.own_extents)?;
    } else {
        release_tree_extents(store, &removed.tree)?;
    }
    invalidate_all_branch_caches(state);
    let audit = push_audit(
        state,
        name,
        None,
        AuditOp::BranchDelete,
        None,
        Some(removed.tree.root.tree_hash.clone()),
        None,
        format!("deleted branch '{name}'"),
    );
    Ok((removed.meta, audit))
}

pub fn delete_branch(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
    force: bool,
) -> RafsResult<BranchMeta> {
    let (meta, audit) = delete_branch_in_mem(store, state, name, force)?;
    let wal_mut = WalMutation::DeleteBranch {
        name: name.to_string(),
        audit: Some(audit),
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn reset_branch(
    store: &mut StorageState,
    state: &mut VolumeState,
    name: &str,
) -> RafsResult<BranchMeta> {
    ensure_writable(store, state)?;
    let base_seq = state
        .branches
        .get(name)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{name}' not found")))?
        .meta
        .base_snapshot_seq;
    if base_seq == 0 {
        return Err(RafsError::InvalidArgument(format!(
            "branch '{name}' has no base snapshot to reset to"
        )));
    }
    let base_snap_rec = state
        .snapshots
        .values()
        .find(|s| s.meta.snapshot_seq == base_seq)
        .ok_or_else(|| {
            RafsError::NotFound(format!("base snapshot seq={base_seq} not found"))
        })?
        .clone();
    let old_br = state.branches[name].clone();
    let old_hash = old_br.tree.root.tree_hash.clone();
    let new_hash = base_snap_rec.tree.root.tree_hash.clone();
    if old_br.overlay_base_snap.is_some() {
        release_own_extent_map(store, &old_br.own_extents)?;
    } else {
        release_tree_extents(store, &old_br.tree)?;
    }
    let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, &base_snap_rec.meta.name)?;
    let ts = now_ms();
    let meta = {
        let br = state.branches.get_mut(name).unwrap();
        br.tree = base_snap_rec.tree;
        br.overlay_base_snap = ov_base;
        br.own_extents = ov_own;
        br.usage_cache = None;
        br.meta.updated_at_ms = ts;
        br.meta.clone()
    };
    invalidate_all_branch_caches(state);
    state.content_seq = state.content_seq.saturating_add(1);
    let audit = push_audit(
        state,
        name,
        None,
        AuditOp::BranchReset,
        None,
        Some(old_hash),
        Some(new_hash),
        format!("reset branch '{name}' to base_snap_seq={base_seq}"),
    );
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::ResetBranch {
            name: name.to_string(),
            base_snap_name: base_snap_rec.meta.name,
        },
        updated_at_ms: ts,
        content_seq: state.content_seq,
        audit: Some(audit),
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn promote_branch(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_branch: &str,
    target_branch: &str,
    agent_id: Option<String>,
) -> RafsResult<String> {
    ensure_writable(store, state)?;
    if source_branch == target_branch {
        return Err(RafsError::InvalidArgument(
            "source and target branches must differ".into(),
        ));
    }
    if !state.branches.contains_key(source_branch) {
        return Err(RafsError::NotFound(format!(
            "source branch '{source_branch}' not found"
        )));
    }
    if !state.branches.contains_key(target_branch) {
        return Err(RafsError::NotFound(format!(
            "target branch '{target_branch}' not found"
        )));
    }
    // R4-BUG-01: Enforce target branch guardrails & inode quota before promoting
    let target_tree_pre = state.branches[target_branch].tree.clone();
    let src_tree_pre = state.branches[source_branch].tree.clone();
    let promo_diff = diff_trees(target_branch, &target_tree_pre, source_branch, &src_tree_pre);
    for entry in &promo_diff.entries {
        let gop = if entry.kind == DiffKind::Deleted { GuardOp::Delete } else { GuardOp::Write };
        enforce_guardrails(state, target_branch, gop, &entry.path, agent_id.clone())?;
    }
    if let Some(max_inodes) = state.branches[target_branch].meta.quota.max_inodes {
        let src_inodes = count_tree_inodes(&src_tree_pre.root);
        if src_inodes > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(),
                limit: max_inodes,
                requested: src_inodes,
            });
        }
    }
    if let Some(max_bytes) = state.branches[target_branch].meta.quota.max_exclusive_bytes {
        let src_usage = crate::quota::compute_branch_usage(store, state, source_branch)?;
        if src_usage.exclusive_cow_bytes > max_bytes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(),
                limit: max_bytes,
                requested: src_usage.exclusive_cow_bytes,
            });
        }
    }
    let safety_name = format!("safety-promote-{}-{}", target_branch, state.next_snapshot_seq);
    let (safety_meta, safety_audit) = create_snapshot_in_mem(
        store,
        state,
        target_branch,
        &safety_name,
        SnapshotCreateOpts {
            pinned: true,
            is_safety_snapshot: true,
            labels: BTreeMap::from([("promoted_from".into(), source_branch.into())]),
            agent_id: agent_id.clone(),
            ..Default::default()
        },
    )?;

    let ts = now_ms();
    let src_tree = state.branches[source_branch].tree.clone();
    let old_target = state.branches[target_branch].clone();
    let old_hash = old_target.tree.root.tree_hash.clone();
    let new_hash = src_tree.root.tree_hash.clone();
    if old_target.overlay_base_snap.is_some() {
        inc_node_refs(store, &src_tree.root)?;
        release_own_extent_map(store, &old_target.own_extents)?;
    } else {
        apply_tree_ref_delta(store, &old_target.tree.root, &src_tree.root)?;
    }
    if let Some(tbr) = state.branches.get_mut(target_branch) {
        tbr.tree = src_tree;
        tbr.overlay_base_snap = None;
        tbr.own_extents.clear();
        tbr.usage_cache = None;
        tbr.meta.updated_at_ms = ts;
    }
    invalidate_all_branch_caches(state);
    state.content_seq = state.content_seq.saturating_add(1);
    let promote_audit = push_audit(
        state,
        target_branch,
        agent_id,
        AuditOp::BranchPromote,
        None,
        Some(old_hash),
        Some(new_hash),
        format!("promoted '{source_branch}' onto '{target_branch}' (safety='{safety_name}')"),
    );
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::PromoteBranch(Box::new(
            crate::wal_replay_r8::PromoteWalOp {
                source_branch: source_branch.to_string(),
                target_branch: target_branch.to_string(),
                safety_snap_name: safety_name.clone(),
                safety_snap_meta: safety_meta,
                safety_audit,
                promote_audit,
            },
        )),
        updated_at_ms: ts,
        content_seq: state.content_seq,
        audit: None,
    };
    if store.unwalled_extent_writes { persist_full_checkpoint(store, state)?; } else { append_wal_mutation(store, state, &wal_mut)?; }
    Ok(safety_name)
}

pub(crate) fn replay_promote_branch_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    op: crate::wal_replay_r8::PromoteWalOp,
    updated_at_ms: u64,
) -> RafsResult<()> {
    let old_target = state
        .branches
        .get(&op.target_branch)
        .ok_or_else(|| RafsError::NotFound(format!("wal replay promote missing target '{}'", op.target_branch)))?
        .clone();
    let src_tree = state
        .branches
        .get(&op.source_branch)
        .ok_or_else(|| RafsError::NotFound(format!("wal replay promote missing source '{}'", op.source_branch)))?
        .tree
        .clone();
    if old_target.overlay_base_snap.is_some() {
        inc_own_extent_map(store, &old_target.own_extents)?;
    } else {
        inc_node_refs(store, &old_target.tree.root)?;
    }
    state.next_snapshot_seq = state.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
    state.snapshots.insert(
        op.safety_snap_name,
        crate::state::SnapshotRecord {
            meta: op.safety_snap_meta,
            tree: old_target.tree.clone(),
            overlay_base_snap: old_target.overlay_base_snap.clone(),
            own_extents: old_target.own_extents.clone(),
            cached_inode_count: count_tree_inodes(&old_target.tree.root),
        },
    );
    if old_target.overlay_base_snap.is_some() {
        inc_node_refs(store, &src_tree.root)?;
        release_own_extent_map(store, &old_target.own_extents)?;
    } else {
        apply_tree_ref_delta(store, &old_target.tree.root, &src_tree.root)?;
    }
    if let Some(tbr) = state.branches.get_mut(&op.target_branch) {
        tbr.tree = src_tree;
        tbr.overlay_base_snap = None;
        tbr.own_extents.clear();
        tbr.usage_cache = None;
        tbr.meta.updated_at_ms = updated_at_ms;
    }
    invalidate_all_branch_caches(state);
    for ev in [op.safety_audit, op.promote_audit] {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

pub fn fork_branch_batch(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_ref: &str,
    names: &[String],
    opts: BranchForkOpts,
) -> RafsResult<Vec<BranchMeta>> {
    ensure_writable(store, state)?;
    if names.is_empty() {
        return Err(RafsError::InvalidArgument("branch batch names cannot be empty".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        validate_ref_name(name)?;
        if !seen.insert(name.as_str()) {
            return Err(RafsError::InvalidArgument(format!("duplicate branch name '{name}' in batch")));
        }
        if state.branches.contains_key(name) || state.snapshots.contains_key(name) {
            return Err(RafsError::AlreadyExists(format!("ref '{name}' already exists")));
        }
    }

    let (parent_branch, base_snap_seq, ancestors, effective_source) =
        if let Some(br) = state.branches.get(source_ref) {
            let mut anc = br.ancestor_snapshots.clone();
            let (base_seq, snap_name) = find_or_create_base_snapshot(store, state, source_ref)?;
            if !anc.contains(&base_seq) {
                anc.push(base_seq);
            }
            (Some(source_ref.to_string()), base_seq, anc, snap_name)
        } else if let Some(sn) = state.snapshots.get(source_ref) {
            let mut anc = state
                .branches
                .get(&sn.meta.source_branch)
                .map(|b| {
                    b.ancestor_snapshots
                        .iter()
                        .copied()
                        .filter(|&s| s < sn.meta.snapshot_seq)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            anc.push(sn.meta.snapshot_seq);
            (
                Some(sn.meta.source_branch.clone()),
                sn.meta.snapshot_seq,
                anc,
                source_ref.to_string(),
            )
        } else {
            return Err(RafsError::NotFound(format!("fork source '{source_ref}' not found")));
        };

    let base_snap_rec = state.snapshots.get(&effective_source).ok_or_else(|| {
        RafsError::NotFound(format!("base snapshot '{effective_source}' not found"))
    })?;
    let tree = base_snap_rec.tree.clone();
    let base_inodes = if base_snap_rec.cached_inode_count > 0 {
        base_snap_rec.cached_inode_count
    } else {
        count_tree_inodes(&tree.root)
    };

    let ts = now_ms();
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
            base_tree_hash: tree.root.tree_hash.clone(),
            created_at_ms: ts,
            updated_at_ms: ts,
            quota: opts.quota.clone(),
            lease,
            pinned: opts.pinned,
            labels: opts.labels.clone(),
        };
        let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, &effective_source)?;
        let excl = if ov_base.is_some() {
            compute_overlay_exclusive_bytes(store, &ov_own)
        } else {
            0
        };
        let rec = BranchRecord {
            meta: meta.clone(),
            tree: tree.clone(),
            ancestor_snapshots: ancestors.clone(),
            overlay_base_snap: ov_base,
            own_extents: ov_own,
            usage_cache: Some(BranchUsageCache {
                inode_count: base_inodes,
                exclusive_cow_bytes: excl,
                valid_content_seq: state.content_seq,
            }),
        };
        state.branches.insert(name.clone(), rec);
        let audit = push_audit(
            state,
            name,
            opts.agent_id.clone().or_else(|| Some(name.clone())),
            AuditOp::BranchFork,
            None,
            None,
            Some(tree.root.tree_hash.clone()),
            format!("batch forked from '{source_ref}' (overlay base '{effective_source}')"),
        );
        wal_branches.push((meta.clone(), ancestors.clone(), Some(audit)));
        created.push(meta);
    }
    state.content_seq = state.content_seq.saturating_add(1);
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::ForkBranchBatch {
            effective_source,
            branches: wal_branches,
        },
        updated_at_ms: ts,
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(created)
}
