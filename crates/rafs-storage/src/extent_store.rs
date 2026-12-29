use crate::container::{
    align_up, dedup_index_insert, read_exact_at, set_free_slots, sync_container,
    sync_free_slots_vec, write_all_at, write_superblock_slot, ExtentRecord, FreeSlot,
    StorageCatalog, StorageState,
};
use crate::extent_cache::{cache_clear, cache_get, cache_put};
use crate::free_index::{free_index_alloc, free_index_insert, free_index_len, free_index_to_vec};
use crate::wal::reset_wal_region;
use ahash::AHashMap;
use rafs_core::{
    compute_crc32c, compute_sha256, decode_extent_header, encode_extent_header, hash_to_hex,
    ExtentHeader, ExtentId, Hash32, RafsError, RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

pub const EXTENT_ALIGN: u64 = 64;
const BATCH_FLUSH_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PrehashedBlock {
    pub data: Vec<u8>,
    pub sha: Hash32,
    pub sha_hex: String,
    pub crc: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct PrehashedSlice<'a> {
    pub data: &'a [u8],
    pub sha: Hash32,
    pub sha_hex: &'a str,
    pub crc: u32,
}

pub fn allocate_data_space(store: &mut StorageState, needed: u64) -> (u64, u64) {
    let aligned = align_up(needed, EXTENT_ALIGN);
    if let Some((off, alloc_len)) = free_index_alloc(&mut store.free_index, aligned, EXTENT_ALIGN * 2) {
        store.free_slots_dirty = true;
        if free_index_len(&store.free_index) <= 32 {
            sync_free_slots_vec(store);
        }
        return (off, alloc_len);
    }
    let off = align_up(store.superblock.next_write_offset, EXTENT_ALIGN);
    store.superblock.next_write_offset = off + aligned;
    (off, aligned)
}

pub fn put_extent(
    store: &mut StorageState,
    data: &[u8],
    enable_dedup: bool,
) -> RafsResult<(ExtentId, bool)> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is latched degraded_ro; writes disabled".into(),
        ));
    }
    if data.len() > u32::MAX as usize {
        return Err(RafsError::InvalidArgument("extent payload too large".into()));
    }
    let sha = compute_sha256(data);
    let sha_hex = hash_to_hex(&sha);
    if enable_dedup {
        if let Some(&existing_id) = store.dedup_index.get(&sha_hex) {
            if let Some(rec) = store.extents.get_mut(&existing_id) {
                if rec.refcount > 0 && rec.payload_len as usize == data.len() {
                    rec.refcount = rec.refcount.saturating_add(1);
                    store.dedup_hits = store.dedup_hits.saturating_add(1);
                    store.dedup_saved_bytes =
                        store.dedup_saved_bytes.saturating_add(data.len() as u64);
                    if store.tracking_delta { store.dirty_extents.push(existing_id); }
                    return Ok((existing_id, true));
                }
            }
        }
    }

    let id = store.next_extent_id;
    store.next_extent_id = store.next_extent_id.saturating_add(1);
    let crc = compute_crc32c(data);
    let hdr = ExtentHeader {
        extent_id: id,
        payload_len: data.len() as u32,
        crc32c: crc,
        sha256: sha,
        flags: 0,
    };
    let hdr_bytes = encode_extent_header(&hdr);
    let total_needed = EXTENT_HEADER_SIZE + data.len();
    let (offset, alloc_len) = allocate_data_space(store, total_needed as u64);

    if data.len() <= BLOCK_SIZE {
        let mut stack_buf = [0u8; EXTENT_HEADER_SIZE + BLOCK_SIZE];
        stack_buf[..EXTENT_HEADER_SIZE].copy_from_slice(&hdr_bytes);
        stack_buf[EXTENT_HEADER_SIZE..total_needed].copy_from_slice(data);
        write_all_at(&store.file, offset, &stack_buf[..total_needed])?;
    } else {
        let mut combined = Vec::with_capacity(total_needed);
        combined.extend_from_slice(&hdr_bytes);
        combined.extend_from_slice(data);
        write_all_at(&store.file, offset, &combined)?;
    }

    let rec = ExtentRecord {
        id,
        offset,
        alloc_len,
        payload_len: data.len() as u32,
        crc32c: crc,
        sha256_hex: sha_hex.clone(),
        refcount: 1,
    };
    store.live_extent_bytes = store.live_extent_bytes.saturating_add(rec.payload_len as u64);
    store.extents.insert(id, rec);
    dedup_index_insert(store, sha_hex, id);
    if store.tracking_delta { store.dirty_extents.push(id); } else { store.unwalled_extent_writes = true; }
    store.extents_dirty_since_sync = true;
    Ok((id, false))
}


