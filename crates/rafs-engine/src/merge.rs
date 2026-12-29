use crate::diff::{diff_trees, DiffEntry, DiffKind};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::posix_ops::{mkdir_at, FileKind};
use crate::snapshot::{create_snapshot_in_mem, SnapshotCreateOpts};
use crate::branch_accounting::release_own_extent_map;
use crate::state::{invalidate_all_branch_caches,
    append_wal_mutation, ensure_writable, persist_full_checkpoint, push_audit, SnapshotRecord, VolumeState, WalMutation,
};
use crate::tree::{apply_tree_ref_delta, build_dir_node, count_tree_inodes, empty_tree, inc_node_refs, lookup_node, replace_node_at_mut, validate_parent_dir_exists, FsTree, NodeKind};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    now_ms, split_path_components, AuditOp, InodeId, MergeStrategy, RafsError, RafsResult, SnapSeq,
};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: String,
    pub reason: String,
    pub target_change: Option<DiffKind>,
    pub source_change: Option<DiffKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    pub source_branch: String,
    pub target_branch: String,
    pub lca_snapshot_seq: SnapSeq,
    pub strategy: MergeStrategy,
    pub committed: bool,
    pub safety_snapshot: Option<String>,
    pub applied_paths: Vec<String>,
    pub conflicts: Vec<MergeConflict>,
    pub new_root_hash: String,
}

pub fn find_lca_tree(
    state: &VolumeState,
    target_branch: &str,
    source_branch: &str,
) -> RafsResult<(SnapSeq, FsTree)> {
    let tbr = state
        .branches
        .get(target_branch)
        .ok_or_else(|| RafsError::NotFound(format!("target branch '{target_branch}' not found")))?;
    let sbr = state
        .branches
        .get(source_branch)
        .ok_or_else(|| RafsError::NotFound(format!("source branch '{source_branch}' not found")))?;

    let t_anc: BTreeSet<SnapSeq> = tbr.ancestor_snapshots.iter().copied().collect();
    let s_anc: BTreeSet<SnapSeq> = sbr.ancestor_snapshots.iter().copied().collect();

    let mut candidates: Vec<SnapSeq> = t_anc.intersection(&s_anc).copied().collect();
    for &seq in &s_anc {
        if state
            .snapshots
            .values()
            .any(|sn| sn.meta.snapshot_seq == seq && sn.meta.source_branch == target_branch)
        {
            candidates.push(seq);
        }
    }
    for &seq in &t_anc {
        if state
            .snapshots
            .values()
            .any(|sn| sn.meta.snapshot_seq == seq && sn.meta.source_branch == source_branch)
        {
            candidates.push(seq);
        }
    }
    if sbr.meta.base_snapshot_seq > 0
        && (t_anc.contains(&sbr.meta.base_snapshot_seq)
            || tbr.meta.base_snapshot_seq == sbr.meta.base_snapshot_seq
            || state.snapshots.values().any(|sn| {
                sn.meta.snapshot_seq == sbr.meta.base_snapshot_seq
                    && sn.meta.source_branch == target_branch
            }))
    {
        candidates.push(sbr.meta.base_snapshot_seq);
    }

    candidates.sort_unstable();
    candidates.dedup();

    for &seq in candidates.iter().rev() {
        if let Some(sn) = state.snapshots.values().find(|s| s.meta.snapshot_seq == seq) {
            return Ok((seq, sn.tree.clone()));
        }
    }
    Ok((0, empty_tree()))
}

fn ensure_parent_dirs_mut(cur: &mut FsTree, comps: &[String], now: u64) -> RafsResult<()> {
    if comps.len() <= 1 || validate_parent_dir_exists(&cur.root, comps).is_ok() {
        return Ok(());
    }
    let parent = format!("/{}", comps[..comps.len() - 1].join("/"));
    *cur = mkdir_at(cur, &parent, 0o755, true, now)?;
    Ok(())
}

fn collect_used_inodes(node: &crate::tree::FsNode, out: &mut AHashSet<InodeId>) {
    out.insert(node.inode_id);
    if let NodeKind::Dir { entries } = &node.kind {
        for c in entries.values() {
            collect_used_inodes(c, out);
        }
    }
}

