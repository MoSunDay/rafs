use crate::extent_cache::{new_extent_cache, ExtentCache, DEFAULT_CACHE_BUDGET_BYTES};
use crate::free_index::{free_index_from_slots, free_index_to_vec, FreeSlotIndex};
use ahash::AHashMap;
use rafs_core::{
    encode_superblock, new_superblock, ExtentId, RafsError, RafsResult, Superblock, BLOCK_SIZE,
    SUPERBLOCK_A_OFFSET, SUPERBLOCK_B_OFFSET,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtentRecord {
    pub id: ExtentId,
    pub offset: u64,
    pub alloc_len: u64,
    pub payload_len: u32,
    pub crc32c: u32,
    pub sha256_hex: String,
    pub refcount: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeSlot {
    pub offset: u64,
    pub alloc_len: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageCatalog {
    pub extents: BTreeMap<ExtentId, ExtentRecord>,
    pub free_slots: Vec<FreeSlot>,
    pub next_extent_id: ExtentId,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    #[serde(default)]
    pub prev_checkpoint_slot: Option<FreeSlot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageDeltaRecord {
    pub upserted_extents: Vec<ExtentRecord>,
    pub removed_extents: Vec<ExtentId>,
    pub free_slots: Option<Vec<FreeSlot>>,
    pub next_extent_id: ExtentId,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    #[serde(default)]
    pub refcount_deltas: Vec<(ExtentId, i64)>,
}

#[derive(Debug)]
pub struct StorageState {
    pub file: Arc<File>,
    pub path: PathBuf,
    pub superblock: Superblock,
    pub active_slot: u8,
    pub wal_cursor: u64,
    pub extents: AHashMap<ExtentId, ExtentRecord>,
    pub live_extent_bytes: u64,
    pub dedup_index: AHashMap<String, ExtentId>,
    pub dedup_dups: AHashMap<String, Vec<ExtentId>>,
    pub free_slots: Vec<FreeSlot>,
    pub free_index: FreeSlotIndex,
    pub next_extent_id: ExtentId,
    pub next_tx_id: u64,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    pub prev_checkpoint_slot: Option<FreeSlot>,
    pub tracking_delta: bool,
    pub unwalled_extent_writes: bool,
    pub dirty_extents: Vec<ExtentId>,
    pub removed_extents: Vec<ExtentId>,
    pub free_slots_dirty: bool,
    pub extents_dirty_since_sync: bool,
    pub cache: Arc<ExtentCache>,
}

pub fn align_up(val: u64, align: u64) -> u64 {
    if align == 0 {
        return val;
    }
    (val + align - 1) & !(align - 1)
}

pub fn default_storage_catalog() -> StorageCatalog {
    StorageCatalog {
        extents: BTreeMap::new(),
        free_slots: Vec::new(),
        next_extent_id: 1,
        dedup_hits: 0,
        dedup_saved_bytes: 0,
        prev_checkpoint_slot: None,
    }
}

pub fn begin_delta_tracking(store: &mut StorageState) {
    store.tracking_delta = true;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
}

pub fn abort_delta_tracking(store: &mut StorageState) {
    store.tracking_delta = false;
    store.dirty_extents.clear();
    store.removed_extents.clear();
    store.free_slots_dirty = false;
}

pub fn take_delta_tracking(store: &mut StorageState) -> Option<StorageDeltaRecord> {
    store.tracking_delta = false;
    store.unwalled_extent_writes = false;
    if store.dirty_extents.is_empty() && store.removed_extents.is_empty() && !store.free_slots_dirty {
        return None;
    }
    store.dirty_extents.sort_unstable();
    store.dirty_extents.dedup();
    store.removed_extents.sort_unstable();
    store.removed_extents.dedup();

    let mut upserted = Vec::with_capacity(store.dirty_extents.len());
    for eid in store.dirty_extents.drain(..) {
        if let Some(rec) = store.extents.get(&eid) {
            upserted.push(rec.clone());
        }
    }
    let removed: Vec<ExtentId> = store
        .removed_extents
        .drain(..)
        .filter(|eid| !store.extents.contains_key(eid))
        .collect();
    let free_slots = if store.free_slots_dirty {
        store.free_slots_dirty = false;
        let vec = free_index_to_vec(&store.free_index);
        store.free_slots = vec.clone();
        Some(vec)
    } else {
        None
    };

    Some(StorageDeltaRecord {
        upserted_extents: upserted,
        removed_extents: removed,
        free_slots,
        next_extent_id: store.next_extent_id,
        dedup_hits: store.dedup_hits,
        dedup_saved_bytes: store.dedup_saved_bytes,
        refcount_deltas: Vec::new(),
    })
}

pub fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> RafsResult<()> {
    file.read_exact_at(buf, offset)
        .map_err(|e| RafsError::Io(format!("read_exact_at(offset={offset}, len={}): {e}", buf.len())))
}

pub fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> RafsResult<()> {
    file.write_all_at(buf, offset)
        .map_err(|e| RafsError::Io(format!("write_all_at(offset={offset}, len={}): {e}", buf.len())))
}

pub fn sync_container(file: &File) -> RafsResult<()> {
    file.sync_data()
        .map_err(|e| RafsError::Io(format!("sync_data failed: {e}")))
}

pub fn write_superblock_slot(file: &File, slot: u8, sb: &Superblock) -> RafsResult<()> {
    let encoded = encode_superblock(sb);
    let offset = if slot == 0 {
        SUPERBLOCK_A_OFFSET
    } else {
        SUPERBLOCK_B_OFFSET
    };
    write_all_at(file, offset, &encoded)?;
    sync_container(file)
}

pub fn create_container(path: &Path, wal_region_size: u64) -> RafsResult<StorageState> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(path)?;

    let sb = new_superblock(wal_region_size);
    file.set_len(sb.data_region_offset)?;
    write_superblock_slot(&file, 0, &sb)?;
    write_superblock_slot(&file, 1, &sb)?;
    let zero_block = [0u8; BLOCK_SIZE];
    write_all_at(&file, sb.wal_region_offset, &zero_block)?;
    sync_container(&file)?;

    Ok(StorageState {
        file: Arc::new(file),
        path: path.to_path_buf(),
        wal_cursor: sb.wal_region_offset,
        superblock: sb,
        active_slot: 1,
        extents: AHashMap::new(),
        live_extent_bytes: 0,
        dedup_index: AHashMap::new(),
        dedup_dups: AHashMap::new(),
        free_slots: Vec::new(),
        free_index: FreeSlotIndex::default(),
        next_extent_id: 1,
        next_tx_id: 1,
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
    })
}

pub fn persist_degraded_ro(store: &mut StorageState) -> RafsResult<()> {
    // R12-BUG-12: Preserve on-disk checkpoint commit_seq/next_write_offset so uncheckpointed
    // WAL frames remain replayable for fsck/salvage after latching degraded_ro.
    let mut slot_a = [0u8; BLOCK_SIZE];
    let mut slot_b = [0u8; BLOCK_SIZE];
    read_exact_at(&store.file, SUPERBLOCK_A_OFFSET, &mut slot_a)?;
    read_exact_at(&store.file, SUPERBLOCK_B_OFFSET, &mut slot_b)?;
    let (mut disk_sb, active) = rafs_core::select_latest_superblock(&slot_a, &slot_b)?;
    disk_sb.degraded_ro = true;
    disk_sb.generation = disk_sb.generation.max(store.superblock.generation).saturating_add(1);
    let next_slot = 1 - active;
    write_superblock_slot(&store.file, next_slot, &disk_sb)?;
    store.superblock.degraded_ro = true;
    store.superblock.generation = disk_sb.generation;
    store.active_slot = next_slot;
    Ok(())
}

pub fn dedup_index_insert(store: &mut StorageState, sha_hex: String, id: ExtentId) {
    match store.dedup_index.get(&sha_hex) {
        None => {
            store.dedup_index.insert(sha_hex, id);
        }
        Some(&existing) if existing != id => {
            let dups = store.dedup_dups.entry(sha_hex).or_default();
            if !dups.contains(&id) {
                dups.push(id);
            }
        }
        _ => {}
    }
}

pub fn dedup_index_remove(store: &mut StorageState, sha_hex: &str, id: ExtentId) {
    if store.dedup_index.get(sha_hex) == Some(&id) {
        store.dedup_index.remove(sha_hex);
        let mut replacement = None;
        let mut remove_key = false;
        if let Some(dups) = store.dedup_dups.get_mut(sha_hex) {
            while let Some(cand) = dups.pop() {
                if store
                    .extents
                    .get(&cand)
                    .map(|r| r.refcount > 0)
                    .unwrap_or(false)
                {
                    replacement = Some(cand);
                    break;
                }
            }
            if dups.is_empty() {
                remove_key = true;
            }
        }
        if remove_key {
            store.dedup_dups.remove(sha_hex);
        }
        if let Some(alt_id) = replacement {
            store.dedup_index.insert(sha_hex.to_string(), alt_id);
        }
    } else if let Some(dups) = store.dedup_dups.get_mut(sha_hex) {
        dups.retain(|&x| x != id);
        if dups.is_empty() {
            store.dedup_dups.remove(sha_hex);
        }
    }
}

pub fn set_free_slots(store: &mut StorageState, slots: Vec<FreeSlot>) {
    store.free_index = free_index_from_slots(&slots);
    store.free_slots = free_index_to_vec(&store.free_index);
}

pub fn sync_free_slots_vec(store: &mut StorageState) {
    store.free_slots = free_index_to_vec(&store.free_index);
}