pub fn put_extent_prehashed(
    store: &mut StorageState,
    data: &[u8],
    sha: Hash32,
    sha_hex: String,
    crc: u32,
    enable_dedup: bool,
) -> RafsResult<(ExtentId, bool)> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is latched degraded_ro; writes disabled".into(),
        ));
    }
    if enable_dedup {
        if let Some(&existing_id) = store.dedup_index.get(&sha_hex) {
            if let Some(rec) = store.extents.get_mut(&existing_id) {
                if rec.refcount > 0 && rec.payload_len as usize == data.len() {
                    rec.refcount = rec.refcount.saturating_add(1);
                    store.dedup_hits = store.dedup_hits.saturating_add(1);
                    store.dedup_saved_bytes =
                        store.dedup_saved_bytes.saturating_add(data.len() as u64);
                    if store.tracking_delta { store.dirty_extents.push(existing_id); }
                    return Ok((existing_id, true));
                }
            }
        }
    }
    let id = store.next_extent_id;
    store.next_extent_id = store.next_extent_id.saturating_add(1);
    let hdr = ExtentHeader {
        extent_id: id,
        payload_len: data.len() as u32,
        crc32c: crc,
        sha256: sha,
        flags: 0,
    };
    let hdr_bytes = encode_extent_header(&hdr);
    let total_needed = EXTENT_HEADER_SIZE + data.len();
    let (offset, alloc_len) = allocate_data_space(store, total_needed as u64);
    if data.len() <= BLOCK_SIZE {
        let mut stack_buf = [0u8; EXTENT_HEADER_SIZE + BLOCK_SIZE];
        stack_buf[..EXTENT_HEADER_SIZE].copy_from_slice(&hdr_bytes);
        stack_buf[EXTENT_HEADER_SIZE..total_needed].copy_from_slice(data);
        write_all_at(&store.file, offset, &stack_buf[..total_needed])?;
    } else {
        let mut combined = Vec::with_capacity(total_needed);
        combined.extend_from_slice(&hdr_bytes);
        combined.extend_from_slice(data);
        write_all_at(&store.file, offset, &combined)?;
    }
    let rec = ExtentRecord {
        id,
        offset,
        alloc_len,
        payload_len: data.len() as u32,
        crc32c: crc,
        sha256_hex: sha_hex.clone(),
        refcount: 1,
    };
    store.live_extent_bytes = store.live_extent_bytes.saturating_add(rec.payload_len as u64);
    store.extents.insert(id, rec);
    dedup_index_insert(store, sha_hex, id);
    if store.tracking_delta { store.dirty_extents.push(id); } else { store.unwalled_extent_writes = true; }
    store.extents_dirty_since_sync = true;
    Ok((id, false))
}

pub fn put_extents_batch_prehashed(
    store: &mut StorageState,
    blocks: &[PrehashedBlock],
    enable_dedup: bool,
) -> RafsResult<Vec<(ExtentId, bool)>> {
    let slices: Vec<PrehashedSlice<'_>> = blocks
        .iter()
        .map(|b| PrehashedSlice {
            data: &b.data,
            sha: b.sha,
            sha_hex: &b.sha_hex,
            crc: b.crc,
        })
        .collect();
    put_extents_batch_prehashed_slices(store, &slices, enable_dedup)
}