fn remap_subtree_inodes_if_needed(
    cur: &mut FsTree,
    node: std::sync::Arc<crate::tree::FsNode>,
    used_inodes: &mut AHashSet<InodeId>,
    ino_remap: &mut AHashMap<InodeId, InodeId>,
) -> std::sync::Arc<crate::tree::FsNode> {
    let mapped_self = remap_node_inode_if_needed(cur, node, None, used_inodes, ino_remap);
    if let NodeKind::Dir { entries } = &mapped_self.kind {
        let mut new_entries = BTreeMap::new();
        for (name, child) in entries {
            new_entries.insert(
                name.clone(),
                remap_subtree_inodes_if_needed(cur, std::sync::Arc::clone(child), used_inodes, ino_remap),
            );
        }
        let mut cloned = (*mapped_self).clone();
        cloned.kind = NodeKind::Dir { entries: new_entries };
        return std::sync::Arc::new(cloned);
    }
    mapped_self
}

fn remap_node_inode_if_needed(
    cur: &mut FsTree,
    src_node: std::sync::Arc<crate::tree::FsNode>,
    existing_ino: Option<InodeId>,
    used_inodes: &mut AHashSet<InodeId>,
    ino_remap: &mut AHashMap<InodeId, InodeId>,
) -> std::sync::Arc<crate::tree::FsNode> {
    if existing_ino == Some(src_node.inode_id) && !ino_remap.contains_key(&src_node.inode_id) {
        used_inodes.insert(src_node.inode_id);
        return src_node;
    }
    if let Some(&mapped) = ino_remap.get(&src_node.inode_id) {
        let mut cloned = (*src_node).clone();
        cloned.inode_id = mapped;
        used_inodes.insert(mapped);
        return std::sync::Arc::new(cloned);
    }
    if used_inodes.contains(&src_node.inode_id) {
        let mut new_id = cur.next_inode_id;
        while used_inodes.contains(&new_id) {
            new_id = new_id.saturating_add(1);
        }
        cur.next_inode_id = new_id.saturating_add(1);
        ino_remap.insert(src_node.inode_id, new_id);
        used_inodes.insert(new_id);
        let mut cloned = (*src_node).clone();
        cloned.inode_id = new_id;
        return std::sync::Arc::new(cloned);
    }
    used_inodes.insert(src_node.inode_id);
    cur.next_inode_id = cur.next_inode_id.max(src_node.inode_id.saturating_add(1));
    src_node
}

