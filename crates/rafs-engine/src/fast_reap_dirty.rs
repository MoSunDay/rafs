use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::{bsearch_extent_record_on_disk, replay_wal_for_fast_write};
use crate::fast_inspect_write::try_fast_reap_expired_branches;
use crate::fast_quota_inspect::{resolve_live_refcount_bound, MAX_FAST_OWN_EXTENTS};
use crate::lease::LeaseReapReport;
use crate::state::WalMutation;
use crate::fast_wal_dirty::read_rbin3_trees_skip_blocks;
use crate::tree_reader::BlkSliceMap;
use crate::wal_codec::encode_wal_mutation;
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_crc32c, encode_wal_header, now_ms, AuditEvent, AuditOp, ExtentId, HealthState,
    RafsResult, Superblock, WalFrameHeader, WAL_HEADER_SIZE,
};
use rafs_storage::{
    append_wal_record_raw, open_storage_rw_header, sync_container, write_all_at, GcReclaimStats,
    WAL_COMMIT_TRAILER, WAL_FLAG_COMMIT,
};
use std::fs::File;
use std::path::Path;

const MAX_FAST_REAP_TOUCHED: usize = 512;

fn commit_raw_wal_payloads(
    file: &File,
    sb: &Superblock,
    wal_cursor: u64,
    next_tx: u64,
    next_seq: u64,
    payloads: &[Vec<u8>],
) -> RafsResult<bool> {
    let mut total_bytes = 0u64;
    for p in payloads {
        total_bytes = total_bytes.saturating_add(WAL_HEADER_SIZE as u64 + p.len() as u64 + 4);
    }
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal_cursor.saturating_add(total_bytes).saturating_add(4) > wal_end {
        return Ok(false);
    }
    if payloads.len() == 1 {
        return Ok(append_wal_record_raw(file, sb, wal_cursor, next_tx, next_seq, &payloads[0])?.is_some());
    }
    let mut batch = Vec::with_capacity(total_bytes as usize + 4);
    let (mut tx, mut seq) = (next_tx, next_seq);
    for p in payloads {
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

pub(crate) fn try_fast_reap_dirty_overlay_branches(
    file: &File,
    sb: &Superblock,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<LeaseReapReport>> {
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_skip_blocks(file, sb)?
    else {
        return Ok(None);
    };
    let buf: Vec<u8> = Vec::new();
    let mut blk_slices = BlkSliceMap::new();
    if !matches!(state.health, HealthState::Healthy) || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(wal) = replay_wal_for_fast_write(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved,
    )? else {
        return Ok(None);
    };
    if wal.live_count_uncertain {
        return Ok(None);
    }
    let now = now_override_ms.unwrap_or_else(now_ms);
    let (mut to_reap, mut skipped_pinned) = (Vec::new(), Vec::new());
    let mut reap_dec: AHashMap<ExtentId, u64> = AHashMap::new();
    for (name, br) in &state.branches {
        if name == "main" {
            continue;
        }
        let expired = br.meta.lease.as_ref().map(|l| l.expires_at_ms <= now).unwrap_or(false);
        if !expired {
            continue;
        }
        if br.meta.pinned {
            skipped_pinned.push(name.clone());
            continue;
        }
        if br.overlay_base_snap.is_none()
            || wal.uncertain_own_branches.contains(name)
            || br.own_extents.len() > MAX_FAST_OWN_EXTENTS
        {
            return Ok(None);
        }
        for (&eid, &cnt) in &br.own_extents {
            if cnt == 0 {
                continue;
            }
            if eid < wal.rc_dec_uncertain_below_eid {
                return Ok(None);
            }
            *reap_dec.entry(eid).or_insert(0) += cnt;
        }
        to_reap.push(name.clone());
    }
    if to_reap.is_empty() {
        return Ok(Some(LeaseReapReport {
            reaped_branches: Vec::new(),
            skipped_pinned,
            gc: GcReclaimStats::default(),
        }));
    }
    let mut touched: AHashSet<ExtentId> = AHashSet::new();
    touched.extend(wal.wal_upserted.keys().copied());
    touched.extend(wal.wal_removed.iter().copied());
    touched.extend(wal.wal_rc_deltas.keys().copied());
    touched.extend(reap_dec.keys().copied());
    if touched.len() > MAX_FAST_REAP_TOUCHED {
        return Ok(None);
    }
    let mut live_extents = hdr.extent_count as i64;
    let mut live_bytes = hdr.live_extent_bytes as i64;
    for eid in touched {
        if eid < wal.rc_dec_uncertain_below_eid {
            return Ok(None);
        }
        let disk_rec = if eid < init_eid {
            bsearch_extent_record_on_disk(file, sb, &hdr, eid)?
        } else {
            None
        };
        let was_live = disk_rec.is_some();
        let Some((rc_lb, is_exact, cur_plen)) = resolve_live_refcount_bound(file, sb, &hdr, eid, &wal)? else {
            return Ok(None);
        };
        let dec = reap_dec.get(&eid).copied().unwrap_or(0);
        let post_lb = rc_lb.saturating_sub(dec);
        if post_lb == 0 && !is_exact {
            return Ok(None);
        }
        if was_live && post_lb == 0 {
            live_extents -= 1;
            live_bytes -= disk_rec.unwrap().payload_len as i64;
        } else if !was_live && post_lb > 0 {
            live_extents += 1;
            live_bytes += cur_plen as i64;
        }
    }
    let mut next_audit = state.next_audit_seq;
    let mut payloads = Vec::with_capacity(to_reap.len());
    for name in &to_reap {
        let audit = AuditEvent {
            seq: next_audit,
            ts_ms: now,
            branch: name.clone(),
            agent_id: None,
            op: AuditOp::LeaseExpiredReap,
            path: None,
            old_hash: None,
            new_hash: None,
            detail: format!("auto-reaped expired branch '{name}'"),
        };
        next_audit = next_audit.saturating_add(1);
        payloads.push(encode_wal_mutation(&WalMutation::DeleteBranch {
            name: name.clone(),
            audit: Some(audit),
        })?);
    }
    if !commit_raw_wal_payloads(
        file, sb, wal.valid_end_offset, wal.max_tx.saturating_add(1), wal.last_seq.saturating_add(1), &payloads,
    )? {
        return Ok(None);
    }
    Ok(Some(LeaseReapReport {
        reaped_branches: to_reap,
        skipped_pinned,
        gc: GcReclaimStats {
            reclaimed_extents: 0,
            reclaimed_bytes: 0,
            live_extents: live_extents.max(0) as u64,
            live_bytes: live_bytes.max(0) as u64,
        },
    }))
}

pub fn try_fast_reap_expired_branches_v2(
    path: &Path,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<LeaseReapReport>> {
    if let Some(rep) = try_fast_reap_expired_branches(path, now_override_ms)? {
        return Ok(Some(rep));
    }
    let (file, sb) = open_storage_rw_header(path)?;
    try_fast_reap_dirty_overlay_branches(&file, &sb, now_override_ms)
}