pub fn put_extents_batch_prehashed_slices(
    store: &mut StorageState,
    blocks: &[PrehashedSlice<'_>],
    enable_dedup: bool,
) -> RafsResult<Vec<(ExtentId, bool)>> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is latched degraded_ro; writes disabled".into(),
        ));
    }
    let mut results = Vec::with_capacity(blocks.len());
    let mut batch_off: Option<u64> = None;
    let mut batch_buf: Vec<u8> = Vec::new();

    for blk in blocks {
        if enable_dedup {
            if let Some(&existing_id) = store.dedup_index.get(blk.sha_hex) {
                if let Some(rec) = store.extents.get_mut(&existing_id) {
                    if rec.refcount > 0 && rec.payload_len as usize == blk.data.len() {
                        rec.refcount = rec.refcount.saturating_add(1);
                        store.dedup_hits = store.dedup_hits.saturating_add(1);
                        store.dedup_saved_bytes =
                            store.dedup_saved_bytes.saturating_add(blk.data.len() as u64);
                        if store.tracking_delta { store.dirty_extents.push(existing_id); }
                        results.push((existing_id, true));
                        continue;
                    }
                }
            }
        }
        let id = store.next_extent_id;
        store.next_extent_id = store.next_extent_id.saturating_add(1);
        let hdr = ExtentHeader {
            extent_id: id,
            payload_len: blk.data.len() as u32,
            crc32c: blk.crc,
            sha256: blk.sha,
            flags: 0,
        };
        let hdr_bytes = encode_extent_header(&hdr);
        let total_needed = EXTENT_HEADER_SIZE + blk.data.len();
        let (offset, alloc_len) = allocate_data_space(store, total_needed as u64);

        let is_contiguous = batch_off
            .map(|start| start + batch_buf.len() as u64 == offset)
            .unwrap_or(false);
        if !is_contiguous || batch_buf.len() + alloc_len as usize > BATCH_FLUSH_BYTES {
            if let Some(start) = batch_off.take() {
                if !batch_buf.is_empty() {
                    write_all_at(&store.file, start, &batch_buf)?;
                    batch_buf.clear();
                }
            }
            batch_off = Some(offset);
        }
        batch_buf.extend_from_slice(&hdr_bytes);
        batch_buf.extend_from_slice(&blk.data);
        let pad = (alloc_len as usize).saturating_sub(total_needed);
        if pad > 0 {
            batch_buf.resize(batch_buf.len() + pad, 0);
        }

        let rec = ExtentRecord {
            id,
            offset,
            alloc_len,
            payload_len: blk.data.len() as u32,
            crc32c: blk.crc,
            sha256_hex: blk.sha_hex.to_string(),
            refcount: 1,
        };
        store.live_extent_bytes = store.live_extent_bytes.saturating_add(rec.payload_len as u64);
    store.extents.insert(id, rec);
        dedup_index_insert(store, blk.sha_hex.to_string(), id);
        if store.tracking_delta { store.dirty_extents.push(id); } else { store.unwalled_extent_writes = true; }
        store.extents_dirty_since_sync = true;
        results.push((id, false));
    }

    if let Some(start) = batch_off {
        if !batch_buf.is_empty() {
            write_all_at(&store.file, start, &batch_buf)?;
        }
    }
    Ok(results)
}

#[derive(Debug, Clone, Copy)]
pub struct ExtentReadMeta {
    pub id: ExtentId,
    pub offset: u64,
    pub alloc_len: u64,
    pub payload_len: u32,
    pub crc32c: u32,
}

impl From<&ExtentRecord> for ExtentReadMeta {
    #[inline]
    fn from(r: &ExtentRecord) -> Self {
        Self { id: r.id, offset: r.offset, alloc_len: r.alloc_len, payload_len: r.payload_len, crc32c: r.crc32c }
    }
}

pub fn decode_verify_extent_slice_meta<'a>(
    raw: &'a [u8],
    meta: ExtentReadMeta,
) -> RafsResult<&'a [u8]> {
    let total = EXTENT_HEADER_SIZE + meta.payload_len as usize;
    if raw.len() < total {
        return Err(RafsError::Corruption(format!(
            "extent {} truncated buffer: got {}, need {}",
            meta.id, raw.len(), total
        )));
    }
    let hdr_arr: [u8; EXTENT_HEADER_SIZE] = raw[..EXTENT_HEADER_SIZE].try_into().unwrap();
    let hdr = decode_extent_header(&hdr_arr)?;
    if hdr.extent_id != meta.id || hdr.payload_len != meta.payload_len {
        return Err(RafsError::Corruption(format!(
            "extent {} header metadata mismatch (hdr_id={}, len={})",
            meta.id, hdr.extent_id, hdr.payload_len
        )));
    }
    let payload = &raw[EXTENT_HEADER_SIZE..total];
    let actual_crc = compute_crc32c(payload);
    if actual_crc != hdr.crc32c || actual_crc != meta.crc32c {
        return Err(RafsError::Corruption(format!(
            "extent {} crc32c mismatch: expected={:#x} actual={:#x}",
            meta.id, meta.crc32c, actual_crc
        )));
    }
    Ok(payload)
}

