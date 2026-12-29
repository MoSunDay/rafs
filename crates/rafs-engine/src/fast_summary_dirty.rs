use crate::bin_codec::{
    parse_rbin3_header, BinTailV2, Rbin3Header, VolumeSummary, RBIN3_FLAG_EXTENTS_SORTED,
    RBIN3_HEADER_SIZE, RBIN3_MAGIC,
};
use crate::branch_accounting::OwnExtentMap;
use crate::dedup_index_disk::bsearch_extent_record_on_disk;
use crate::state::{MetaPolicyOp, StorageDelta, WalMutation};
use crate::summary_wal::apply_wal_meta_to_summary;
use crate::wal_codec::decode_wal_mutation;
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_crc32c, now_ms, ExtentId, HealthState, RafsError, RafsResult, Superblock,
};
use rafs_storage::{
    free_index_from_slots, free_index_insert, free_index_len, read_exact_at, scan_wal_records,
    ExtentRecord, FreeSlotIndex, RecoveryReport,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;

pub(crate) fn read_rbin3_tail_with_header(
    file: &File,
    sb: &Superblock,
) -> RafsResult<Option<(Rbin3Header, BinTailV2)>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC {
        return Ok(None);
    }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption(
            "rbin3 tail slice out of checkpoint bounds".into(),
        ));
    }
    let mut tail_buf = vec![0u8; hdr.tail_byte_len as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.tail_off as u64, &mut tail_buf)?;
    let actual_crc = compute_crc32c(&tail_buf);
    if actual_crc != hdr.tail_crc32c {
        return Err(RafsError::Corruption(format!(
            "rbin3 tail crc mismatch: expected={:#x} actual={actual_crc:#x}",
            hdr.tail_crc32c
        )));
    }
    let json_len = u32::from_le_bytes(tail_buf[0..4].try_into().unwrap()) as usize;
    if 4 + json_len > tail_buf.len() {
        return Err(RafsError::Corruption("rbin3 tail json length out of bounds".into()));
    }
    let tail: BinTailV2 = serde_json::from_slice(&tail_buf[4..4 + json_len])?;
    Ok(Some((hdr, tail)))
}

pub(crate) fn apply_own_delta_map(own: &mut OwnExtentMap, deltas: &[(ExtentId, i64)]) {
    for &(eid, d) in deltas {
        if d > 0 {
            *own.entry(eid).or_insert(0) += d as u64;
        } else if d < 0 {
            let sub = (-d) as u64;
            if let Some(cur) = own.get_mut(&eid) {
                if *cur <= sub { own.remove(&eid); } else { *cur -= sub; }
            }
        }
    }
}

pub(crate) struct ExactDirtyState<'a> {
    pub file: &'a File,
    pub sb: &'a Superblock,
    pub hdr: &'a Rbin3Header,
    pub sorted: bool,
    pub tracked: AHashMap<ExtentId, Option<ExtentRecord>>,
    pub live_extents: usize,
    pub live_extent_bytes: u64,
    pub free_index: FreeSlotIndex,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    pub init_eid: ExtentId,
    pub next_eid: ExtentId,
    pub rc_inc_uncertain_below: ExtentId,
    pub rc_dec_uncertain_below: ExtentId,
    pub rc_inc_uncertain_eids: AHashSet<ExtentId>,
    pub pre_ckpt_full_snaps: AHashSet<String>,
    pub pre_ckpt_full_snap_hashes: AHashMap<String, String>,
    pub covering_pre_ckpt_snaps: AHashSet<String>,
    pub post_ckpt_full_snaps: AHashMap<String, OwnExtentMap>,
    pub post_ckpt_full_branches: AHashSet<String>,
    pub full_branch_post_counts: AHashMap<String, OwnExtentMap>,
    pub full_branch_post_unknown: AHashSet<String>,
    pub pre_ckpt_rc_dec_seen: bool,
}

pub(crate) fn get_tracked_rec(
    st: &mut ExactDirtyState<'_>,
    eid: ExtentId,
) -> RafsResult<Option<Option<ExtentRecord>>> {
    if let Some(v) = st.tracked.get(&eid) {
        return Ok(Some(v.clone()));
    }
    if !st.sorted {
        return Ok(None);
    }
    let disk = bsearch_extent_record_on_disk(st.file, st.sb, st.hdr, eid)?;
    st.tracked.insert(eid, disk.clone());
    Ok(Some(disk))
}

