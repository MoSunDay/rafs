use crate::bin_codec::{read_rbin3_fast_tail_from_file, FastBranchInfo, FastWalTail};
use crate::branch::BranchForkOpts;
use crate::checkpoint::CheckpointRequest;
use crate::snapshot::SnapshotCreateOpts;
use crate::state::{MetaPolicyOp, WalMutation};
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use rafs_core::{
    now_ms, validate_ref_name, AuditEvent, AuditOp, BranchLease, BranchMeta, CheckpointMeta,
    compute_crc32c, encode_wal_header, CommitSeq, HealthState, RafsResult, SnapshotMeta, Superblock, WalFrameHeader, WAL_HEADER_SIZE,
};
use rafs_storage::{append_wal_record_raw, open_storage_rw_header, scan_wal_records, sync_container, write_all_at, WAL_COMMIT_TRAILER, WAL_FLAG_COMMIT};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;

pub(crate) struct FastWalCtx {
    pub file: File,
    pub sb: Superblock,
    pub tail: FastWalTail,
    pub wal_cursor: u64,
    pub next_tx_id: u64,
    pub next_commit_seq: CommitSeq,
}

fn resolve_inherited_overlay(tail: &FastWalTail, snap_name: &str) -> (Option<String>, bool) {
    match tail.snapshots.get(snap_name) {
        Some((_, None)) => (Some(snap_name.to_string()), true),
        Some((_, Some(root_base))) => {
            if tail.snapshots.contains_key(root_base) {
                (Some(root_base.clone()), tail.empty_overlay_snaps.contains(snap_name))
            } else {
                (None, false)
            }
        }
        None => (None, false),
    }
}

fn project_branch_data_mutation(
    tail: &mut FastWalTail,
    branch: &str,
    updated_at_ms: u64,
    content_seq: CommitSeq,
    audit: Option<AuditEvent>,
    mutates_extents: bool,
    storage_changed: bool,
) {
    if let Some(b) = tail.branches.get_mut(branch) {
        b.root_hash = None;
        b.meta.updated_at_ms = updated_at_ms;
        if mutates_extents {
            b.own_extents_empty = false;
        }
    }
    tail.content_seq = tail.content_seq.max(content_seq);
    if let Some(ev) = audit {
        tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
    }
    if storage_changed {
        tail.live_extents = None;
    }
}

