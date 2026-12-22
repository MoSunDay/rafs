use crate::extent_cache::{new_extent_cache, DEFAULT_CACHE_BUDGET_BYTES};
use crate::container::{read_exact_at, write_superblock_slot, StorageState};
use crate::extent_store::{read_checkpoint_blob, write_checkpoint_blob};
use crate::wal::{scan_wal_records, WalRecord};
use rafs_core::{
    select_latest_superblock, CommitSeq, RafsResult, Superblock, BLOCK_SIZE, SUPERBLOCK_A_OFFSET,
    SUPERBLOCK_B_OFFSET,
};
use serde::{Deserialize, Serialize};
use ahash::AHashMap;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub active_slot: u8,
    pub recovered_generation: u64,
    pub wal_epoch: u64,
    pub checkpoint_commit_seq: CommitSeq,
    pub replayed_wal_frames: usize,
    pub final_commit_seq: CommitSeq,
    pub bad_tail_detected: bool,
    pub bad_tail_reason: Option<String>,
    pub degraded_ro: bool,
}

pub fn recover_storage(
    path: &Path,
) -> RafsResult<(StorageState, Option<Vec<u8>>, Vec<WalRecord>, RecoveryReport)> {
    recover_storage_with_mode(path, true)
}

pub fn recover_storage_readonly(
    path: &Path,
) -> RafsResult<(StorageState, Option<Vec<u8>>, Vec<WalRecord>, RecoveryReport)> {
    recover_storage_with_mode(path, false)
}

fn recover_storage_with_mode(
    path: &Path,
    writable: bool,
) -> RafsResult<(StorageState, Option<Vec<u8>>, Vec<WalRecord>, RecoveryReport)> {
    let file = OpenOptions::new().read(true).write(writable).open(path)?;
    let mut slot_a = [0u8; BLOCK_SIZE];
    let mut slot_b = [0u8; BLOCK_SIZE];
    read_exact_at(&file, SUPERBLOCK_A_OFFSET, &mut slot_a)?;
    read_exact_at(&file, SUPERBLOCK_B_OFFSET, &mut slot_b)?;

    let (mut sb, active_slot) = select_latest_superblock(&slot_a, &slot_b)?;
    let ckpt_seq = sb.commit_seq;
    let scan = scan_wal_records(&file, &sb)?;

    let final_seq = scan
        .records
        .last()
        .map(|r| r.commit_seq)
        .unwrap_or(sb.commit_seq);
    let next_tx = scan
        .records
        .last()
        .map(|r| r.tx_id.saturating_add(1))
        .unwrap_or(1);

    sb.commit_seq = final_seq;
    if scan.bad_tail_detected {
        sb.wal_fenced = true;
    }

    let store = StorageState {
        file: Arc::new(file),
        path: path.to_path_buf(),
        wal_cursor: scan.valid_end_offset,
        active_slot,
        superblock: sb.clone(),
        extents: AHashMap::new(),
        live_extent_bytes: 0,
        dedup_index: AHashMap::new(),
        dedup_dups: AHashMap::new(),
        free_slots: Vec::new(),
        free_index: crate::free_index::FreeSlotIndex::default(),
        next_extent_id: 1,
        next_tx_id: next_tx,
        dedup_hits: 0,
        dedup_saved_bytes: 0,
        prev_checkpoint_slot: None,
        tracking_delta: false,
            unwalled_extent_writes: false,
        dirty_extents: Vec::new(),
        removed_extents: Vec::new(),
        free_slots_dirty: false,
        extents_dirty_since_sync: false,
        cache: new_extent_cache(DEFAULT_CACHE_BUDGET_BYTES),
    };

    let checkpoint_blob = read_checkpoint_blob(&store)?;
    let report = RecoveryReport {
        active_slot,
        recovered_generation: sb.generation,
        wal_epoch: sb.wal_epoch,
        checkpoint_commit_seq: ckpt_seq,
        replayed_wal_frames: scan.records.len(),
        final_commit_seq: final_seq,
        bad_tail_detected: scan.bad_tail_detected,
        bad_tail_reason: scan.bad_tail_reason,
        degraded_ro: sb.degraded_ro,
    };
    Ok((store, checkpoint_blob, scan.records, report))
}

pub fn seal_recovered_tail(store: &mut StorageState, checkpoint_payload: &[u8]) -> RafsResult<u64> {
    let gen = write_checkpoint_blob(store, checkpoint_payload, true)?;
    let other_slot = 1 - store.active_slot;
    write_superblock_slot(&store.file, other_slot, &store.superblock)?;
    Ok(gen)
}

pub fn probe_storage_readonly_header(
    path: &Path,
) -> RafsResult<(Arc<std::fs::File>, Superblock, RecoveryReport, bool)> {
    let file = OpenOptions::new().read(true).write(false).open(path)?;
    let mut slot_a = [0u8; BLOCK_SIZE];
    let mut slot_b = [0u8; BLOCK_SIZE];
    read_exact_at(&file, SUPERBLOCK_A_OFFSET, &mut slot_a)?;
    read_exact_at(&file, SUPERBLOCK_B_OFFSET, &mut slot_b)?;

    let (sb, active_slot) = select_latest_superblock(&slot_a, &slot_b)?;
    let mut has_clean_empty_wal = !sb.wal_fenced && sb.checkpoint_len >= 53;
    if has_clean_empty_wal {
        if sb.wal_region_size >= 4 {
            let mut magic_probe = [0u8; 4];
            read_exact_at(&file, sb.wal_region_offset, &mut magic_probe)?;
            if magic_probe != [0u8; 4] {
                has_clean_empty_wal = false;
            }
        } else {
            has_clean_empty_wal = false;
        }
    }
    let report = RecoveryReport {
        active_slot,
        recovered_generation: sb.generation,
        wal_epoch: sb.wal_epoch,
        checkpoint_commit_seq: sb.commit_seq,
        replayed_wal_frames: 0,
        final_commit_seq: sb.commit_seq,
        bad_tail_detected: false,
        bad_tail_reason: None,
        degraded_ro: sb.degraded_ro,
    };
    Ok((Arc::new(file), sb, report, has_clean_empty_wal))
}

pub fn open_storage_rw_header(path: &Path) -> RafsResult<(std::fs::File, Superblock)> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut slot_a = [0u8; BLOCK_SIZE];
    let mut slot_b = [0u8; BLOCK_SIZE];
    read_exact_at(&file, SUPERBLOCK_A_OFFSET, &mut slot_a)?;
    read_exact_at(&file, SUPERBLOCK_B_OFFSET, &mut slot_b)?;
    let (sb, _) = select_latest_superblock(&slot_a, &slot_b)?;
    Ok((file, sb))
}
