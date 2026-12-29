use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_extent_with_owner};
use crate::tree::{
    build_file_node, compute_all_chunk_hashes, compute_block_chunk_hash,
    compute_content_hash_from_chunks, compute_node_tree_hash_with_owner, lookup_node, refresh_dir_hash_delta,
    validate_parent_dir_exists, BlockRef, FsNode, FsTree,
    NodeKind, CONTENT_CHUNK_BLOCKS,
};
use rafs_core::{
    compute_crc32c, compute_sha256, hash_to_hex, split_path_components, ExtentId, Hash32, InodeId,
    RafsError, RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE,
};
use std::sync::Arc;
use rafs_storage::{
    cache_get, cache_put, dec_ref, decode_verify_extent_slice_crc, get_extent, get_extent_cached,
    put_extent_prehashed, put_extents_batch_prehashed_slices, read_exact_at, ExtentRecord,
    PrehashedSlice, StorageState,
};
use rayon::prelude::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteSummary {
    pub bytes_written: usize,
    pub new_size: u64,
    pub cow_blocks_written: usize,
    pub dedup_hits: usize,
    pub content_hash: String,
}

#[derive(Debug, Clone)]
pub struct FileWriteDelta {
    pub inode_id: InodeId,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ctime_ms: u64,
    pub mtime_ms: u64,
    pub nlink: u32,
    pub xattrs: BTreeMap<String, Vec<u8>>,
    pub size: u64,
    pub updated_blocks: Vec<(u64, BlockRef)>,
    pub content_hash: String,
    pub tree_hash: String,
    pub own_extents_delta: Vec<(ExtentId, i64)>,
}

pub(crate) fn read_node_range(
    node: &FsNode,
    store: &StorageState,
    offset: u64,
    len: usize,
) -> RafsResult<Vec<u8>> {
    let NodeKind::File { size, blocks, .. } = &node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, "node"));
    };
    if offset >= *size || len == 0 {
        return Ok(Vec::new());
    }
    let to_read = ((*size - offset).min(len as u64)) as usize;
    let mut out = vec![0u8; to_read];
    if to_read <= BLOCK_SIZE {
        let mut pos = 0usize;
        while pos < to_read {
            let cur_off = offset + pos as u64;
            let blk_idx = cur_off / BLOCK_SIZE as u64;
            let blk_off = (cur_off % BLOCK_SIZE as u64) as usize;
            let chunk = (BLOCK_SIZE - blk_off).min(to_read - pos);
            if let Some(bref) = blocks.get(&blk_idx) {
                let ext_data = get_extent_cached(store, bref.extent_id)?;
                let avail = ext_data.len().saturating_sub(blk_off).min(chunk);
                if avail > 0 {
                    out[pos..pos + avail].copy_from_slice(&ext_data[blk_off..blk_off + avail]);
                }
            }
            pos += chunk;
        }
        return Ok(out);
    }

    let populate_cache = to_read <= 64 * 1024;
    let mut misses: Vec<(usize, usize, usize, &ExtentRecord)> = Vec::new();
    let mut pos = 0usize;
    while pos < to_read {
        let cur_off = offset + pos as u64;
        let blk_idx = cur_off / BLOCK_SIZE as u64;
        let blk_off = (cur_off % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - blk_off).min(to_read - pos);
        if let Some(bref) = blocks.get(&blk_idx) {
            if let Some(hit) = cache_get(&store.cache, bref.extent_id) {
                let avail = hit.len().saturating_sub(blk_off).min(chunk);
                if avail > 0 {
                    out[pos..pos + avail].copy_from_slice(&hit[blk_off..blk_off + avail]);
                }
            } else {
                let rec = store
                    .extents
                    .get(&bref.extent_id)
                    .ok_or_else(|| RafsError::NotFound(format!("extent {} not found", bref.extent_id)))?;
                misses.push((pos, blk_off, chunk, rec));
            }
        }
        pos += chunk;
    }

    if !misses.is_empty() {
        const MAX_COALESCE: u64 = 256 * 1024;
        misses.sort_unstable_by_key(|m| m.3.offset);
        let mut run_buf: Vec<u8> = Vec::new();
        let mut i = 0usize;
        while i < misses.len() {
            let run_start = misses[i].3.offset;
            let mut alloc_end = run_start + misses[i].3.alloc_len;
            let mut read_end = run_start + EXTENT_HEADER_SIZE as u64 + misses[i].3.payload_len as u64;
            let mut j = i + 1;
            while j < misses.len() {
                let next = misses[j].3;
                let next_read_end = next.offset + EXTENT_HEADER_SIZE as u64 + next.payload_len as u64;
                let cand_read_end = read_end.max(next_read_end);
                if next.offset <= alloc_end && cand_read_end - run_start <= MAX_COALESCE {
                    alloc_end = alloc_end.max(next.offset + next.alloc_len);
                    read_end = cand_read_end;
                    j += 1;
                } else {
                    break;
                }
            }
            let run_len = (read_end - run_start) as usize;
            if run_buf.len() < run_len {
                run_buf.resize(run_len, 0);
            }
            read_exact_at(&store.file, run_start, &mut run_buf[..run_len])?;
            for &(out_pos, blk_off, chunk, rec) in &misses[i..j] {
                let rel = (rec.offset - run_start) as usize;
                let used = EXTENT_HEADER_SIZE + rec.payload_len as usize;
                let payload = decode_verify_extent_slice_crc(&run_buf[rel..rel + used], rec)?;
                let avail = payload.len().saturating_sub(blk_off).min(chunk);
                if avail > 0 {
                    out[out_pos..out_pos + avail].copy_from_slice(&payload[blk_off..blk_off + avail]);
                }
                if populate_cache {
                    cache_put(&store.cache, rec.id, Arc::from(payload));
                }
            }
            i = j;
        }
    }
    Ok(out)
}