pub fn decode_verify_extent_slice_crc<'a>(
    raw: &'a [u8],
    rec: &ExtentRecord,
) -> RafsResult<&'a [u8]> {
    decode_verify_extent_slice_meta(raw, ExtentReadMeta::from(rec))
}

fn sha256_matches_hex(hash: &[u8; 32], expected_hex: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let eb = expected_hex.as_bytes();
    if eb.len() != 64 {
        return false;
    }
    for (i, &b) in hash.iter().enumerate() {
        if eb[i * 2] != HEX[(b >> 4) as usize] || eb[i * 2 + 1] != HEX[(b & 0x0f) as usize] {
            return false;
        }
    }
    true
}

pub fn decode_verify_extent_slice_full<'a>(
    raw: &'a [u8],
    rec: &ExtentRecord,
) -> RafsResult<&'a [u8]> {
    let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
    if raw.len() < total {
        return Err(RafsError::Corruption(format!(
            "extent {} truncated read: need={} got={}",
            rec.id, total, raw.len()
        )));
    }
    let hdr_arr: [u8; EXTENT_HEADER_SIZE] = raw[..EXTENT_HEADER_SIZE].try_into().unwrap();
    let hdr = decode_extent_header(&hdr_arr)?;
    if hdr.extent_id != rec.id || hdr.payload_len != rec.payload_len {
        return Err(RafsError::Corruption(format!(
            "extent {} header metadata mismatch (hdr_id={}, len={})",
            rec.id, hdr.extent_id, hdr.payload_len
        )));
    }
    let payload = &raw[EXTENT_HEADER_SIZE..total];
    let actual_crc = compute_crc32c(payload);
    if actual_crc != hdr.crc32c || actual_crc != rec.crc32c {
        return Err(RafsError::Corruption(format!(
            "extent {} crc32c mismatch: expected={:#x} actual={:#x}",
            rec.id, rec.crc32c, actual_crc
        )));
    }
    let actual_sha = compute_sha256(payload);
    if actual_sha != hdr.sha256 || !sha256_matches_hex(&actual_sha, &rec.sha256_hex) {
        return Err(RafsError::Corruption(format!(
            "extent {} sha256 mismatch: expected={} actual={}",
            rec.id, rec.sha256_hex, hash_to_hex(&actual_sha)
        )));
    }
    Ok(payload)
}

pub fn read_extent_raw_verified_crc(file: &File, rec: &ExtentRecord) -> RafsResult<Vec<u8>> {
    let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
    let mut combined = vec![0u8; total];
    read_exact_at(file, rec.offset, &mut combined)?;
    let hdr_arr: [u8; EXTENT_HEADER_SIZE] = combined[..EXTENT_HEADER_SIZE].try_into().unwrap();
    let hdr = decode_extent_header(&hdr_arr)?;
    if hdr.extent_id != rec.id || hdr.payload_len != rec.payload_len {
        return Err(RafsError::Corruption(format!(
            "extent {} header metadata mismatch (hdr_id={}, len={})",
            rec.id, hdr.extent_id, hdr.payload_len
        )));
    }
    let payload = combined.split_off(EXTENT_HEADER_SIZE);
    let actual_crc = compute_crc32c(&payload);
    if actual_crc != hdr.crc32c || actual_crc != rec.crc32c {
        return Err(RafsError::Corruption(format!(
            "extent {} crc32c mismatch: expected={:#x} actual={:#x}",
            rec.id, rec.crc32c, actual_crc
        )));
    }
    Ok(payload)
}

