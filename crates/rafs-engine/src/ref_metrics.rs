use crate::bin_codec::{parse_rbin3_header, BinTailV2, RBIN3_HEADER_SIZE, RBIN3_MAGIC};
use crate::bin_wire::read_bytes;
use crate::branch_accounting::compute_overlay_exclusive_bytes;
use crate::state::{BranchRecord, MetaPolicyOp, SnapshotRecord, WalMutation};
use crate::tree::{collect_tree_extents_fast, count_tree_inodes, FsNode};
use crate::wal_codec::decode_wal_mutation;
use ahash::AHashMap;
use rafs_core::{
    compute_crc32c, AuditEvent, BranchMeta, ExtentId, RafsError, RafsResult, SnapSeq, SnapshotMeta,
    Superblock,
};
use rafs_storage::{read_exact_at, scan_wal_records, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BinRefMetrics {
    pub inode_count: u64,
    pub file_blocks: usize,
    pub unique_extents: usize,
    pub logical_bytes: u64,
    pub unique_bytes: u64,
    pub shared_bytes: u64,
    pub exclusive_bytes: u64,
}

type TreeSummaryCache = AHashMap<*const FsNode, (u64, usize, u64, u64, AHashMap<ExtentId, u64>)>;

fn cached_tree_summary<'a>(
    store: &StorageState,
    root: &Arc<FsNode>,
    cache: &'a mut TreeSummaryCache,
) -> &'a (u64, usize, u64, u64, AHashMap<ExtentId, u64>) {
    let ptr = Arc::as_ptr(root);
    cache.entry(ptr).or_insert_with(|| {
        let mut exts = AHashMap::new();
        collect_tree_extents_fast(root, &mut exts);
        let (mut file_blocks, mut logical_bytes, mut unique_bytes) = (0usize, 0u64, 0u64);
        for (eid, cnt) in &exts {
            file_blocks += *cnt as usize;
            if let Some(ext) = store.extents.get(eid) {
                logical_bytes += ext.payload_len as u64 * *cnt;
                unique_bytes += ext.payload_len as u64;
            }
        }
        (count_tree_inodes(root), file_blocks, logical_bytes, unique_bytes, exts)
    })
}

pub(crate) fn compute_branch_rbin3_metrics(
    store: &StorageState,
    br: &BranchRecord,
    cache: &mut TreeSummaryCache,
) -> BinRefMetrics {
    let (inode_count, file_blocks, logical_bytes, unique_bytes, exts) =
        cached_tree_summary(store, &br.tree.root, cache);
    let (exclusive_bytes, shared_bytes) = if br.overlay_base_snap.is_some() {
        let excl = compute_overlay_exclusive_bytes(store, &br.own_extents);
        let mut sh = 0u64;
        for eid in exts.keys() {
            if let Some(ext) = store.extents.get(eid) {
                let own_cnt = br.own_extents.get(eid).copied().unwrap_or(0);
                if !(own_cnt > 0 && ext.refcount == own_cnt) {
                    sh += ext.payload_len as u64;
                }
            }
        }
        (excl, sh)
    } else {
        let (mut excl, mut sh) = (0u64, 0u64);
        for (eid, cnt) in exts {
            if let Some(ext) = store.extents.get(eid) {
                if ext.refcount == *cnt { excl += ext.payload_len as u64; } else { sh += ext.payload_len as u64; }
            }
        }
        (excl, sh)
    };
    BinRefMetrics {
        inode_count: *inode_count, file_blocks: *file_blocks, unique_extents: exts.len(),
        logical_bytes: *logical_bytes, unique_bytes: *unique_bytes, shared_bytes, exclusive_bytes,
    }
}