pub fn read_file_range(
    tree: &FsTree,
    store: &StorageState,
    path: &str,
    offset: u64,
    len: usize,
) -> RafsResult<Vec<u8>> {
    let node = lookup_node(tree, path)?;
    read_node_range(&node, store, offset, len)
}

pub fn read_file_all(tree: &FsTree, store: &StorageState, path: &str) -> RafsResult<Vec<u8>> {
    let node = lookup_node(tree, path)?;
    let NodeKind::File { size, .. } = &node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, path));
    };
    read_file_range(tree, store, path, 0, *size as usize)
}

pub fn read_file_all_verified(tree: &FsTree, store: &StorageState, path: &str) -> RafsResult<Vec<u8>> {
    let node = lookup_node(tree, path)?;
    let NodeKind::File { size, blocks, .. } = &node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, path));
    };
    let mut out = vec![0u8; *size as usize];
    for (&blk_idx, bref) in blocks {
        let ext = get_extent(store, bref.extent_id)?;
        let start = (blk_idx as usize) * BLOCK_SIZE;
        let end = (start + ext.len()).min(out.len());
        if start < end {
            out[start..end].copy_from_slice(&ext[..end - start]);
        }
    }
    Ok(out)
}


pub fn prehash_aligned_blocks(offset: u64, data: &[u8]) -> Option<Vec<(Hash32, String, u32)>> {
    if data.is_empty() || (offset as usize) % BLOCK_SIZE != 0 {
        return None;
    }
    if data.len() >= 32 * 1024 {
        let out: Vec<(Hash32, String, u32)> = data
            .par_chunks(BLOCK_SIZE)
            .map(|chunk| {
                let sha = compute_sha256(chunk);
                let sha_hex = hash_to_hex(&sha);
                let crc = compute_crc32c(chunk);
                (sha, sha_hex, crc)
            })
            .collect();
        return Some(out);
    }
    let mut out = Vec::with_capacity((data.len() + BLOCK_SIZE - 1) / BLOCK_SIZE);
    for chunk in data.chunks(BLOCK_SIZE) {
        let sha = compute_sha256(chunk);
        let sha_hex = hash_to_hex(&sha);
        let crc = compute_crc32c(chunk);
        out.push((sha, sha_hex, crc));
    }
    Some(out)
}

