use crate::hardlink_sync::sync_hardlink_content_siblings;
use crate::reflink::clone_range_from_node_in_place;
use crate::branch::inherit_snapshot_overlay;
use crate::branch_accounting::release_own_extent_map;
use crate::state::{apply_storage_delta, invalidate_all_branch_caches, release_tree_extents, resolve_ref_tree, BranchRecord, MetaPolicyOp, StorageDelta, VolumeState};
use crate::tree::{lookup_node, BlockRef};
use crate::truncate_io::apply_wal_truncate_in_place;
use rafs_core::{split_path_components, AuditEvent, CommitSeq, MergeStrategy, RafsError, RafsResult, SnapshotMeta};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromoteWalOp {
    pub source_branch: String,
    pub target_branch: String,
    pub safety_snap_name: String,
    pub safety_snap_meta: SnapshotMeta,
    pub safety_audit: AuditEvent,
    pub promote_audit: AuditEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeWalOp {
    pub source_branch: String,
    pub target_branch: String,
    pub strategy: MergeStrategy,
    pub safety_snap_name: String,
    pub safety_snap_meta: SnapshotMeta,
    pub safety_audit: AuditEvent,
    pub merge_audit: AuditEvent,
}
use rafs_storage::StorageState;

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_reflink_range(
    store: &mut StorageState,
    state: &mut VolumeState,
    src_ref: &str,
    src_path: &str,
    src_off: u64,
    dst_branch: &str,
    dst_path: &str,
    dst_off: u64,
    len: u64,
    updated_at_ms: u64,
    content_seq: CommitSeq,
    audit: Option<AuditEvent>,
) -> RafsResult<()> {
    let src_node = {
        let src_tree = resolve_ref_tree(state, src_ref)?;
        lookup_node(src_tree, src_path)?
    };
    let same_file = src_ref == dst_branch && src_path == dst_path;
    let dst_comps = split_path_components(dst_path)?;
    let dedup = state.dedup_enabled;
    {
        let br = state.branches.get_mut(dst_branch).ok_or_else(|| {
            RafsError::NotFound(format!("wal replay missing branch {dst_branch}"))
        })?;
        let mut own_opt = if br.overlay_base_snap.is_some() {
            Some(&mut br.own_extents)
        } else {
            None
        };
        let (_, node_opt, _) = clone_range_from_node_in_place(
            &src_node,
            same_file,
            &mut br.tree,
            store,
            own_opt.as_deref_mut(),
            src_off,
            dst_path,
            dst_off,
            len,
            dedup,
            false,
            updated_at_ms,
        )?;
        if let Some(ref updated_arc) = node_opt {
            if updated_arc.nlink > 1 {
                let _ = sync_hardlink_content_siblings(
                    &mut br.tree,
                    store,
                    &mut own_opt,
                    &dst_comps,
                    updated_arc,
                    updated_at_ms,
                )?;
            }
        }
        br.meta.updated_at_ms = updated_at_ms;
        br.usage_cache = None;
    }
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    state.content_seq = state.content_seq.max(content_seq);
    if let Some(ev) = audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_truncate_file(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch: &str,
    path: &str,
    new_size: u64,
    updated_at_ms: u64,
    content_seq: CommitSeq,
    audit: Option<AuditEvent>,
    tail_block: Option<(u64, BlockRef)>,
    tail_delta: Option<StorageDelta>,
) -> RafsResult<()> {
    if let Some(delta) = tail_delta {
        apply_storage_delta(store, delta);
    }
    let comps = split_path_components(path)?;
    {
        let br = state.branches.get_mut(branch).ok_or_else(|| {
            RafsError::NotFound(format!("wal replay missing branch {branch}"))
        })?;
        let mut own_opt = if br.overlay_base_snap.is_some() {
            Some(&mut br.own_extents)
        } else {
            None
        };
        let node = apply_wal_truncate_in_place(
            &mut br.tree,
            store,
            own_opt.as_deref_mut(),
            path,
            new_size,
            tail_block,
            updated_at_ms,
        )?;
        if node.nlink > 1 {
            let _ = sync_hardlink_content_siblings(
                &mut br.tree,
                store,
                &mut own_opt,
                &comps,
                &node,
                updated_at_ms,
            )?;
        }
        br.meta.updated_at_ms = updated_at_ms;
        br.usage_cache = None;
    }
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    state.content_seq = state.content_seq.max(content_seq);
    if let Some(ev) = audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_punch_hole(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch: &str,
    path: &str,
    offset: u64,
    length: u64,
    updated_at_ms: u64,
    content_seq: CommitSeq,
    audit: Option<AuditEvent>,
    edge_blocks: &[(u64, Option<BlockRef>)],
    edge_delta: Option<StorageDelta>,
) -> RafsResult<()> {
    if let Some(delta) = edge_delta {
        apply_storage_delta(store, delta);
    }
    let comps = split_path_components(path)?;
    {
        let br = state.branches.get_mut(branch).ok_or_else(|| {
            RafsError::NotFound(format!("wal replay missing branch {branch}"))
        })?;
        let mut own_opt = if br.overlay_base_snap.is_some() {
            Some(&mut br.own_extents)
        } else {
            None
        };
        if let Some(node) = crate::punch_hole::apply_wal_punch_hole_in_place(
            &mut br.tree, store, own_opt.as_deref_mut(), path, offset, length, edge_blocks, updated_at_ms,
        )? {
            if node.nlink > 1 {
                let _ = sync_hardlink_content_siblings(
                    &mut br.tree, store, &mut own_opt, &comps, &node, updated_at_ms,
                )?;
            }
        }
        br.meta.updated_at_ms = updated_at_ms;
        br.usage_cache = None;
    }
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
    state.content_seq = state.content_seq.max(content_seq);
    if let Some(ev) = audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

pub(crate) fn replay_meta_policy(
    store: &mut StorageState,
    state: &mut VolumeState,
    op: MetaPolicyOp,
    updated_at_ms: u64,
    content_seq: CommitSeq,
    audit: Option<AuditEvent>,
) -> RafsResult<()> {
    match op {
        MetaPolicyOp::SetSnapshotPin { name, pinned } => {
            if let Some(rec) = state.snapshots.get_mut(&name) {
                rec.meta.pinned = pinned;
            }
        }
        MetaPolicyOp::AddGuardrail { rule } => {
            state.guardrails.retain(|r| r.id != rule.id);
            state.guardrails.push(rule);
        }
        MetaPolicyOp::RemoveGuardrail { rule_id } => {
            state.guardrails.retain(|r| r.id != rule_id);
        }
        MetaPolicyOp::SetBranchQuota { branch, policy } => {
            if let Some(br) = state.branches.get_mut(&branch) {
                br.meta.quota = policy;
            }
        }
        MetaPolicyOp::ResetBranch { name, base_snap_name } => {
            let base_snap = state.snapshots.get(&base_snap_name).cloned().ok_or_else(|| {
                RafsError::NotFound(format!("wal replay reset base snapshot '{base_snap_name}' not found"))
            })?;
            let old_br = state.branches.get(&name).cloned().ok_or_else(|| {
                RafsError::NotFound(format!("wal replay reset branch '{name}' not found"))
            })?;
            if old_br.overlay_base_snap.is_some() {
                release_own_extent_map(store, &old_br.own_extents)?;
            } else {
                release_tree_extents(store, &old_br.tree)?;
            }
            let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, &base_snap_name)?;
            if let Some(br) = state.branches.get_mut(&name) {
                br.tree = base_snap.tree;
                br.overlay_base_snap = ov_base;
                br.own_extents = ov_own;
                br.usage_cache = None;
                br.meta.updated_at_ms = updated_at_ms;
            }
            invalidate_all_branch_caches(state);
        }
        MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
            let base_snap = state.snapshots.get(&effective_source).cloned().ok_or_else(|| {
                RafsError::NotFound(format!("wal replay fork-batch base snapshot '{effective_source}' not found"))
            })?;
            for (meta, ancestor_snapshots, ev) in branches {
                let (ov_base, ov_own) = inherit_snapshot_overlay(store, state, &effective_source)?;
                state.branches.insert(
                    meta.name.clone(),
                    BranchRecord {
                        meta,
                        tree: base_snap.tree.clone(),
                        ancestor_snapshots,
                        overlay_base_snap: ov_base,
                        own_extents: ov_own,
                        usage_cache: None,
                    },
                );
                if let Some(ev) = ev {
                    state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
                    state.audit_log.push(ev);
                }
            }
            invalidate_all_branch_caches(state);
        }
        MetaPolicyOp::SetBranchLease { branch, lease } => {
            if let Some(br) = state.branches.get_mut(&branch) {
                br.meta.lease = lease;
            }
        }
        MetaPolicyOp::DeleteSnapshot { name, force_unpin } => {
            crate::snapshot::delete_snapshot_core(store, state, &name, force_unpin, false)?;
        }
        MetaPolicyOp::RollbackBranch {
            branch,
            target_snapshot,
            safety_snap_name,
            safety_snap_meta,
            safety_audit,
            rollback_audit,
            restore_audit,
        } => {
            crate::rollback::replay_rollback_branch_in_mem(
                store,
                state,
                &branch,
                &target_snapshot,
                safety_snap_name,
                safety_snap_meta,
                safety_audit,
                rollback_audit,
                restore_audit,
                updated_at_ms,
            )?;
        }
        MetaPolicyOp::CloneFile { branch, src_path, dst_path } => {
            let br = state.branches.get_mut(&branch).ok_or_else(|| {
                RafsError::NotFound(format!("wal replay clone missing branch '{branch}'"))
            })?;
            let own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let _ = crate::reflink::clone_file_cow_in_place(
                &mut br.tree, store, own_opt, &src_path, &dst_path, updated_at_ms,
            )?;
            br.meta.updated_at_ms = updated_at_ms;
            br.usage_cache = None;
            invalidate_all_branch_caches(state);
        }
        MetaPolicyOp::PromoteBranch(op) => {
            crate::branch::replay_promote_branch_in_mem(store, state, *op, updated_at_ms)?;
        }
        MetaPolicyOp::MergeBranch(op) => {
            crate::merge::replay_merge_branch_in_mem(store, state, *op, updated_at_ms)?;
        }
    }
    state.content_seq = state.content_seq.max(content_seq);
    if let Some(ev) = audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

pub(crate) fn filter_wal_extents_to_verify<'a>(
    candidates: Vec<(usize, &'a rafs_storage::ExtentRecord)>,
) -> Vec<(usize, &'a rafs_storage::ExtentRecord)> {
    // R13-BUG-09: An extent upserted in WAL frame i may be freed by a later frame (via
    // TruncateFile, PunchHole, refcount_deltas, DeleteBranch, DeleteSnapshot) and have its
    // disk slot [offset, offset+alloc_len) lawfully reused by a later WAL frame j > i.
    // Skip CRC pre-verification for any superseded extent whose physical disk range overlaps
    // a strictly newer WAL upsert (the newer upsert itself is still verified).
    if candidates.len() <= 1 {
        return candidates;
    }
    let mut intervals: Vec<(u64, u64, usize, usize)> = candidates
        .iter()
        .enumerate()
        .map(|(k, &(fidx, ext))| (ext.offset, ext.offset.saturating_add(ext.alloc_len), fidx, k))
        .collect();
    intervals.sort_unstable_by_key(|&(start, end, fidx, _)| (start, end, fidx));
    let mut overwritten = vec![false; candidates.len()];
    for i in 0..intervals.len() {
        let (_, end_i, fidx_i, ki) = intervals[i];
        let mut j = i + 1;
        while j < intervals.len() && intervals[j].0 < end_i {
            let fidx_j = intervals[j].2;
            if fidx_j > fidx_i {
                overwritten[ki] = true;
            } else if fidx_i > fidx_j {
                overwritten[intervals[j].3] = true;
            }
            j += 1;
        }
    }
    candidates
        .into_iter()
        .enumerate()
        .filter_map(|(k, item)| if overwritten[k] { None } else { Some(item) })
        .collect()
}
