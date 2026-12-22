use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_extents_batch_with_owner};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::hardlink_sync::sync_hardlink_content_siblings;
use crate::posix_mut::lookup_node_ref;
use crate::quota::check_branch_quota;
use crate::state::ensure_writable;
use crate::tree::{
    compute_all_chunk_hashes, compute_block_chunk_hash, compute_content_hash_from_chunks,
    compute_node_tree_hash_with_owner, refresh_dir_hash_delta, BlockRef, FsNode, FsTree, NodeKind,
    CONTENT_CHUNK_BLOCKS,
};
use crate::volume::{VolumeHandle, VolumeInner};
use crate::volume_commit::{commit_punch_hole_change, finish_pending_sync};
use rafs_core::{
    normalize_path, now_ms, split_path_components, ExtentId, RafsError, RafsResult, BLOCK_SIZE,
};
use rafs_storage::{
    abort_delta_tracking, begin_delta_tracking, get_extent, put_extent, take_delta_tracking, StorageDeltaRecord,
    StorageState,
};
use std::collections::BTreeMap;
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
pub fn punch_hole_cow_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    length: u64,
    dedup: bool,
    now: u64,
) -> RafsResult<(Option<Arc<FsNode>>, Vec<(ExtentId, i64)>)> {
    let (node, od, _, _) = punch_hole_cow_in_place_wal_info(
        tree, store, own_extents, path, offset, length, dedup, false, now,
    )?;
    Ok((node, od))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn punch_hole_cow_in_place_wal_info(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    length: u64,
    dedup: bool,
    capture_edge_delta: bool,
    now: u64,
) -> RafsResult<(
    Option<Arc<FsNode>>,
    Vec<(ExtentId, i64)>,
    Vec<(u64, Option<BlockRef>)>,
    Option<StorageDeltaRecord>,
)> {
    let norm = normalize_path(path)?;
    let comps = split_path_components(&norm)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot punch hole in root '/'".into()));
    }
    let bs = BLOCK_SIZE as u64;
    let (file_size, edge_updates) = {
        let existing = lookup_node_ref(&tree.root, &comps)?;
        let NodeKind::File { size, blocks, .. } = &existing.kind else {
            return match &existing.kind {
                NodeKind::Dir { .. } => Err(RafsError::IsADirectory(format!("'{norm}' is a directory"))),
                _ => Err(RafsError::InvalidArgument(format!("'{norm}' is not a regular file"))),
            };
        };
        let end = offset.saturating_add(length).min(*size);
        if length == 0 || offset >= *size || offset >= end {
            return Ok((None, Vec::new(), Vec::new(), None));
        }
        let first_blk = offset / bs;
        let last_blk = (end - 1) / bs;
        let mut edges: Vec<(u64, Option<Vec<u8>>)> = Vec::new();
        for blk_idx in [first_blk, last_blk] {
            if edges.iter().any(|(b, _)| *b == blk_idx) {
                continue;
            }
            let b_start = blk_idx * bs;
            let b_end = b_start + bs;
            let z_start = offset.max(b_start) - b_start;
            let z_end = end.min(b_end) - b_start;
            if z_start == 0 && z_end == bs {
                continue;
            }
            if let Some(bref) = blocks.get(&blk_idx) {
                let mut buf = get_extent(store, bref.extent_id)?;
                let zs = (z_start as usize).min(buf.len());
                let ze = (z_end as usize).min(buf.len());
                if zs < ze {
                    buf[zs..ze].fill(0);
                    if buf.iter().all(|&b| b == 0) {
                        edges.push((blk_idx, None));
                    } else {
                        edges.push((blk_idx, Some(buf)));
                    }
                }
            }
        }
        (*size, edges)
    };

    let has_new_edge = edge_updates.iter().any(|(_, d)| d.is_some());
    if capture_edge_delta && has_new_edge {
        begin_delta_tracking(store);
    }
    let mut prepared_edges: Vec<(u64, Option<BlockRef>)> = Vec::with_capacity(edge_updates.len());
    for (blk_idx, data_opt) in edge_updates {
        match data_opt {
            Some(buf) => {
                let (eid, _) = match put_extent(store, &buf, dedup) { Ok(v) => v, Err(e) => { abort_delta_tracking(store); return Err(e); } };
                let sha = store.extents.get(&eid).map(|r| r.sha256_hex.clone()).unwrap_or_default();
                prepared_edges.push((
                    blk_idx,
                    Some(BlockRef { extent_id: eid, len: buf.len() as u32, sha256_hex: sha }),
                ));
            }
            None => prepared_edges.push((blk_idx, None)),
        }
    }
    let edge_delta = if capture_edge_delta && has_new_edge {
        take_delta_tracking(store)
    } else {
        None
    };

    let (updated, own_delta) = apply_punch_hole_body(
        tree, store, own_extents, &comps, file_size, offset, length, &prepared_edges, now,
    )?;
    Ok((Some(updated), own_delta, prepared_edges, edge_delta))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_wal_punch_hole_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    length: u64,
    edge_blocks: &[(u64, Option<BlockRef>)],
    now: u64,
) -> RafsResult<Option<Arc<FsNode>>> {
    let norm = normalize_path(path)?;
    let comps = split_path_components(&norm)?;
    let file_size = {
        let existing = lookup_node_ref(&tree.root, &comps)?;
        let NodeKind::File { size, .. } = &existing.kind else {
            return Err(RafsError::InvalidArgument(format!("'{norm}' is not a regular file")));
        };
        let end = offset.saturating_add(length).min(*size);
        if length == 0 || offset >= *size || offset >= end {
            return Ok(None);
        }
        *size
    };
    let (updated, _) = apply_punch_hole_body(
        tree, store, own_extents, &comps, file_size, offset, length, edge_blocks, now,
    )?;
    Ok(Some(updated))
}