pub(crate) fn load_fast_wal_ctx(path: &Path) -> RafsResult<Option<FastWalCtx>> {
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced {
        return Ok(None);
    }
    let Some(mut tail) = read_rbin3_fast_tail_from_file(&file, &sb)? else {
        return Ok(None);
    };
    if !matches!(tail.health, HealthState::Healthy) {
        return Ok(None);
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    let mut last_seq = sb.commit_seq;
    let mut max_tx_id = 0u64;
    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx_id = max_tx_id.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        match mutation {
            WalMutation::CreateSnapshot { meta, source_branch, audit } => {
                tail.next_snapshot_seq = tail.next_snapshot_seq.max(meta.snapshot_seq + 1);
                let br_info = tail.branches.get(&source_branch);
                let ov_base = br_info.and_then(|b| b.overlay_base_snap.clone());
                if ov_base.is_some() && br_info.map(|b| b.own_extents_empty).unwrap_or(false) {
                    tail.empty_overlay_snaps.insert(meta.name.clone());
                } else {
                    tail.empty_overlay_snaps.remove(&meta.name);
                }
                tail.snapshots.insert(meta.name.clone(), (meta, ov_base));
                if let Some(ev) = audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
            }
            WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit } => {
                tail.next_snapshot_seq = tail.next_snapshot_seq.max(snap_meta.snapshot_seq + 1);
                let br_info = tail.branches.get(&source_branch);
                let ov_base = br_info.and_then(|b| b.overlay_base_snap.clone());
                if ov_base.is_some() && br_info.map(|b| b.own_extents_empty).unwrap_or(false) {
                    tail.empty_overlay_snaps.insert(snap_meta.name.clone());
                } else {
                    tail.empty_overlay_snaps.remove(&snap_meta.name);
                }
                tail.snapshots.insert(snap_meta.name.clone(), (snap_meta, ov_base));
                tail.checkpoints.push(meta);
                if let Some(ev) = snap_audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
                if let Some(ev) = ckpt_audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
            }
            WalMutation::ForkBranch { source_ref, meta, ancestor_snapshots, audit } => {
                let rh = Some(meta.base_tree_hash.clone());
                let (ov_base, ov_empty) = resolve_inherited_overlay(&tail, &source_ref);
                tail.branches.insert(meta.name.clone(), FastBranchInfo {
                    meta,
                    root_hash: rh,
                    ancestor_snapshots,
                    overlay_base_snap: ov_base,
                    own_extents_empty: ov_empty,
                });
                if let Some(ev) = audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
            }
            WalMutation::DeleteBranch { name, audit } => {
                if let Some(old) = tail.branches.remove(&name) {
                    if !(old.overlay_base_snap.is_some() && old.own_extents_empty) {
                        tail.live_extents = None;
                    }
                }
                if let Some(ev) = audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
            }
            WalMutation::MetaPolicy { op, updated_at_ms, content_seq, audit } => {
                match op {
                    MetaPolicyOp::SetSnapshotPin { name, pinned } => {
                        if let Some((s, _)) = tail.snapshots.get_mut(&name) { s.pinned = pinned; }
                    }
                    MetaPolicyOp::AddGuardrail { rule } => {
                        tail.guardrails.retain(|r| r.id != rule.id);
                        tail.guardrails.push(rule);
                    }
                    MetaPolicyOp::RemoveGuardrail { rule_id } => {
                        tail.guardrails.retain(|r| r.id != rule_id);
                    }
                    MetaPolicyOp::SetBranchQuota { branch, policy } => {
                        if let Some(b) = tail.branches.get_mut(&branch) { b.meta.quota = policy; }
                    }
                    MetaPolicyOp::ResetBranch { name, base_snap_name } => {
                        let rh = tail.snapshots.get(&base_snap_name).map(|(m, _)| m.root_hash.clone());
                        let (ov_base, ov_empty) = resolve_inherited_overlay(&tail, &base_snap_name);
                        if let Some(b) = tail.branches.get_mut(&name) {
                            if !(b.overlay_base_snap.is_some() && b.own_extents_empty) {
                                tail.live_extents = None;
                            }
                            b.meta.updated_at_ms = updated_at_ms;
                            if let Some(rh) = rh {
                                b.root_hash = Some(rh);
                                b.overlay_base_snap = ov_base;
                                b.own_extents_empty = ov_empty;
                            }
                        }
                    }
                    MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
                        let (ov_base, ov_empty) = resolve_inherited_overlay(&tail, &effective_source);
                        for (meta, ancestor_snapshots, ev) in branches {
                            let rh = Some(meta.base_tree_hash.clone());
                            tail.branches.insert(meta.name.clone(), FastBranchInfo {
                                meta,
                                root_hash: rh,
                                ancestor_snapshots,
                                overlay_base_snap: ov_base.clone(),
                                own_extents_empty: ov_empty,
                            });
                            if let Some(ev) = ev {
                                tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                            }
                        }
                    }
                    MetaPolicyOp::SetBranchLease { branch, lease } => {
                        if let Some(br) = tail.branches.get_mut(&branch) {
                            br.meta.lease = lease;
                        }
                    }
                    MetaPolicyOp::DeleteSnapshot { name, .. } => {
                        for br in tail.branches.values_mut() {
                            if br.overlay_base_snap.as_deref() == Some(name.as_str()) {
                                br.overlay_base_snap = None;
                                br.own_extents_empty = false;
                            }
                        }
                        for (sname, (_, ov_base)) in tail.snapshots.iter_mut() {
                            if ov_base.as_deref() == Some(name.as_str()) {
                                *ov_base = None;
                                tail.empty_overlay_snaps.remove(sname);
                            }
                        }
                        if !tail.empty_overlay_snaps.remove(&name) {
                            tail.live_extents = None;
                        }
                        tail.snapshots.remove(&name);
                        tail.checkpoints.retain(|c| c.snapshot_name != name);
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
                        tail.next_snapshot_seq = tail.next_snapshot_seq.max(safety_snap_meta.snapshot_seq + 1);
                        let br_info = tail.branches.get(&branch);
                        let br_ov = br_info.and_then(|b| b.overlay_base_snap.clone());
                        if br_ov.is_some() && br_info.map(|b| b.own_extents_empty).unwrap_or(false) {
                            tail.empty_overlay_snaps.insert(safety_snap_name.clone());
                        } else {
                            tail.empty_overlay_snaps.remove(&safety_snap_name);
                        }
                        tail.snapshots.insert(safety_snap_name, (safety_snap_meta, br_ov));
                        let target_info = tail.snapshots.get(&target_snapshot).map(|(m, _)| (m.snapshot_seq, m.root_hash.clone()));
                        let (resolved_ov, ov_empty) = resolve_inherited_overlay(&tail, &target_snapshot);
                        if let Some((tseq, thash)) = target_info {
                            if let Some(b) = tail.branches.get_mut(&branch) {
                                b.root_hash = Some(thash);
                                b.meta.updated_at_ms = updated_at_ms;
                                if branch == "main" {
                                    b.overlay_base_snap = None;
                                    b.own_extents_empty = false;
                                } else {
                                    b.meta.base_snapshot_seq = tseq;
                                    if !b.ancestor_snapshots.contains(&tseq) {
                                        b.ancestor_snapshots.push(tseq);
                                    }
                                    b.overlay_base_snap = resolved_ov;
                                    b.own_extents_empty = ov_empty;
                                }
                            }
                        }
                        tail.live_extents = None;
                        for ev in [Some(safety_audit), Some(rollback_audit), restore_audit].into_iter().flatten() {
                            tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                        }
                    }
                    MetaPolicyOp::CloneFile { branch, .. } => {
                        tail.live_extents = None;
                        if let Some(b) = tail.branches.get_mut(&branch) {
                            b.root_hash = None;
                            b.own_extents_empty = false;
                            b.meta.updated_at_ms = updated_at_ms;
                        }
                    }
                    MetaPolicyOp::PromoteBranch(op) => {
                        tail.next_snapshot_seq = tail.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
                        let src_hash = tail.branches.get(&op.source_branch).and_then(|s| s.root_hash.clone());
                        let old_t = tail.branches.get(&op.target_branch);
                        let old_ov = old_t.and_then(|b| b.overlay_base_snap.clone());
                        if old_ov.is_some() && old_t.map(|b| b.own_extents_empty).unwrap_or(false) {
                            tail.empty_overlay_snaps.insert(op.safety_snap_name.clone());
                        } else {
                            tail.empty_overlay_snaps.remove(&op.safety_snap_name);
                        }
                        tail.snapshots.insert(op.safety_snap_name, (op.safety_snap_meta, old_ov));
                        if let Some(b) = tail.branches.get_mut(&op.target_branch) {
                            b.root_hash = src_hash;
                            b.overlay_base_snap = None;
                            b.own_extents_empty = false;
                            b.meta.updated_at_ms = updated_at_ms;
                        }
                        tail.next_audit_seq = tail.next_audit_seq
                            .max(op.safety_audit.seq + 1)
                            .max(op.promote_audit.seq + 1);
                        tail.live_extents = None;
                    }
                    MetaPolicyOp::MergeBranch(op) => {
                        tail.next_snapshot_seq = tail.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
                        let old_t = tail.branches.get(&op.target_branch);
                        let old_ov = old_t.and_then(|b| b.overlay_base_snap.clone());
                        if old_ov.is_some() && old_t.map(|b| b.own_extents_empty).unwrap_or(false) {
                            tail.empty_overlay_snaps.insert(op.safety_snap_name.clone());
                        } else {
                            tail.empty_overlay_snaps.remove(&op.safety_snap_name);
                        }
                        tail.snapshots.insert(op.safety_snap_name, (op.safety_snap_meta, old_ov));
                        if let Some(b) = tail.branches.get_mut(&op.target_branch) {
                            b.root_hash = None;
                            b.overlay_base_snap = None;
                            b.own_extents_empty = false;
                            b.meta.updated_at_ms = updated_at_ms;
                        }
                        tail.next_audit_seq = tail.next_audit_seq
                            .max(op.safety_audit.seq + 1)
                            .max(op.merge_audit.seq + 1);
                        tail.live_extents = None;
                    }
                }
                tail.content_seq = tail.content_seq.max(content_seq);
                if let Some(ev) = audit {
                    tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1);
                }
            }
            WalMutation::WriteFileBlocks { branch, updated_at_ms, content_seq, audit, storage_delta, .. }
            | WalMutation::ApplyNode { branch, updated_at_ms, content_seq, audit, storage_delta, .. }
            | WalMutation::RenamePath { branch, updated_at_ms, content_seq, audit, storage_delta, .. }
            | WalMutation::Hardlink { branch, updated_at_ms, content_seq, audit, storage_delta, .. } => {
                let sd_changed = storage_delta
                    .as_ref()
                    .map(|d| {
                        !d.upserted_extents.is_empty()
                            || !d.removed_extents.is_empty()
                            || !d.refcount_deltas.is_empty()
                    })
                    .unwrap_or(false);
                project_branch_data_mutation(&mut tail, &branch, updated_at_ms, content_seq, audit, true, sd_changed);
            }
            WalMutation::SetNodeMeta { branch, updated_at_ms, content_seq, audit, .. } => {
                project_branch_data_mutation(&mut tail, &branch, updated_at_ms, content_seq, audit, false, false);
            }
            WalMutation::ReflinkRange { dst_branch, updated_at_ms, content_seq, audit, .. } => {
                project_branch_data_mutation(&mut tail, &dst_branch, updated_at_ms, content_seq, audit, true, true);
            }
            WalMutation::TruncateFile { branch, updated_at_ms, content_seq, audit, .. } => {
                project_branch_data_mutation(&mut tail, &branch, updated_at_ms, content_seq, audit, true, true);
            }
            WalMutation::PunchHole { branch, updated_at_ms, content_seq, audit, .. } => {
                project_branch_data_mutation(&mut tail, &branch, updated_at_ms, content_seq, audit, true, true);
            }
            WalMutation::ImportDelta3(op) => {
                let is_empty = op.own_extents.is_empty();
                if op.as_branch {
                    if let Some(bm) = op.branch_meta {
                        let rh = Some(bm.base_tree_hash.clone());
                        tail.branches.insert(op.import_name, FastBranchInfo {
                            meta: bm, root_hash: rh, ancestor_snapshots: Vec::new(),
                            overlay_base_snap: Some(op.base_snap_name), own_extents_empty: is_empty,
                        });
                    }
                } else if let Some(sm) = op.snapshot_meta {
                    tail.next_snapshot_seq = tail.next_snapshot_seq.max(sm.snapshot_seq + 1);
                    if is_empty { tail.empty_overlay_snaps.insert(op.import_name.clone()); }
                    tail.snapshots.insert(op.import_name, (sm, Some(op.base_snap_name)));
                }
                tail.content_seq = tail.content_seq.max(op.content_seq);
                if let Some(ev) = op.audit { tail.next_audit_seq = tail.next_audit_seq.max(ev.seq + 1); }
                if op.storage_delta.is_some() { tail.live_extents = None; }
            }
            WalMutation::ImportDirBatch(op) => {
                let sd_changed = op.storage_delta.as_ref().map(|d| !d.upserted_extents.is_empty() || !d.removed_extents.is_empty() || !d.refcount_deltas.is_empty()).unwrap_or(false);
                project_branch_data_mutation(&mut tail, &op.branch, op.updated_at_ms, op.content_seq, None, !op.own_extents_delta.is_empty() || sd_changed, sd_changed);
            }
        }
    }
    Ok(Some(FastWalCtx {
        file,
        sb,
        tail,
        wal_cursor: scan.valid_end_offset,
        next_tx_id: max_tx_id.saturating_add(1),
        next_commit_seq: last_seq.saturating_add(1),
    }))
}

