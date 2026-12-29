pub mod container;
pub mod extent_cache;
pub mod extent_store;
pub mod free_index;
pub mod recovery;
pub mod refcount;
pub mod wal;

pub use container::{
    align_up, abort_delta_tracking, begin_delta_tracking, create_container, dedup_index_insert, dedup_index_remove, default_storage_catalog, persist_degraded_ro, read_exact_at, set_free_slots, sync_free_slots_vec, take_delta_tracking, StorageDeltaRecord,
    sync_container, write_all_at, write_superblock_slot, ExtentRecord, FreeSlot, StorageCatalog,
    StorageState,
};
pub use extent_cache::{
    cache_clear, cache_evict, cache_get, cache_put, new_extent_cache, ExtentCache,
    DEFAULT_CACHE_BUDGET_BYTES,
};
pub use extent_store::{
    decode_verify_extent_slice_crc, decode_verify_extent_slice_full, decode_verify_extent_slice_meta, ExtentReadMeta, export_storage_catalog, get_extent, get_extent_cached, put_extent, put_extent_prehashed, put_extents_batch_prehashed, put_extents_batch_prehashed_slices,
    read_checkpoint_blob, read_extent_into_buf_verified_full, read_extent_raw_verified_crc, read_extent_raw_verified_full,
    restore_storage_catalog, verify_extent, verify_extent_raw_full, write_checkpoint_blob, write_checkpoint_blob_with, PrehashedBlock, PrehashedSlice, EXTENT_ALIGN,
};
pub use recovery::{open_storage_rw_header, probe_storage_readonly_header, recover_storage, recover_storage_readonly, seal_recovered_tail, RecoveryReport};
pub use refcount::{
    audit_refcounts, dec_ref, dec_refs_batch, inc_ref, inc_refs_batch, reclaim_unreferenced, GcReclaimStats, RefcountAudit,
};
pub use wal::{
    append_wal_record, append_wal_record_raw, prepare_wal_frame, reset_wal_region, scan_wal_records, PreparedWalFrame, WalRecord, WalScanResult,
    WAL_COMMIT_TRAILER, WAL_FLAG_COMMIT,
};
pub use free_index::{free_index_alloc, free_index_from_slots, free_index_insert, free_index_len, free_index_to_vec, FreeSlotIndex};
