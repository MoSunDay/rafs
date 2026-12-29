use crate::bin_codec::{read_rbin3_summary_from_file, volume_summary_from_full, VolumeSummary};
use crate::branch_accounting::inc_own_extent_map;
use crate::dir_hash::DirAccCache;
use crate::state::{open_volume_image_readonly, MetaPolicyOp, SnapshotRecord, VolumeState, WalMutation};
use crate::tree::{
    collect_tree_extents_fast, count_tree_inodes, refresh_dir_hash_delta, BlockRef, ChunkHashCache,
    FsNode, NodeKind,
};
use crate::wal_codec::decode_wal_mutation;
use rafs_core::{AuditEvent, ExtentId, InodeId, RafsError, RafsResult, SnapshotMeta};
use rafs_storage::{probe_storage_readonly_header, scan_wal_records, StorageState};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_wal_file_blocks_mut(
    dir: &mut Arc<FsNode>,
    comps: &[String],
    inode_id: InodeId,
    mode: u32,
    uid: u32,
    gid: u32,
    ctime_ms: u64,
    mtime_ms: u64,
    nlink: u32,
    xattrs: BTreeMap<String, Vec<u8>>,
    size: u64,
    updated_blocks: Vec<(u64, BlockRef)>,
    content_hash: String,
    tree_hash: String,
    updated_at_ms: u64,
) {
    let dir_mut = Arc::make_mut(dir);
    let head = &comps[0];
    let old_child_hash = match &dir_mut.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    let new_child_hash = if comps.len() == 1 {
        let NodeKind::Dir { entries } = &mut dir_mut.kind else { return; };
        if let Some(existing_arc) = entries.get_mut(head) {
            if matches!(existing_arc.kind, NodeKind::File { .. }) {
                let f = Arc::make_mut(existing_arc);
                if let NodeKind::File { size: fsz, blocks, content_hash: fch } = &mut f.kind {
                    let bm = blocks.make_mut();
                    for (idx, bref) in updated_blocks {
                        bm.insert(idx, bref);
                    }
                    *fsz = size;
                    *fch = content_hash;
                }
                f.inode_id = inode_id;
                f.mode = mode;
                f.uid = uid;
                f.gid = gid;
                f.ctime_ms = ctime_ms;
                f.mtime_ms = mtime_ms;
                f.nlink = nlink;
                f.xattrs = xattrs;
                f.tree_hash = tree_hash.clone();
                f.chunk_hashes = ChunkHashCache::default();
            } else {
                let mut blocks = BTreeMap::new();
                for (idx, bref) in updated_blocks { blocks.insert(idx, bref); }
                *existing_arc = Arc::new(FsNode {
                    inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs,
                    kind: NodeKind::File { size, blocks: crate::tree::BlockMap::from(blocks), content_hash },
                    tree_hash: tree_hash.clone(),
                    chunk_hashes: ChunkHashCache::default(),
                    dir_acc: DirAccCache::default(),
                });
            }
        } else {
            let mut blocks = BTreeMap::new();
            for (idx, bref) in updated_blocks { blocks.insert(idx, bref); }
            entries.insert(
                head.clone(),
                Arc::new(FsNode {
                    inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs,
                    kind: NodeKind::File { size, blocks: crate::tree::BlockMap::from(blocks), content_hash },
                    tree_hash: tree_hash.clone(),
                    chunk_hashes: ChunkHashCache::default(),
                    dir_acc: DirAccCache::default(),
                }),
            );
        }
        Some(tree_hash)
    } else {
        let NodeKind::Dir { entries } = &mut dir_mut.kind else { return; };
        if let Some(child) = entries.get_mut(head) {
            apply_wal_file_blocks_mut(
                child, &comps[1..], inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink,
                xattrs, size, updated_blocks, content_hash, tree_hash, updated_at_ms,
            );
            Some(child.tree_hash.clone())
        } else {
            None
        }
    };
    refresh_dir_hash_delta(dir_mut, head, old_child_hash.as_deref(), new_child_hash.as_deref(), updated_at_ms);
}

pub(crate) type ReplaySnapCache = Option<(*const FsNode, Vec<(ExtentId, u64)>, u64, u64)>;

pub(crate) fn flush_snap_cache_refs(store: &mut StorageState, snap_cache: &mut ReplaySnapCache) {
    if let Some((_, ref flat, _, ref mut pending_mult)) = snap_cache {
        if *pending_mult > 0 && !flat.is_empty() {
            let mult = *pending_mult;
            for &(eid, cnt) in flat {
                if let Some(rec) = store.extents.get_mut(&eid) {
                    rec.refcount = rec.refcount.saturating_add(cnt.saturating_mul(mult));
                }
            }
            *pending_mult = 0;
        }
    }
}