pub(crate) fn compute_snapshot_rbin3_metrics(
    store: &StorageState,
    sn: &SnapshotRecord,
    cache: &mut TreeSummaryCache,
) -> BinRefMetrics {
    let (inode_count, file_blocks, logical_bytes, unique_bytes, exts) =
        cached_tree_summary(store, &sn.tree.root, cache);
    let exclusive_bytes = if sn.overlay_base_snap.is_some() {
        compute_overlay_exclusive_bytes(store, &sn.own_extents)
    } else {
        let mut excl = 0u64;
        for (eid, cnt) in exts {
            if let Some(ext) = store.extents.get(eid) {
                if ext.refcount == *cnt { excl += ext.payload_len as u64; }
            }
        }
        excl
    };
    BinRefMetrics {
        inode_count: *inode_count, file_blocks: *file_blocks, unique_extents: exts.len(),
        logical_bytes: *logical_bytes, unique_bytes: *unique_bytes,
        shared_bytes: unique_bytes.saturating_sub(exclusive_bytes), exclusive_bytes,
    }
}

pub(crate) fn read_rbin3_tail_v2(file: &File, sb: &Superblock) -> RafsResult<Option<BinTailV2>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 { return Ok(None); }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC { return Ok(None); }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption("rbin3 tail out of checkpoint bounds".into()));
    }
    let mut tail_buf = vec![0u8; hdr.tail_byte_len as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.tail_off as u64, &mut tail_buf)?;
    if compute_crc32c(&tail_buf) != hdr.tail_crc32c {
        return Err(RafsError::Corruption("rbin3 tail crc mismatch".into()));
    }
    let mut pos = 0usize;
    let tail_json = read_bytes(&tail_buf, &mut pos)?;
    Ok(Some(serde_json::from_slice(tail_json)?))
}

pub(crate) struct FastRefView {
    pub branches: BTreeMap<String, FastBranchView>,
    pub snapshots: BTreeMap<String, FastSnapView>,
    pub next_audit_seq: u64,
    pub refcounts_mutated: bool,
    pub init_next_extent_id: u64,
    pub pre_ckpt_rc_inc: bool,
    pub pre_ckpt_rc_dec: bool,
    pub post_ckpt_full_snaps: ahash::AHashSet<String>,
    pub post_ckpt_full_branches: ahash::AHashSet<String>,
}

pub(crate) struct FastBranchView {
    pub meta: BranchMeta,
    pub ancestor_snapshots: Vec<SnapSeq>,
    pub overlay_base_snap: Option<String>,
    pub own_extents_empty: bool,
    pub own_has_pre_ckpt: bool,
    pub metrics: Option<BinRefMetrics>,
    pub ckpt_metrics: Option<BinRefMetrics>,
}

pub(crate) struct FastSnapView {
    pub meta: SnapshotMeta,
    pub overlay_base_snap: Option<String>,
    pub own_extents_empty: bool,
    pub metrics: Option<BinRefMetrics>,
}

pub(crate) fn overlay_metrics_from_base(base: &BinRefMetrics) -> BinRefMetrics {
    BinRefMetrics {
        inode_count: base.inode_count, file_blocks: base.file_blocks,
        unique_extents: base.unique_extents, logical_bytes: base.logical_bytes,
        unique_bytes: base.unique_bytes, shared_bytes: base.unique_bytes, exclusive_bytes: 0,
    }
}

fn track_delta_pre_ckpt(view: &mut FastRefView, d: &crate::state::StorageDelta) {
    let lim = view.init_next_extent_id;
    for &eid in &d.removed_extents {
        if eid < lim { view.pre_ckpt_rc_dec = true; }
    }
    for rec in &d.upserted_extents {
        if rec.id < lim { view.pre_ckpt_rc_inc = true; view.pre_ckpt_rc_dec = true; }
    }
    for &(eid, rd) in &d.refcount_deltas {
        if eid < lim {
            if rd > 0 { view.pre_ckpt_rc_inc = true; }
            else if rd < 0 { view.pre_ckpt_rc_dec = true; }
        }
    }
}

fn mark_branch_mutated(view: &mut FastRefView, branch: &str, ts: u64, clear_ov: bool) {
    view.refcounts_mutated = true;
    if let Some(b) = view.branches.get_mut(branch) {
        if clear_ov { b.overlay_base_snap = None; }
        b.own_extents_empty = false;
        b.metrics = None;
        b.meta.updated_at_ms = ts;
    }
}

