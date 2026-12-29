use crate::bin_codec::{Rbin3Header, EXTENT_WIRE_SIZE, RBIN3_FLAG_EXTENTS_SORTED};
use crate::bin_wire::{push_u32, push_u64, read_extent_wire};
use ahash::AHashMap;
use rafs_core::{hex_to_hash, ExtentId, Hash32, RafsResult, Superblock, EXTENT_HEADER_SIZE};
use rafs_storage::{decode_verify_extent_slice_crc, read_exact_at, ExtentRecord};
use std::fs::File;

pub(crate) const RBIN3_FLAG_DEDUP_INDEX: u32 = 2;
pub(crate) const DEDUP_INDEX_ENTRY_SIZE: usize = 40;

pub(crate) fn append_sorted_dedup_index(
    out: &mut Vec<u8>,
    dedup_index: &AHashMap<String, ExtentId>,
) -> RafsResult<()> {
    let mut entries: Vec<(Hash32, ExtentId)> = Vec::with_capacity(dedup_index.len());
    for (sha_hex, &eid) in dedup_index {
        let sha = hex_to_hash(sha_hex)?;
        entries.push((sha, eid));
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    out.reserve(4 + entries.len() * DEDUP_INDEX_ENTRY_SIZE);
    push_u32(out, entries.len() as u32);
    for (sha, eid) in entries {
        out.extend_from_slice(&sha);
        push_u64(out, eid);
    }
    Ok(())
}

pub(crate) fn lookup_dedup_sha256_on_disk(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    target_sha: &Hash32,
) -> RafsResult<Option<ExtentId>> {
    if (hdr.flags & RBIN3_FLAG_DEDUP_INDEX) == 0 {
        return Ok(None);
    }
    let rel_off = (hdr.tail_off as u64).saturating_add(hdr.tail_byte_len as u64);
    if rel_off.saturating_add(4) > sb.checkpoint_len {
        return Ok(None);
    }
    let abs_base = sb.checkpoint_offset.saturating_add(rel_off);
    let mut cnt_buf = [0u8; 4];
    read_exact_at(file, abs_base, &mut cnt_buf)?;
    let count = u32::from_le_bytes(cnt_buf) as u64;
    let table_bytes = count.saturating_mul(DEDUP_INDEX_ENTRY_SIZE as u64);
    if rel_off.saturating_add(4).saturating_add(table_bytes) > sb.checkpoint_len {
        return Ok(None);
    }
    if count == 0 {
        return Ok(None);
    }
    let table_off = abs_base.saturating_add(4);
    // Uniform SHA-256 interpolation window: 1 pread covers ±384 entries around expected rank!
    let prefix = u64::from_be_bytes(target_sha[0..8].try_into().unwrap());
    let est = ((u128::from(prefix) * u128::from(count)) >> 64) as u64;
    let w_lo = est.saturating_sub(384);
    let w_hi = (est + 385).min(count);
    let w_cnt = (w_hi - w_lo) as usize;
    let mut wbuf = vec![0u8; w_cnt * DEDUP_INDEX_ENTRY_SIZE];
    read_exact_at(file, table_off + w_lo * (DEDUP_INDEX_ENTRY_SIZE as u64), &mut wbuf)?;
    let first_cmp = wbuf[..32].cmp(target_sha.as_slice());
    let last_off = (w_cnt - 1) * DEDUP_INDEX_ENTRY_SIZE;
    let last_cmp = wbuf[last_off..last_off + 32].cmp(target_sha.as_slice());
    if first_cmp != std::cmp::Ordering::Greater && last_cmp != std::cmp::Ordering::Less {
        let (mut l, mut r) = (0usize, w_cnt);
        while l < r {
            let m = l + (r - l) / 2;
            let o = m * DEDUP_INDEX_ENTRY_SIZE;
            match wbuf[o..o + 32].cmp(target_sha.as_slice()) {
                std::cmp::Ordering::Equal => {
                    return Ok(Some(u64::from_le_bytes(wbuf[o + 32..o + 40].try_into().unwrap())));
                }
                std::cmp::Ordering::Less => l = m + 1,
                std::cmp::Ordering::Greater => r = m,
            }
        }
        return Ok(None);
    }
    let (mut lo, mut hi) = if first_cmp == std::cmp::Ordering::Greater { (0, w_lo) } else { (w_hi, count) };
    let mut raw = [0u8; DEDUP_INDEX_ENTRY_SIZE];
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        read_exact_at(file, table_off + mid * (DEDUP_INDEX_ENTRY_SIZE as u64), &mut raw)?;
        match raw[..32].cmp(target_sha.as_slice()) {
            std::cmp::Ordering::Equal => {
                return Ok(Some(u64::from_le_bytes(raw[32..40].try_into().unwrap())));
            }
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Ok(None)
}

pub(crate) fn bsearch_extent_record_on_disk(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    target_id: ExtentId,
) -> RafsResult<Option<ExtentRecord>> {
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let count = hdr.extent_count as u64;
    let table_bytes = count.saturating_mul(EXTENT_WIRE_SIZE as u64);
    if (hdr.extents_off as u64) + 4 + table_bytes > hdr.nodes_off as u64 {
        return Ok(None);
    }
    let ext_base = sb.checkpoint_offset + hdr.extents_off as u64 + 4;
    let mut raw = [0u8; EXTENT_WIRE_SIZE];
    if target_id > 0 && target_id <= count {
        read_exact_at(file, ext_base + (target_id - 1) * (EXTENT_WIRE_SIZE as u64), &mut raw)?;
        let probe_id = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        if probe_id == target_id {
            let mut pos = 0usize;
            return Ok(Some(read_extent_wire(&raw, &mut pos)?));
        }
    }
    let mut lo = 0u64;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        read_exact_at(file, ext_base + mid * (EXTENT_WIRE_SIZE as u64), &mut raw)?;
        let mid_id = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        if mid_id == target_id {
            let mut pos = 0usize;
            return Ok(Some(read_extent_wire(&raw, &mut pos)?));
        } else if mid_id < target_id {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(None)
}

pub(crate) fn read_verified_extent_payload_from_file(
    file: &File,
    rec: &ExtentRecord,
) -> RafsResult<Vec<u8>> {
    let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
    let mut raw = vec![0u8; total];
    read_exact_at(file, rec.offset, &mut raw)?;
    let payload = decode_verify_extent_slice_crc(&raw, rec)?;
    Ok(payload.to_vec())
}

use crate::state::{MetaPolicyOp, StorageDelta, VolumeState, WalMutation};
use crate::tree_reader::{try_replay_wal_tree_only, BlkSliceMap};
use crate::wal_codec::decode_wal_mutation;
use ahash::AHashSet;
use rafs_core::CommitSeq;
use rafs_storage::scan_wal_records;

pub(crate) struct FastWriteWalReplay {
    pub valid_end_offset: u64,
    pub last_seq: CommitSeq,
    pub max_tx: u64,
    pub next_eid: u64,
    pub next_off: u64,
    pub dedup_hits: u64,
    pub dedup_saved: u64,
    pub wal_dedup: AHashMap<String, ExtentId>,
    pub uncertain_own_branches: AHashSet<String>,
    pub uncertain_own_snaps: AHashSet<String>,
    pub wal_upserted: AHashMap<ExtentId, ExtentRecord>,
    pub wal_removed: AHashSet<ExtentId>,
    pub wal_rc_deltas: AHashMap<ExtentId, i64>,
    pub rc_inc_uncertain_below_eid: ExtentId,
    pub rc_dec_uncertain_below_eid: ExtentId,
    pub live_count_uncertain: bool,
    pub large_clones: crate::fast_clone_large::LargeCloneTrack,
}

pub(crate) fn maybe_evict_wal_dedup_on_dec(
    eid: ExtentId,
    wal_upserted: &AHashMap<ExtentId, ExtentRecord>,
    wal_rc_deltas: &AHashMap<ExtentId, i64>,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>,
    rc_dec_uncertain_below_eid: ExtentId,
) {
    if eid >= rc_dec_uncertain_below_eid {
        if let Some(up) = wal_upserted.get(&eid) {
            let rc_lb = (up.refcount as i64)
                .saturating_add(wal_rc_deltas.get(&eid).copied().unwrap_or(0));
            if rc_lb > 0 {
                return;
            }
        }
    }
    if let Some(Some(prev)) = wal_extents.insert(eid, None) {
        if wal_dedup.get(&prev.sha256_hex) == Some(&eid) {
            wal_dedup.remove(&prev.sha256_hex);
        }
    } else {
        wal_dedup.retain(|_, v| *v != eid);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_wal_delta_to_maps(
    d: &StorageDelta,
    next_eid: &mut u64,
    next_off: &mut u64,
    dedup_hits: &mut u64,
    dedup_saved: &mut u64,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_dedup: &mut AHashMap<String, ExtentId>,
    wal_upserted: &mut AHashMap<ExtentId, ExtentRecord>,
    wal_removed: &mut AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_dec_uncertain_below_eid: ExtentId,
) {
    for &eid in &d.removed_extents {
        wal_removed.insert(eid);
        wal_upserted.remove(&eid);
        wal_rc_deltas.remove(&eid);
        if let Some(Some(prev)) = wal_extents.insert(eid, None) {
            if wal_dedup.get(&prev.sha256_hex) == Some(&eid) {
                wal_dedup.remove(&prev.sha256_hex);
            }
        } else {
            wal_dedup.retain(|_, v| *v != eid);
        }
    }
    for rec in &d.upserted_extents {
        *next_off = (*next_off).max(rec.offset.saturating_add(rec.alloc_len));
        wal_removed.remove(&rec.id);
        wal_rc_deltas.remove(&rec.id);
        wal_upserted.insert(rec.id, rec.clone());
        if rec.refcount > 0 {
            wal_dedup.insert(rec.sha256_hex.clone(), rec.id);
        }
        wal_extents.insert(rec.id, Some(rec.clone()));
    }
    for &(eid, rd) in &d.refcount_deltas {
        if !wal_removed.contains(&eid) {
            *wal_rc_deltas.entry(eid).or_insert(0) += rd;
        }
        if rd < 0 {
            maybe_evict_wal_dedup_on_dec(
                eid, wal_upserted, wal_rc_deltas, wal_extents, wal_dedup, rc_dec_uncertain_below_eid,
            );
        }
    }
    *next_eid = (*next_eid).max(d.next_extent_id);
    *dedup_hits = d.dedup_hits;
    *dedup_saved = d.dedup_saved_bytes;
}

pub(crate) enum DedupProbe {
    Live(ExtentRecord),
    Dead,
    Uncertain,
}

pub(crate) fn probe_live_extent_for_dedup(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    wal: &FastWriteWalReplay,
) -> RafsResult<DedupProbe> {
    if wal.wal_removed.contains(&eid) {
        return Ok(DedupProbe::Dead);
    }
    if eid < wal.rc_dec_uncertain_below_eid {
        return Ok(DedupProbe::Uncertain);
    }
    let base = if let Some(up) = wal.wal_upserted.get(&eid) {
        Some(up.clone())
    } else {
        bsearch_extent_record_on_disk(file, sb, hdr, eid)?
    };
    let Some(mut rec) = base else {
        return Ok(DedupProbe::Dead);
    };
    let delta = wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
    let rc_lb = (rec.refcount as i64).saturating_add(delta);
    if rc_lb > 0 {
        rec.refcount = rc_lb as u64;
        return Ok(DedupProbe::Live(rec));
    }
    if eid < wal.rc_inc_uncertain_below_eid {
        return Ok(DedupProbe::Uncertain);
    }
    Ok(DedupProbe::Dead)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_wal_for_fast_write(
    file: &File,
    sb: &Superblock,
    state: &mut VolumeState,
    buf: &[u8],
    blk_slices: &mut BlkSliceMap,
    next_eid: u64,
    dedup_hits: u64,
    dedup_saved: u64,
) -> RafsResult<Option<FastWriteWalReplay>> {
    replay_wal_for_fast_write_opts(
        file, sb, state, buf, blk_slices, next_eid, dedup_hits, dedup_saved, true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn replay_wal_for_fast_write_opts(
    file: &File,
    sb: &Superblock,
    state: &mut VolumeState,
    buf: &[u8],
    blk_slices: &mut BlkSliceMap,
    mut next_eid: u64,
    mut dedup_hits: u64,
    mut dedup_saved: u64,
    check_wal_headroom: bool,
) -> RafsResult<Option<FastWriteWalReplay>> {
    let scan = scan_wal_records(file, sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    if check_wal_headroom {
        let wal_used = scan.valid_end_offset.saturating_sub(sb.wal_region_offset);
        if wal_used >= (sb.wal_region_size * 3) / 4 {
            return Ok(None);
        }
    }
    let init_eid = next_eid;
    let mut pre_ckpt_full_snaps: AHashSet<String> = state
        .snapshots
        .iter()
        .filter(|(_, sn)| sn.overlay_base_snap.is_none())
        .map(|(k, _)| k.clone())
        .collect();
    let mut full_branch_post: crate::fast_rollback_chain::FullPostMap = AHashMap::new();
    let mut post_ckpt_full_snaps: AHashMap<String, crate::branch_accounting::OwnExtentMap> = AHashMap::new();
    let mut post_ckpt_full_branches: AHashSet<String> = AHashSet::new();
    let mut imm_full_snaps: AHashSet<String> = AHashSet::new();
    let mut unpaired_imm_bumps: usize = 0;
    let mut other_pre_rc_inc = false;
    let mut next_off = sb.next_write_offset;
    let (mut last_seq, mut max_tx) = (sb.commit_seq, 0u64);
    let mut wal_extents: AHashMap<ExtentId, Option<ExtentRecord>> = AHashMap::new();
    let mut wal_dedup: AHashMap<String, ExtentId> = AHashMap::new();
    let mut uncertain_own_branches: AHashSet<String> = AHashSet::new();
    let mut uncertain_own_snaps: AHashSet<String> = AHashSet::new();
    let mut wal_upserted: AHashMap<ExtentId, ExtentRecord> = AHashMap::new();
    let mut wal_removed: AHashSet<ExtentId> = AHashSet::new();
    let mut wal_rc_deltas: AHashMap<ExtentId, i64> = AHashMap::new();
    let mut rc_inc_uncertain_below_eid: ExtentId = 0;
    let mut rc_dec_uncertain_below_eid: ExtentId = 0;
    let mut live_count_uncertain = false;
    let mut large_clones = crate::fast_clone_large::LargeCloneTrack::default();

    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx = max_tx.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        let inc_before_step = rc_inc_uncertain_below_eid;
        let is_imm_snap_op = matches!(&mutation, WalMutation::CreateSnapshot { .. } | WalMutation::CreateCheckpoint { .. });
        match &mutation {
            WalMutation::WriteFileBlocks { branch, own_extents_delta, storage_delta, .. }
            | WalMutation::ApplyNode { branch, own_extents_delta, storage_delta, .. } => {
                large_clones.on_own_delta(branch, own_extents_delta, init_eid);
                if let Some(d) = storage_delta { apply_wal_delta_to_maps(d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved, &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas, rc_dec_uncertain_below_eid); }
            }
            WalMutation::RenamePath { storage_delta, .. }
            | WalMutation::Hardlink { storage_delta, .. } => {
                if let Some(d) = storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas, rc_dec_uncertain_below_eid,
                    );
                }
            }
            WalMutation::TruncateFile { branch: b, tail_delta: delta_opt, .. }
            | WalMutation::PunchHole { branch: b, edge_delta: delta_opt, .. } => {
                if let Some(d) = delta_opt {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas, rc_dec_uncertain_below_eid,
                    );
                }
                uncertain_own_branches.insert(b.clone());
                full_branch_post.insert(b.clone(), None);
                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                live_count_uncertain = true;
            }
            WalMutation::ImportDelta3(op) => {
                if let Some(ref d) = op.storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas, rc_dec_uncertain_below_eid,
                    );
                }
                if op.as_branch {
                    uncertain_own_branches.remove(&op.import_name);
                    full_branch_post.remove(&op.import_name);
                } else {
                    uncertain_own_snaps.remove(&op.import_name);
                }
            }
            WalMutation::ImportDirBatch(op) => {
                if let Some(ref d) = op.storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas, rc_dec_uncertain_below_eid,
                    );
                }
            }
            WalMutation::ReflinkRange { dst_branch, .. } => {
                uncertain_own_branches.insert(dst_branch.clone());
                full_branch_post.insert(dst_branch.clone(), None);
                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                live_count_uncertain = true;
            }
            WalMutation::CreateSnapshot { meta, source_branch, .. }
            | WalMutation::CreateCheckpoint { snap_meta: meta, source_branch, .. } => {
                let before_inc = rc_inc_uncertain_below_eid;
                large_clones.on_snap_create(source_branch, &meta.name);
                crate::fast_full_snap::apply_snap_create_to_wal_maps(
                    state, source_branch, &meta.name, init_eid, next_eid, &mut pre_ckpt_full_snaps,
                    &uncertain_own_branches, &mut uncertain_own_snaps, &wal_removed, &mut wal_rc_deltas,
                    &mut rc_inc_uncertain_below_eid, &full_branch_post, &mut post_ckpt_full_snaps,
                );
                if post_ckpt_full_snaps.contains_key(&meta.name) {
                    if imm_full_snaps.insert(meta.name.clone()) { unpaired_imm_bumps += 1; }
                } else if rc_inc_uncertain_below_eid > before_inc {
                    other_pre_rc_inc = true;
                }
            }
            WalMutation::ForkBranch { source_ref, meta, .. } => {
                full_branch_post.remove(&meta.name);
                large_clones.on_branch_fork(source_ref, &meta.name);
                if let Some(sn) = state.snapshots.get(source_ref) {
                    if let Some(root_base) = sn.overlay_base_snap.as_deref() {
                        if state.snapshots.contains_key(root_base) && !uncertain_own_snaps.contains(source_ref) {
                            for (&eid, &cnt) in &sn.own_extents {
                                if cnt > 0 && !wal_removed.contains(&eid) {
                                    *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                                }
                            }
                        } else {
                            uncertain_own_branches.insert(meta.name.clone());
                            full_branch_post.insert(meta.name.clone(), None);
                            rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        }
                    }
                } else {
                    full_branch_post.insert(meta.name.clone(), None);
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                }
            }
            WalMutation::DeleteBranch { name, .. } => {
                let no_pre_dec = rc_dec_uncertain_below_eid == 0
                    && !wal_removed.iter().any(|&e| e < init_eid)
                    && !wal_rc_deltas.iter().any(|(&e, &d)| e < init_eid && d < 0)
                    && !wal_upserted.keys().any(|&e| e < init_eid);
                if let Some(br) = state.branches.get(name) {
                    let known_ov = br.overlay_base_snap.is_some()
                        && !uncertain_own_branches.contains(name)
                        && br.own_extents.keys().all(|&eid| eid >= rc_dec_uncertain_below_eid);
                    if known_ov {
                        full_branch_post.remove(name);
                        post_ckpt_full_branches.remove(name);
                        large_clones.on_branch_clear(name);
                        for (&eid, &cnt) in &br.own_extents {
                            if cnt > 0 && !wal_removed.contains(&eid) {
                                *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                            }
                            maybe_evict_wal_dedup_on_dec(
                                eid, &wal_upserted, &wal_rc_deltas, &mut wal_extents, &mut wal_dedup, rc_dec_uncertain_below_eid,
                            );
                        }
                    } else if br.overlay_base_snap.is_none()
                        && crate::fast_full_cancel::try_cancel_delete_full_branch_wal(
                            name, &mut post_ckpt_full_branches, &mut full_branch_post, no_pre_dec,
                            &wal_removed, &mut wal_rc_deltas, &wal_upserted, &mut wal_extents, &mut wal_dedup,
                            rc_dec_uncertain_below_eid,
                        )
                    {
                    } else {
                        full_branch_post.remove(name);
                        post_ckpt_full_branches.remove(name);
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                        live_count_uncertain = true;
                    }
                } else {
                    full_branch_post.remove(name);
                    post_ckpt_full_branches.remove(name);
                }
            }
            WalMutation::MetaPolicy { op, .. } => match op {
                MetaPolicyOp::SetSnapshotPin { .. }
                | MetaPolicyOp::AddGuardrail { .. }
                | MetaPolicyOp::RemoveGuardrail { .. }
                | MetaPolicyOp::SetBranchQuota { .. }
                | MetaPolicyOp::SetBranchLease { .. } => {}
                MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
                    if let Some(sn) = state.snapshots.get(effective_source) {
                        if let Some(root_base) = sn.overlay_base_snap.as_deref() {
                            if state.snapshots.contains_key(root_base) && !uncertain_own_snaps.contains(effective_source) {
                                let mult = branches.len() as i64;
                                for (&eid, &cnt) in &sn.own_extents {
                                    if cnt > 0 && !wal_removed.contains(&eid) {
                                        *wal_rc_deltas.entry(eid).or_insert(0) += (cnt as i64) * mult;
                                    }
                                }
                            } else {
                                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                                for (m, _, _) in branches {
                                    uncertain_own_branches.insert(m.name.clone());
                                    full_branch_post.insert(m.name.clone(), None);
                                }
                            }
                        }
                    } else {
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        for (m, _, _) in branches {
                            full_branch_post.insert(m.name.clone(), None);
                        }
                    }
                }
                MetaPolicyOp::CloneFile { .. } => {}
                MetaPolicyOp::ResetBranch { name, base_snap_name } => {
                    crate::fast_clone_reset::apply_reset_branch_to_wal_maps(
                        state, name, base_snap_name, next_eid,
                        &mut uncertain_own_branches, &uncertain_own_snaps,
                        &wal_upserted, &mut wal_extents, &mut wal_dedup, &wal_removed, &mut wal_rc_deltas,
                        &mut rc_inc_uncertain_below_eid, &mut rc_dec_uncertain_below_eid,
                        &mut live_count_uncertain, &mut full_branch_post, &mut large_clones,
                    );
                }
                MetaPolicyOp::RollbackBranch { branch, target_snapshot, safety_snap_name, .. } => {
                    let old_is_full = state.branches.get(branch).map(|b| b.overlay_base_snap.is_none()).unwrap_or(false);
                    let old_tgt_post = crate::fast_rollback_chain::known_branch_post_extents(
                        state, branch, init_eid, &pre_ckpt_full_snaps, &uncertain_own_branches, &full_branch_post,
                    );
                    let old_root = state.branches.get(branch).map(|b| std::sync::Arc::clone(&b.tree.root));
                    let tgt_root = state.snapshots.get(target_snapshot).map(|s| std::sync::Arc::clone(&s.tree.root));
                    crate::fast_full_cancel::register_safety_full_snap_wal(
                        old_is_full, safety_snap_name, old_tgt_post, old_root.as_ref(), tgt_root.as_ref(),
                        buf, blk_slices, init_eid, &mut post_ckpt_full_snaps,
                    )?;
                    crate::fast_rollback_chain::apply_rollback_branch_to_wal_maps(
                        state, branch, target_snapshot, safety_snap_name, init_eid, next_eid,
                        &pre_ckpt_full_snaps, &mut uncertain_own_branches, &mut uncertain_own_snaps,
                        &wal_removed, &mut wal_rc_deltas, &mut rc_inc_uncertain_below_eid,
                        &mut full_branch_post,
                    );
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    pre_ckpt_full_snaps.remove(name);
                    large_clones.on_snap_delete(name);
                    let has_dep = state.branches.values().any(|b| b.overlay_base_snap.as_deref() == Some(name.as_str()))
                        || state.snapshots.values().any(|sn| sn.overlay_base_snap.as_deref() == Some(name.as_str()));
                    let known_ov = !has_dep && state.snapshots.get(name).map(|sn| {
                        sn.overlay_base_snap.is_some()
                            && !uncertain_own_snaps.contains(name)
                            && sn.own_extents.keys().all(|&eid| eid >= rc_dec_uncertain_below_eid)
                    }).unwrap_or(false);
                    let was_imm = imm_full_snaps.remove(name);
                    let basic_ok = rc_dec_uncertain_below_eid == 0
                        && !wal_removed.iter().any(|&e| e < init_eid)
                        && !wal_upserted.keys().any(|&e| e < init_eid);
                    let pre_dec_ok = if !basic_ok {
                        false
                    } else if !wal_rc_deltas.iter().any(|(&e, &d)| e < init_eid && d < 0) {
                        true
                    } else if was_imm {
                        crate::fast_full_cancel::pre_ckpt_decs_survive_on_disk(file, sb, init_eid, &wal_rc_deltas)?
                    } else {
                        false
                    };
                    let paired_full_post = if !has_dep && pre_dec_ok {
                        post_ckpt_full_snaps.remove(name)
                    } else {
                        post_ckpt_full_snaps.remove(name);
                        None
                    };
                    if paired_full_post.is_some() && was_imm {
                        unpaired_imm_bumps = unpaired_imm_bumps.saturating_sub(1);
                        if unpaired_imm_bumps == 0 && !other_pre_rc_inc && rc_inc_uncertain_below_eid <= init_eid {
                            rc_inc_uncertain_below_eid = 0;
                        }
                    } else if was_imm {
                        other_pre_rc_inc = true;
                    }
                    if known_ov {
                        if let Some(sn) = state.snapshots.get(name) {
                            for (&eid, &cnt) in &sn.own_extents {
                                if cnt > 0 && !wal_removed.contains(&eid) {
                                    *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                                }
                                maybe_evict_wal_dedup_on_dec(
                                    eid, &wal_upserted, &wal_rc_deltas, &mut wal_extents, &mut wal_dedup, rc_dec_uncertain_below_eid,
                                );
                            }
                        }
                    } else if let Some(post_map) = paired_full_post {
                        for (&eid, &cnt) in &post_map {
                            if cnt > 0 && !wal_removed.contains(&eid) {
                                *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                            }
                            maybe_evict_wal_dedup_on_dec(
                                eid, &wal_upserted, &wal_rc_deltas, &mut wal_extents, &mut wal_dedup, rc_dec_uncertain_below_eid,
                            );
                        }
                    } else {
                        for (bn, b) in &state.branches {
                            if b.overlay_base_snap.as_deref() == Some(name.as_str()) {
                                uncertain_own_branches.insert(bn.clone());
                                full_branch_post.insert(bn.clone(), None);
                            }
                        }
                        for (sn_k, sn_v) in &state.snapshots {
                            if sn_v.overlay_base_snap.as_deref() == Some(name.as_str()) {
                                uncertain_own_snaps.insert(sn_k.clone());
                            }
                        }
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                        live_count_uncertain = true;
                    }
                }
                MetaPolicyOp::PromoteBranch(op) => {
                    if uncertain_own_branches.contains(&op.target_branch) {
                        uncertain_own_snaps.insert(op.safety_snap_name.clone());
                    } else {
                        uncertain_own_snaps.remove(&op.safety_snap_name);
                    }
                    let old_is_full = state.branches.get(&op.target_branch).map(|b| b.overlay_base_snap.is_none()).unwrap_or(false);
                    if !old_is_full && state.branches.contains_key(&op.target_branch) {
                        post_ckpt_full_branches.insert(op.target_branch.clone());
                    }
                    let old_tgt_post = crate::fast_rollback_chain::known_branch_post_extents(
                        state, &op.target_branch, init_eid, &pre_ckpt_full_snaps, &uncertain_own_branches, &full_branch_post,
                    );
                    let old_root = state.branches.get(&op.target_branch).map(|b| std::sync::Arc::clone(&b.tree.root));
                    let src_root = state.branches.get(&op.source_branch).map(|b| std::sync::Arc::clone(&b.tree.root));
                    crate::fast_full_cancel::register_safety_full_snap_wal(
                        old_is_full, &op.safety_snap_name, old_tgt_post, old_root.as_ref(), src_root.as_ref(),
                        buf, blk_slices, init_eid, &mut post_ckpt_full_snaps,
                    )?;
                    crate::fast_rollback_chain::apply_promote_post_to_wal_maps(
                        state, &op.source_branch, &op.target_branch, init_eid, next_eid,
                        &pre_ckpt_full_snaps, &mut uncertain_own_branches, &wal_removed,
                        &mut wal_rc_deltas, &mut rc_inc_uncertain_below_eid, &mut full_branch_post,
                    );
                }
                MetaPolicyOp::MergeBranch(_) => {}
            },
            WalMutation::SetNodeMeta { .. } => {}
        }
        let full_mut_ctx = match &mutation {
            WalMutation::WriteFileBlocks { branch, .. }
            | WalMutation::ApplyNode { branch, .. }
            | WalMutation::RenamePath { branch, .. }
            | WalMutation::Hardlink { branch, .. } => state.branches.get(branch)
                .filter(|b| b.overlay_base_snap.is_none())
                .map(|b| (branch.clone(), std::sync::Arc::clone(&b.tree.root))),
            WalMutation::ImportDirBatch(op) => state.branches.get(&op.branch)
                .filter(|b| b.overlay_base_snap.is_none())
                .map(|b| (op.branch.clone(), std::sync::Arc::clone(&b.tree.root))),
            _ => None,
        };
        let merge_ctx = if let WalMutation::MetaPolicy { op: MetaPolicyOp::MergeBranch(op), .. } = &mutation {
            let tgt_name = op.target_branch.clone();
            if uncertain_own_branches.contains(&tgt_name) {
                uncertain_own_snaps.insert(op.safety_snap_name.clone());
            } else {
                uncertain_own_snaps.remove(&op.safety_snap_name);
            }
            let old_is_full = state.branches.get(&tgt_name).map(|b| b.overlay_base_snap.is_none()).unwrap_or(false);
            if !old_is_full && state.branches.contains_key(&tgt_name) {
                post_ckpt_full_branches.insert(tgt_name.clone());
            }
            let old_tgt_post = crate::fast_rollback_chain::known_branch_post_extents(
                state, &tgt_name, init_eid, &pre_ckpt_full_snaps, &uncertain_own_branches, &full_branch_post,
            );
            let src_known = crate::fast_rollback_chain::known_branch_post_extents(
                state, &op.source_branch, init_eid, &pre_ckpt_full_snaps, &uncertain_own_branches, &full_branch_post,
            ).is_some();
            let old_root = state.branches.get(&tgt_name).map(|t| std::sync::Arc::clone(&t.tree.root));
            Some((tgt_name, old_is_full, op.safety_snap_name.clone(), old_tgt_post, src_known, old_root))
        } else {
            None
        };
        let clone_own_upd = if let WalMutation::MetaPolicy {
            op: MetaPolicyOp::CloneFile { branch, src_path, dst_path }, ..
        } = &mutation {
            crate::fast_clone_reset::apply_clone_file_to_wal_maps(
                state, branch, src_path, dst_path, buf, blk_slices, init_eid, next_eid,
                &mut uncertain_own_branches, &wal_upserted, &mut wal_extents, &mut wal_dedup, &wal_removed,
                &mut wal_rc_deltas, &mut rc_inc_uncertain_below_eid, &mut rc_dec_uncertain_below_eid,
                &mut live_count_uncertain, &mut full_branch_post, &mut large_clones,
            )?
        } else {
            None
        };
        if !try_replay_wal_tree_only(state, mutation, Some((buf, blk_slices)))? {
            return Ok(None);
        }
        if let Some((cb, next_own)) = clone_own_upd {
            if let Some(br) = state.branches.get_mut(&cb) {
                br.own_extents = next_own;
            }
        }
        if let Some((fb, old_root)) = full_mut_ctx {
            if let Some(new_br) = state.branches.get(&fb) {
                if new_br.overlay_base_snap.is_none() {
                    crate::fast_rollback_chain::update_full_branch_post_from_diff(
                        &mut full_branch_post, &fb, &old_root, &new_br.tree.root, blk_slices, init_eid,
                    );
                }
            }
        }
        if let Some((tgt_name, old_is_full, safety_name, old_tgt_post, src_known, old_root_opt)) = merge_ctx {
            crate::fast_full_cancel::register_safety_full_snap_wal(
                old_is_full, &safety_name, old_tgt_post.clone(), old_root_opt.as_ref(),
                state.branches.get(&tgt_name).map(|t| &t.tree.root),
                buf, blk_slices, init_eid, &mut post_ckpt_full_snaps,
            )?;
            crate::fast_rollback_chain::apply_merge_post_to_wal_maps(
                &tgt_name, old_tgt_post, src_known, old_root_opt,
                state.branches.get(&tgt_name).map(|t| &t.tree.root),
                blk_slices, init_eid, next_eid, &mut uncertain_own_branches, &wal_removed,
                &mut wal_rc_deltas, &mut rc_inc_uncertain_below_eid, &mut full_branch_post,
            );
        }
        if !is_imm_snap_op && rc_inc_uncertain_below_eid > inc_before_step {
            other_pre_rc_inc = true;
        }
    }
    Ok(Some(FastWriteWalReplay {
        valid_end_offset: scan.valid_end_offset,
        last_seq,
        max_tx,
        next_eid,
        next_off,
        dedup_hits,
        dedup_saved,
        wal_dedup,
        uncertain_own_branches,
        uncertain_own_snaps,
        wal_upserted,
        wal_removed,
        wal_rc_deltas,
        rc_inc_uncertain_below_eid,
        rc_dec_uncertain_below_eid,
        live_count_uncertain,
        large_clones,
    }))
}


pub(crate) fn apply_refcount_deltas(store: &mut rafs_storage::StorageState, deltas: &[(ExtentId, i64)]) {
    let mut freed_any = false;
    for &(eid, d) in deltas {
        if d > 0 {
            if let Some(rec) = store.extents.get_mut(&eid) {
                rec.refcount = rec.refcount.saturating_add(d as u64);
            }
        } else if d < 0 {
            let sub = (-d) as u64;
            let drop_it = store.extents.get_mut(&eid).map(|rec| {
                if rec.refcount <= sub {
                    true
                } else {
                    rec.refcount -= sub;
                    false
                }
            }).unwrap_or(false);
            if drop_it {
                rafs_storage::cache_evict(&store.cache, eid);
                if let Some(rec) = store.extents.remove(&eid) {
                    store.live_extent_bytes = store.live_extent_bytes.saturating_sub(rec.payload_len as u64);
                    rafs_storage::dedup_index_remove(store, &rec.sha256_hex, eid);
                    rafs_storage::free_index_insert(&mut store.free_index, rec.offset, rec.alloc_len);
                    freed_any = true;
                }
            }
        }
    }
    if freed_any {
        rafs_storage::sync_free_slots_vec(store);
    }
}