pub(crate) fn apply_tracked_rc_delta(
    st: &mut ExactDirtyState<'_>,
    eid: ExtentId,
    delta: i64,
) -> RafsResult<bool> {
    if delta == 0 { return Ok(true); }
    let inc_unc = eid < st.rc_inc_uncertain_below || st.rc_inc_uncertain_eids.contains(&eid);
    if delta < 0 {
        if eid < st.init_eid { st.pre_ckpt_rc_dec_seen = true; }
        if eid < st.rc_dec_uncertain_below { return Ok(false); }
        let Some(Some(mut rec)) = get_tracked_rec(st, eid)? else { return Ok(false); };
        let sub = (-delta) as u64;
        if rec.refcount <= sub {
            if inc_unc { return Ok(false); }
            st.live_extents = st.live_extents.saturating_sub(1);
            st.live_extent_bytes = st.live_extent_bytes.saturating_sub(rec.payload_len as u64);
            free_index_insert(&mut st.free_index, rec.offset, rec.alloc_len);
            st.tracked.insert(eid, None);
        } else {
            rec.refcount -= sub;
            st.tracked.insert(eid, Some(rec));
        }
        return Ok(true);
    }
    if eid < st.rc_dec_uncertain_below { return Ok(true); }
    if let Some(Some(mut rec)) = get_tracked_rec(st, eid)? {
        rec.refcount = rec.refcount.saturating_add(delta as u64);
        st.tracked.insert(eid, Some(rec));
        return Ok(true);
    }
    Ok(inc_unc)
}

pub(crate) fn apply_tracked_storage_delta(
    st: &mut ExactDirtyState<'_>,
    d: &StorageDelta,
    full_branch: Option<&str>,
) -> RafsResult<bool> {
    if !d.removed_extents.is_empty() && d.free_slots.is_none() {
        return Ok(false);
    }
    let track_fb = full_branch.filter(|b| !st.full_branch_post_unknown.contains(*b));
    let mut fb_deltas: Vec<(ExtentId, i64)> = Vec::new();
    let mut fb_mark_unknown = false;
    for &eid in &d.removed_extents {
        if eid < st.init_eid { st.pre_ckpt_rc_dec_seen = true; }
        let Some(opt) = get_tracked_rec(st, eid)? else { return Ok(false); };
        if let Some(rec) = opt {
            st.live_extents = st.live_extents.saturating_sub(1);
            st.live_extent_bytes = st.live_extent_bytes.saturating_sub(rec.payload_len as u64);
            if track_fb.is_some() && eid >= st.init_eid {
                fb_deltas.push((eid, -(rec.refcount as i64)));
            }
        }
        st.tracked.insert(eid, None);
    }
    for rec in &d.upserted_extents {
        let prev = if rec.id < st.next_eid {
            let Some(opt) = get_tracked_rec(st, rec.id)? else { return Ok(false); };
            opt
        } else {
            None
        };
        let prev_rc = prev.as_ref().map(|r| r.refcount).unwrap_or(0);
        if rec.id < st.init_eid && rec.refcount < prev_rc {
            st.pre_ckpt_rc_dec_seen = true;
        }
        if track_fb.is_some() && rec.id >= st.init_eid {
            if prev.is_some() && (rec.id < st.rc_inc_uncertain_below || st.rc_inc_uncertain_eids.contains(&rec.id)) {
                fb_mark_unknown = true;
            } else {
                let diff = rec.refcount as i64 - prev_rc as i64;
                if diff != 0 { fb_deltas.push((rec.id, diff)); }
            }
        }
        if let Some(old) = prev {
            st.live_extents = st.live_extents.saturating_sub(1);
            st.live_extent_bytes = st.live_extent_bytes.saturating_sub(old.payload_len as u64);
        }
        st.live_extents = st.live_extents.saturating_add(1);
        st.live_extent_bytes = st.live_extent_bytes.saturating_add(rec.payload_len as u64);
        st.tracked.insert(rec.id, Some(rec.clone()));
    }
    for &(eid, rd) in &d.refcount_deltas {
        if !apply_tracked_rc_delta(st, eid, rd)? { return Ok(false); }
        if track_fb.is_some() && eid >= st.init_eid && rd != 0 {
            fb_deltas.push((eid, rd));
        }
    }
    if let Some(bname) = track_fb {
        if fb_mark_unknown {
            st.full_branch_post_unknown.insert(bname.to_string());
        } else if !fb_deltas.is_empty() {
            let counts = st.full_branch_post_counts.entry(bname.to_string()).or_default();
            apply_own_delta_map(counts, &fb_deltas);
        }
    }
    if let Some(ref slots) = d.free_slots {
        st.free_index = free_index_from_slots(slots);
    }
    st.next_eid = st.next_eid.max(d.next_extent_id);
    st.dedup_hits = d.dedup_hits;
    st.dedup_saved_bytes = d.dedup_saved_bytes;
    Ok(true)
}