fn bump_audit(view: &mut FastRefView, ev: Option<AuditEvent>) {
    if let Some(e) = ev { view.next_audit_seq = view.next_audit_seq.max(e.seq + 1); }
}

fn apply_meta_policy_to_view(view: &mut FastRefView, op: MetaPolicyOp, ts: u64) {
    match op {
        MetaPolicyOp::SetSnapshotPin { name, pinned } => {
            if let Some(s) = view.snapshots.get_mut(&name) { s.meta.pinned = pinned; }
        }
        MetaPolicyOp::AddGuardrail { .. } | MetaPolicyOp::RemoveGuardrail { .. } => {}
        MetaPolicyOp::SetBranchQuota { branch, policy } => {
            if let Some(b) = view.branches.get_mut(&branch) { b.meta.quota = policy; }
        }
        MetaPolicyOp::SetBranchLease { branch, lease } => {
            if let Some(b) = view.branches.get_mut(&branch) { b.meta.lease = lease; }
        }
        MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
            let (ov_base, ov_empty, has_pre, base_m) = match view.snapshots.get(&effective_source) {
                Some(sn) if sn.overlay_base_snap.is_none() => (
                    Some(effective_source.clone()), true, false,
                    sn.metrics.as_ref().map(overlay_metrics_from_base),
                ),
                Some(sn) => match sn.overlay_base_snap.as_deref() {
                    Some(rb) if view.snapshots.contains_key(rb) && sn.own_extents_empty => (
                        Some(rb.to_string()), true, false,
                        view.snapshots.get(rb).and_then(|r| r.metrics.as_ref()).map(overlay_metrics_from_base),
                    ),
                    Some(rb) if view.snapshots.contains_key(rb) => {
                        view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true;
                        (Some(rb.to_string()), false, true, None)
                    }
                    _ => { view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true; (None, false, true, None) }
                },
                None => { view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true; (None, false, true, None) }
            };
            for (meta, ancestor_snapshots, ev) in branches {
                bump_audit(view, ev);
                view.branches.insert(meta.name.clone(), FastBranchView {
                    meta, ancestor_snapshots, overlay_base_snap: ov_base.clone(),
                    own_extents_empty: ov_empty, own_has_pre_ckpt: has_pre, metrics: base_m.clone(),
                    ckpt_metrics: None,
                });
            }
        }
        MetaPolicyOp::DeleteSnapshot { name, .. } => {
            let has_dep = view.branches.values().any(|b| b.overlay_base_snap.as_deref() == Some(name.as_str()))
                || view.snapshots.values().any(|s| s.overlay_base_snap.as_deref() == Some(name.as_str()));
            let paired_post_full = view.post_ckpt_full_snaps.remove(&name) && !has_dep && !view.pre_ckpt_rc_dec;
            if let Some(old) = view.snapshots.remove(&name) {
                if !(old.overlay_base_snap.is_some() && old.own_extents_empty) {
                    view.refcounts_mutated = true;
                    if !paired_post_full {
                        view.pre_ckpt_rc_dec = true;
                    }
                }
            }
            for b in view.branches.values_mut() {
                if b.overlay_base_snap.as_deref() == Some(name.as_str()) {
                    b.overlay_base_snap = None; b.own_extents_empty = false; b.own_has_pre_ckpt = true; b.metrics = None;
                }
            }
            for s in view.snapshots.values_mut() {
                if s.overlay_base_snap.as_deref() == Some(name.as_str()) {
                    s.overlay_base_snap = None; s.own_extents_empty = false; s.metrics = None;
                }
            }
        }
        MetaPolicyOp::ResetBranch { name, base_snap_name } => {
            let (old_ov_no_pre, old_ov_empty) = view.branches.get(&name).map(|b| (
                b.overlay_base_snap.is_some() && !b.own_has_pre_ckpt,
                b.overlay_base_snap.is_some() && b.own_extents_empty,
            )).unwrap_or((false, false));
            let (ov_base, ov_empty, base_m) = match view.snapshots.get(&base_snap_name) {
                Some(s) if s.overlay_base_snap.is_none() => (
                    Some(base_snap_name.clone()), true, s.metrics.as_ref().map(overlay_metrics_from_base),
                ),
                Some(s) => match s.overlay_base_snap.as_deref() {
                    Some(rb) if view.snapshots.contains_key(rb) => (
                        Some(rb.to_string()),
                        s.own_extents_empty,
                        if s.own_extents_empty { s.metrics.as_ref().map(overlay_metrics_from_base) } else { None },
                    ),
                    _ => (None, false, None),
                },
                None => (None, false, None),
            };
            if !old_ov_empty || !ov_empty { view.refcounts_mutated = true; }
            if !ov_empty { view.pre_ckpt_rc_inc = true; }
            if !old_ov_no_pre { view.pre_ckpt_rc_dec = true; }
            if let Some(b) = view.branches.get_mut(&name) {
                b.overlay_base_snap = ov_base;
                b.own_extents_empty = ov_empty; b.own_has_pre_ckpt = !ov_empty;
                b.metrics = base_m; b.meta.updated_at_ms = ts;
            }
        }
        MetaPolicyOp::CloneFile { branch, .. } => {
            view.pre_ckpt_rc_inc = true; view.pre_ckpt_rc_dec = true;
            if let Some(b) = view.branches.get_mut(&branch) { b.own_has_pre_ckpt = true; }
            mark_branch_mutated(view, &branch, ts, false);
        }
        MetaPolicyOp::PromoteBranch(op) => {
            bump_audit(view, Some(op.safety_audit)); bump_audit(view, Some(op.promote_audit));
            view.pre_ckpt_rc_inc = true;
            let ov = view.branches.get(&op.target_branch).and_then(|b| b.overlay_base_snap.clone());
            if ov.is_some() { view.post_ckpt_full_branches.insert(op.target_branch.clone()); }
            view.snapshots.insert(op.safety_snap_name, FastSnapView {
                meta: op.safety_snap_meta, overlay_base_snap: ov, own_extents_empty: false, metrics: None,
            });
            if let Some(b) = view.branches.get_mut(&op.target_branch) { b.own_has_pre_ckpt = true; }
            mark_branch_mutated(view, &op.target_branch, ts, true);
        }
        MetaPolicyOp::MergeBranch(op) => {
            bump_audit(view, Some(op.safety_audit)); bump_audit(view, Some(op.merge_audit));
            view.pre_ckpt_rc_inc = true;
            let ov = view.branches.get(&op.target_branch).and_then(|b| b.overlay_base_snap.clone());
            if ov.is_some() { view.post_ckpt_full_branches.insert(op.target_branch.clone()); }
            view.snapshots.insert(op.safety_snap_name, FastSnapView {
                meta: op.safety_snap_meta, overlay_base_snap: ov, own_extents_empty: false, metrics: None,
            });
            if let Some(b) = view.branches.get_mut(&op.target_branch) { b.own_has_pre_ckpt = true; }
            mark_branch_mutated(view, &op.target_branch, ts, true);
        }
        MetaPolicyOp::RollbackBranch { branch, target_snapshot, safety_snap_name, safety_snap_meta, safety_audit, rollback_audit, restore_audit } => {
            bump_audit(view, Some(safety_audit)); bump_audit(view, Some(rollback_audit)); bump_audit(view, restore_audit);
            let old_ov = view.branches.get(&branch).and_then(|b| b.overlay_base_snap.clone());
            let old_empty = view.branches.get(&branch).map(|b| b.overlay_base_snap.is_some() && b.own_extents_empty).unwrap_or(false);
            view.snapshots.insert(safety_snap_name, FastSnapView {
                meta: safety_snap_meta, overlay_base_snap: old_ov, own_extents_empty: old_empty, metrics: None,
            });
            if branch == "main" {
                view.pre_ckpt_rc_inc = true;
                if let Some(b) = view.branches.get_mut(&branch) { b.own_has_pre_ckpt = true; }
                mark_branch_mutated(view, &branch, ts, true);
            } else {
                let target_info = view.snapshots.get(&target_snapshot).map(|s| (
                    s.meta.snapshot_seq,
                    s.overlay_base_snap.clone(),
                    s.own_extents_empty,
                    s.metrics.as_ref().map(overlay_metrics_from_base),
                ));
                match target_info {
                    Some((tseq, None, _, base_m)) => {
                        if let Some(b) = view.branches.get_mut(&branch) {
                            b.overlay_base_snap = Some(target_snapshot);
                            b.own_extents_empty = true;
                            b.own_has_pre_ckpt = false;
                            b.metrics = base_m;
                            b.meta.base_snapshot_seq = tseq;
                            b.meta.updated_at_ms = ts;
                            if !b.ancestor_snapshots.contains(&tseq) { b.ancestor_snapshots.push(tseq); }
                        }
                    }
                    Some((tseq, Some(rb), is_empty, _)) if view.snapshots.contains_key(&rb) => {
                        view.pre_ckpt_rc_inc = true;
                        view.refcounts_mutated = true;
                        let base_m = if is_empty {
                            view.snapshots.get(&rb).and_then(|s| s.metrics.as_ref()).map(overlay_metrics_from_base)
                        } else {
                            None
                        };
                        if let Some(b) = view.branches.get_mut(&branch) {
                            b.overlay_base_snap = Some(rb);
                            b.own_extents_empty = is_empty;
                            b.own_has_pre_ckpt = !is_empty;
                            b.metrics = base_m;
                            b.meta.base_snapshot_seq = tseq;
                            b.meta.updated_at_ms = ts;
                            if !b.ancestor_snapshots.contains(&tseq) { b.ancestor_snapshots.push(tseq); }
                        }
                    }
                    _ => {
                        view.pre_ckpt_rc_inc = true;
                        if let Some(b) = view.branches.get_mut(&branch) { b.own_has_pre_ckpt = true; }
                        mark_branch_mutated(view, &branch, ts, true);
                    }
                }
            }
        }
    }
}

