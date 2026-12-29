use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_extents_batch_with_owner};
use crate::posix_mut::lookup_node_ref;
use crate::tree::{
    compute_all_chunk_hashes, compute_block_chunk_hash, compute_content_hash_from_chunks,
    compute_node_tree_hash_with_owner, lookup_node, refresh_dir_hash_delta, validate_parent_dir_exists, BlockRef, FsNode,
    FsTree, NodeKind, CONTENT_CHUNK_BLOCKS,
};
use rafs_core::{
    compute_crc32c, compute_sha256, hash_to_hex, split_path_components, ExtentId, RafsError,
    RafsResult, BLOCK_SIZE,
};
use rafs_storage::{
    abort_delta_tracking, begin_delta_tracking, get_extent, put_extent_prehashed, take_delta_tracking,
    StorageDeltaRecord, StorageState,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub fn truncate_file_cow(
    tree: &FsTree,
    store: &mut StorageState,
    path: &str,
    new_size: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<FsTree> {
    truncate_file_cow_owned(tree, store, None, path, new_size, enable_dedup, now)
}

pub fn truncate_file_cow_owned(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    new_size: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<FsTree> {
    let mut cloned = tree.clone();
    let _ = truncate_file_cow_in_place(&mut cloned, store, own_extents, path, new_size, enable_dedup, now)?;
    Ok(cloned)
}

pub fn truncate_file_cow_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    new_size: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(Arc<FsNode>, Vec<(ExtentId, i64)>)> {
    let (node, own_delta, _, _) = truncate_file_cow_in_place_wal_info(
        tree, store, own_extents, path, new_size, enable_dedup, false, now,
    )?;
    Ok((node, own_delta))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn truncate_file_cow_in_place_wal_info(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    new_size: u64,
    enable_dedup: bool,
    capture_tail_delta: bool,
    now: u64,
) -> RafsResult<(
    Arc<FsNode>,
    Vec<(ExtentId, i64)>,
    Option<(u64, BlockRef)>,
    Option<StorageDeltaRecord>,
)> {
    if new_size > i64::MAX as u64 {
        return Err(RafsError::FileTooLarge("truncate size exceeds i64::MAX".into()));
    }
    let comps = split_path_components(path)?;
    validate_parent_dir_exists(&tree.root, &comps)?;

    let (old_size, tail_update, tail_delta) = {
        let node = lookup_node_ref(&tree.root, &comps)?;
        let NodeKind::File { size, blocks, .. } = &node.kind else {
            return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, path));
        };
        if new_size == *size {
            let existing = lookup_node(tree, path)?;
            return Ok((existing, Vec::new(), None, None));
        }
        let mut tail_upd: Option<(u64, BlockRef, ExtentId)> = None;
        let mut td: Option<StorageDeltaRecord> = None;
        if new_size < *size && new_size > 0 {
            let last = (new_size - 1) / BLOCK_SIZE as u64;
            let rem = (new_size % BLOCK_SIZE as u64) as usize;
            if rem > 0 {
                if let Some(old_ref) = blocks.get(&last) {
                    if old_ref.len as usize > rem {
                        let mut data = get_extent(store, old_ref.extent_id)?;
                        data.truncate(rem);
                        let sha = compute_sha256(&data);
                        let hex = hash_to_hex(&sha);
                        let crc = compute_crc32c(&data);
                        if capture_tail_delta {
                            begin_delta_tracking(store);
                        }
                        let (eid, _) =
                            match put_extent_prehashed(store, &data, sha, hex.clone(), crc, enable_dedup) {
                                Ok(v) => v,
                                Err(e) => {
                                    if capture_tail_delta {
                                        abort_delta_tracking(store);
                                    }
                                    return Err(e);
                                }
                            };
                        if capture_tail_delta {
                            td = take_delta_tracking(store);
                        }
                        tail_upd = Some((
                            last,
                            BlockRef { extent_id: eid, len: data.len() as u32, sha256_hex: hex },
                            old_ref.extent_id,
                        ));
                    }
                }
            }
        }
        (*size, tail_upd, td)
    };

    let wal_tail = tail_update.as_ref().map(|(idx, bref, _)| (*idx, bref.clone()));
    let (updated_node, own_delta) = apply_truncate_body(
        tree, store, own_extents, &comps, old_size, new_size, tail_update, now,
    )?;
    Ok((updated_node, own_delta, wal_tail, tail_delta))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_wal_truncate_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    new_size: u64,
    wal_tail: Option<(u64, BlockRef)>,
    now: u64,
) -> RafsResult<Arc<FsNode>> {
    let comps = split_path_components(path)?;
    validate_parent_dir_exists(&tree.root, &comps)?;
    let (old_size, tail_update) = {
        let node = lookup_node_ref(&tree.root, &comps)?;
        let NodeKind::File { size, blocks, .. } = &node.kind else {
            return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, path));
        };
        if new_size == *size {
            return lookup_node(tree, path);
        }
        let tu = wal_tail.and_then(|(idx, bref)| {
            blocks.get(&idx).map(|old_ref| (idx, bref, old_ref.extent_id))
        });
        (*size, tu)
    };
    let (updated_node, _) = apply_truncate_body(
        tree, store, own_extents, &comps, old_size, new_size, tail_update, now,
    )?;
    Ok(updated_node)
}