pub fn read_extent_raw_verified_full(file: &File, rec: &ExtentRecord) -> RafsResult<Vec<u8>> {
    let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
    let mut combined = vec![0u8; total];
    read_exact_at(file, rec.offset, &mut combined)?;
    let hdr_arr: [u8; EXTENT_HEADER_SIZE] = combined[..EXTENT_HEADER_SIZE].try_into().unwrap();
    let hdr = decode_extent_header(&hdr_arr)?;
    if hdr.extent_id != rec.id || hdr.payload_len != rec.payload_len {
        return Err(RafsError::Corruption(format!(
            "extent {} header metadata mismatch (hdr_id={}, len={})",
            rec.id, hdr.extent_id, hdr.payload_len
        )));
    }
    let payload = combined.split_off(EXTENT_HEADER_SIZE);
    let actual_crc = compute_crc32c(&payload);
    if actual_crc != hdr.crc32c || actual_crc != rec.crc32c {
        return Err(RafsError::Corruption(format!(
            "extent {} crc32c mismatch: expected={:#x} actual={:#x}",
            rec.id, rec.crc32c, actual_crc
        )));
    }
    let actual_sha = compute_sha256(&payload);
    let actual_hex = hash_to_hex(&actual_sha);
    if actual_sha != hdr.sha256 || actual_hex != rec.sha256_hex {
        return Err(RafsError::Corruption(format!(
            "extent {} sha256 mismatch: expected={} actual={}",
            rec.id, rec.sha256_hex, actual_hex
        )));
    }
    Ok(payload)
}



pub fn read_extent_into_buf_verified_full(
    file: &File,
    rec: &ExtentRecord,
    dst: &mut [u8],
) -> RafsResult<()> {
    let plen = rec.payload_len as usize;
    if dst.len() != plen {
        return Err(RafsError::InvalidArgument("extent dst slice length mismatch".into()));
    }
    let total = EXTENT_HEADER_SIZE + plen;
    if total <= EXTENT_HEADER_SIZE + BLOCK_SIZE {
        let mut stack_buf = [0u8; EXTENT_HEADER_SIZE + BLOCK_SIZE];
        let slice = &mut stack_buf[..total];
        read_exact_at(file, rec.offset, slice)?;
        let hdr_arr: [u8; EXTENT_HEADER_SIZE] = slice[..EXTENT_HEADER_SIZE].try_into().unwrap();
        let hdr = decode_extent_header(&hdr_arr)?;
        if hdr.extent_id != rec.id || hdr.payload_len != rec.payload_len {
            return Err(RafsError::Corruption(format!("extent {} header mismatch", rec.id)));
        }
        let payload = &slice[EXTENT_HEADER_SIZE..];
        let actual_crc = compute_crc32c(payload);
        if actual_crc != hdr.crc32c || actual_crc != rec.crc32c {
            return Err(RafsError::Corruption(format!("extent {} crc32c mismatch", rec.id)));
        }
        let actual_sha = compute_sha256(payload);
        if actual_sha != hdr.sha256 || hash_to_hex(&actual_sha) != rec.sha256_hex {
            return Err(RafsError::Corruption(format!("extent {} sha256 mismatch", rec.id)));
        }
        dst.copy_from_slice(payload);
        return Ok(());
    }
    let data = read_extent_raw_verified_full(file, rec)?;
    dst.copy_from_slice(&data);
    Ok(())
}

pub fn verify_extent_raw_full(file: &File, rec: &ExtentRecord) -> RafsResult<()> {
    let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
    if total <= EXTENT_HEADER_SIZE + BLOCK_SIZE {
        let mut stack_buf = [0u8; EXTENT_HEADER_SIZE + BLOCK_SIZE];
        let slice = &mut stack_buf[..total];
        read_exact_at(file, rec.offset, slice)?;
        let hdr_arr: [u8; EXTENT_HEADER_SIZE] = slice[..EXTENT_HEADER_SIZE].try_into().unwrap();
        let hdr = decode_extent_header(&hdr_arr)?;
        if hdr.extent_id != rec.id || hdr.payload_len != rec.payload_len {
            return Err(RafsError::Corruption(format!(
                "extent {} header metadata mismatch (hdr_id={}, len={})",
                rec.id, hdr.extent_id, hdr.payload_len
            )));
        }
        let payload = &slice[EXTENT_HEADER_SIZE..];
        let actual_crc = compute_crc32c(payload);
        if actual_crc != hdr.crc32c || actual_crc != rec.crc32c {
            return Err(RafsError::Corruption(format!(
                "extent {} crc32c mismatch: expected={:#x} actual={:#x}",
                rec.id, rec.crc32c, actual_crc
            )));
        }
        let actual_sha = compute_sha256(payload);
        let actual_hex = hash_to_hex(&actual_sha);
        if actual_sha != hdr.sha256 || actual_hex != rec.sha256_hex {
            return Err(RafsError::Corruption(format!(
                "extent {} sha256 mismatch: expected={} actual={}",
                rec.id, rec.sha256_hex, actual_hex
            )));
        }
        return Ok(());
    }
    let _ = read_extent_raw_verified_full(file, rec)?;
    Ok(())
}

