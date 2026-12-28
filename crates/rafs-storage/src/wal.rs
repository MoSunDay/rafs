use crate::container::{read_exact_at, sync_container, write_all_at, StorageState};
use rafs_core::{
    compute_crc32c, decode_wal_header, encode_wal_header, CommitSeq, RafsError, RafsResult,
    Superblock, WalFrameHeader, BLOCK_SIZE, WAL_HEADER_SIZE,
};
use std::fs::File;

pub const WAL_FLAG_COMMIT: u32 = 1 << 0;
pub const WAL_COMMIT_TRAILER: u32 = 0xC0DE_5AFE;
pub const WAL_TRAILER_SIZE: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecord {
    pub wal_epoch: u64,
    pub tx_id: u64,
    pub commit_seq: CommitSeq,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalScanResult {
    pub records: Vec<WalRecord>,
    pub valid_end_offset: u64,
    pub bad_tail_detected: bool,
    pub bad_tail_offset: Option<u64>,
    pub bad_tail_reason: Option<String>,
}

pub fn reset_wal_region(file: &File, sb: &Superblock) -> RafsResult<()> {
    let zero = [0u8; BLOCK_SIZE];
    write_all_at(file, sb.wal_region_offset, &zero)?;
    sync_container(file)
}

pub fn append_wal_record(store: &mut StorageState, payload: &[u8]) -> RafsResult<CommitSeq> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is degraded_ro; WAL append rejected".into(),
        ));
    }
    if store.superblock.wal_fenced {
        return Err(RafsError::WalFence(
            "cannot append while global WAL fence is active".into(),
        ));
    }
    if payload.len() > u32::MAX as usize {
        return Err(RafsError::InvalidArgument("WAL payload too large".into()));
    }
    let frame_size = WAL_HEADER_SIZE as u64 + payload.len() as u64 + WAL_TRAILER_SIZE as u64;
    let wal_end = store.superblock.wal_region_offset + store.superblock.wal_region_size;
    if store.wal_cursor + frame_size + 4 > wal_end {
        return Err(RafsError::NoSpace("wal_region_full_requires_checkpoint".into()));
    }

    if store.extents_dirty_since_sync {
        sync_container(&store.file)?;
        store.extents_dirty_since_sync = false;
    }

    let next_seq = store.superblock.commit_seq.saturating_add(1);
    let tx_id = store.next_tx_id;
    store.next_tx_id = store.next_tx_id.saturating_add(1);

    let hdr = WalFrameHeader {
        wal_epoch: store.superblock.wal_epoch,
        tx_id,
        commit_seq: next_seq,
        payload_len: payload.len() as u32,
        payload_crc32c: compute_crc32c(payload),
        flags: WAL_FLAG_COMMIT,
    };
    let mut frame = Vec::with_capacity(frame_size as usize + 4);
    frame.extend_from_slice(&encode_wal_header(&hdr));
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&WAL_COMMIT_TRAILER.to_le_bytes());
    frame.extend_from_slice(&[0u8; 4]);

    write_all_at(&store.file, store.wal_cursor, &frame)?;
    sync_container(&store.file)?;

    store.wal_cursor += frame_size;
    store.superblock.commit_seq = next_seq;
    Ok(next_seq)
}

pub fn append_wal_record_raw(
    file: &File,
    sb: &Superblock,
    wal_cursor: u64,
    tx_id: u64,
    commit_seq: CommitSeq,
    payload: &[u8],
) -> RafsResult<Option<u64>> {
    if sb.degraded_ro || sb.wal_fenced || payload.len() > u32::MAX as usize {
        return Ok(None);
    }
    let frame_size = WAL_HEADER_SIZE as u64 + payload.len() as u64 + WAL_TRAILER_SIZE as u64;
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal_cursor.saturating_add(frame_size).saturating_add(4) > wal_end {
        return Ok(None);
    }
    let hdr = WalFrameHeader {
        wal_epoch: sb.wal_epoch,
        tx_id,
        commit_seq,
        payload_len: payload.len() as u32,
        payload_crc32c: compute_crc32c(payload),
        flags: WAL_FLAG_COMMIT,
    };
    let mut frame = Vec::with_capacity(frame_size as usize + 4);
    frame.extend_from_slice(&encode_wal_header(&hdr));
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&WAL_COMMIT_TRAILER.to_le_bytes());
    frame.extend_from_slice(&[0u8; 4]);
    write_all_at(file, wal_cursor, &frame)?;
    sync_container(file)?;
    Ok(Some(wal_cursor + frame_size))
}