pub(crate) fn commit_fast_wal_frames(ctx: &mut FastWalCtx, mutations: &[WalMutation]) -> RafsResult<bool> {
    if mutations.is_empty() {
        return Ok(true);
    }
    let wal_used = ctx.wal_cursor.saturating_sub(ctx.sb.wal_region_offset);
    let threshold = (ctx.sb.wal_region_size * 3) / 4;
    if wal_used >= threshold {
        return Ok(false);
    }
    let mut payloads = Vec::with_capacity(mutations.len());
    let mut total_bytes = 0u64;
    for m in mutations {
        let p = encode_wal_mutation(m)?;
        total_bytes = total_bytes.saturating_add(WAL_HEADER_SIZE as u64 + p.len() as u64 + 4u64);
        payloads.push(p);
    }
    let wal_end = ctx.sb.wal_region_offset + ctx.sb.wal_region_size;
    if ctx.wal_cursor.saturating_add(total_bytes).saturating_add(4) > wal_end {
        return Ok(false);
    }
    if payloads.len() == 1 {
        let Some(next_cur) = append_wal_record_raw(
            &ctx.file, &ctx.sb, ctx.wal_cursor, ctx.next_tx_id, ctx.next_commit_seq, &payloads[0],
        )? else {
            return Ok(false);
        };
        ctx.wal_cursor = next_cur;
        ctx.next_tx_id = ctx.next_tx_id.saturating_add(1);
        ctx.next_commit_seq = ctx.next_commit_seq.saturating_add(1);
        return Ok(true);
    }
    let mut batch = Vec::with_capacity(total_bytes as usize + 4);
    let mut tx = ctx.next_tx_id;
    let mut seq = ctx.next_commit_seq;
    for p in &payloads {
        let hdr = WalFrameHeader {
            wal_epoch: ctx.sb.wal_epoch, tx_id: tx, commit_seq: seq,
            payload_len: p.len() as u32, payload_crc32c: compute_crc32c(p), flags: WAL_FLAG_COMMIT,
        };
        batch.extend_from_slice(&encode_wal_header(&hdr));
        batch.extend_from_slice(p);
        batch.extend_from_slice(&WAL_COMMIT_TRAILER.to_le_bytes());
        tx = tx.saturating_add(1);
        seq = seq.saturating_add(1);
    }
    batch.extend_from_slice(&[0u8; 4]);
    write_all_at(&ctx.file, ctx.wal_cursor, &batch)?;
    sync_container(&ctx.file)?;
    ctx.wal_cursor = ctx.wal_cursor.saturating_add(total_bytes);
    ctx.next_tx_id = tx;
    ctx.next_commit_seq = seq;
    Ok(true)
}

