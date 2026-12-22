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

fn try_overlay_wal_on_summary(summary: &mut VolumeSummary, mutation: WalMutation) -> bool {
    match mutation {
        WalMutation::CreateSnapshot { meta, source_branch, audit } => {
            if summary.full_branches.contains(&source_branch) {
                summary.full_snapshots.insert(meta.name.clone());
            } else if summary.empty_overlay_branches.contains(&source_branch) {
                summary.empty_overlay_snapshots.insert(meta.name.clone());
            }
            summary.snapshots.insert(meta.name.clone(), meta);
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::ForkBranch { source_ref, meta, audit, .. } => {
            if summary.full_snapshots.contains(&source_ref) {
                summary.empty_overlay_branches.insert(meta.name.clone());
            } else {
                summary.empty_overlay_branches.remove(&meta.name);
            }
            summary.branches.insert(meta.name.clone(), meta);
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::DeleteBranch { name, audit } => {
            if !summary.empty_overlay_branches.remove(&name) {
                return false;
            }
            summary.branches.remove(&name);
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::MetaPolicy { op, updated_at_ms, audit, .. } => {
            match op {
                MetaPolicyOp::SetSnapshotPin { name, pinned } => {
                    if let Some(s) = summary.snapshots.get_mut(&name) { s.pinned = pinned; }
                }
                MetaPolicyOp::AddGuardrail { rule } => {
                    summary.guardrails.retain(|r| r.id != rule.id);
                    summary.guardrails.push(rule);
                }
                MetaPolicyOp::RemoveGuardrail { rule_id } => {
                    summary.guardrails.retain(|r| r.id != rule_id);
                }
                MetaPolicyOp::SetBranchQuota { branch, policy } => {
                    if let Some(b) = summary.branches.get_mut(&branch) { b.quota = policy; }
                }
                MetaPolicyOp::ResetBranch { name, base_snap_name } => {
                    if !summary.empty_overlay_branches.contains(&name)
                        || !summary.full_snapshots.contains(&base_snap_name)
                    {
                        return false;
                    }
                    if let Some(b) = summary.branches.get_mut(&name) { b.updated_at_ms = updated_at_ms; }
                }
                MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
                    if !summary.full_snapshots.contains(&effective_source) {
                        return false;
                    }
                    for (meta, _, ev) in branches {
                        summary.empty_overlay_branches.insert(meta.name.clone());
                        summary.branches.insert(meta.name.clone(), meta);
                        if let Some(ev) = ev { summary.audit_log.push(ev); }
                    }
                }
                MetaPolicyOp::SetBranchLease { branch, lease } => {
                    if let Some(b) = summary.branches.get_mut(&branch) { b.lease = lease; }
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    if !summary.empty_overlay_snapshots.remove(&name) {
                        return false;
                    }
                    summary.snapshots.remove(&name);
                    summary.checkpoints.retain(|c| c.snapshot_name != name);
                }
                MetaPolicyOp::RollbackBranch { .. } | MetaPolicyOp::CloneFile { .. } | MetaPolicyOp::PromoteBranch(_) | MetaPolicyOp::MergeBranch(_) => return false,
            }
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit } => {
            if summary.full_branches.contains(&source_branch) {
                summary.full_snapshots.insert(snap_meta.name.clone());
            } else if summary.empty_overlay_branches.contains(&source_branch) {
                summary.empty_overlay_snapshots.insert(snap_meta.name.clone());
            }
            summary.snapshots.insert(snap_meta.name.clone(), snap_meta);
            summary.checkpoints.push(meta);
            if let Some(ev) = snap_audit { summary.audit_log.push(ev); }
            if let Some(ev) = ckpt_audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::SetNodeMeta { branch, updated_at_ms, audit, .. } => {
            if let Some(bm) = summary.branches.get_mut(&branch) { bm.updated_at_ms = updated_at_ms; }
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::Hardlink { branch, updated_at_ms, audit, storage_delta, .. } => {
            summary.empty_overlay_branches.remove(&branch);
            if let Some(bm) = summary.branches.get_mut(&branch) { bm.updated_at_ms = updated_at_ms; }
            if let Some(d) = storage_delta {
                if !d.removed_extents.is_empty() || !d.upserted_extents.is_empty() { return false; }
                summary.dedup_hits = d.dedup_hits;
                summary.dedup_saved_bytes = d.dedup_saved_bytes;
                if let Some(slots) = d.free_slots { summary.free_slots_count = slots.len(); }
            }
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::RenamePath { branch, updated_at_ms, audit, storage_delta, .. } => {
            if let Some(d) = storage_delta {
                if !d.removed_extents.is_empty() || !d.upserted_extents.is_empty() { return false; }
                summary.dedup_hits = d.dedup_hits;
                summary.dedup_saved_bytes = d.dedup_saved_bytes;
                if let Some(slots) = d.free_slots { summary.free_slots_count = slots.len(); }
            }
            if let Some(bm) = summary.branches.get_mut(&branch) { bm.updated_at_ms = updated_at_ms; }
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        WalMutation::ApplyNode { branch, updated_at_ms, audit, storage_delta: None, .. } => {
            summary.empty_overlay_branches.remove(&branch);
            if let Some(bm) = summary.branches.get_mut(&branch) { bm.updated_at_ms = updated_at_ms; }
            if let Some(ev) = audit { summary.audit_log.push(ev); }
            true
        }
        _ => false,
    }
}

pub fn open_volume_summary_readonly(path: &Path) -> RafsResult<VolumeSummary> {
    let (file, sb, report, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if has_clean_empty_wal {
        if let Some(summary) = read_rbin3_summary_from_file(&file, &sb, report)? {
            return Ok(summary);
        }
    } else if !sb.wal_fenced && sb.checkpoint_len >= 53 {
        if let Some(mut summary) = read_rbin3_summary_from_file(&file, &sb, report)? {
            let scan = scan_wal_records(&file, &sb)?;
            if !scan.bad_tail_detected {
                let mut ok = true;
                let mut last_seq = sb.commit_seq;
                let n_frames = scan.records.len();
                for rec in scan.records {
                    let mutation = match decode_wal_mutation(&rec.payload) {
                        Ok(m) => m,
                        Err(_) => { ok = false; break; }
                    };
                    if !try_overlay_wal_on_summary(&mut summary, mutation) {
                        ok = false;
                        break;
                    }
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
