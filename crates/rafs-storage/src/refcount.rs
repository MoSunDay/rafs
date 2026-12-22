use crate::container::{dedup_index_remove, sync_free_slots_vec, FreeSlot, StorageState};
use crate::extent_cache::cache_evict;
use crate::free_index::{free_index_insert, free_index_len};
use rafs_core::{ExtentId, RafsError, RafsResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReclaimStats {
    pub reclaimed_extents: u64,
    pub reclaimed_bytes: u64,
    pub live_extents: u64,
    pub live_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefcountAudit {
    pub missing_extents: Vec<ExtentId>,
    pub orphan_extents: Vec<ExtentId>,
    pub mismatched_refcounts: Vec<(ExtentId, u64, u64)>,
}

pub fn inc_ref(store: &mut StorageState, id: ExtentId) -> RafsResult<u64> {
    let rec = store
        .extents
        .get_mut(&id)
        .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found for inc_ref")))?;
    rec.refcount = rec.refcount.saturating_add(1);
    let out = rec.refcount;
    if store.tracking_delta { store.dirty_extents.push(id); }
    Ok(out)
}

pub fn inc_refs_batch(store: &mut StorageState, counts: &[(ExtentId, u64)]) -> RafsResult<()> {
    for &(id, cnt) in counts {
        if cnt == 0 {
            continue;
        }
        let rec = store
            .extents
            .get_mut(&id)
            .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found for inc_ref")))?;
        rec.refcount = rec.refcount.saturating_add(cnt);
        if store.tracking_delta { store.dirty_extents.push(id); }
    }
    Ok(())
}

pub fn dec_ref(store: &mut StorageState, id: ExtentId) -> RafsResult<bool> {
    let should_free = {
        let rec = store
            .extents
            .get_mut(&id)
            .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found for dec_ref")))?;
        if rec.refcount == 0 {
            return Err(RafsError::Corruption(format!(
                "extent {id} refcount underflow"
            )));
        }
        rec.refcount -= 1;
        rec.refcount == 0
    };
    if should_free {
        free_extent_record_fast(store, id);
        if free_index_len(&store.free_index) <= 32 {
            sync_free_slots_vec(store);
        }
    } else if store.tracking_delta {
        store.dirty_extents.push(id);
    }
    Ok(should_free)
}

pub fn dec_refs_batch(store: &mut StorageState, counts: &[(ExtentId, u64)]) -> RafsResult<u64> {
    let mut freed = 0u64;
    for &(id, cnt) in counts {
        if cnt == 0 {
            continue;
        }
        let should_free = {
            let rec = store
                .extents
                .get_mut(&id)
                .ok_or_else(|| RafsError::NotFound(format!("extent {id} not found for dec_ref")))?;
            if rec.refcount < cnt {
                return Err(RafsError::Corruption(format!(
                    "extent {id} refcount underflow (have={}, sub={cnt})",
                    rec.refcount
                )));
            }
            rec.refcount -= cnt;
            rec.refcount == 0
        };
        if should_free {
            free_extent_record_fast(store, id);
            freed += 1;
        } else if store.tracking_delta {
            store.dirty_extents.push(id);
        }
    }
    if freed > 0 {
        sync_free_slots_vec(store);
    }
    Ok(freed)
}

fn free_extent_record_fast(store: &mut StorageState, id: ExtentId) {
    cache_evict(&store.cache, id);
    if let Some(rec) = store.extents.remove(&id) {
        store.live_extent_bytes = store.live_extent_bytes.saturating_sub(rec.payload_len as u64);
        dedup_index_remove(store, &rec.sha256_hex, id);
        if store.tracking_delta {
            store.removed_extents.push(id);
            store.free_slots_dirty = true;
        }
        free_index_insert(&mut store.free_index, rec.offset, rec.alloc_len);
    }
}

pub fn coalesce_free_slots(slots: &mut Vec<FreeSlot>) {
    if slots.len() <= 1 {
        return;
    }
    slots.sort_by_key(|s| s.offset);
    let mut merged: Vec<FreeSlot> = Vec::with_capacity(slots.len());
    for slot in slots.drain(..) {
        if let Some(last) = merged.last_mut() {
            if last.offset + last.alloc_len == slot.offset {
                last.alloc_len += slot.alloc_len;
                continue;
            }
        }
        merged.push(slot);
    }
    *slots = merged;
}

pub fn reclaim_unreferenced(
    store: &mut StorageState,
    reachable_counts: &BTreeMap<ExtentId, u64>,
) -> GcReclaimStats {
    let mut to_free = Vec::new();
    let mut live_extents = 0u64;
    let mut live_bytes = 0u64;

    for (&id, rec) in store.extents.iter_mut() {
        let count = reachable_counts.get(&id).copied().unwrap_or(0);
        if count == 0 {
            to_free.push((id, rec.payload_len as u64));
        } else {
            rec.refcount = count;
            live_extents += 1;
            live_bytes += rec.payload_len as u64;
        }
    }

    let mut reclaimed_extents = 0u64;
    let mut reclaimed_bytes = 0u64;
    for (id, bytes) in to_free {
        free_extent_record_fast(store, id);
        reclaimed_extents += 1;
        reclaimed_bytes += bytes;
    }
    if reclaimed_extents > 0 {
        sync_free_slots_vec(store);
    }

    GcReclaimStats {
        reclaimed_extents,
        reclaimed_bytes,
        live_extents,
        live_bytes,
    }
}

pub fn audit_refcounts(
    store: &StorageState,
    reachable_counts: &BTreeMap<ExtentId, u64>,
) -> RefcountAudit {
    let mut audit = RefcountAudit::default();
    for (&id, &expected) in reachable_counts {
        match store.extents.get(&id) {
            None => audit.missing_extents.push(id),
            Some(rec) if rec.refcount != expected => {
                audit.mismatched_refcounts.push((id, expected, rec.refcount));
            }
            _ => {}
        }
    }
    for (&id, rec) in &store.extents {
        if !reachable_counts.contains_key(&id) && rec.refcount > 0 {
            audit.orphan_extents.push(id);
        }
    }
    audit
}