pub(crate) fn commit_fast_wal(ctx: &FastWalCtx, wal_mut: &WalMutation) -> RafsResult<bool> {
    let wal_used = ctx.wal_cursor.saturating_sub(ctx.sb.wal_region_offset);
    if wal_used >= (ctx.sb.wal_region_size * 3) / 4 {
        return Ok(false);
    }
    let payload = encode_wal_mutation(wal_mut)?;
    Ok(append_wal_record_raw(
        &ctx.file,
        &ctx.sb,
        ctx.wal_cursor,
        ctx.next_tx_id,
        ctx.next_commit_seq,
        &payload,
    )?
    .is_some())
}

pub fn try_fast_create_snapshot(
    path: &Path,
    source_branch: &str,
    name: &str,
    opts: SnapshotCreateOpts,
) -> RafsResult<Option<SnapshotMeta>> {
    if validate_ref_name(name).is_err() {
        return Ok(None);
    }
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    if ctx.tail.snapshots.contains_key(name) || ctx.tail.branches.contains_key(name) {
        return Ok(None);
    }
    let Some(br_info) = ctx.tail.branches.get(source_branch) else {
        return Ok(None);
    };
    let root_hash = match br_info.root_hash.clone() {
        Some(h) => h,
        None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, source_branch)? {
            Some(h) => h,
            None => return Ok(None),
        },
    };
    let seq = ctx.tail.next_snapshot_seq;
    let ts = now_ms();
    let meta = SnapshotMeta {
        name: name.to_string(),
        snapshot_seq: seq,
        root_content_seq: ctx.tail.content_seq,
        created_at_ms: ts,
        source_branch: source_branch.to_string(),
        root_hash: root_hash.clone(),
        pinned: opts.pinned,
        is_safety_snapshot: opts.is_safety_snapshot,
        application_consistent: opts.application_consistent,
        labels: opts.labels,
    };
    let audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: ts,
        branch: source_branch.to_string(),
        agent_id: opts.agent_id,
        op: AuditOp::SnapshotCreate,
        path: None,
        old_hash: None,
        new_hash: Some(meta.root_hash.clone()),
        detail: format!("created snapshot '{}' (seq={})", meta.name, meta.snapshot_seq),
    };
    let wal_mut = WalMutation::CreateSnapshot {
        meta: meta.clone(),
        source_branch: source_branch.to_string(),
        audit: Some(audit),
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(meta))
    } else {
        Ok(None)
    }
}