pub fn scan_wal_records(file: &File, sb: &Superblock) -> RafsResult<WalScanResult> {
    const SCAN_WIN: usize = 64 * 1024;
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    let mut cursor = sb.wal_region_offset;
    let mut expected_seq = sb.commit_seq.saturating_add(1);
    let mut records = Vec::new();
    let mut win: Vec<u8> = Vec::new();
    let mut win_base: u64 = 0;

    while cursor + WAL_HEADER_SIZE as u64 <= wal_end {
        if cursor < win_base || cursor + WAL_HEADER_SIZE as u64 > win_base + win.len() as u64 {
            let to_read = (wal_end - cursor).min(SCAN_WIN as u64) as usize;
            win.resize(to_read, 0);
            read_exact_at(file, cursor, &mut win)?;
            win_base = cursor;
        }
        let rel = (cursor - win_base) as usize;
        if win[rel..rel + 4] == [0u8; 4] {
            break;
        }
        let hdr = match decode_wal_header(win[rel..rel + WAL_HEADER_SIZE].try_into().unwrap()) {
            Ok(h) => h,
            Err(e) => {
                return Ok(WalScanResult {
                    records,
                    valid_end_offset: cursor,
                    bad_tail_detected: true,
                    bad_tail_offset: Some(cursor),
                    bad_tail_reason: Some(format!("corrupt wal header: {e}")),
                });
            }
        };
        if hdr.wal_epoch != sb.wal_epoch {
            break;
        }
        let frame_size = WAL_HEADER_SIZE as u64 + hdr.payload_len as u64 + WAL_TRAILER_SIZE as u64;
        if cursor + frame_size > wal_end {
            return Ok(WalScanResult {
                records,
                valid_end_offset: cursor,
                bad_tail_detected: true,
                bad_tail_offset: Some(cursor),
                bad_tail_reason: Some("wal frame exceeds wal region".into()),
            });
        }
        let (payload, trailer) = if cursor + frame_size <= win_base + win.len() as u64 {
            let p_start = rel + WAL_HEADER_SIZE;
            let p_end = p_start + hdr.payload_len as usize;
            let tr = u32::from_le_bytes(win[p_end..p_end + WAL_TRAILER_SIZE].try_into().unwrap());
            (win[p_start..p_end].to_vec(), tr)
        } else if frame_size <= SCAN_WIN as u64 {
            let to_read = (wal_end - cursor).min(SCAN_WIN as u64) as usize;
            win.resize(to_read, 0);
            read_exact_at(file, cursor, &mut win)?;
            win_base = cursor;
            let p_start = WAL_HEADER_SIZE;
            let p_end = p_start + hdr.payload_len as usize;
            let tr = u32::from_le_bytes(win[p_end..p_end + WAL_TRAILER_SIZE].try_into().unwrap());
            (win[p_start..p_end].to_vec(), tr)
        } else {
            let mut body = vec![0u8; hdr.payload_len as usize + WAL_TRAILER_SIZE];
            read_exact_at(file, cursor + WAL_HEADER_SIZE as u64, &mut body)?;
            let tr = u32::from_le_bytes(body[hdr.payload_len as usize..].try_into().unwrap());
            body.truncate(hdr.payload_len as usize);
            (body, tr)
        };
        let actual_crc = compute_crc32c(&payload);
        if trailer != WAL_COMMIT_TRAILER
            || actual_crc != hdr.payload_crc32c
            || (hdr.flags & WAL_FLAG_COMMIT) == 0
            || hdr.commit_seq != expected_seq
        {
            return Ok(WalScanResult {
                records,
                valid_end_offset: cursor,
                bad_tail_detected: true,
                bad_tail_offset: Some(cursor),
                bad_tail_reason: Some(format!(
                    "invalid wal frame at offset={cursor} (seq={} expected={} trailer={trailer:#x})",
                    hdr.commit_seq, expected_seq
                )),
            });
        }

        records.push(WalRecord {
            wal_epoch: hdr.wal_epoch,
            tx_id: hdr.tx_id,
            commit_seq: hdr.commit_seq,
            payload,
        });
        cursor += frame_size;
        expected_seq = expected_seq.saturating_add(1);
    }

    Ok(WalScanResult {
        records,
        valid_end_offset: cursor,
        bad_tail_detected: false,
        bad_tail_offset: None,
        bad_tail_reason: None,
    })
}

#[derive(Debug, Clone)]
pub struct PreparedWalFrame {
    pub wal_offset: u64,
    pub commit_seq: CommitSeq,
    pub has_dirty_extents: bool,
    pub bytes: Vec<u8>,
}

pub fn prepare_wal_frame(store: &mut StorageState, payload: &[u8]) -> RafsResult<PreparedWalFrame> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is degraded_ro; WAL append rejected".into(),
        ));
    }
    if store.superblock.wal_fenced {
        return Err(RafsError::WalFence(
            "cannot append while global WAL fence is active".into(),
        ));
    }
    if payload.len() > u32::MAX as usize {
        return Err(RafsError::InvalidArgument("WAL payload too large".into()));
    }
    let frame_size = WAL_HEADER_SIZE as u64 + payload.len() as u64 + WAL_TRAILER_SIZE as u64;
    let wal_end = store.superblock.wal_region_offset + store.superblock.wal_region_size;
    if store.wal_cursor + frame_size + 4 > wal_end {
        return Err(RafsError::NoSpace("wal_region_full_requires_checkpoint".into()));
    }

    let has_dirty_extents = store.extents_dirty_since_sync;
    store.extents_dirty_since_sync = false;

    let wal_offset = store.wal_cursor;
    let next_seq = store.superblock.commit_seq.saturating_add(1);
    let tx_id = store.next_tx_id;
    store.next_tx_id = store.next_tx_id.saturating_add(1);

    let hdr = WalFrameHeader {
        wal_epoch: store.superblock.wal_epoch,
        tx_id,
        commit_seq: next_seq,
        payload_len: payload.len() as u32,
        payload_crc32c: compute_crc32c(payload),
        flags: WAL_FLAG_COMMIT,
    };
    let mut bytes = Vec::with_capacity(frame_size as usize);
    bytes.extend_from_slice(&encode_wal_header(&hdr));
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(&WAL_COMMIT_TRAILER.to_le_bytes());

    store.wal_cursor += frame_size;
    store.superblock.commit_seq = next_seq;
    Ok(PreparedWalFrame {
        wal_offset,
        commit_seq: next_seq,
        has_dirty_extents,
        bytes,
    })
}