fn apply_source_entry_mut(
    cur: &mut FsTree,
    source_tree: &FsTree,
    entry: &DiffEntry,
    used_inodes: &mut AHashSet<InodeId>,
    ino_remap: &mut AHashMap<InodeId, InodeId>,
    now: u64,
) -> RafsResult<()> {
    let comps = split_path_components(&entry.path)?;
    if comps.is_empty() {
        return Ok(());
    }
    match entry.kind {
        DiffKind::Deleted => {
            let Ok(old_node) = lookup_node(cur, &entry.path) else {
                return Ok(());
            };
            let mut touched_hl = Vec::new();
            crate::fast_bugfix_r19::collect_subtree_hardlink_inodes(&old_node, &mut touched_hl);
            drop(old_node);
            replace_node_at_mut(&mut cur.root, &comps, None, now)?;
            if !touched_hl.is_empty() {
                crate::hardlink_sync::recalibrate_nlinks_for_inodes(&mut cur.root, &touched_hl, now);
            }
            Ok(())
        }
        DiffKind::Added | DiffKind::Modified | DiffKind::TypeChanged | DiffKind::MetadataChanged => {
            let src_node = lookup_node(source_tree, &entry.path)?;
            if matches!(src_node.kind, NodeKind::Dir { .. }) {
                let existing = lookup_node(cur, &entry.path);
                match existing {
                    Ok(ex) if matches!(ex.kind, NodeKind::Dir { .. }) => {
                        let mut updated = (*build_dir_node(
                            ex.inode_id,
                            src_node.mode,
                            match &ex.kind { NodeKind::Dir { entries } => entries.clone(), _ => unreachable!() },
                            src_node.xattrs.clone(),
                            now,
                        )).clone();
                        updated.uid = src_node.uid;
                        updated.gid = src_node.gid;
                        updated.nlink = ex.nlink;
                        if updated.uid != 0 || updated.gid != 0 { crate::posix_mut::recompute_node_tree_hash_in_place(&mut updated); }
                        drop(ex);
                        replace_node_at_mut(&mut cur.root, &comps, Some(std::sync::Arc::new(updated)), now)?;
                        return Ok(());
                    }
                    Ok(ex) => {
                        let old_hl = (ex.nlink > 1).then_some((ex.inode_id, ex.nlink));
                        drop(ex);
                        let mapped = remap_subtree_inodes_if_needed(cur, src_node, used_inodes, ino_remap);
                        replace_node_at_mut(&mut cur.root, &comps, Some(mapped), now)?;
                        if let Some((ino, nl)) = old_hl {
                            crate::posix_dir_mut::sync_inode_nlink_in_place(
                                &mut cur.root, ino, nl.saturating_sub(1).max(1), now,
                            );
                        }
                        return Ok(());
                    }
                    Err(RafsError::NotFound(_)) => {
                        ensure_parent_dirs_mut(cur, &comps, now)?;
                        let mut id = cur.next_inode_id;
                        while used_inodes.contains(&id) { id = id.saturating_add(1); }
                        used_inodes.insert(id);
                        let mut nd = (*build_dir_node(id, src_node.mode, BTreeMap::new(), src_node.xattrs.clone(), now)).clone();
                        nd.uid = src_node.uid;
                        nd.gid = src_node.gid;
                        if nd.uid != 0 || nd.gid != 0 { crate::posix_mut::recompute_node_tree_hash_in_place(&mut nd); }
                        replace_node_at_mut(&mut cur.root, &comps, Some(std::sync::Arc::new(nd)), now)?;
                        cur.next_inode_id = id + 1;
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }
            ensure_parent_dirs_mut(cur, &comps, now)?;
            let existing = lookup_node(cur, &entry.path).ok();
            let existing_ino = existing.as_ref().map(|n| n.inode_id);
            let mut touched_hl = Vec::new();
            if let Some(ref ex) = existing {
                crate::fast_bugfix_r19::collect_subtree_hardlink_inodes(ex, &mut touched_hl);
            }
            drop(existing);
            let mapped = remap_node_inode_if_needed(cur, src_node, existing_ino, used_inodes, ino_remap);
            let mapped_ino = mapped.inode_id;
            replace_node_at_mut(&mut cur.root, &comps, Some(mapped), now)?;
            touched_hl.retain(|&ino| ino != mapped_ino);
            if !touched_hl.is_empty() {
                crate::hardlink_sync::recalibrate_nlinks_for_inodes(&mut cur.root, &touched_hl, now);
            }
            Ok(())
        }
    }
}

pub(crate) struct MergePlan {
    pub lca_seq: SnapSeq,
    pub conflicts: Vec<MergeConflict>,
    pub adds_mods: Vec<DiffEntry>,
    pub dels: Vec<DiffEntry>,
    pub target_tree: FsTree,
    pub source_tree: FsTree,
}

pub(crate) fn compute_merge_plan(
    state: &VolumeState,
    source_branch: &str,
    target_branch: &str,
    strategy: MergeStrategy,
) -> RafsResult<MergePlan> {
    if source_branch == target_branch {
        return Err(RafsError::InvalidArgument(
            "cannot merge a branch into itself".into(),
        ));
    }
    let (lca_seq, lca_tree) = find_lca_tree(state, target_branch, source_branch)?;
    let target_tree = state.branches[target_branch].tree.clone();
    let source_tree = state.branches[source_branch].tree.clone();

    let diff_target = diff_trees("lca", &lca_tree, target_branch, &target_tree);
    let diff_source = diff_trees("lca", &lca_tree, source_branch, &source_tree);

    let target_map: BTreeMap<String, DiffEntry> = diff_target
        .entries
        .into_iter()
        .map(|e| (e.path.clone(), e))
        .collect();
    let target_deleted: BTreeSet<String> = target_map
        .iter()
        .filter(|(_, e)| e.kind == DiffKind::Deleted)
        .map(|(p, _)| p.clone())
        .collect();

    let find_deleted_ancestor = |path: &str, deleted: &BTreeSet<String>| -> Option<String> {
        let mut cur = path;
        while let Some(pos) = cur.rfind('/') {
            if pos == 0 {
                break;
            }
            cur = &cur[..pos];
            if deleted.contains(cur) {
                return Some(cur.to_string());
            }
        }
        None
    };

    let mut conflicts = Vec::new();
    let mut to_apply: Vec<DiffEntry> = Vec::new();

    for s_entry in diff_source.entries {
        if let Some(t_entry) = target_map.get(&s_entry.path) {
            let same_result = match (
                lookup_node(&target_tree, &s_entry.path).ok(),
                lookup_node(&source_tree, &s_entry.path).ok(),
            ) {
                (None, None) => true,
                (Some(tn), Some(sn)) => tn.tree_hash == sn.tree_hash,
                _ => false,
            };
            if same_result {
                continue;
            }
            if t_entry.new_kind == Some(FileKind::Dir) && s_entry.new_kind == Some(FileKind::Dir) {
                let both_meta_same = match (
                    lookup_node(&target_tree, &s_entry.path).ok(),
                    lookup_node(&source_tree, &s_entry.path).ok(),
                ) {
                    (Some(tn), Some(sn)) => tn.mode == sn.mode && tn.uid == sn.uid && tn.gid == sn.gid && tn.xattrs == sn.xattrs,
                    _ => true,
                };
                if both_meta_same {
                    continue;
                }
            }
            conflicts.push(MergeConflict {
                path: s_entry.path.clone(),
                reason: format!(
                    "concurrent change: target={:?}, source={:?}",
                    t_entry.kind, s_entry.kind
                ),
                target_change: Some(t_entry.kind),
                source_change: Some(s_entry.kind),
            });
            match strategy {
                MergeStrategy::Abort | MergeStrategy::Ours => {}
                MergeStrategy::Theirs => to_apply.push(s_entry),
            }
        } else if s_entry.kind != DiffKind::Deleted {
            if let Some(anc) = find_deleted_ancestor(&s_entry.path, &target_deleted) {
                conflicts.push(MergeConflict {
                    path: s_entry.path.clone(),
                    reason: format!("ancestor directory '{anc}' deleted on target while source changed '{}'", s_entry.path),
                    target_change: Some(DiffKind::Deleted),
                    source_change: Some(s_entry.kind),
                });
                if strategy == MergeStrategy::Theirs {
                    to_apply.push(s_entry);
                }
            } else {
                to_apply.push(s_entry);
            }
        } else {
            let prefix = format!("{}/", s_entry.path);
            let target_touched_child = target_map
                .iter()
                .find(|(p, e)| p.starts_with(&prefix) && e.kind != DiffKind::Deleted);
            if let Some((child_p, ce)) = target_touched_child {
                conflicts.push(MergeConflict {
                    path: s_entry.path.clone(),
                    reason: format!("source deleted directory '{}' while target modified '{child_p}'", s_entry.path),
                    target_change: Some(ce.kind),
                    source_change: Some(DiffKind::Deleted),
                });
                if strategy == MergeStrategy::Theirs {
                    to_apply.push(s_entry);
                }
            } else {
                to_apply.push(s_entry);
            }
        }
    }
    let (mut adds_mods, mut dels): (Vec<DiffEntry>, Vec<DiffEntry>) = to_apply
        .into_iter()
        .partition(|e| e.kind != DiffKind::Deleted);
    adds_mods.sort_by_key(|e| e.path.matches('/').count());
    dels.sort_by(|a, b| b.path.matches('/').count().cmp(&a.path.matches('/').count()));
    Ok(MergePlan { lca_seq, conflicts, adds_mods, dels, target_tree, source_tree })
}

pub(crate) fn apply_merge_plan_to_tree(
    plan: &MergePlan,
    ts: u64,
) -> RafsResult<(FsTree, Vec<String>)> {
    let mut merged = plan.target_tree.clone();
    let mut used_inodes = AHashSet::new();
    collect_used_inodes(&merged.root, &mut used_inodes);
    let mut ino_remap = AHashMap::new();
    let mut applied_paths = Vec::new();
    for entry in plan.adds_mods.iter().chain(plan.dels.iter()) {
        apply_source_entry_mut(&mut merged, &plan.source_tree, entry, &mut used_inodes, &mut ino_remap, ts)?;
        applied_paths.push(entry.path.clone());
    }
    if !applied_paths.is_empty() {
        crate::hardlink_sync::recalibrate_all_hardlink_nlinks(&mut merged.root);
    }
    merged.next_inode_id = merged.next_inode_id.max(plan.source_tree.next_inode_id);
    Ok((merged, applied_paths))
}

pub fn merge_branches(
    store: &mut StorageState,
    state: &mut VolumeState,
    source_branch: &str,
    target_branch: &str,
    strategy: MergeStrategy,
    agent_id: Option<String>,
) -> RafsResult<MergeReport> {
    ensure_writable(store, state)?;
    let plan = compute_merge_plan(state, source_branch, target_branch, strategy)?;
    let lca_seq = plan.lca_seq;
    let conflicts = plan.conflicts.clone();
    if !conflicts.is_empty() && strategy == MergeStrategy::Abort {
        return Ok(MergeReport {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            lca_snapshot_seq: lca_seq,
            strategy,
            committed: false,
            safety_snapshot: None,
            applied_paths: Vec::new(),
            conflicts,
            new_root_hash: plan.target_tree.root.tree_hash.clone(),
        });
    }
    for entry in plan.adds_mods.iter().chain(plan.dels.iter()) {
        let gop = if entry.kind == DiffKind::Deleted { GuardOp::Delete } else { GuardOp::Write };
        enforce_guardrails(state, target_branch, gop, &entry.path, agent_id.clone())?;
    }
    let ts = now_ms();
    let (merged, applied_paths) = apply_merge_plan_to_tree(&plan, ts)?;
    if let Some(max_inodes) = state.branches[target_branch].meta.quota.max_inodes {
        let merged_inodes = count_tree_inodes(&merged.root);
        if merged_inodes > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(),
                limit: max_inodes,
                requested: merged_inodes,
            });
        }
    }
    if let Some(max_bytes) = state.branches[target_branch].meta.quota.max_exclusive_bytes {
        let mut merged_exts = AHashMap::new();
        crate::tree::collect_tree_extents_fast(&merged.root, &mut merged_exts);
        let t_rec = &state.branches[target_branch];
        let s_rec = &state.branches[source_branch];
        let mut t_full = AHashMap::new();
        if t_rec.overlay_base_snap.is_none() {
            crate::tree::collect_tree_extents_fast(&t_rec.tree.root, &mut t_full);
        }
        let mut s_full = AHashMap::new();
        if s_rec.overlay_base_snap.is_none() {
            crate::tree::collect_tree_extents_fast(&s_rec.tree.root, &mut s_full);
        }
        let mut req_exclusive = 0u64;
        for &eid in merged_exts.keys() {
            if let Some(ext) = store.extents.get(&eid) {
                let t_own = if t_rec.overlay_base_snap.is_some() {
                    t_rec.own_extents.get(&eid).copied().unwrap_or(0)
                } else {
                    t_full.get(&eid).copied().unwrap_or(0)
                };
                let s_own = if s_rec.overlay_base_snap.is_some() {
                    s_rec.own_extents.get(&eid).copied().unwrap_or(0)
                } else {
                    s_full.get(&eid).copied().unwrap_or(0)
                };
                if ext.refcount <= t_own.saturating_add(s_own) {
                    req_exclusive = req_exclusive.saturating_add(ext.payload_len as u64);
                }
            }
        }
        if req_exclusive > max_bytes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(),
                limit: max_bytes,
                requested: req_exclusive,
            });
        }
    }

    let safety_name = format!("safety-merge-{}-{}", target_branch, state.next_snapshot_seq);
    let (safety_meta, safety_audit) = create_snapshot_in_mem(
        store,
        state,
        target_branch,
        &safety_name,
        SnapshotCreateOpts {
            pinned: true,
            is_safety_snapshot: true,
            labels: BTreeMap::from([("merge_source".into(), source_branch.into())]),
            agent_id: agent_id.clone(),
            ..Default::default()
        },
    )?;

    let old_target = state.branches[target_branch].clone();
    let old_hash = old_target.tree.root.tree_hash.clone();
    let new_hash = merged.root.tree_hash.clone();
    if old_target.overlay_base_snap.is_some() {
        inc_node_refs(store, &merged.root)?;
        release_own_extent_map(store, &old_target.own_extents)?;
    } else {
        apply_tree_ref_delta(store, &old_target.tree.root, &merged.root)?;
    }
    if let Some(tbr) = state.branches.get_mut(target_branch) {
        tbr.tree = merged;
        tbr.overlay_base_snap = None;
        tbr.own_extents.clear();
        tbr.usage_cache = None;
        tbr.meta.updated_at_ms = ts;
    }
    invalidate_all_branch_caches(state);
    state.content_seq = state.content_seq.saturating_add(1);

    let merge_audit = push_audit(
        state,
        target_branch,
        agent_id,
        AuditOp::Merge,
        None,
        Some(old_hash),
        Some(new_hash.clone()),
        format!(
            "merged '{source_branch}' into '{target_branch}' (strategy={strategy:?}, applied={}, conflicts={})",
            applied_paths.len(),
            conflicts.len()
        ),
    );
    let wal_mut = WalMutation::MetaPolicy {
        op: crate::state::MetaPolicyOp::MergeBranch(Box::new(
            crate::wal_replay_r8::MergeWalOp {
                source_branch: source_branch.to_string(),
                target_branch: target_branch.to_string(),
                strategy,
                safety_snap_name: safety_name.clone(),
                safety_snap_meta: safety_meta,
                safety_audit,
                merge_audit,
            },
        )),
        updated_at_ms: ts,
        content_seq: state.content_seq,
        audit: None,
    };
    if store.unwalled_extent_writes { persist_full_checkpoint(store, state)?; } else { append_wal_mutation(store, state, &wal_mut)?; }

    Ok(MergeReport {
        source_branch: source_branch.to_string(),
        target_branch: target_branch.to_string(),
        lca_snapshot_seq: lca_seq,
        strategy,
        committed: true,
        safety_snapshot: Some(safety_name),
        applied_paths,
        conflicts,
        new_root_hash: new_hash,
    })
}