#[allow(clippy::too_many_arguments)]
fn apply_truncate_body(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    comps: &[String],
    old_size: u64,
    new_size: u64,
    tail_update: Option<(u64, BlockRef, ExtentId)>,
    now: u64,
) -> RafsResult<(Arc<FsNode>, Vec<(ExtentId, i64)>)> {
    let mut to_release: Vec<ExtentId> = Vec::new();
    let mut to_release_counts: Vec<(ExtentId, u64)> = Vec::new();
    let mut newly_added: Vec<ExtentId> = Vec::new();
    if let Some((_, ref bref, _)) = tail_update {
        newly_added.push(bref.extent_id);
    }

    let updated_node = {
        #[allow(clippy::too_many_arguments)]
        fn apply_trunc_mut(
            dir: &mut Arc<FsNode>,
            comps: &[String],
            old_size: u64,
            new_size: u64,
            tail_update: Option<(u64, BlockRef, ExtentId)>,
            now: u64,
            to_release: &mut Vec<ExtentId>,
            to_release_counts: &mut Vec<(ExtentId, u64)>,
        ) -> Arc<FsNode> {
            let dir_mut = Arc::make_mut(dir);
            let head = &comps[0];
            let old_child_hash = match &dir_mut.kind {
                NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
                _ => None,
            };
            let result = if comps.len() == 1 {
                let NodeKind::Dir { entries } = &mut dir_mut.kind else { unreachable!() };
                let file_arc = entries.get_mut(head).expect("validated file");
                let file_mut = Arc::make_mut(file_arc);
                if let NodeKind::File { size, blocks, content_hash } = &mut file_mut.kind {
                    let mut dropped_tail_cid: Option<u64> = None;
                    let mut cached_pre_chunks: Option<BTreeMap<u64, rafs_core::Hash32>> = None;
                    if new_size < old_size {
                        if new_size == 0 {
                            let dropped = blocks.clear_fast();
                            to_release_counts.extend_from_slice(dropped.extent_counts_cached());
                        } else {
                            let last = (new_size - 1) / BLOCK_SIZE as u64;
                            if file_mut.chunk_hashes.0.is_none() && blocks.len() >= 256 {
                                cached_pre_chunks = Some(blocks.chunk_hashes_cached().clone());
                            }
                            if Arc::strong_count(&blocks.inner) > 1 {
                                for (_, old) in blocks.inner.range((last + 1)..) {
                                    to_release.push(old.extent_id);
                                }
                                let mut kept: BTreeMap<u64, BlockRef> = blocks
                                    .inner
                                    .range(..=last)
                                    .map(|(&k, v)| (k, v.clone()))
                                    .collect();
                                if let Some((t_last, bref, old_eid)) = tail_update {
                                    kept.insert(t_last, bref);
                                    to_release.push(old_eid);
                                }
                                *blocks = crate::tree::BlockMap::from_map(kept);
                            } else {
                                let bm = blocks.make_mut();
                                let dropped = bm.split_off(&(last + 1));
                                to_release.reserve(dropped.len() + 1);
                                for (_, old) in dropped {
                                    to_release.push(old.extent_id);
                                }
                                if let Some((t_last, bref, old_eid)) = tail_update {
                                    bm.insert(t_last, bref);
                                    to_release.push(old_eid);
                                }
                            }
                            dropped_tail_cid = Some(last / CONTENT_CHUNK_BLOCKS);
                        }
                    }
                    *size = new_size;
                    let chunks = if blocks.is_empty() {
                        BTreeMap::new()
                    } else if let Some(mut c) = file_mut.chunk_hashes.0.take().map(Arc::unwrap_or_clone).or(cached_pre_chunks) {
                        if let Some(last_cid) = dropped_tail_cid {
                            let _ = c.split_off(&(last_cid + 1));
                            match compute_block_chunk_hash(last_cid, blocks) {
                                Some(h) => { c.insert(last_cid, h); }
                                None => { c.remove(&last_cid); }
                            }
                        }
                        c
                    } else {
                        compute_all_chunk_hashes(blocks)
                    };
                    *content_hash = compute_content_hash_from_chunks(*size, &chunks);
                    file_mut.chunk_hashes = crate::tree::ChunkHashCache(Some(Arc::new(chunks)));
                }
                file_mut.ctime_ms = now;
                file_mut.mtime_ms = now;
                file_mut.tree_hash = compute_node_tree_hash_with_owner(
                    file_mut.mode, file_mut.uid, file_mut.gid, &file_mut.xattrs, &file_mut.kind,
                );
                Arc::clone(file_arc)
            } else {
                let NodeKind::Dir { entries } = &mut dir_mut.kind else { unreachable!() };
                let child = entries.get_mut(head).expect("validated parent");
                apply_trunc_mut(child, &comps[1..], old_size, new_size, tail_update, now, to_release, to_release_counts)
            };
            let new_child_hash = match &dir_mut.kind {
                NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
                _ => None,
            };
            refresh_dir_hash_delta(dir_mut, head, old_child_hash.as_deref(), new_child_hash.as_deref(), now);
            result
        }
        apply_trunc_mut(&mut tree.root, comps, old_size, new_size, tail_update, now, &mut to_release, &mut to_release_counts)
    };

    let mut own_delta_map: ahash::AHashMap<ExtentId, i64> = ahash::AHashMap::new();
    let track_own = own_extents.is_some();
    for eid in newly_added {
        record_own_acquire(&mut own_extents, eid);
        if track_own { *own_delta_map.entry(eid).or_insert(0) += 1; }
    }
    if !to_release.is_empty() || !to_release_counts.is_empty() {
        let rel_pairs: Vec<(ExtentId, u64)> = if to_release.is_empty() {
            to_release_counts
        } else {
            let mut rel_counts: ahash::AHashMap<ExtentId, u64> = ahash::AHashMap::new();
            for (eid, cnt) in to_release_counts {
                *rel_counts.entry(eid).or_insert(0) += cnt;
            }
            for eid in to_release {
                *rel_counts.entry(eid).or_insert(0) += 1;
            }
            rel_counts.into_iter().collect()
        };
        let dec_own = release_extents_batch_with_owner(store, &mut own_extents, &rel_pairs)?;
        if track_own {
            for (eid, cnt) in dec_own {
                *own_delta_map.entry(eid).or_insert(0) -= cnt as i64;
            }
        }
    }
    let own_delta = if track_own {
        own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect()
    } else {
        Vec::new()
    };
    Ok((updated_node, own_delta))
}
