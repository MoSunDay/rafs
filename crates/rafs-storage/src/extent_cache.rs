use ahash::AHashMap;
use parking_lot::RwLock;
use rafs_core::ExtentId;
use std::collections::VecDeque;
use std::sync::Arc;

pub const CACHE_SHARDS: usize = 16;
pub const DEFAULT_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Default)]
struct CacheShard {
    entries: AHashMap<ExtentId, Arc<[u8]>>,
    order: VecDeque<ExtentId>,
    bytes: usize,
}

#[derive(Debug)]
pub struct ExtentCache {
    shards: Vec<RwLock<CacheShard>>,
    max_shard_bytes: usize,
}

#[inline]
fn shard_index(id: ExtentId) -> usize {
    (id as usize) & (CACHE_SHARDS - 1)
}

pub fn new_extent_cache(max_bytes: usize) -> Arc<ExtentCache> {
    let mut shards = Vec::with_capacity(CACHE_SHARDS);
    for _ in 0..CACHE_SHARDS {
        shards.push(RwLock::new(CacheShard::default()));
    }
    let max_shard_bytes = (max_bytes / CACHE_SHARDS).max(64 * 1024);
    Arc::new(ExtentCache {
        shards,
        max_shard_bytes,
    })
}

pub fn cache_get(cache: &ExtentCache, id: ExtentId) -> Option<Arc<[u8]>> {
    let shard = cache.shards[shard_index(id)].read();
    shard.entries.get(&id).map(Arc::clone)
}

pub fn cache_put(cache: &ExtentCache, id: ExtentId, data: Arc<[u8]>) {
    let len = data.len();
    if len == 0 || len > cache.max_shard_bytes {
        return;
    }
    let mut shard = cache.shards[shard_index(id)].write();
    if shard.entries.contains_key(&id) {
        return;
    }
    while shard.bytes + len > cache.max_shard_bytes {
        let Some(old_id) = shard.order.pop_front() else {
            break;
        };
        if let Some(old) = shard.entries.remove(&old_id) {
            shard.bytes = shard.bytes.saturating_sub(old.len());
        }
    }
    shard.entries.insert(id, data);
    shard.order.push_back(id);
    shard.bytes = shard.bytes.saturating_add(len);
}

pub fn cache_evict(cache: &ExtentCache, id: ExtentId) {
    let mut shard = cache.shards[shard_index(id)].write();
    if let Some(old) = shard.entries.remove(&id) {
        shard.bytes = shard.bytes.saturating_sub(old.len());
    }
}

pub fn cache_clear(cache: &ExtentCache) {
    for lock in &cache.shards {
        let mut shard = lock.write();
        shard.entries.clear();
        shard.order.clear();
        shard.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_cache_shards_evicts_on_budget_and_explicit_evict() {
        let cache = new_extent_cache(16 * 64 * 1024); // 64 KiB per shard
        // All IDs congruent mod 16 land on shard 0
        for i in 0..32u64 {
            let id = i * 16;
            let payload: Arc<[u8]> = Arc::from(vec![(i & 0xff) as u8; 4096]);
            cache_put(&cache, id, payload);
        }
        // Only latest 16 entries (64 KiB) fit in shard 0
        assert!(cache_get(&cache, 0).is_none());
        assert!(cache_get(&cache, 31 * 16).is_some());
        cache_evict(&cache, 31 * 16);
        assert!(cache_get(&cache, 31 * 16).is_none());
        cache_clear(&cache);
        assert!(cache_get(&cache, 30 * 16).is_none());
    }
}
