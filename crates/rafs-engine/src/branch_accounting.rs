use crate::tree::{collect_tree_extents_fast, FsNode, FsTree};
use ahash::AHashMap;
use rafs_core::{CommitSeq, ExtentId, RafsResult};
use rafs_storage::{dec_ref, dec_refs_batch, inc_refs_batch, StorageState};

pub type OwnExtentMap = AHashMap<ExtentId, u64>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchUsageCache {
    pub inode_count: u64,
    pub exclusive_cow_bytes: u64,
    pub valid_content_seq: CommitSeq,
}

pub fn record_own_acquire(own: &mut Option<&mut OwnExtentMap>, eid: ExtentId) {
    if let Some(map) = own.as_deref_mut() {
        *map.entry(eid).or_insert(0) += 1;
    }
}

pub fn acquire_extents_batch_with_owner(
    own: &mut Option<&mut OwnExtentMap>,
    pairs: &[(ExtentId, u64)],
) {
    if let Some(map) = own.as_deref_mut() {
        map.reserve(pairs.len());
        for &(eid, cnt) in pairs {
            if cnt > 0 {
                *map.entry(eid).or_insert(0) += cnt;
            }
        }
    }
}

pub fn release_extents_batch_with_owner(
    store: &mut StorageState,
    own: &mut Option<&mut OwnExtentMap>,
    pairs: &[(ExtentId, u64)],
) -> RafsResult<Vec<(ExtentId, u64)>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let to_dec: Vec<(ExtentId, u64)> = if let Some(map) = own.as_deref_mut() {
        let mut out = Vec::with_capacity(pairs.len());
        for &(eid, cnt) in pairs {
            if cnt == 0 {
                continue;
            }
            if let Some(owned) = map.get_mut(&eid) {
                let take = (*owned).min(cnt);
                if *owned > take {
                    *owned -= take;
                } else {
                    map.remove(&eid);
                }
                if take > 0 {
                    out.push((eid, take));
                }
            }
        }
        out
    } else {
        pairs.iter().copied().filter(|&(_, c)| c > 0).collect()
    };
    if !to_dec.is_empty() {
        let _ = dec_refs_batch(store, &to_dec)?;
    }
    Ok(to_dec)
}

pub fn release_extent_with_owner(
    store: &mut StorageState,
    own: &mut Option<&mut OwnExtentMap>,
    eid: ExtentId,
) -> RafsResult<bool> {
    if let Some(map) = own.as_deref_mut() {
        let owned = match map.get_mut(&eid) {
            Some(cnt) if *cnt > 1 => {
                *cnt -= 1;
                true
            }
            Some(_) => {
                map.remove(&eid);
                true
            }
            None => false,
        };
        if !owned {
            return Ok(false);
        }
    }
    dec_ref(store, eid)
}

pub fn release_node_with_owner(
    store: &mut StorageState,
    own: &mut Option<&mut OwnExtentMap>,
    node: &FsNode,
) -> RafsResult<()> {
    let mut counts = AHashMap::new();
    collect_tree_extents_fast(node, &mut counts);
    let pairs: Vec<(ExtentId, u64)> = counts.into_iter().collect();
    let _ = release_extents_batch_with_owner(store, own, &pairs)?;
    Ok(())
}

pub fn acquire_node_with_owner(
    store: &mut StorageState,
    own: &mut Option<&mut OwnExtentMap>,
    node: &FsNode,
) -> RafsResult<()> {
    let mut counts = AHashMap::new();
    collect_tree_extents_fast(node, &mut counts);
    let pairs: Vec<(ExtentId, u64)> = counts.into_iter().collect();
    if !pairs.is_empty() {
        inc_refs_batch(store, &pairs)?;
        acquire_extents_batch_with_owner(own, &pairs);
    }
    Ok(())
}

pub fn release_own_extent_map(
    store: &mut StorageState,
    own: &OwnExtentMap,
) -> RafsResult<()> {
    let pairs: Vec<(ExtentId, u64)> = own.iter().map(|(&eid, &cnt)| (eid, cnt)).collect();
    let _ = dec_refs_batch(store, &pairs)?;
    Ok(())
}

pub fn inc_own_extent_map(
    store: &mut StorageState,
    own: &OwnExtentMap,
) -> RafsResult<()> {
    let pairs: Vec<(ExtentId, u64)> = own.iter().map(|(&eid, &cnt)| (eid, cnt)).collect();
    inc_refs_batch(store, &pairs)
}

pub fn compute_overlay_exclusive_bytes(
    store: &StorageState,
    own: &OwnExtentMap,
) -> u64 {
    let mut exclusive = 0u64;
    for (&eid, &cnt) in own {
        if let Some(ext) = store.extents.get(&eid) {
            if ext.refcount == cnt {
                exclusive += ext.payload_len as u64;
            }
        }
    }
    exclusive
}

pub fn diff_own_extents(
    before: &OwnExtentMap,
    after: &OwnExtentMap,
) -> Vec<(ExtentId, i64)> {
    let mut out = Vec::new();
    for (&eid, &acnt) in after {
        let bcnt = before.get(&eid).copied().unwrap_or(0);
        if acnt != bcnt {
            out.push((eid, acnt as i64 - bcnt as i64));
        }
    }
    for (&eid, &bcnt) in before {
        if !after.contains_key(&eid) && bcnt > 0 {
            out.push((eid, -(bcnt as i64)));
        }
    }
    out
}

pub fn apply_own_extents_delta(own: &mut OwnExtentMap, delta: &[(ExtentId, i64)]) {
    for &(eid, diff) in delta {
        let cur = own.get(&eid).copied().unwrap_or(0) as i64;
        let next = (cur + diff).max(0) as u64;
        if next == 0 {
            own.remove(&eid);
        } else {
            own.insert(eid, next);
        }
    }
}

pub fn materialize_overlay_into_full(
    store: &mut StorageState,
    tree: &FsTree,
    own_extents: &mut OwnExtentMap,
) -> RafsResult<()> {
    let mut full = ahash::AHashMap::new();
    crate::tree::collect_tree_extents_fast(&tree.root, &mut full);
    let mut inc_pairs = Vec::new();
    let mut dec_pairs = Vec::new();
    for (&eid, &full_cnt) in &full {
        let owned = own_extents.get(&eid).copied().unwrap_or(0);
        if full_cnt > owned {
            inc_pairs.push((eid, full_cnt - owned));
        } else if owned > full_cnt {
            dec_pairs.push((eid, owned - full_cnt));
        }
    }
    for (&eid, &owned) in own_extents.iter() {
        if !full.contains_key(&eid) && owned > 0 {
            dec_pairs.push((eid, owned));
        }
    }
    if !inc_pairs.is_empty() {
        inc_refs_batch(store, &inc_pairs)?;
    }
    if !dec_pairs.is_empty() {
        let _ = dec_refs_batch(store, &dec_pairs)?;
    }
    own_extents.clear();
    Ok(())
}

pub mod own_extents_serde {
    use super::OwnExtentMap;
    use rafs_core::ExtentId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(map: &OwnExtentMap, ser: S) -> Result<S::Ok, S::Error> {
        let sorted: BTreeMap<ExtentId, u64> = map.iter().map(|(&k, &v)| (k, v)).collect();
        sorted.serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<OwnExtentMap, D::Error> {
        let sorted = BTreeMap::<ExtentId, u64>::deserialize(de)?;
        Ok(sorted.into_iter().collect())
    }
}