pub fn write_file_cow(
    tree: &FsTree,
    store: &mut StorageState,
    path: &str,
    offset: u64,
    data: &[u8],
    create_if_missing: bool,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(FsTree, WriteSummary)> {
    write_file_cow_owned(tree, store, None, path, offset, data, create_if_missing, enable_dedup, now)
}

pub fn write_file_cow_owned(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    data: &[u8],
    create_if_missing: bool,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(FsTree, WriteSummary)> {
    write_file_cow_owned_prehashed(tree, store, own_extents, path, offset, data, None, create_if_missing, enable_dedup, now)
}

fn lookup_node_ref<'a>(root: &'a FsNode, comps: &[String]) -> RafsResult<&'a FsNode> {
    let mut cur = root;
    for seg in comps {
        match &cur.kind {
            NodeKind::Dir { entries } => {
                cur = entries.get(seg).ok_or_else(|| {
                    RafsError::NotFound(format!("missing path segment '{seg}'"))
                })?;
            }
            _ => {
                return Err(RafsError::NotADirectory(
                    "non-directory component while traversing path".into(),
                ));
            }
        }
    }
    Ok(cur)
}

fn apply_file_write_mut(
    dir: &mut Arc<FsNode>,
    comps: &[String],
    offset: u64,
    data_len: usize,
    updated_blocks: &[(u64, BlockRef)],
    new_inode_id: InodeId,
    now: u64,
    replaced_extents: &mut Vec<ExtentId>,
) -> FileWriteDelta {
    let dir_mut = Arc::make_mut(dir);
    let head = &comps[0];
    let old_child_hash = match &dir_mut.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    let delta = if comps.len() == 1 {
        let NodeKind::Dir { entries } = &mut dir_mut.kind else {
            unreachable!("validated parent dir");
        };
        if let Some(existing_arc) = entries.get_mut(head) {
            let file_mut = Arc::make_mut(existing_arc);
            let mut min_blk = u64::MAX;
            let mut max_blk = 0u64;
            let (new_size, content_hash) = {
                let NodeKind::File { size, blocks, content_hash } = &mut file_mut.kind else {
                    unreachable!("validated regular file");
                };
                {
                    let bm = blocks.make_mut();
                    for (blk_idx, bref) in updated_blocks {
                        if *blk_idx < min_blk { min_blk = *blk_idx; }
                        if *blk_idx > max_blk { max_blk = *blk_idx; }
                        if let Some(old_ref) = bm.insert(*blk_idx, bref.clone()) {
                            replaced_extents.push(old_ref.extent_id);
                        }
                    }
                }
                if data_len > 0 {
                    *size = (*size).max(offset + data_len as u64);
                }
                if !updated_blocks.is_empty() || data_len > 0 {
                    let chunks_arc = file_mut.chunk_hashes.0.get_or_insert_with(|| {
                        Arc::new(compute_all_chunk_hashes(blocks))
                    });
                    if !updated_blocks.is_empty() {
                        let chunks_mut = Arc::make_mut(chunks_arc);
                        let start_cid = min_blk / CONTENT_CHUNK_BLOCKS;
                        let end_cid = max_blk / CONTENT_CHUNK_BLOCKS;
                        for cid in start_cid..=end_cid {
                            match compute_block_chunk_hash(cid, blocks) {
                                Some(h) => { chunks_mut.insert(cid, h); }
                                None => { chunks_mut.remove(&cid); }
                            }
                        }
                    }
                    *content_hash = compute_content_hash_from_chunks(*size, chunks_arc);
                }
                (*size, content_hash.clone())
            };
            file_mut.ctime_ms = now;
            file_mut.mtime_ms = now;
            file_mut.tree_hash =
                compute_node_tree_hash_with_owner(file_mut.mode, file_mut.uid, file_mut.gid, &file_mut.xattrs, &file_mut.kind);
            FileWriteDelta {
                inode_id: file_mut.inode_id,
                mode: file_mut.mode,
                uid: file_mut.uid,
                gid: file_mut.gid,
                ctime_ms: file_mut.ctime_ms,
                mtime_ms: file_mut.mtime_ms,
                nlink: file_mut.nlink,
                xattrs: file_mut.xattrs.clone(),
                size: new_size,
                updated_blocks: updated_blocks.to_vec(),
                content_hash,
                tree_hash: file_mut.tree_hash.clone(),
                own_extents_delta: Vec::new(),
            }
        } else {
            let mut blocks = BTreeMap::new();
            for (idx, bref) in updated_blocks {
                blocks.insert(*idx, bref.clone());
            }
            let new_size = if data_len == 0 { 0 } else { offset + data_len as u64 };
            let new_node =
                build_file_node(new_inode_id, 0o644, new_size, blocks, BTreeMap::new(), now);
            let content_hash = match &new_node.kind {
                NodeKind::File { content_hash, .. } => content_hash.clone(),
                _ => String::new(),
            };
            let delta = FileWriteDelta {
                inode_id: new_node.inode_id,
                mode: new_node.mode,
                uid: new_node.uid,
                gid: new_node.gid,
                ctime_ms: new_node.ctime_ms,
                mtime_ms: new_node.mtime_ms,
                nlink: new_node.nlink,
                xattrs: BTreeMap::new(),
                size: new_size,
                updated_blocks: updated_blocks.to_vec(),
                content_hash,
                tree_hash: new_node.tree_hash.clone(),
                own_extents_delta: Vec::new(),
            };
            entries.insert(head.clone(), new_node);
            delta
        }
    } else {
        let NodeKind::Dir { entries } = &mut dir_mut.kind else {
            unreachable!("validated parent dir");
        };
        let child = entries.get_mut(head).expect("validated parent child");
        apply_file_write_mut(
            child,
            &comps[1..],
            offset,
            data_len,
            updated_blocks,
            new_inode_id,
            now,
            replaced_extents,
        )
    };
    let new_child_hash = match &dir_mut.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    refresh_dir_hash_delta(dir_mut, head, old_child_hash.as_deref(), new_child_hash.as_deref(), now);
    delta
}

