use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::branch_accounting::OwnExtentMap;
use crate::fast_summary_dirty::{
    read_rbin3_tail_with_header, step_exact_dirty_wal, ExactDirtyState,
};
use crate::retention_gc::RetentionReport;
use crate::state::{MetaPolicyOp, WalMutation};
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_crc32c, encode_wal_header, now_ms, AuditEvent, AuditOp, HealthState, RafsResult,
    RetentionPolicy, SnapSeq, SnapshotMeta, WalFrameHeader, WAL_HEADER_SIZE,
};
use rafs_storage::{
    append_wal_record_raw, free_index_from_slots, open_storage_rw_header, scan_wal_records,
    sync_container, write_all_at, GcReclaimStats, WAL_COMMIT_TRAILER, WAL_FLAG_COMMIT,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;

fn bump_audit(next_audit: &mut u64, ev: &Option<AuditEvent>) {
    if let Some(e) = ev {
        *next_audit = (*next_audit).max(e.seq.saturating_add(1));
    }
}

fn track_wal_meta_for_retention(
    mutation: &WalMutation,
    sn_meta: &mut BTreeMap<String, SnapshotMeta>,
    br_anc: &mut AHashMap<String, Vec<SnapSeq>>,
    next_audit: &mut u64,
    content_seq: &mut u64,
) {
    match mutation {
        WalMutation::CreateSnapshot { meta, audit, .. } => {
            sn_meta.insert(meta.name.clone(), meta.clone());
            bump_audit(next_audit, audit);
        }
        WalMutation::CreateCheckpoint { snap_meta, snap_audit, ckpt_audit, .. } => {
            sn_meta.insert(snap_meta.name.clone(), snap_meta.clone());
            bump_audit(next_audit, snap_audit);
            bump_audit(next_audit, ckpt_audit);
        }
        WalMutation::ForkBranch { meta, ancestor_snapshots, audit, .. } => {
            br_anc.insert(meta.name.clone(), ancestor_snapshots.clone());
            bump_audit(next_audit, audit);
        }
        WalMutation::DeleteBranch { name, audit } => {
            br_anc.remove(name);
            bump_audit(next_audit, audit);
        }
        WalMutation::WriteFileBlocks { content_seq: cs, audit, .. }
        | WalMutation::ApplyNode { content_seq: cs, audit, .. }
        | WalMutation::RenamePath { content_seq: cs, audit, .. }
        | WalMutation::Hardlink { content_seq: cs, audit, .. }
        | WalMutation::SetNodeMeta { content_seq: cs, audit, .. }
        | WalMutation::TruncateFile { content_seq: cs, audit, .. }
        | WalMutation::PunchHole { content_seq: cs, audit, .. }
        | WalMutation::ReflinkRange { content_seq: cs, audit, .. } => {
            *content_seq = (*content_seq).max(*cs);
            bump_audit(next_audit, audit);
        }
        WalMutation::ImportDirBatch(op) => {
            *content_seq = (*content_seq).max(op.content_seq);
        }
        WalMutation::ImportDelta3(op) => {
            *content_seq = (*content_seq).max(op.content_seq);
            if op.as_branch {
                br_anc.insert(op.import_name.clone(), Vec::new());
            } else if let Some(sm) = &op.snapshot_meta {
                sn_meta.insert(op.import_name.clone(), sm.clone());
            }
            bump_audit(next_audit, &op.audit);
        }
        WalMutation::MetaPolicy { op, content_seq: cs, audit, .. } => {
            *content_seq = (*content_seq).max(*cs);
            match op {
                MetaPolicyOp::SetSnapshotPin { name, pinned } => {
                    if let Some(s) = sn_meta.get_mut(name) { s.pinned = *pinned; }
                }
                MetaPolicyOp::ForkBranchBatch { branches, .. } => {
                    for (m, anc, ev) in branches {
                        br_anc.insert(m.name.clone(), anc.clone());
                        bump_audit(next_audit, ev);
                    }
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    sn_meta.remove(name);
                }
                MetaPolicyOp::PromoteBranch(op) => {
                    sn_meta.insert(op.safety_snap_name.clone(), op.safety_snap_meta.clone());
                    *next_audit = (*next_audit)
                        .max(op.safety_audit.seq.saturating_add(1))
                        .max(op.promote_audit.seq.saturating_add(1));
                }
                MetaPolicyOp::MergeBranch(op) => {
                    sn_meta.insert(op.safety_snap_name.clone(), op.safety_snap_meta.clone());
                    *next_audit = (*next_audit)
                        .max(op.safety_audit.seq.saturating_add(1))
                        .max(op.merge_audit.seq.saturating_add(1));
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
                    sn_meta.insert(safety_snap_name.clone(), safety_snap_meta.clone());
                    if branch != "main" {
                        if let Some(tseq) = sn_meta.get(target_snapshot).map(|m| m.snapshot_seq) {
                            let anc = br_anc.entry(branch.clone()).or_default();
                            if !anc.contains(&tseq) {
                                anc.push(tseq);
                            }
                        }
                    }
                    *next_audit = (*next_audit)
                        .max(safety_audit.seq.saturating_add(1))
                        .max(rollback_audit.seq.saturating_add(1));
                    bump_audit(next_audit, restore_audit);
                }
                _ => {}
            }
            bump_audit(next_audit, audit);
        }
    }
}

pub(crate) fn commit_coalesced_retention_wal(
    file: &File,
    sb: &rafs_core::Superblock,
    wal_cursor: u64,
    next_tx: u64,
    next_seq: u64,
    mutations: &[WalMutation],
) -> RafsResult<bool> {
    if mutations.is_empty() {
        return Ok(true);
    }
    let wal_used = wal_cursor.saturating_sub(sb.wal_region_offset);
    if wal_used >= (sb.wal_region_size * 3) / 4 {
        return Ok(false);
    }
    let mut payloads = Vec::with_capacity(mutations.len());
    let mut total_bytes = 0u64;
    for m in mutations {
        let p = encode_wal_mutation(m)?;
        total_bytes = total_bytes.saturating_add(WAL_HEADER_SIZE as u64 + p.len() as u64 + 4);
        payloads.push(p);
    }
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal_cursor.saturating_add(total_bytes).saturating_add(4) > wal_end {
        return Ok(false);
    }
    if payloads.len() == 1 {
        return Ok(append_wal_record_raw(file, sb, wal_cursor, next_tx, next_seq, &payloads[0])?.is_some());
    }
    let mut batch = Vec::with_capacity(total_bytes as usize + 4);
    let mut tx = next_tx;
    let mut seq = next_seq;
    for p in &payloads {
        let hdr = WalFrameHeader {
            wal_epoch: sb.wal_epoch,
            tx_id: tx,
            commit_seq: seq,
            payload_len: p.len() as u32,
            payload_crc32c: compute_crc32c(p),
            flags: WAL_FLAG_COMMIT,
        };
        batch.extend_from_slice(&encode_wal_header(&hdr));
        batch.extend_from_slice(p);
        batch.extend_from_slice(&WAL_COMMIT_TRAILER.to_le_bytes());
        tx = tx.saturating_add(1);
        seq = seq.saturating_add(1);
    }
    batch.extend_from_slice(&[0u8; 4]);
    write_all_at(file, wal_cursor, &batch)?;
    sync_container(file)?;
    Ok(true)
}

pub fn try_fast_apply_retention_v2(
    path: &Path,
    policy: &RetentionPolicy,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<RetentionReport>> {
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, tail)) = read_rbin3_tail_with_header(&file, &sb)? else {
        return Ok(None);
    };
    if !matches!(tail.health, HealthState::Healthy) {
        return Ok(None);
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }

    let mut br_ov: AHashMap<String, (Option<String>, OwnExtentMap)> = AHashMap::new();
    let mut br_anc: AHashMap<String, Vec<SnapSeq>> = AHashMap::new();
    for (k, v) in tail.branches {
        br_ov.insert(k.clone(), (v.overlay_base_snap, v.own_extents.into_iter().collect()));
        br_anc.insert(k, v.ancestor_snapshots);
    }
    let covering_pre_ckpt_snaps = crate::fast_full_cancel::collect_covering_pre_ckpt_snaps(&tail.snapshots, hdr.extent_count);
    let mut sn_ov: AHashMap<String, (Option<String>, OwnExtentMap)> = AHashMap::new();
    let mut pre_ckpt_full_snaps: AHashSet<String> = AHashSet::new();
    let mut pre_ckpt_full_snap_hashes: AHashMap<String, String> = AHashMap::new();
    let mut sn_meta: BTreeMap<String, SnapshotMeta> = BTreeMap::new();
    for (k, v) in tail.snapshots {
        if v.overlay_base_snap.is_none() {
            pre_ckpt_full_snaps.insert(k.clone());
            pre_ckpt_full_snap_hashes.insert(k.clone(), v.meta.root_hash.clone());
        }
        sn_ov.insert(k.clone(), (v.overlay_base_snap, v.own_extents.into_iter().collect()));
        sn_meta.insert(k, v.meta);
    }
    let mut st = ExactDirtyState {
        file: &file,
        sb: &sb,
        hdr: &hdr,
        sorted: (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) != 0,
        tracked: AHashMap::new(),
        live_extents: hdr.extent_count as usize,
        live_extent_bytes: hdr.live_extent_bytes,
        free_index: free_index_from_slots(&tail.free_slots),
        dedup_hits: tail.dedup_hits,
        dedup_saved_bytes: tail.dedup_saved_bytes,
        init_eid: tail.next_extent_id,
        next_eid: tail.next_extent_id,
        rc_inc_uncertain_below: 0,
        rc_dec_uncertain_below: 0,
        rc_inc_uncertain_eids: AHashSet::new(),
        pre_ckpt_full_snaps,
        pre_ckpt_full_snap_hashes,
        covering_pre_ckpt_snaps,
        post_ckpt_full_snaps: AHashMap::new(),
        post_ckpt_full_branches: AHashSet::new(),
        full_branch_post_counts: AHashMap::new(),
        full_branch_post_unknown: AHashSet::new(),
        pre_ckpt_rc_dec_seen: false,
    };
    let mut next_audit = tail.next_audit_seq;
    let mut content_seq = tail.content_seq;
    let mut last_seq = sb.commit_seq;
    let mut max_tx = 0u64;

    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx = max_tx.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        if !step_exact_dirty_wal(&mut st, &mut br_ov, &mut sn_ov, &mutation)? {
            return crate::fast_retention_tree::try_fast_apply_retention_tree_dirty(&file, &sb, policy, now_override_ms);
        }
        track_wal_meta_for_retention(
            &mutation, &mut sn_meta, &mut br_anc, &mut next_audit, &mut content_seq,
        );
    }

    let now = now_override_ms.unwrap_or_else(now_ms);
    let mut ordered: Vec<SnapshotMeta> = sn_meta.into_values().collect();
    ordered.sort_by_key(|m| m.snapshot_seq);

    let protected_ancestors: BTreeSet<SnapSeq> = br_anc
        .values()
        .flat_map(|v| v.iter().copied())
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
            gc: GcReclaimStats {
                reclaimed_extents: 0,
                reclaimed_bytes: 0,
                live_extents: st.live_extents as u64,
                live_bytes: st.live_extent_bytes,
            },
        }));
    }

    let pre_live_extents = st.live_extents;
    let pre_live_bytes = st.live_extent_bytes;
    for meta in &to_delete {
        if !crate::fast_full_cancel::try_cancel_delete_full_snap_dirty(
            &mut st, &br_ov, &mut sn_ov, &meta.name,
        )? {
            return Ok(None);
        }
    }

    let mut frames = Vec::with_capacity(to_delete.len());
    let mut deleted_snapshots = Vec::with_capacity(to_delete.len());
    for meta in &to_delete {
        let audit = AuditEvent {
            seq: next_audit,
            ts_ms: now,
            branch: meta.source_branch.clone(),
            agent_id: None,
            op: AuditOp::SnapshotDelete,
            path: None,
            old_hash: Some(meta.root_hash.clone()),
            new_hash: None,
            detail: format!("deleted snapshot '{}' via retention", meta.name),
        };
        next_audit = next_audit.saturating_add(1);
        frames.push(WalMutation::MetaPolicy {
            op: MetaPolicyOp::DeleteSnapshot {
                name: meta.name.clone(),
                force_unpin: false,
            },
            updated_at_ms: now,
            content_seq,
            audit: Some(audit),
        });
        deleted_snapshots.push(meta.name.clone());
    }

    if !commit_coalesced_retention_wal(
        &file,
        &sb,
        scan.valid_end_offset,
        max_tx.saturating_add(1),
        last_seq.saturating_add(1),
        &frames,
    )? {
        return Ok(None);
    }

    Ok(Some(RetentionReport {
        kept_snapshots,
        deleted_snapshots,
        protected_pinned_or_ancestor: protected_list,
        gc: GcReclaimStats {
            reclaimed_extents: pre_live_extents.saturating_sub(st.live_extents) as u64,
            reclaimed_bytes: pre_live_bytes.saturating_sub(st.live_extent_bytes),
            live_extents: st.live_extents as u64,
            live_bytes: st.live_extent_bytes,
        },
    }))
}
