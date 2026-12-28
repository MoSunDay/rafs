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
    pub wal_extents: AHashMap<ExtentId, Option<ExtentRecord>>,
    pub wal_dedup: AHashMap<String, ExtentId>,
    pub uncertain_own_branches: AHashSet<String>,
    pub uncertain_own_snaps: AHashSet<String>,
    pub wal_upserted: AHashMap<ExtentId, ExtentRecord>,
    pub wal_removed: AHashSet<ExtentId>,
    pub wal_rc_deltas: AHashMap<ExtentId, i64>,
    pub rc_inc_uncertain_below_eid: ExtentId,
    pub rc_dec_uncertain_below_eid: ExtentId,
    pub live_count_uncertain: bool,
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
            if let Some(Some(prev)) = wal_extents.insert(eid, None) {
                if wal_dedup.get(&prev.sha256_hex) == Some(&eid) {
                    wal_dedup.remove(&prev.sha256_hex);
                }
            } else {
                wal_dedup.retain(|_, v| *v != eid);
            }
        }
    }
    *next_eid = (*next_eid).max(d.next_extent_id);
    *dedup_hits = d.dedup_hits;
    *dedup_saved = d.dedup_saved_bytes;
}

pub(crate) fn resolve_live_extent(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    local_extents: &AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_extents: &AHashMap<ExtentId, Option<ExtentRecord>>,
) -> RafsResult<Option<ExtentRecord>> {
    if let Some(opt) = local_extents.get(&eid) {
        return Ok(opt.clone());
    }
    if let Some(opt) = wal_extents.get(&eid) {
        return Ok(opt.clone());
    }
    bsearch_extent_record_on_disk(file, sb, hdr, eid)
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

    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx = max_tx.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        match &mutation {
            WalMutation::WriteFileBlocks { storage_delta, .. }
            | WalMutation::ApplyNode { storage_delta, .. }
            | WalMutation::RenamePath { storage_delta, .. }
            | WalMutation::Hardlink { storage_delta, .. } => {
                if let Some(d) = storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas,
                    );
                }
            }
            WalMutation::TruncateFile { branch: b, tail_delta, .. } => {
                if let Some(d) = tail_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas,
                    );
                }
                uncertain_own_branches.insert(b.clone());
                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                live_count_uncertain = true;
            }
            WalMutation::PunchHole { branch: b, edge_delta, .. } => {
                if let Some(d) = edge_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas,
                    );
                }
                uncertain_own_branches.insert(b.clone());
                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                live_count_uncertain = true;
            }
            WalMutation::ImportDelta3(op) => {
                if let Some(ref d) = op.storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas,
                    );
                }
                if op.as_branch && !op.own_extents.is_empty() {
                    uncertain_own_branches.insert(op.import_name.clone());
                }
            }
            WalMutation::ImportDirBatch(op) => {
                if let Some(ref d) = op.storage_delta {
                    apply_wal_delta_to_maps(
                        d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved,
                        &mut wal_extents, &mut wal_dedup, &mut wal_upserted, &mut wal_removed, &mut wal_rc_deltas,
                    );
                }
            }
            WalMutation::ReflinkRange { dst_branch, .. } => {
                uncertain_own_branches.insert(dst_branch.clone());
                rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                live_count_uncertain = true;
            }
            WalMutation::CreateSnapshot { meta, source_branch, .. } => {
                if let Some(br) = state.branches.get(source_branch) {
                    if br.overlay_base_snap.is_some() && !uncertain_own_branches.contains(source_branch) {
                        for (&eid, &cnt) in &br.own_extents {
                            if cnt > 0 && !wal_removed.contains(&eid) {
                                *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                            }
                        }
                    } else {
                        if br.overlay_base_snap.is_some() {
                            uncertain_own_snaps.insert(meta.name.clone());
                        }
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                    }
                } else {
                    uncertain_own_snaps.insert(meta.name.clone());
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                }
            }
            WalMutation::CreateCheckpoint { snap_meta, source_branch, .. } => {
                if let Some(br) = state.branches.get(source_branch) {
                    if br.overlay_base_snap.is_some() && !uncertain_own_branches.contains(source_branch) {
                        for (&eid, &cnt) in &br.own_extents {
                            if cnt > 0 && !wal_removed.contains(&eid) {
                                *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                            }
                        }
                    } else {
                        if br.overlay_base_snap.is_some() {
                            uncertain_own_snaps.insert(snap_meta.name.clone());
                        }
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                    }
                } else {
                    uncertain_own_snaps.insert(snap_meta.name.clone());
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                }
            }
            WalMutation::ForkBranch { source_ref, meta, .. } => {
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
                            rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        }
                    }
                } else {
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                }
            }
            WalMutation::DeleteBranch { name, .. } => {
                if let Some(br) = state.branches.get(name) {
                    let known_ov = br.overlay_base_snap.is_some()
                        && !uncertain_own_branches.contains(name)
                        && br.own_extents.keys().all(|&eid| eid >= rc_dec_uncertain_below_eid);
                    if known_ov {
                        for (&eid, &cnt) in &br.own_extents {
                            if cnt > 0 && !wal_removed.contains(&eid) {
                                *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                            }
                            if let Some(Some(prev)) = wal_extents.insert(eid, None) {
                                if wal_dedup.get(&prev.sha256_hex) == Some(&eid) {
                                    wal_dedup.remove(&prev.sha256_hex);
                                }
                            } else {
                                wal_dedup.retain(|_, v| *v != eid);
                            }
                        }
                    } else {
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                        rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                        live_count_uncertain = true;
                    }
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
                                }
                            }
                        }
                    } else {
                        rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                    }
                }
                MetaPolicyOp::CloneFile { branch: b, .. }
                | MetaPolicyOp::ResetBranch { name: b, .. }
                | MetaPolicyOp::RollbackBranch { branch: b, .. } => {
                    uncertain_own_branches.insert(b.clone());
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                    rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                    live_count_uncertain = true;
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    let has_dep = state.branches.values().any(|b| b.overlay_base_snap.as_deref() == Some(name.as_str()))
                        || state.snapshots.values().any(|sn| sn.overlay_base_snap.as_deref() == Some(name.as_str()));
                    let known_ov = !has_dep && state.snapshots.get(name).map(|sn| {
                        sn.overlay_base_snap.is_some()
                            && !uncertain_own_snaps.contains(name)
                            && sn.own_extents.keys().all(|&eid| eid >= rc_dec_uncertain_below_eid)
                    }).unwrap_or(false);
                    if known_ov {
                        if let Some(sn) = state.snapshots.get(name) {
                            for (&eid, &cnt) in &sn.own_extents {
                                if cnt > 0 && !wal_removed.contains(&eid) {
                                    *wal_rc_deltas.entry(eid).or_insert(0) -= cnt as i64;
                                }
                                if let Some(Some(prev)) = wal_extents.insert(eid, None) {
                                    if wal_dedup.get(&prev.sha256_hex) == Some(&eid) {
                                        wal_dedup.remove(&prev.sha256_hex);
                                    }
                                } else {
                                    wal_dedup.retain(|_, v| *v != eid);
                                }
                            }
                        }
                    } else {
                        for (bn, b) in &state.branches {
                            if b.overlay_base_snap.as_deref() == Some(name.as_str()) {
                                uncertain_own_branches.insert(bn.clone());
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
                MetaPolicyOp::PromoteBranch(_)
                | MetaPolicyOp::MergeBranch(_) => {
                    rc_inc_uncertain_below_eid = rc_inc_uncertain_below_eid.max(next_eid);
                    rc_dec_uncertain_below_eid = rc_dec_uncertain_below_eid.max(next_eid);
                    live_count_uncertain = true;
                }
            },
            WalMutation::SetNodeMeta { .. } => {}
        }
        if !try_replay_wal_tree_only(state, mutation, Some((buf, blk_slices)))? {
            return Ok(None);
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
        wal_extents,
        wal_dedup,
        uncertain_own_branches,
        uncertain_own_snaps,
        wal_upserted,
        wal_removed,
        wal_rc_deltas,
        rc_inc_uncertain_below_eid,
        rc_dec_uncertain_below_eid,
        live_count_uncertain,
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