pub fn try_fast_create_checkpoint(
    path: &Path,
    req: &CheckpointRequest,
) -> RafsResult<Option<CheckpointMeta>> {
    let Some(ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    let Some(br_info) = ctx.tail.branches.get(&req.branch) else {
        return Ok(None);
    };
    let root_hash = match br_info.root_hash.clone() {
        Some(h) => h,
        None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, &req.branch)? {
            Some(h) => h,
            None => return Ok(None),
        },
    };
    let seq = ctx.tail.next_snapshot_seq;
    let snap_name = format!("ckpt-{}-s{}-{}", req.branch, req.step, seq);
    if validate_ref_name(&snap_name).is_err()
        || ctx.tail.snapshots.contains_key(&snap_name)
        || ctx.tail.branches.contains_key(&snap_name)
    {
        return Ok(None);
    }
    let ckpt_id = format!("ck-{seq:06}");
    let labels = BTreeMap::from([
        ("checkpoint_id".into(), ckpt_id.clone()),
        ("agent_id".into(), req.agent_id.clone()),
        ("task_id".into(), req.task_id.clone()),
        ("step".into(), req.step.to_string()),
        ("tool_name".into(), req.tool_name.clone()),
    ]);
    let ts = now_ms();
    let snap = SnapshotMeta {
        name: snap_name,
        snapshot_seq: seq,
        root_content_seq: ctx.tail.content_seq,
        created_at_ms: ts,
        source_branch: req.branch.clone(),
        root_hash: root_hash.clone(),
        pinned: req.pinned,
        is_safety_snapshot: false,
        application_consistent: true,
        labels,
    };
    let snap_audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: ts,
        branch: req.branch.clone(),
        agent_id: Some(req.agent_id.clone()),
        op: AuditOp::SnapshotCreate,
        path: None,
        old_hash: None,
        new_hash: Some(snap.root_hash.clone()),
        detail: format!("created snapshot '{}' (seq={})", snap.name, snap.snapshot_seq),
    };
    let meta = CheckpointMeta {
        id: ckpt_id,
        snapshot_name: snap.name.clone(),
        branch: req.branch.clone(),
        agent_id: req.agent_id.clone(),
        task_id: req.task_id.clone(),
        step: req.step,
        tool_name: req.tool_name.clone(),
        reason: req.reason.clone(),
        created_at_ms: ts,
        tree_hash: snap.root_hash.clone(),
    };
    let ckpt_audit = AuditEvent {
        seq: ctx.tail.next_audit_seq.saturating_add(1),
        ts_ms: ts,
        branch: req.branch.clone(),
        agent_id: Some(req.agent_id.clone()),
        op: AuditOp::CheckpointCreate,
        path: None,
        old_hash: None,
        new_hash: Some(meta.tree_hash.clone()),
        detail: format!(
            "checkpoint '{}' step={} tool='{}' reason='{}'",
            meta.id, meta.step, meta.tool_name, meta.reason
        ),
    };
    let wal_mut = WalMutation::CreateCheckpoint {
        meta: meta.clone(),
        snap_meta: snap,
        source_branch: req.branch.clone(),
        snap_audit: Some(snap_audit),
        ckpt_audit: Some(ckpt_audit),
    };
    if commit_fast_wal(&ctx, &wal_mut)? {
        Ok(Some(meta))
    } else {
        Ok(None)
    }
}