pub(crate) fn apply_own_rc_vec(
    st: &mut ExactDirtyState<'_>,
    own: &OwnExtentMap,
    sign: i64,
) -> RafsResult<bool> {
    for (&eid, &cnt) in own {
        if cnt > 0 && !apply_tracked_rc_delta(st, eid, sign * (cnt as i64))? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn apply_ov_snap_create(
    st: &mut ExactDirtyState<'_>,
    br_ov: &AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    src_branch: &str,
    snap_name: &str,
) -> RafsResult<bool> {
    let Some((ov, own)) = br_ov.get(src_branch) else { return Ok(false); };
    if ov.is_some() {
        if !apply_own_rc_vec(st, own, 1)? { return Ok(false); }
        sn_ov.insert(snap_name.to_string(), (ov.clone(), own.clone()));
    } else {
        if st.full_branch_post_unknown.contains(src_branch) {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
        } else {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
            let post_own = st.full_branch_post_counts.get(src_branch).cloned().unwrap_or_default();
            if !apply_own_rc_vec(st, &post_own, 1)? { return Ok(false); }
            if post_own.is_empty() {
                st.pre_ckpt_full_snaps.insert(snap_name.to_string());
            }
            st.post_ckpt_full_snaps.insert(snap_name.to_string(), post_own);
        }
        sn_ov.insert(snap_name.to_string(), (None, OwnExtentMap::new()));
    }
    Ok(true)
}

pub(crate) fn apply_ov_fork(
    st: &mut ExactDirtyState<'_>,
    sn_ov: &AHashMap<String, (Option<String>, OwnExtentMap)>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    src_ref: &str,
    br_name: &str,
) -> RafsResult<bool> {
    let Some((ov, own)) = sn_ov.get(src_ref) else {
        st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
        st.full_branch_post_unknown.insert(br_name.to_string());
        br_ov.insert(br_name.to_string(), (None, OwnExtentMap::new()));
        return Ok(true);
    };
    if let Some(root) = ov {
        if !sn_ov.contains_key(root) {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
            st.full_branch_post_unknown.insert(br_name.to_string());
            br_ov.insert(br_name.to_string(), (None, OwnExtentMap::new()));
            return Ok(true);
        }
        if !apply_own_rc_vec(st, own, 1)? { return Ok(false); }
        br_ov.insert(br_name.to_string(), (Some(root.clone()), own.clone()));
    } else {
        br_ov.insert(br_name.to_string(), (Some(src_ref.to_string()), OwnExtentMap::new()));
    }
    Ok(true)
}

pub(crate) fn step_exact_dirty_wal(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    mutation: &WalMutation,
) -> RafsResult<bool> {
    match mutation {
        WalMutation::WriteFileBlocks { branch, storage_delta, own_extents_delta, .. }
        | WalMutation::ApplyNode { branch, storage_delta, own_extents_delta, .. }
        | WalMutation::RenamePath { branch, storage_delta, own_extents_delta, .. }
        | WalMutation::Hardlink { branch, storage_delta, own_extents_delta, .. } => {
            let fb = br_ov.get(branch).filter(|(ov, _)| ov.is_none()).map(|_| branch.as_str());
            let d_ok = match storage_delta { Some(d) => apply_tracked_storage_delta(st, d, fb)?, None => true };
            if d_ok {
                if let Some((Some(_), own)) = br_ov.get_mut(branch) {
                    if !own_extents_delta.is_empty() { apply_own_delta_map(own, own_extents_delta); }
                }
            }
            Ok(d_ok)
        }
        WalMutation::ImportDirBatch(op) => {
            let fb = br_ov.get(&op.branch).filter(|(ov, _)| ov.is_none()).map(|_| op.branch.as_str());
            let d_ok = match &op.storage_delta { Some(d) => apply_tracked_storage_delta(st, d, fb)?, None => true };
            if d_ok {
                if let Some((Some(_), own)) = br_ov.get_mut(&op.branch) {
                    if !op.own_extents_delta.is_empty() { apply_own_delta_map(own, &op.own_extents_delta); }
                }
            }
            Ok(d_ok)
        }
        WalMutation::ImportDelta3(op) => {
            let d_ok = match &op.storage_delta { Some(d) => apply_tracked_storage_delta(st, d, None)?, None => true };
            if d_ok {
                let eff_base = sn_ov
                    .get(&op.base_snap_name)
                    .and_then(|(ov, _)| ov.clone())
                    .unwrap_or_else(|| op.base_snap_name.clone());
                let own: OwnExtentMap = op.own_extents.iter().copied().filter(|&(_, c)| c > 0).collect();
                let pair = (Some(eff_base), own);
                if op.as_branch { br_ov.insert(op.import_name.clone(), pair); }
                else { sn_ov.insert(op.import_name.clone(), pair); }
            }
            Ok(d_ok)
        }
        WalMutation::CreateSnapshot { meta, source_branch, .. } => {
            apply_ov_snap_create(st, br_ov, sn_ov, source_branch, &meta.name)
        }
        WalMutation::CreateCheckpoint { snap_meta, source_branch, .. } => {
            apply_ov_snap_create(st, br_ov, sn_ov, source_branch, &snap_meta.name)
        }
        WalMutation::ForkBranch { source_ref, meta, .. } => {
            apply_ov_fork(st, sn_ov, br_ov, source_ref, &meta.name)
        }
        WalMutation::DeleteBranch { name, .. } => {
            crate::fast_full_cancel::try_cancel_delete_full_branch_dirty(st, br_ov, name)
        }
        WalMutation::SetNodeMeta { .. } => Ok(true),
        WalMutation::MetaPolicy { op, .. } => match op {
            MetaPolicyOp::SetSnapshotPin { .. }
            | MetaPolicyOp::AddGuardrail { .. }
            | MetaPolicyOp::RemoveGuardrail { .. }
            | MetaPolicyOp::SetBranchQuota { .. }
            | MetaPolicyOp::SetBranchLease { .. } => Ok(true),
            MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
                for (m, _, _) in branches {
                    if !apply_ov_fork(st, sn_ov, br_ov, effective_source, &m.name)? { return Ok(false); }
                }
                Ok(true)
            }
            MetaPolicyOp::ResetBranch { name, base_snap_name } => {
                let old_ok = match br_ov.get(name) {
                    Some((Some(_), own)) => apply_own_rc_vec(st, &own.clone(), -1)?,
                    _ => false,
                };
                if !old_ok { return Ok(false); }
                apply_ov_fork(st, sn_ov, br_ov, base_snap_name, name)
            }
            MetaPolicyOp::DeleteSnapshot { name, .. } => {
                crate::fast_full_cancel::try_cancel_delete_full_snap_dirty(st, br_ov, sn_ov, name)
            }
            MetaPolicyOp::PromoteBranch(op) => {
                crate::fast_full_cancel::step_exact_dirty_promote(st, br_ov, sn_ov, op)
            }
            MetaPolicyOp::MergeBranch(op) => {
                crate::fast_full_cancel::step_exact_dirty_merge(st, br_ov, sn_ov, op)
            }
            MetaPolicyOp::RollbackBranch { branch, target_snapshot, safety_snap_name, .. } => {
                crate::fast_rollback_chain::step_exact_dirty_rollback(
                    st, br_ov, sn_ov, branch, target_snapshot, safety_snap_name,
                )
            }
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

pub(crate) fn try_open_volume_summary_exact_dirty(
    file: &File,
    sb: &Superblock,
    report: RecoveryReport,
) -> RafsResult<Option<VolumeSummary>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 { return Ok(None); }
    let Some((hdr, tail)) = read_rbin3_tail_with_header(file, sb)? else { return Ok(None); };
    let scan = scan_wal_records(file, sb)?;
    if scan.bad_tail_detected { return Ok(None); }
    let health = if report.degraded_ro && matches!(tail.health, HealthState::Healthy) {
        HealthState::DegradedReadOnly { reason: "superblock degraded_ro latched".into(), detected_at_ms: now_ms() }
    } else {
        tail.health
    };
    let mut br_ov: AHashMap<String, (Option<String>, OwnExtentMap)> = AHashMap::new();
    let mut branches = BTreeMap::new();
    for (k, v) in tail.branches {
        br_ov.insert(k.clone(), (v.overlay_base_snap, v.own_extents.into_iter().collect()));
        branches.insert(k, v.meta);
    }
    let covering_pre_ckpt_snaps = crate::fast_full_cancel::collect_covering_pre_ckpt_snaps(&tail.snapshots, hdr.extent_count);
    let mut sn_ov: AHashMap<String, (Option<String>, OwnExtentMap)> = AHashMap::new();
    let mut pre_ckpt_full_snaps: AHashSet<String> = AHashSet::new();
    let mut pre_ckpt_full_snap_hashes: AHashMap<String, String> = AHashMap::new();
    let mut snapshots = BTreeMap::new();
    for (k, v) in tail.snapshots {
        if v.overlay_base_snap.is_none() {
            pre_ckpt_full_snaps.insert(k.clone());
            pre_ckpt_full_snap_hashes.insert(k.clone(), v.meta.root_hash.clone());
        }
        sn_ov.insert(k.clone(), (v.overlay_base_snap, v.own_extents.into_iter().collect()));
        snapshots.insert(k, v.meta);
    }
    let mut st = ExactDirtyState {
        file, sb, hdr: &hdr, sorted: (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) != 0,
        tracked: AHashMap::new(), live_extents: hdr.extent_count as usize,
        live_extent_bytes: hdr.live_extent_bytes, free_index: free_index_from_slots(&tail.free_slots),
        dedup_hits: tail.dedup_hits, dedup_saved_bytes: tail.dedup_saved_bytes,
        init_eid: tail.next_extent_id, next_eid: tail.next_extent_id,
        rc_inc_uncertain_below: 0, rc_dec_uncertain_below: 0,
        rc_inc_uncertain_eids: AHashSet::new(), pre_ckpt_full_snaps, pre_ckpt_full_snap_hashes, covering_pre_ckpt_snaps,
        post_ckpt_full_snaps: AHashMap::new(), post_ckpt_full_branches: AHashSet::new(), full_branch_post_counts: AHashMap::new(),
        full_branch_post_unknown: AHashSet::new(), pre_ckpt_rc_dec_seen: false,
    };
    let mut summary = VolumeSummary {
        superblock: sb.clone(), recovery: report, health, branches, snapshots,
        checkpoints: tail.checkpoints, guardrails: tail.guardrails, audit_log: tail.audit_log,
        live_extents: st.live_extents, live_extent_bytes: st.live_extent_bytes,
        free_slots_count: free_index_len(&st.free_index), dedup_enabled: tail.dedup_enabled,
        dedup_hits: st.dedup_hits, dedup_saved_bytes: st.dedup_saved_bytes,
        empty_overlay_branches: BTreeSet::new(), full_branches: BTreeSet::new(),
        full_snapshots: BTreeSet::new(), empty_overlay_snapshots: BTreeSet::new(),
    };
    let mut last_seq = sb.commit_seq;
    let n_frames = scan.records.len();
    for rec in scan.records {
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else { return Ok(None); };
        if !step_exact_dirty_wal(&mut st, &mut br_ov, &mut sn_ov, &mutation)? {
            return Ok(None);
        }
        apply_wal_meta_to_summary(&mut summary, &mutation);
        last_seq = rec.commit_seq;
    }
    for (k, (ov, own)) in br_ov {
        if ov.is_none() { summary.full_branches.insert(k); }
        else if own.is_empty() { summary.empty_overlay_branches.insert(k); }
    }
    for (k, (ov, own)) in sn_ov {
        if ov.is_none() { summary.full_snapshots.insert(k); }
        else if own.is_empty() { summary.empty_overlay_snapshots.insert(k); }
    }
    summary.live_extents = st.live_extents;
    summary.live_extent_bytes = st.live_extent_bytes;
    summary.free_slots_count = free_index_len(&st.free_index);
    summary.dedup_hits = st.dedup_hits;
    summary.dedup_saved_bytes = st.dedup_saved_bytes;
    summary.superblock.commit_seq = last_seq;
    summary.recovery.replayed_wal_frames = n_frames;
    summary.recovery.final_commit_seq = last_seq;
    Ok(Some(summary))
}