pub fn write_file_cow_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    data: &[u8],
    prehashed: Option<&[(Hash32, String, u32)]>,
    create_if_missing: bool,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(WriteSummary, FileWriteDelta)> {
    let comps = split_path_components(path)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot write to root '/'".into()));
    }
    validate_parent_dir_exists(&tree.root, &comps)?;
    if offset.checked_add(data.len() as u64).map_or(true, |e| e > i64::MAX as u64) {
        return Err(RafsError::FileTooLarge("write range exceeds i64::MAX".into()));
    }

    // Phase 1: read-only lookup & extent writes (ZERO tree mutation; clean rollback on any error).
    let (is_new, existing_for_rmw) = match lookup_node_ref(&tree.root, &comps) {
        Ok(node) => match &node.kind {
            NodeKind::File { .. } => (false, true),
            NodeKind::Dir { .. } => {
                return Err(RafsError::IsADirectory(format!("'{path}' is a directory")));
            }
            NodeKind::Symlink { .. } => {
                return Err(RafsError::InvalidArgument(format!("'{path}' is a symlink")));
            }
        },
        Err(RafsError::NotFound(_)) if create_if_missing => (true, false),
        Err(e) => return Err(e),
    };

    let mut newly_written_extents: Vec<ExtentId> = Vec::new();
    let mut updated_blocks: Vec<(u64, BlockRef)> =
        Vec::with_capacity((data.len() / BLOCK_SIZE) + 2);
    let mut cow_blocks_written = 0usize;
    let mut dedup_hits = 0usize;
    let mut pos = 0usize;

    // Fast path: aligned multi-block writes batch all full 4 KiB blocks into coalesced pwrite syscalls.
    if (offset as usize) % BLOCK_SIZE == 0 && data.len() >= 2 * BLOCK_SIZE {
        let full_blocks = data.len() / BLOCK_SIZE;
        let full_bytes = full_blocks * BLOCK_SIZE;
        let local_pre;
        let hashes: &[(Hash32, String, u32)] = match prehashed {
            Some(v) if v.len() >= full_blocks => &v[..full_blocks],
            _ => {
                local_pre = prehash_aligned_blocks(offset, &data[..full_bytes]).unwrap_or_default();
                &local_pre
            }
        };
        let mut batch: Vec<PrehashedSlice<'_>> = Vec::with_capacity(full_blocks);
        for i in 0..full_blocks {
            let (sha, ref hex, crc) = hashes[i];
            batch.push(PrehashedSlice {
                data: &data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE],
                sha,
                sha_hex: hex.as_str(),
                crc,
            });
        }
        let batch_res = put_extents_batch_prehashed_slices(store, &batch, enable_dedup)?;
        let base_blk = offset / BLOCK_SIZE as u64;
        for (i, (new_eid, is_hit)) in batch_res.into_iter().enumerate() {
            newly_written_extents.push(new_eid);
            if is_hit { dedup_hits += 1; }
            cow_blocks_written += 1;
            updated_blocks.push((
                base_blk + i as u64,
                BlockRef {
                    extent_id: new_eid,
                    len: BLOCK_SIZE as u32,
                    sha256_hex: hashes[i].1.clone(),
                },
            ));
        }
        pos = full_bytes;
    }

    while pos < data.len() {
        let cur_off = offset + pos as u64;
        let blk_idx = cur_off / BLOCK_SIZE as u64;
        let blk_off = (cur_off % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - blk_off).min(data.len() - pos);

        let existing_eid = if existing_for_rmw && !(blk_off == 0 && chunk == BLOCK_SIZE) {
            if let Ok(node) = lookup_node_ref(&tree.root, &comps) {
                if let NodeKind::File { blocks, .. } = &node.kind {
                    blocks.get(&blk_idx).map(|b| b.extent_id)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let (put_res, sha_hex, blk_len) = if blk_off == 0 && chunk == BLOCK_SIZE {
            let slice = &data[pos..pos + BLOCK_SIZE];
            let pre_idx = pos / BLOCK_SIZE;
            if let Some((sha, hex, crc)) = prehashed.and_then(|v| v.get(pre_idx)) {
                (
                    put_extent_prehashed(store, slice, *sha, hex.clone(), *crc, enable_dedup),
                    hex.clone(),
                    BLOCK_SIZE as u32,
                )
            } else {
                let sha = compute_sha256(slice);
                let hex = hash_to_hex(&sha);
                let crc = compute_crc32c(slice);
                (
                    put_extent_prehashed(store, slice, sha, hex.clone(), crc, enable_dedup),
                    hex,
                    BLOCK_SIZE as u32,
                )
            }
        } else {
            let mut buf = if let Some(old_eid) = existing_eid {
                let mut prev = match get_extent(store, old_eid) {
                    Ok(v) => v,
                    Err(e) => {
                        for eid in newly_written_extents { let _ = dec_ref(store, eid); }
                        return Err(e);
                    }
                };
                if prev.len() < blk_off + chunk {
                    prev.resize(blk_off + chunk, 0);
                }
                prev
            } else {
                vec![0u8; blk_off + chunk]
            };
            buf[blk_off..blk_off + chunk].copy_from_slice(&data[pos..pos + chunk]);
            let pre_idx = pos / BLOCK_SIZE;
            let pre_entry = if blk_off == 0 && buf.len() == chunk {
                prehashed.and_then(|v| v.get(pre_idx))
            } else {
                None
            };
            if let Some((sha, hex, crc)) = pre_entry {
                (
                    put_extent_prehashed(store, &buf, *sha, hex.clone(), *crc, enable_dedup),
                    hex.clone(),
                    buf.len() as u32,
                )
            } else {
                let sha = compute_sha256(&buf);
                let hex = hash_to_hex(&sha);
                let crc = compute_crc32c(&buf);
                (
                    put_extent_prehashed(store, &buf, sha, hex.clone(), crc, enable_dedup),
                    hex,
                    buf.len() as u32,
                )
            }
        };

        let (new_eid, is_hit) = match put_res {
            Ok(pair) => pair,
            Err(e) => {
                for eid in newly_written_extents { let _ = dec_ref(store, eid); }
                return Err(e);
            }
        };
        newly_written_extents.push(new_eid);
        if is_hit { dedup_hits += 1; }
        cow_blocks_written += 1;
        updated_blocks.push((
            blk_idx,
            BlockRef { extent_id: new_eid, len: blk_len, sha256_hex: sha_hex },
        ));
        pos += chunk;
    }

    // Phase 2: infallible O(1)/O(k log B) in-place or COW tree update via Arc::make_mut.
    let alloc_inode = tree.next_inode_id;
    let mut replaced_extents: Vec<ExtentId> = Vec::new();
    let mut delta = apply_file_write_mut(
        &mut tree.root,
        &comps,
        offset,
        data.len(),
        &updated_blocks,
        alloc_inode,
        now,
        &mut replaced_extents,
    );
    if is_new && tree.next_inode_id <= delta.inode_id {
        tree.next_inode_id = delta.inode_id + 1;
    }

    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let track_own = own_extents.is_some();
    for new_eid in newly_written_extents {
        record_own_acquire(&mut own_extents, new_eid);
        if track_own {
            *own_delta_map.entry(new_eid).or_insert(0) += 1;
        }
    }
    for old_eid in replaced_extents {
        let was_owned = own_extents
            .as_deref()
            .map(|m| m.contains_key(&old_eid))
            .unwrap_or(false);
        let _ = release_extent_with_owner(store, &mut own_extents, old_eid);
        if was_owned {
            *own_delta_map.entry(old_eid).or_insert(0) -= 1;
        }
    }
    if track_own {
        delta.own_extents_delta = own_delta_map
            .into_iter()
            .filter(|&(_, d)| d != 0)
            .collect();
    }

    let summary = WriteSummary {
        bytes_written: data.len(),
        new_size: delta.size,
        cow_blocks_written,
        dedup_hits,
        content_hash: delta.content_hash.clone(),
    };
    Ok((summary, delta))
}

pub fn write_file_cow_owned_prehashed(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    offset: u64,
    data: &[u8],
    prehashed: Option<&[(Hash32, String, u32)]>,
    create_if_missing: bool,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(FsTree, WriteSummary)> {
    let mut cloned = tree.clone();
    let (summary, _) = write_file_cow_in_place(
        &mut cloned,
        store,
        own_extents,
        path,
        offset,
        data,
        prehashed,
        create_if_missing,
        enable_dedup,
        now,
    )?;
    Ok((cloned, summary))
}

pub use crate::truncate_io::{truncate_file_cow, truncate_file_cow_in_place, truncate_file_cow_owned};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::empty_tree;
    use rafs_core::DEFAULT_WAL_REGION_SIZE;
    use rafs_storage::create_container;
    use tempfile::tempdir;

    #[test]
    fn partial_block_cow_preserves_untouched_blocks_and_sparse_truncate() {
        let dir = tempdir().unwrap();
        let mut store = create_container(&dir.path().join("io.rafs"), DEFAULT_WAL_REGION_SIZE).unwrap();
        let t0 = empty_tree();
        let initial = vec![b'A'; 8192];
        let (t1, sum1) = write_file_cow(&t0, &mut store, "/big.bin", 0, &initial, true, true, 1).unwrap();
        assert_eq!(sum1.cow_blocks_written, 2);
        assert_eq!(sum1.dedup_hits, 1);

        let (t2, sum2) = write_file_cow(&t1, &mut store, "/big.bin", 4096, b"HELLO", false, true, 2).unwrap();
        assert_eq!(sum2.cow_blocks_written, 1);
        let read_back = read_file_all(&t2, &store, "/big.bin").unwrap();
        assert_eq!(&read_back[0..4096], &[b'A'; 4096][..]);
        assert_eq!(&read_back[4096..4101], b"HELLO");
        assert_eq!(&read_back[4101..8192], &[b'A'; 4091][..]);

        let t3 = truncate_file_cow(&t2, &mut store, "/big.bin", 4101, true, 3).unwrap();
        assert_eq!(read_file_all(&t3, &store, "/big.bin").unwrap().len(), 4101);
        let t4 = truncate_file_cow(&t3, &mut store, "/big.bin", 12000, true, 4).unwrap();
        let grown = read_file_all(&t4, &store, "/big.bin").unwrap();
        assert_eq!(grown.len(), 12000);
        assert_eq!(&grown[4101..12000], &vec![0u8; 12000 - 4101][..]);
    }
}