pub fn get_extent(store: &StorageState, id: ExtentId) -> RafsResult<Vec<u8>> {
    let rec = store
        .extents
        .get(&id)
        .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found")))?;
    read_extent_raw_verified_full(&store.file, rec)
}

pub fn get_extent_cached(store: &StorageState, id: ExtentId) -> RafsResult<Arc<[u8]>> {
    if let Some(hit) = cache_get(&store.cache, id) {
        return Ok(hit);
    }
    let rec = store
        .extents
        .get(&id)
        .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found")))?;
    let payload = read_extent_raw_verified_crc(&store.file, rec)?;
    let arc: Arc<[u8]> = Arc::from(payload);
    cache_put(&store.cache, id, Arc::clone(&arc));
    Ok(arc)
}

pub fn verify_extent(store: &StorageState, id: ExtentId) -> RafsResult<()> {
    let _ = get_extent(store, id)?;
    Ok(())
}

pub fn export_storage_catalog(store: &StorageState) -> StorageCatalog {
    let extents: BTreeMap<ExtentId, ExtentRecord> = store
        .extents
        .iter()
        .map(|(&id, rec)| (id, rec.clone()))
        .collect();
    StorageCatalog {
        extents,
        free_slots: free_index_to_vec(&store.free_index),
        next_extent_id: store.next_extent_id,
        dedup_hits: store.dedup_hits,
        dedup_saved_bytes: store.dedup_saved_bytes,
        prev_checkpoint_slot: store.prev_checkpoint_slot.clone(),
    }
}

pub fn restore_storage_catalog(store: &mut StorageState, catalog: StorageCatalog) {
    let mut extents = AHashMap::with_capacity(catalog.extents.len());
    let mut dedup: AHashMap<String, ExtentId> = AHashMap::with_capacity(catalog.extents.len());
    let mut dedup_dups: AHashMap<String, Vec<ExtentId>> = AHashMap::new();
    let mut high = store.superblock.next_write_offset;
    for (id, rec) in catalog.extents {
        high = high.max(rec.offset.saturating_add(rec.alloc_len));
        if rec.refcount > 0 {
            match dedup.get(&rec.sha256_hex) {
                None => {
                    dedup.insert(rec.sha256_hex.clone(), id);
                }
                Some(&existing) if existing != id => {
                    dedup_dups.entry(rec.sha256_hex.clone()).or_default().push(id);
                }
                _ => {}
            }
        }
        extents.insert(id, rec);
    }
    if store.superblock.checkpoint_len > 0 {
        let ck_end = store
            .superblock
            .checkpoint_offset
            .saturating_add(align_up(store.superblock.checkpoint_len, EXTENT_ALIGN));
        high = high.max(ck_end);
    }
    cache_clear(&store.cache);
    store.live_extent_bytes = extents.values().map(|r| r.payload_len as u64).sum();
    store.extents = extents;
    store.dedup_index = dedup;
    store.dedup_dups = dedup_dups;
    set_free_slots(store, catalog.free_slots);
    store.next_extent_id = catalog.next_extent_id.max(1);
    store.dedup_hits = catalog.dedup_hits;
    store.dedup_saved_bytes = catalog.dedup_saved_bytes;
    store.prev_checkpoint_slot = catalog.prev_checkpoint_slot;
    store.superblock.next_write_offset = high;
    store.extents_dirty_since_sync = false;
}