pub(crate) fn replay_merge_branch_in_mem(
    store: &mut StorageState,
    state: &mut VolumeState,
    op: crate::wal_replay_r8::MergeWalOp,
    updated_at_ms: u64,
) -> RafsResult<()> {
    let plan = compute_merge_plan(state, &op.source_branch, &op.target_branch, op.strategy)?;
    let (merged, _) = apply_merge_plan_to_tree(&plan, updated_at_ms)?;
    let old_target = state
        .branches
        .get(&op.target_branch)
        .ok_or_else(|| RafsError::NotFound(format!("wal replay merge missing target '{}'", op.target_branch)))?
        .clone();
    if old_target.overlay_base_snap.is_some() {
        crate::branch_accounting::inc_own_extent_map(store, &old_target.own_extents)?;
    } else {
        inc_node_refs(store, &old_target.tree.root)?;
    }
    state.next_snapshot_seq = state.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
    state.snapshots.insert(
        op.safety_snap_name,
        SnapshotRecord {
            meta: op.safety_snap_meta,
            tree: old_target.tree.clone(),
            overlay_base_snap: old_target.overlay_base_snap.clone(),
            own_extents: old_target.own_extents.clone(),
            cached_inode_count: count_tree_inodes(&old_target.tree.root),
        },
    );
    if old_target.overlay_base_snap.is_some() {
        inc_node_refs(store, &merged.root)?;
        release_own_extent_map(store, &old_target.own_extents)?;
    } else {
        apply_tree_ref_delta(store, &old_target.tree.root, &merged.root)?;
    }
    if let Some(tbr) = state.branches.get_mut(&op.target_branch) {
        tbr.tree = merged;
        tbr.overlay_base_snap = None;
        tbr.own_extents.clear();
        tbr.usage_cache = None;
        tbr.meta.updated_at_ms = updated_at_ms;
    }
    invalidate_all_branch_caches(state);
    for ev in [op.safety_audit, op.merge_audit] {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::{fork_branch, BranchForkOpts};
    use crate::cow_io::{read_file_all, write_file_cow, write_file_cow_owned};
    use crate::state::{create_volume_image, open_volume_image};
    use rafs_core::now_ms;
    use tempfile::tempdir;

    #[test]
    fn three_way_merge_handles_disjoint_edits_and_conflict_strategies() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("merge.rafs");
        let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();

        // Seed shared baseline on main
        let (t, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/shared.txt", 0, b"base", true, true, now_ms()).unwrap();
        let (t, _) = write_file_cow(&t, &mut store, "/only_a.txt", 0, b"a0", true, true, now_ms()).unwrap();
        let (t, _) = write_file_cow(&t, &mut store, "/only_b.txt", 0, b"b0", true, true, now_ms()).unwrap();
        state.branches.get_mut("main").unwrap().tree = t;

        // Fork two concurrent agents
        fork_branch(&mut store, &mut state, "main", "agent-a", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "main", "agent-b", BranchForkOpts::default()).unwrap();

        // Agent A modifies /only_a.txt and /shared.txt
        {
            let ba = state.branches.get_mut("agent-a").unwrap();
            let (ta, _) = write_file_cow_owned(&ba.tree, &mut store, Some(&mut ba.own_extents), "/only_a.txt", 0, b"a-from-A", false, true, now_ms()).unwrap();
            let (ta, _) = write_file_cow_owned(&ta, &mut store, Some(&mut ba.own_extents), "/shared.txt", 0, b"shared-A", false, true, now_ms()).unwrap();
            ba.tree = ta;
        }
        // Agent B modifies /only_b.txt and /shared.txt
        {
            let bb = state.branches.get_mut("agent-b").unwrap();
            let (tb, _) = write_file_cow_owned(&bb.tree, &mut store, Some(&mut bb.own_extents), "/only_b.txt", 0, b"b-from-B", false, true, now_ms()).unwrap();
            let (tb, _) = write_file_cow_owned(&tb, &mut store, Some(&mut bb.own_extents), "/shared.txt", 0, b"shared-B", false, true, now_ms()).unwrap();
            bb.tree = tb;
        }

        // 1. Merge agent-a into main -> clean fast-forward merge
        let rep_a = merge_branches(&mut store, &mut state, "agent-a", "main", MergeStrategy::Abort, Some("orch".into())).unwrap();
        assert!(rep_a.committed);
        assert!(rep_a.conflicts.is_empty());
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/only_a.txt").unwrap(), b"a-from-A");

        // 2. Merge agent-b into main with Abort -> conflict on /shared.txt, ZERO mutation on main
        let hash_before = state.branches["main"].tree.root.tree_hash.clone();
        let rep_abort = merge_branches(&mut store, &mut state, "agent-b", "main", MergeStrategy::Abort, None).unwrap();
        assert!(!rep_abort.committed);
        assert_eq!(rep_abort.conflicts.len(), 1);
        assert_eq!(rep_abort.conflicts[0].path, "/shared.txt");
        assert_eq!(state.branches["main"].tree.root.tree_hash, hash_before);
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/only_b.txt").unwrap(), b"b0");

        // 3. Merge agent-b with Ours -> takes /only_b.txt from B, keeps /shared.txt from main (A)
        let rep_ours = merge_branches(&mut store, &mut state, "agent-b", "main", MergeStrategy::Ours, None).unwrap();
        assert!(rep_ours.committed);
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/only_a.txt").unwrap(), b"a-from-A");
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/only_b.txt").unwrap(), b"b-from-B");
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/shared.txt").unwrap(), b"shared-A");

        // 4. Merge agent-b with Theirs -> overwrites /shared.txt with B
        let rep_theirs = merge_branches(&mut store, &mut state, "agent-b", "main", MergeStrategy::Theirs, None).unwrap();
        assert!(rep_theirs.committed);
        assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/shared.txt").unwrap(), b"shared-B");

        // 5. Reopen volume from disk and confirm merged state persisted cleanly
        drop(store);
        let (store2, state2, _) = open_volume_image(&img).unwrap();
        assert_eq!(read_file_all(&state2.branches["main"].tree, &store2, "/only_a.txt").unwrap(), b"a-from-A");
        assert_eq!(read_file_all(&state2.branches["main"].tree, &store2, "/only_b.txt").unwrap(), b"b-from-B");
        assert_eq!(read_file_all(&state2.branches["main"].tree, &store2, "/shared.txt").unwrap(), b"shared-B");
    }
}