fn apply_wal_to_ref_view(view: &mut FastRefView, mutation: WalMutation) -> bool {
    match mutation {
        WalMutation::CreateSnapshot { meta, source_branch, audit } => {
            bump_audit(view, audit);
            let Some(br) = view.branches.get(&source_branch) else { return false; };
            let is_empty_ov = br.overlay_base_snap.is_some() && br.own_extents_empty;
            if !is_empty_ov {
                view.refcounts_mutated = true;
                if br.overlay_base_snap.is_none() || br.own_has_pre_ckpt {
                    view.pre_ckpt_rc_inc = true;
                }
            }
            let metrics = if is_empty_ov {
                br.overlay_base_snap.as_deref().and_then(|b| view.snapshots.get(b))
                    .and_then(|s| s.metrics.as_ref()).map(overlay_metrics_from_base)
            } else {
                br.metrics.as_ref().map(overlay_metrics_from_base)
            };
            let ov_base = br.overlay_base_snap.clone();
            let updated_br_m = if !is_empty_ov {
                br.metrics.as_ref().map(overlay_metrics_from_base)
            } else {
                None
            };
            if let Some(m) = updated_br_m {
                if let Some(bmut) = view.branches.get_mut(&source_branch) {
                    bmut.metrics = Some(m);
                }
            }
            if ov_base.is_none() {
                view.post_ckpt_full_snaps.insert(meta.name.clone());
            }
            view.snapshots.insert(meta.name.clone(), FastSnapView {
                meta, overlay_base_snap: ov_base, own_extents_empty: is_empty_ov, metrics,
            });
            true
        }
        WalMutation::CreateCheckpoint { snap_meta, source_branch, snap_audit, ckpt_audit, .. } => {
            bump_audit(view, ckpt_audit);
            apply_wal_to_ref_view(view, WalMutation::CreateSnapshot { meta: snap_meta, source_branch, audit: snap_audit })
        }
        WalMutation::ForkBranch { source_ref, meta, ancestor_snapshots, audit } => {
            bump_audit(view, audit);
            let (ov_base, ov_empty, has_pre, metrics) = match view.snapshots.get(&source_ref) {
                Some(sn) if sn.overlay_base_snap.is_none() => (
                    Some(source_ref), true, false, sn.metrics.as_ref().map(overlay_metrics_from_base),
                ),
                Some(sn) => match sn.overlay_base_snap.as_deref() {
                    Some(rb) if view.snapshots.contains_key(rb) && sn.own_extents_empty => (
                        Some(rb.to_string()), true, false,
                        view.snapshots.get(rb).and_then(|r| r.metrics.as_ref()).map(overlay_metrics_from_base),
                    ),
                    Some(rb) if view.snapshots.contains_key(rb) => {
                        view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true;
                        (Some(rb.to_string()), false, true, None)
                    }
                    _ => { view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true; (None, false, true, None) }
                },
                None => { view.refcounts_mutated = true; view.pre_ckpt_rc_inc = true; (None, false, true, None) }
            };
            let ckpt_m = metrics.clone();
            view.branches.insert(meta.name.clone(), FastBranchView {
                meta, ancestor_snapshots, overlay_base_snap: ov_base, own_extents_empty: ov_empty,
                own_has_pre_ckpt: has_pre, metrics, ckpt_metrics: ckpt_m,
            });
            true
        }
        WalMutation::DeleteBranch { name, audit } => {
            bump_audit(view, audit);
            let paired_post_full = view.post_ckpt_full_branches.remove(&name) && !view.pre_ckpt_rc_dec;
            if let Some(old) = view.branches.remove(&name) {
                if !(old.overlay_base_snap.is_some() && old.own_extents_empty) { view.refcounts_mutated = true; }
                if !(old.overlay_base_snap.is_some() && !old.own_has_pre_ckpt) && !paired_post_full {
                    view.pre_ckpt_rc_dec = true;
                }
            }
            true
        }
        WalMutation::SetNodeMeta { branch, updated_at_ms, audit, .. } => {
            bump_audit(view, audit);
            if let Some(b) = view.branches.get_mut(&branch) { b.meta.updated_at_ms = updated_at_ms; }
            true
        }
        WalMutation::WriteFileBlocks { branch, updated_at_ms, audit, storage_delta, own_extents_delta, .. }
        | WalMutation::ApplyNode { branch, updated_at_ms, audit, storage_delta, own_extents_delta, .. }
        | WalMutation::RenamePath { branch, updated_at_ms, audit, storage_delta, own_extents_delta, .. }
        | WalMutation::Hardlink { branch, updated_at_ms, audit, storage_delta, own_extents_delta, .. } => {
            bump_audit(view, audit);
            if let Some(ref d) = storage_delta { track_delta_pre_ckpt(view, d); }
            let lim = view.init_next_extent_id;
            if own_extents_delta.iter().any(|&(eid, d)| d > 0 && eid < lim) {
                if let Some(b) = view.branches.get_mut(&branch) { b.own_has_pre_ckpt = true; }
            }
            mark_branch_mutated(view, &branch, updated_at_ms, false);
            true
        }
        WalMutation::TruncateFile { branch, updated_at_ms, audit, .. }
        | WalMutation::PunchHole { branch, updated_at_ms, audit, .. } => {
            bump_audit(view, audit);
            view.pre_ckpt_rc_inc = true; view.pre_ckpt_rc_dec = true;
            if let Some(b) = view.branches.get_mut(&branch) { b.own_has_pre_ckpt = true; }
            mark_branch_mutated(view, &branch, updated_at_ms, false);
            true
        }
        WalMutation::ReflinkRange { dst_branch, updated_at_ms, audit, .. } => {
            bump_audit(view, audit);
            view.pre_ckpt_rc_inc = true; view.pre_ckpt_rc_dec = true;
            if let Some(b) = view.branches.get_mut(&dst_branch) { b.own_has_pre_ckpt = true; }
            mark_branch_mutated(view, &dst_branch, updated_at_ms, false);
            true
        }
        WalMutation::MetaPolicy { op, updated_at_ms, audit, .. } => {
            bump_audit(view, audit); apply_meta_policy_to_view(view, op, updated_at_ms); true
        }
        WalMutation::ImportDelta3(op) => {
            bump_audit(view, op.audit);
            let is_empty = op.own_extents.is_empty();
            if !is_empty || op.storage_delta.is_some() { view.refcounts_mutated = true; }
            if let Some(ref d) = op.storage_delta { track_delta_pre_ckpt(view, d); }
            let eff_base = view
                .snapshots
                .get(&op.base_snap_name)
                .and_then(|s| s.overlay_base_snap.clone())
                .unwrap_or(op.base_snap_name);
            let has_pre = op.own_extents.iter().any(|&(eid, cnt)| cnt > 0 && eid < view.init_next_extent_id);
            if op.as_branch {
                if let Some(meta) = op.branch_meta {
                    view.branches.insert(op.import_name, FastBranchView {
                        meta, ancestor_snapshots: Vec::new(),
                        overlay_base_snap: Some(eff_base), own_extents_empty: is_empty,
                        own_has_pre_ckpt: has_pre, metrics: None, ckpt_metrics: None,
                    });
                }
            } else if let Some(meta) = op.snapshot_meta {
                view.snapshots.insert(op.import_name, FastSnapView {
                    meta, overlay_base_snap: Some(eff_base), own_extents_empty: is_empty, metrics: None,
                });
            }
            true
        }
        WalMutation::ImportDirBatch(op) => {
            if let Some(ref d) = op.storage_delta { track_delta_pre_ckpt(view, d); }
            let lim = view.init_next_extent_id;
            if op.own_extents_delta.iter().any(|&(eid, d)| d > 0 && eid < lim) {
                if let Some(b) = view.branches.get_mut(&op.branch) { b.own_has_pre_ckpt = true; }
            }
            mark_branch_mutated(view, &op.branch, op.updated_at_ms, false);
            true
        }
    }
}