pub(crate) fn plan_branch_auto_base_snap(
    ctx: &FastWalCtx,
    source_branch: &str,
    br_hash: &str,
    ts: u64,
    forbidden_names: &[&str],
) -> Option<(u64, String, WalMutation)> {
    let seq = ctx.tail.next_snapshot_seq;
    let snap_name = format!("base-{source_branch}-{seq}");
    if validate_ref_name(&snap_name).is_err()
        || ctx.tail.snapshots.contains_key(&snap_name)
        || ctx.tail.branches.contains_key(&snap_name)
        || forbidden_names.contains(&snap_name.as_str())
    {
        return None;
    }
    let snap_meta = SnapshotMeta {
        name: snap_name.clone(),
        snapshot_seq: seq,
        root_content_seq: ctx.tail.content_seq,
        created_at_ms: ts,
        source_branch: source_branch.to_string(),
        root_hash: br_hash.to_string(),
        pinned: false,
        is_safety_snapshot: false,
        application_consistent: false,
        labels: BTreeMap::from([("auto_base".into(), "true".into())]),
    };
    let snap_audit = AuditEvent {
        seq: ctx.tail.next_audit_seq,
        ts_ms: ts,
        branch: source_branch.to_string(),
        agent_id: None,
        op: AuditOp::SnapshotCreate,
        path: None,
        old_hash: None,
        new_hash: Some(br_hash.to_string()),
        detail: format!("created snapshot '{snap_name}' (seq={seq})"),
    };
    let frame = WalMutation::CreateSnapshot {
        meta: snap_meta,
        source_branch: source_branch.to_string(),
        audit: Some(snap_audit),
    };
    Some((seq, snap_name, frame))
}