pub(crate) fn replay_snapshot_record(
    store: &mut StorageState,
    state: &mut VolumeState,
    meta: SnapshotMeta,
    source_branch: &str,
    audit: Option<AuditEvent>,
    snap_cache: &mut ReplaySnapCache,
) -> RafsResult<()> {
    let br = state.branches.get(source_branch).ok_or_else(|| {
        RafsError::NotFound(format!("wal replay missing branch {source_branch}"))
    })?.clone();
    let ptr = Arc::as_ptr(&br.tree.root);
    let ino_cnt = if br.overlay_base_snap.is_some() {
        inc_own_extent_map(store, &br.own_extents)?;
        if let Some((_, _, ic, _)) = snap_cache.as_ref().filter(|(p, _, _, _)| *p == ptr) {
            *ic
        } else {
            flush_snap_cache_refs(store, snap_cache);
            let ic = count_tree_inodes(&br.tree.root);
            *snap_cache = Some((ptr, Vec::new(), ic, 0));
            ic
        }
    } else {
        let hit = snap_cache.as_ref().map(|(p, flat, _, _)| *p == ptr && !flat.is_empty()).unwrap_or(false);
        if !hit {
            flush_snap_cache_refs(store, snap_cache);
            let mut counts = ahash::AHashMap::new();
            collect_tree_extents_fast(&br.tree.root, &mut counts);
            let flat: Vec<(ExtentId, u64)> = counts.into_iter().collect();
            let ic = count_tree_inodes(&br.tree.root);
            *snap_cache = Some((ptr, flat, ic, 0));
        }
        let (_, _, ic, ref mut pending_mult) = snap_cache.as_mut().unwrap();
        *pending_mult = pending_mult.saturating_add(1);
        *ic
    };
    state.next_snapshot_seq = state.next_snapshot_seq.max(meta.snapshot_seq + 1);
    state.snapshots.insert(meta.name.clone(), SnapshotRecord {
        meta,
        tree: br.tree,
        overlay_base_snap: br.overlay_base_snap,
        own_extents: br.own_extents,
        cached_inode_count: ino_cnt,
    });
    if let Some(ev) = audit {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
    Ok(())
}

fn push_sum_audit(log: &mut Vec<AuditEvent>, ev: Option<AuditEvent>) {
    if let Some(e) = ev {
        log.push(e);
    }
}

pub(crate) fn apply_wal_meta_to_summary(summary: &mut VolumeSummary, mutation: &WalMutation) {
    match mutation {
        WalMutation::CreateSnapshot { meta, audit, .. } => {
            summary.snapshots.insert(meta.name.clone(), meta.clone());
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
        WalMutation::CreateCheckpoint { meta, snap_meta, snap_audit, ckpt_audit, .. } => {
            summary.snapshots.insert(snap_meta.name.clone(), snap_meta.clone());
            summary.checkpoints.push(meta.clone());
            push_sum_audit(&mut summary.audit_log, snap_audit.clone());
            push_sum_audit(&mut summary.audit_log, ckpt_audit.clone());
        }
        WalMutation::ForkBranch { meta, audit, .. } => {
            summary.branches.insert(meta.name.clone(), meta.clone());
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
        WalMutation::DeleteBranch { name, audit } => {
            summary.branches.remove(name);
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
        WalMutation::WriteFileBlocks { branch, updated_at_ms, audit, .. }
        | WalMutation::ApplyNode { branch, updated_at_ms, audit, .. }
        | WalMutation::TruncateFile { branch, updated_at_ms, audit, .. }
        | WalMutation::PunchHole { branch, updated_at_ms, audit, .. }
        | WalMutation::SetNodeMeta { branch, updated_at_ms, audit, .. }
        | WalMutation::Hardlink { branch, updated_at_ms, audit, .. }
        | WalMutation::RenamePath { branch, updated_at_ms, audit, .. } => {
            if let Some(bm) = summary.branches.get_mut(branch) {
                bm.updated_at_ms = *updated_at_ms;
            }
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
        WalMutation::ReflinkRange { dst_branch, updated_at_ms, audit, .. } => {
            if let Some(bm) = summary.branches.get_mut(dst_branch) {
                bm.updated_at_ms = *updated_at_ms;
            }
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
        WalMutation::ImportDelta3(op) => {
            if op.as_branch {
                if let Some(bm) = &op.branch_meta {
                    summary.branches.insert(op.import_name.clone(), bm.clone());
                }
            } else if let Some(sm) = &op.snapshot_meta {
                summary.snapshots.insert(op.import_name.clone(), sm.clone());
            }
            push_sum_audit(&mut summary.audit_log, op.audit.clone());
        }
        WalMutation::ImportDirBatch(op) => {
            if let Some(bm) = summary.branches.get_mut(&op.branch) {
                bm.updated_at_ms = op.updated_at_ms;
            }
        }
        WalMutation::MetaPolicy { op, updated_at_ms, audit, .. } => {
            match op {
                MetaPolicyOp::SetSnapshotPin { name, pinned } => {
                    if let Some(s) = summary.snapshots.get_mut(name) { s.pinned = *pinned; }
                }
                MetaPolicyOp::AddGuardrail { rule } => {
                    summary.guardrails.retain(|r| r.id != rule.id);
                    summary.guardrails.push(rule.clone());
                }
                MetaPolicyOp::RemoveGuardrail { rule_id } => {
                    summary.guardrails.retain(|r| r.id != *rule_id);
                }
                MetaPolicyOp::SetBranchQuota { branch, policy } => {
                    if let Some(b) = summary.branches.get_mut(branch) { b.quota = policy.clone(); }
                }
                MetaPolicyOp::SetBranchLease { branch, lease } => {
                    if let Some(b) = summary.branches.get_mut(branch) { b.lease = lease.clone(); }
                }
                MetaPolicyOp::ResetBranch { name, .. } | MetaPolicyOp::CloneFile { branch: name, .. } => {
                    if let Some(b) = summary.branches.get_mut(name) { b.updated_at_ms = *updated_at_ms; }
                }
                MetaPolicyOp::ForkBranchBatch { branches, .. } => {
                    for (meta, _, ev) in branches {
                        summary.branches.insert(meta.name.clone(), meta.clone());
                        push_sum_audit(&mut summary.audit_log, ev.clone());
                    }
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    summary.snapshots.remove(name);
                    summary.checkpoints.retain(|c| c.snapshot_name != *name);
                }
                MetaPolicyOp::RollbackBranch {
                    branch, target_snapshot, safety_snap_name, safety_snap_meta,
                    safety_audit, rollback_audit, restore_audit,
                } => {
                    summary.snapshots.insert(safety_snap_name.clone(), safety_snap_meta.clone());
                    let target_seq = summary.snapshots.get(target_snapshot).map(|s| s.snapshot_seq);
                    if let Some(b) = summary.branches.get_mut(branch) {
                        b.updated_at_ms = *updated_at_ms;
                        if branch != "main" {
                            if let Some(seq) = target_seq { b.base_snapshot_seq = seq; }
                        }
                    }
                    summary.audit_log.push(safety_audit.clone());
                    summary.audit_log.push(rollback_audit.clone());
                    push_sum_audit(&mut summary.audit_log, restore_audit.clone());
                }
                MetaPolicyOp::PromoteBranch(op) => {
                    summary.snapshots.insert(op.safety_snap_name.clone(), op.safety_snap_meta.clone());
                    if let Some(b) = summary.branches.get_mut(&op.target_branch) {
                        b.updated_at_ms = *updated_at_ms;
                    }
                    summary.audit_log.push(op.safety_audit.clone());
                    summary.audit_log.push(op.promote_audit.clone());
                }
                MetaPolicyOp::MergeBranch(op) => {
                    summary.snapshots.insert(op.safety_snap_name.clone(), op.safety_snap_meta.clone());
                    if let Some(b) = summary.branches.get_mut(&op.target_branch) {
                        b.updated_at_ms = *updated_at_ms;
                    }
                    summary.audit_log.push(op.safety_audit.clone());
                    summary.audit_log.push(op.merge_audit.clone());
                }
            }
            push_sum_audit(&mut summary.audit_log, audit.clone());
        }
    }
}

pub fn open_volume_summary_meta_readonly(path: &Path) -> RafsResult<VolumeSummary> {
    let (file, sb, report, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if !sb.wal_fenced && sb.checkpoint_len >= 53 {
        if let Some(mut summary) = read_rbin3_summary_from_file(&file, &sb, report)? {
            if has_clean_empty_wal {
                return Ok(summary);
            }
            let scan = scan_wal_records(&file, &sb)?;
            if !scan.bad_tail_detected {
                let mut ok = true;
                let mut last_seq = sb.commit_seq;
                let n_frames = scan.records.len();
                for rec in scan.records {
                    let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
                        ok = false;
                        break;
                    };
                    apply_wal_meta_to_summary(&mut summary, &mutation);
                    last_seq = rec.commit_seq;
                }
                if ok {
                    summary.superblock.commit_seq = last_seq;
                    summary.recovery.replayed_wal_frames = n_frames;
                    summary.recovery.final_commit_seq = last_seq;
                    return Ok(summary);
                }
            }
        }
    }
    let (store, state, full_report) = open_volume_image_readonly(path)?;
    Ok(volume_summary_from_full(&store, &state, full_report))
}

pub fn open_volume_summary_readonly(path: &Path) -> RafsResult<VolumeSummary> {
    let (file, sb, report, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if has_clean_empty_wal {
        if let Some(summary) = read_rbin3_summary_from_file(&file, &sb, report)? {
            return Ok(summary);
        }
    } else if let Some(summary) =
        crate::fast_summary_dirty::try_open_volume_summary_exact_dirty(&file, &sb, report.clone())?
    {
        return Ok(summary);
    } else if let Some(summary) =
        crate::fast_clone_reset::try_open_volume_summary_tree_dirty(&file, &sb, report)?
    {
        return Ok(summary);
    }
    let (store, state, full_report) = open_volume_image_readonly(path)?;
    Ok(volume_summary_from_full(&store, &state, full_report))
}