pub(crate) fn load_fast_ref_view(
    file: &File,
    sb: &Superblock,
    has_clean_empty_wal: bool,
) -> RafsResult<Option<(FastRefView, u64, u64, u64)>> {
    if sb.wal_fenced { return Ok(None); }
    let Some(tail) = read_rbin3_tail_v2(file, sb)? else { return Ok(None); };
    let init_eid = tail.next_extent_id;
    let mut view = FastRefView {
        branches: tail.branches.into_iter().map(|(k, v)| {
            let own_empty = v.own_extents.is_empty();
            let own_pre = v.own_extents.keys().any(|&eid| eid < init_eid);
            (k, FastBranchView {
                meta: v.meta, ancestor_snapshots: v.ancestor_snapshots,
                overlay_base_snap: v.overlay_base_snap, own_extents_empty: own_empty,
                own_has_pre_ckpt: own_pre, ckpt_metrics: v.metrics.clone(), metrics: v.metrics,
            })
        }).collect(),
        snapshots: tail.snapshots.into_iter().map(|(k, v)| (k, FastSnapView {
            meta: v.meta, overlay_base_snap: v.overlay_base_snap, own_extents_empty: v.own_extents.is_empty(), metrics: v.metrics,
        })).collect(),
        next_audit_seq: tail.next_audit_seq,
        refcounts_mutated: false,
        init_next_extent_id: init_eid,
        pre_ckpt_rc_inc: false,
        pre_ckpt_rc_dec: false,
        post_ckpt_full_snaps: ahash::AHashSet::new(),
        post_ckpt_full_branches: ahash::AHashSet::new(),
    };
    if has_clean_empty_wal {
        return Ok(Some((view, sb.wal_region_offset, 1, sb.commit_seq.saturating_add(1))));
    }
    let scan = scan_wal_records(file, sb)?;
    if scan.bad_tail_detected { return Ok(None); }
    let (mut last_seq, mut max_tx) = (sb.commit_seq, 0u64);
    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx = max_tx.max(rec.tx_id);
        let Ok(m) = decode_wal_mutation(&rec.payload) else { return Ok(None); };
        if !apply_wal_to_ref_view(&mut view, m) { return Ok(None); }
    }
    Ok(Some((view, scan.valid_end_offset, max_tx.saturating_add(1), last_seq.saturating_add(1))))
}