fn write_checkpoint_blob_at(
    store: &mut StorageState,
    payload: &[u8],
    offset: u64,
    rotate_wal: bool,
) -> RafsResult<u64> {
    let crc = compute_crc32c(payload);
    let prev_active_ckpt = if store.superblock.checkpoint_len > 0 {
        Some(FreeSlot {
            offset: store.superblock.checkpoint_offset,
            alloc_len: align_up(store.superblock.checkpoint_len, EXTENT_ALIGN),
        })
    } else {
        None
    };
    write_all_at(&store.file, offset, payload)?;
    sync_container(&store.file)?;
    store.extents_dirty_since_sync = false;

    store.superblock.checkpoint_offset = offset;
    store.superblock.checkpoint_len = payload.len() as u64;
    store.superblock.checkpoint_crc32c = crc;
    store.superblock.generation = store.superblock.generation.saturating_add(1);
    if rotate_wal {
        store.superblock.wal_epoch = store.superblock.wal_epoch.saturating_add(1);
        store.superblock.wal_fenced = false;
        reset_wal_region(&store.file, &store.superblock)?;
        store.wal_cursor = store.superblock.wal_region_offset;
    }

    let next_slot = 1 - store.active_slot;
    write_superblock_slot(&store.file, next_slot, &store.superblock)?;
    store.active_slot = next_slot;

    if let Some(reclaimable) = store.prev_checkpoint_slot.take() {
        free_index_insert(&mut store.free_index, reclaimable.offset, reclaimable.alloc_len);
        sync_free_slots_vec(store);
        store.free_slots_dirty = true;
    }
    store.prev_checkpoint_slot = prev_active_ckpt;
    Ok(store.superblock.generation)
}

pub fn write_checkpoint_blob(
    store: &mut StorageState,
    payload: &[u8],
    rotate_wal: bool,
) -> RafsResult<u64> {
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is latched degraded_ro; checkpoint disabled".into(),
        ));
    }
    let ckpt_alloc = align_up(payload.len() as u64, EXTENT_ALIGN);
    let offset = align_up(store.superblock.next_write_offset, EXTENT_ALIGN);
    store.superblock.next_write_offset = offset + ckpt_alloc;
    write_checkpoint_blob_at(store, payload, offset, rotate_wal)
}

pub fn write_checkpoint_blob_with<F>(
    store: &mut StorageState,
    mut encode: F,
    rotate_wal: bool,
) -> RafsResult<u64>
where
    F: FnMut(&StorageState) -> RafsResult<Vec<u8>>,
{
    if store.superblock.degraded_ro {
        return Err(RafsError::ReadOnly(
            "volume is latched degraded_ro; checkpoint disabled".into(),
        ));
    }
    let mut payload = encode(store)?;
    let need = align_up(payload.len() as u64, EXTENT_ALIGN);
    let offset = if let Some((slot_off, granted)) = free_index_alloc(&mut store.free_index, need, EXTENT_ALIGN) {
        sync_free_slots_vec(store);
        let reencoded = encode(store)?;
        if align_up(reencoded.len() as u64, EXTENT_ALIGN) <= granted {
            payload = reencoded;
            slot_off
        } else {
            free_index_insert(&mut store.free_index, slot_off, granted);
            sync_free_slots_vec(store);
            payload = encode(store)?;
            let tail_need = align_up(payload.len() as u64, EXTENT_ALIGN);
            let off = align_up(store.superblock.next_write_offset, EXTENT_ALIGN);
            store.superblock.next_write_offset = off + tail_need;
            off
        }
    } else {
        let off = align_up(store.superblock.next_write_offset, EXTENT_ALIGN);
        store.superblock.next_write_offset = off + need;
        off
    };
    write_checkpoint_blob_at(store, &payload, offset, rotate_wal)
}

pub fn read_checkpoint_blob(store: &StorageState) -> RafsResult<Option<Vec<u8>>> {
    if store.superblock.checkpoint_len == 0 {
        return Ok(None);
    }
    let len = store.superblock.checkpoint_len as usize;
    let mut buf = vec![0u8; len];
    read_exact_at(&store.file, store.superblock.checkpoint_offset, &mut buf)?;
    let actual = compute_crc32c(&buf);
    if actual != store.superblock.checkpoint_crc32c {
        return Err(RafsError::Corruption(format!(
            "checkpoint crc mismatch: expected={:#x} actual={:#x}",
            store.superblock.checkpoint_crc32c, actual
        )));
    }
    Ok(Some(buf))
}