pub fn try_fast_fork_branch(
    path: &Path,
    source_ref: &str,
    new_name: &str,
    opts: BranchForkOpts,
) -> RafsResult<Option<BranchMeta>> {
    if validate_ref_name(new_name).is_err() {
        return Ok(None);
    }
    let Some(mut ctx) = load_fast_wal_ctx(path)? else {
        return Ok(None);
    };
    if ctx.tail.branches.contains_key(new_name) || ctx.tail.snapshots.contains_key(new_name) {
        return Ok(None);
    }
    let ts = now_ms();
    let mut frames: Vec<WalMutation> = Vec::with_capacity(2);
    let mut next_audit = ctx.tail.next_audit_seq;
    let (parent_branch, base_snap_seq, anc, effective_source, base_tree_hash) =
        if let Some((sn, _)) = ctx.tail.snapshots.get(source_ref) {
            let mut a: Vec<_> = ctx
                .tail
                .branches
                .get(&sn.source_branch)
                .map(|b| b.ancestor_snapshots.iter().copied().filter(|&s| s < sn.snapshot_seq).collect())
                .unwrap_or_default();
            a.push(sn.snapshot_seq);
            (Some(sn.source_branch.clone()), sn.snapshot_seq, a, source_ref.to_string(), sn.root_hash.clone())
        } else if let Some(br) = ctx.tail.branches.get(source_ref) {
            let br_hash = match br.root_hash.clone() {
                Some(h) => h,
                None => match crate::fast_wal_dirty::resolve_branch_root_hash_from_tree(&ctx.file, &ctx.sb, source_ref)? {
                    Some(h) => h,
                    None => return Ok(None),
                },
            };
            let mut a = br.ancestor_snapshots.clone();
            let (seq, sname) = if let Some((sn, _)) = ctx
                .tail
                .snapshots
                .values()
                .filter(|(s, _)| s.source_branch == source_ref && s.root_hash == br_hash)
                .max_by_key(|(s, ov_base)| (ov_base.is_none(), s.snapshot_seq))
            {
                (sn.snapshot_seq, sn.name.clone())
            } else {
                let Some((seq, sname, snap_frame)) =
                    plan_branch_auto_base_snap(&ctx, source_ref, &br_hash, ts, &[new_name])
                else {
                    return Ok(None);
                };
                frames.push(snap_frame);
                next_audit = next_audit.saturating_add(1);
                (seq, sname)
            };
            if !a.contains(&seq) {
                a.push(seq);
            }
            (Some(source_ref.to_string()), seq, a, sname, br_hash.clone())
        } else {
            return Ok(None);
        };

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
        base_tree_hash,
        created_at_ms: ts,
        updated_at_ms: ts,
        quota: opts.quota,
        lease,
        pinned: opts.pinned,
        labels: opts.labels,
    };
    let audit = AuditEvent {
        seq: next_audit,
        ts_ms: ts,
        branch: new_name.to_string(),
        agent_id: opts.agent_id,
        op: AuditOp::BranchFork,
        path: None,
        old_hash: None,
        new_hash: Some(meta.base_tree_hash.clone()),
        detail: format!(
            "forked branch '{new_name}' from '{source_ref}' (base_snap_seq={base_snap_seq})"
        ),
    };
    frames.push(WalMutation::ForkBranch {
        source_ref: effective_source,
        meta: meta.clone(),
        ancestor_snapshots: anc,
        audit: Some(audit),
    });
    if commit_fast_wal_frames(&mut ctx, &frames)? {
        Ok(Some(meta))
    } else {
        Ok(None)
    }
}