#[allow(clippy::too_many_arguments)]
fn apply_punch_hole_body(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    comps: &[String],
    file_size: u64,
    offset: u64,
    length: u64,
    prepared_edges: &[(u64, Option<BlockRef>)],
    now: u64,
) -> RafsResult<(Arc<FsNode>, Vec<(ExtentId, i64)>)> {
    let bs = BLOCK_SIZE as u64;
    let end = offset.saturating_add(length).min(file_size);
    let first_blk = offset / bs;
    let last_blk = (end - 1) / bs;
    let full_lo = if offset % bs == 0 { first_blk } else { first_blk + 1 };
    let full_hi_excl = if end % bs == 0 { last_blk + 1 } else { last_blk };

    let mut newly_added: Vec<ExtentId> = Vec::new();
    for (_, bref_opt) in prepared_edges {
        if let Some(bref) = bref_opt {
            newly_added.push(bref.extent_id);
        }
    }
    let mut to_release: Vec<ExtentId> = Vec::new();
    let updated_node = {
        #[allow(clippy::too_many_arguments)]
        fn apply_mut(
            dir: &mut Arc<FsNode>,
            comps: &[String],
            full_lo: u64,
            full_hi_excl: u64,
            edges: &[(u64, Option<BlockRef>)],
            now: u64,
            to_release: &mut Vec<ExtentId>,
        ) -> Arc<FsNode> {
            let dir_mut = Arc::make_mut(dir);
            let head = &comps[0];
            let old_h = match &dir_mut.kind {
                NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
                _ => None,
            };
            let result = if comps.len() == 1 {
                let NodeKind::Dir { entries } = &mut dir_mut.kind else { unreachable!() };
                let file_arc = entries.get_mut(head).expect("validated file");
                let file_mut = Arc::make_mut(file_arc);
                if let NodeKind::File { size, blocks, content_hash } = &mut file_mut.kind {
                    let mut recompute_cids: Vec<u64> = Vec::new();
                    let mut remove_cids: Vec<u64> = Vec::new();
                    let cached_pre = if file_mut.chunk_hashes.0.is_none() && blocks.len() >= 256 {
                        Some(blocks.chunk_hashes_cached().clone())
                    } else {
                        None
                    };
                    if full_lo < full_hi_excl && Arc::strong_count(&blocks.inner) > 1 {
                        let mut kept: BTreeMap<u64, BlockRef> = BTreeMap::new();
                        for (&k, v) in blocks.range(..full_lo) { kept.insert(k, v.clone()); }
                        for (&k, v) in blocks.range(full_hi_excl..) { kept.insert(k, v.clone()); }
                        for (&_, v) in blocks.range(full_lo..full_hi_excl) {
                            to_release.push(v.extent_id);
                        }
                        for (blk_idx, bref_opt) in edges {
                            let prev = match bref_opt {
                                Some(bref) => kept.insert(*blk_idx, bref.clone()),
                                None => kept.remove(blk_idx),
                            };
                            if let Some(old) = prev { to_release.push(old.extent_id); }
                            recompute_cids.push(*blk_idx / CONTENT_CHUNK_BLOCKS);
                        }
                        *blocks = crate::tree::BlockMap::from_map(kept);
                    } else {
                        let bm = blocks.make_mut();
                        if full_lo < full_hi_excl {
                            let drop_keys: Vec<u64> = bm.range(full_lo..full_hi_excl).map(|(&k, _)| k).collect();
                            for k in drop_keys {
                                if let Some(old) = bm.remove(&k) { to_release.push(old.extent_id); }
                            }
                        }
                        for (blk_idx, bref_opt) in edges {
                            let prev = match bref_opt {
                                Some(bref) => bm.insert(*blk_idx, bref.clone()),
                                None => bm.remove(blk_idx),
                            };
                            if let Some(old) = prev { to_release.push(old.extent_id); }
                            recompute_cids.push(*blk_idx / CONTENT_CHUNK_BLOCKS);
                        }
                    }
                    if full_lo < full_hi_excl {
                        let c_first = full_lo / CONTENT_CHUNK_BLOCKS;
                        let c_last = (full_hi_excl - 1) / CONTENT_CHUNK_BLOCKS;
                        recompute_cids.push(c_first);
                        recompute_cids.push(c_last);
                        for cid in (c_first + 1)..c_last {
                            remove_cids.push(cid);
                        }
                    }
                    recompute_cids.sort_unstable();
                    recompute_cids.dedup();
                    let chunks = if blocks.is_empty() {
                        BTreeMap::new()
                    } else if let Some(mut c) = file_mut.chunk_hashes.0.take().map(Arc::unwrap_or_clone).or(cached_pre) {
                        for cid in remove_cids { c.remove(&cid); }
                        for cid in recompute_cids {
                            match compute_block_chunk_hash(cid, blocks) {
                                Some(h) => { c.insert(cid, h); }
                                None => { c.remove(&cid); }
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
                apply_mut(child, &comps[1..], full_lo, full_hi_excl, edges, now, to_release)
            };
            let new_h = match &dir_mut.kind {
                NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
                _ => None,
            };
            refresh_dir_hash_delta(dir_mut, head, old_h.as_deref(), new_h.as_deref(), now);
            result
        }
        apply_mut(&mut tree.root, comps, full_lo, full_hi_excl, prepared_edges, now, &mut to_release)
    };

    let mut own_delta_map: ahash::AHashMap<ExtentId, i64> = ahash::AHashMap::new();
    let track_own = own_extents.is_some();
    for eid in newly_added {
        record_own_acquire(&mut own_extents, eid);
        if track_own { *own_delta_map.entry(eid).or_insert(0) += 1; }
    }
    if !to_release.is_empty() {
        let mut rel_counts: ahash::AHashMap<ExtentId, u64> = ahash::AHashMap::new();
        for eid in to_release {
            *rel_counts.entry(eid).or_insert(0) += 1;
        }
        let rel_pairs: Vec<(ExtentId, u64)> = rel_counts.into_iter().collect();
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

pub fn vol_punch_hole(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    offset: u64,
    length: u64,
    agent_id: Option<String>,
) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let comps = split_path_components(&norm)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        let dedup = state.dedup_enabled;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let edge_budget = if offset % BLOCK_SIZE as u64 != 0 || (offset.saturating_add(length)) % BLOCK_SIZE as u64 != 0 {
            2 * BLOCK_SIZE as u64
        } else {
            0
        };
        if edge_budget > 0 {
            check_branch_quota(store, state, branch, edge_budget, 0, Some(&norm), agent_id.clone())?;
        }
        let ts = now_ms();
        let (node_opt, edge_blocks, edge_delta) = {
            let br = state
                .branches
                .get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let mut own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (node_opt, _, eb, ed) = punch_hole_cow_in_place_wal_info(
                &mut br.tree, store, own_opt.as_deref_mut(), &norm, offset, length, dedup, *durable_writes, ts,
            )?;
            if let Some(ref updated_arc) = node_opt {
                if updated_arc.nlink > 1 {
                    let _ = sync_hardlink_content_siblings(
                        &mut br.tree, store, &mut own_opt, &comps, updated_arc, ts,
                    )?;
                }
            }
            (node_opt, eb, ed)
        };
        let Some(updated_node) = node_opt else {
            return Ok(());
        };
        let new_hash = Some(updated_node.tree_hash.clone());
        commit_punch_hole_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint,
            branch, norm, offset, length, edge_blocks, edge_delta, new_hash, agent_id, ts,
        )?
    };
    finish_pending_sync(pending)
}
