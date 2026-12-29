use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{acquire_extents_batch_with_owner, release_extents_batch_with_owner};
use crate::cow_io::{read_node_range, write_file_cow_in_place};
use crate::tree::{
    collect_tree_extents, compute_all_chunk_hashes, compute_content_hash_from_chunks,
    compute_node_tree_hash_with_owner, lookup_node, replace_node_at_mut, BlockRef, ChunkHashCache,
    FsNode, FsTree, NodeKind,
};
use ahash::AHashMap;
use rafs_core::{
    compute_sha256, hash_to_hex, normalize_path, split_path_components, ExtentId, RafsError,
    RafsResult, BLOCK_SIZE,
};
use rafs_storage::{dec_refs_batch, get_extent, inc_refs_batch, put_extent, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflinkStats {
    pub shared_blocks: usize,
    pub copied_edge_bytes: usize,
    pub cloned_bytes: u64,
}

fn count_extents_slice(eids: &[ExtentId]) -> Vec<(ExtentId, u64)> {
    let mut map: AHashMap<ExtentId, u64> = AHashMap::with_capacity(eids.len());
    for &eid in eids {
        *map.entry(eid).or_insert(0) += 1;
    }
    map.into_iter().collect()
}

fn validate_parent_dir_exists(root: &Arc<FsNode>, comps: &[String]) -> RafsResult<()> {
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("reflink target cannot be '/'".into()));
    }
    let mut cur = root;
    for comp in &comps[..comps.len() - 1] {
        let NodeKind::Dir { entries } = &cur.kind else {
            return Err(RafsError::NotADirectory(format!("parent '{comp}' is not a directory")));
        };
        let next = entries
            .get(comp)
            .ok_or_else(|| RafsError::NotFound(format!("parent directory component '{comp}' not found")))?;
        if !matches!(next.kind, NodeKind::Dir { .. }) {
            return Err(RafsError::NotADirectory(format!("parent '{comp}' is not a directory")));
        }
        cur = next;
    }
    Ok(())
}

fn finalize_own_delta_batch(
    store: &mut StorageState,
    own_extents: &mut Option<&mut OwnExtentMap>,
    bumped_pairs: &[(ExtentId, u64)],
    replaced_pairs: &[(ExtentId, u64)],
    need_own_delta: bool,
) -> RafsResult<Vec<(ExtentId, i64)>> {
    let emit_delta = need_own_delta && own_extents.is_some();
    let mut own_delta_map: AHashMap<ExtentId, i64> = if emit_delta {
        AHashMap::with_capacity(bumped_pairs.len() + replaced_pairs.len())
    } else {
        AHashMap::new()
    };
    if !bumped_pairs.is_empty() {
        acquire_extents_batch_with_owner(own_extents, bumped_pairs);
        if emit_delta {
            for &(eid, cnt) in bumped_pairs {
                *own_delta_map.entry(eid).or_insert(0) += cnt as i64;
            }
        }
    }
    if !replaced_pairs.is_empty() {
        let dec_own = release_extents_batch_with_owner(store, own_extents, replaced_pairs)?;
        if emit_delta {
            for (eid, cnt) in dec_own {
                *own_delta_map.entry(eid).or_insert(0) -= cnt as i64;
            }
        }
    }
    Ok(if emit_delta {
        own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect()
    } else {
        Vec::new()
    })
}

pub fn clone_file_cow(
    tree: &FsTree,
    store: &mut StorageState,
    src_path: &str,
    dst_path: &str,
    now: u64,
) -> RafsResult<(FsTree, ReflinkStats)> {
    clone_file_cow_owned(tree, store, None, src_path, dst_path, now)
}

pub fn clone_file_cow_owned(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    src_path: &str,
    dst_path: &str,
    now: u64,
) -> RafsResult<(FsTree, ReflinkStats)> {
    let mut cloned = tree.clone();
    let (stats, _, _) = clone_file_cow_in_place(&mut cloned, store, own_extents, src_path, dst_path, now)?;
    Ok((cloned, stats))
}

pub fn clone_file_cow_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    src_path: &str,
    dst_path: &str,
    now: u64,
) -> RafsResult<(ReflinkStats, Option<Arc<FsNode>>, Vec<(ExtentId, i64)>)> {
    let src_node = lookup_node(tree, src_path)?;
    let NodeKind::File { size, blocks, content_hash } = &src_node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&src_node.kind, src_path));
    };
    if normalize_path(src_path)? == normalize_path(dst_path)? {
        return Ok((
            ReflinkStats {
                shared_blocks: blocks.len(),
                copied_edge_bytes: 0,
                cloned_bytes: *size,
            },
            None,
            Vec::new(),
        ));
    }
    let dst_comps = split_path_components(dst_path)?;
    validate_parent_dir_exists(&tree.root, &dst_comps)?;
    let existing_dst = lookup_node(tree, dst_path).ok();
    if let Some(ref existing) = existing_dst {
        if matches!(existing.kind, NodeKind::Dir { .. }) {
            return Err(RafsError::IsADirectory(format!(
                "reflink target '{dst_path}' is a directory"
            )));
        }
    }

    let bumped_pairs = blocks.extent_counts_cached().to_vec();
    if !bumped_pairs.is_empty() {
        inc_refs_batch(store, &bumped_pairs)?;
    }

    let id = tree.next_inode_id;
    let shared_blocks = blocks.len();
    let cloned_bytes = *size;
    let kind = NodeKind::File {
        size: *size,
        blocks: blocks.clone(),
        content_hash: content_hash.clone(),
    };
    let mode = src_node.mode;
    let uid = src_node.uid;
    let gid = src_node.gid;
    let xattrs = src_node.xattrs.clone();
    let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind);
    let chunk_hashes = src_node.chunk_hashes.clone();
    drop(src_node);

    let new_node = Arc::new(FsNode {
        inode_id: id,
        mode,
        uid,
        gid,
        ctime_ms: now,
        mtime_ms: now,
        nlink: 1,
        xattrs,
        kind,
        tree_hash,
        chunk_hashes,
        dir_acc: Default::default(),
    });
    if let Err(e) = replace_node_at_mut(&mut tree.root, &dst_comps, Some(Arc::clone(&new_node)), now) {
        if !bumped_pairs.is_empty() {
            let _ = dec_refs_batch(store, &bumped_pairs);
        }
        return Err(e);
    }
    tree.next_inode_id = id + 1;

    let mut replaced_pairs = Vec::new();
    if let Some(old_dst) = existing_dst {
        if old_dst.nlink > 1 {
            crate::posix_dir_mut::sync_inode_nlink_in_place(
                &mut tree.root,
                old_dst.inode_id,
                old_dst.nlink.saturating_sub(1).max(1),
                now,
            );
        }
        let mut old_cnts = BTreeMap::new();
        collect_tree_extents(&old_dst, &mut old_cnts);
        replaced_pairs.extend(old_cnts);
    }
    let own_delta = finalize_own_delta_batch(store, &mut own_extents, &bumped_pairs, &replaced_pairs, true)?;
    Ok((
        ReflinkStats { shared_blocks, copied_edge_bytes: 0, cloned_bytes },
        Some(new_node),
        own_delta,
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn clone_range_cow(
    tree: &FsTree,
    store: &mut StorageState,
    src_path: &str,
    src_off: u64,
    dst_path: &str,
    dst_off: u64,
    len: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(FsTree, ReflinkStats)> {
    clone_range_cow_owned(tree, store, None, src_path, src_off, dst_path, dst_off, len, enable_dedup, now)
}

#[allow(clippy::too_many_arguments)]
pub fn clone_range_cow_owned(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    src_path: &str,
    src_off: u64,
    dst_path: &str,
    dst_off: u64,
    len: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(FsTree, ReflinkStats)> {
    let mut cloned = tree.clone();
    let (stats, _, _) = clone_range_cow_in_place(
        &mut cloned, store, own_extents, src_path, src_off, dst_path, dst_off, len, enable_dedup, now,
    )?;
    Ok((cloned, stats))
}

#[allow(clippy::too_many_arguments)]
pub fn clone_range_cow_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    src_path: &str,
    src_off: u64,
    dst_path: &str,
    dst_off: u64,
    len: u64,
    enable_dedup: bool,
    now: u64,
) -> RafsResult<(ReflinkStats, Option<Arc<FsNode>>, Vec<(ExtentId, i64)>)> {
    let src_node = lookup_node(tree, src_path)?;
    let same_file = normalize_path(src_path)? == normalize_path(dst_path)?;
    clone_range_from_node_in_place(
        &src_node, same_file, tree, store, own_extents, src_off, dst_path, dst_off, len, enable_dedup, true, now,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn clone_range_from_node_in_place(
    src_node: &Arc<FsNode>,
    same_file: bool,
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    src_off: u64,
    dst_path: &str,
    dst_off: u64,
    len: u64,
    enable_dedup: bool,
    need_own_delta: bool,
    now: u64,
) -> RafsResult<(ReflinkStats, Option<Arc<FsNode>>, Vec<(ExtentId, i64)>)> {
    let NodeKind::File {
        size: src_size,
        blocks: src_blocks,
        content_hash: src_content_hash,
    } = &src_node.kind
    else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&src_node.kind, "clone_range source"));
    };
    if src_off >= *src_size || len == 0 {
        return Ok((
            ReflinkStats { shared_blocks: 0, copied_edge_bytes: 0, cloned_bytes: 0 },
            None,
            Vec::new(),
        ));
    }
    let effective_len = (*src_size - src_off).min(len);
    if dst_off.checked_add(effective_len).map_or(true, |e| e > i64::MAX as u64) {
        return Err(RafsError::FileTooLarge("clone_range destination exceeds i64::MAX".into()));
    }
    let bs = BLOCK_SIZE as u64;

    if same_file && src_off == dst_off {
        return Ok((
            ReflinkStats {
                shared_blocks: ((effective_len + bs - 1) / bs) as usize,
                copied_edge_bytes: 0,
                cloned_bytes: effective_len,
            },
            None,
            Vec::new(),
        ));
    }

    if src_off % bs == 0 && dst_off % bs == 0 {
        let dst_comps = split_path_components(dst_path)?;
        validate_parent_dir_exists(&tree.root, &dst_comps)?;
        let (inode_id, mode, uid, gid, nlink, old_size, old_blocks_opt, xattrs, mut next_inode) =
            match lookup_node(tree, dst_path) {
                Ok(n) => match &n.kind {
                    NodeKind::File { size, blocks, .. } => (
                        n.inode_id, n.mode, n.uid, n.gid, n.nlink, *size,
                        Some(blocks.clone()), n.xattrs.clone(), tree.next_inode_id,
                    ),
                    k => return Err(crate::fast_bugfix_r18::non_file_kind_err(k, dst_path)),
                },
                Err(RafsError::NotFound(_)) => {
                    let id = tree.next_inode_id;
                    (id, 0o644, 0, 0, 1, 0, None, BTreeMap::new(), id + 1)
                }
                Err(e) => return Err(e),
            };

        // Fast single-clone full-file reflink: zero chunk SHA-256 + batched refcounts + optional own_delta!
        let is_full_replace = src_off == 0 && dst_off == 0 && effective_len == *src_size && old_size <= *src_size;
        if is_full_replace {
            let bumped_slice = src_blocks.extent_counts_cached();
            if !bumped_slice.is_empty() {
                inc_refs_batch(store, bumped_slice)?;
            }
            let replaced_pairs: &[(ExtentId, u64)] = old_blocks_opt
                .as_ref()
                .map(|b| b.extent_counts_cached())
                .unwrap_or(&[]);
            let shared_blocks = src_blocks.len();
            let kind = NodeKind::File {
                size: *src_size,
                blocks: src_blocks.clone(),
                content_hash: src_content_hash.clone(),
            };
            let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind);
            let node = Arc::new(FsNode {
                inode_id,
                mode,
                uid,
                gid,
                ctime_ms: now,
                mtime_ms: now,
                nlink,
                xattrs,
                kind,
                tree_hash,
                chunk_hashes: src_node.chunk_hashes.clone(),
                dir_acc: Default::default(),
            });
            if let Err(e) = replace_node_at_mut(&mut tree.root, &dst_comps, Some(Arc::clone(&node)), now) {
                if !bumped_slice.is_empty() {
                    let _ = dec_refs_batch(store, bumped_slice);
                }
                return Err(e);
            }
            if next_inode <= inode_id {
                next_inode = inode_id + 1;
            }
            tree.next_inode_id = next_inode;
            let own_delta = finalize_own_delta_batch(store, &mut own_extents, bumped_slice, replaced_pairs, need_own_delta)?;
            return Ok((
                ReflinkStats { shared_blocks, copied_edge_bytes: 0, cloned_bytes: effective_len },
                Some(node),
                own_delta,
            ));
        }

        let mut dst_blocks = old_blocks_opt.map(|b| (*b).clone()).unwrap_or_default();
        let full_blks = effective_len / bs;
        let tail_rem = (effective_len % bs) as usize;
        let can_share_tail = tail_rem > 0
            && src_off + effective_len == *src_size
            && dst_off + effective_len >= old_size;
        let share_blks = if can_share_tail { full_blks + 1 } else { full_blks };
        let src_start = src_off / bs;
        let dst_start = dst_off / bs;
        let mut bumped = Vec::with_capacity(share_blks as usize + 1);
        let mut replaced = Vec::new();
        let mut shared_blocks = 0usize;
        let mut copied_edge_bytes = 0usize;

        for i in 0..share_blks {
            let d_idx = dst_start + i;
            if let Some(sb) = src_blocks.get(&(src_start + i)) {
                bumped.push(sb.extent_id);
                if let Some(old) = dst_blocks.insert(d_idx, sb.clone()) {
                    replaced.push(old.extent_id);
                }
                shared_blocks += 1;
            } else if let Some(old) = dst_blocks.remove(&d_idx) {
                replaced.push(old.extent_id);
            }
        }
        let mut bumped_pairs = count_extents_slice(&bumped);
        if !bumped_pairs.is_empty() {
            inc_refs_batch(store, &bumped_pairs)?;
        }

        // R5-BUG-01: Partial tail block when dst extends past dst_off + effective_len must RMW.
        if tail_rem > 0 && !can_share_tail {
            let s_idx = src_start + full_blks;
            let d_idx = dst_start + full_blks;
            let src_tail = match src_blocks.get(&s_idx) {
                Some(sb) => match get_extent(store, sb.extent_id) {
                    Ok(v) => v,
                    Err(e) => {
                        if !bumped_pairs.is_empty() { let _ = dec_refs_batch(store, &bumped_pairs); }
                        return Err(e);
                    }
                },
                None => Vec::new(),
            };
            let mut dst_buf = match dst_blocks.get(&d_idx) {
                Some(db) => match get_extent(store, db.extent_id) {
                    Ok(v) => v,
                    Err(e) => {
                        if !bumped_pairs.is_empty() { let _ = dec_refs_batch(store, &bumped_pairs); }
                        return Err(e);
                    }
                },
                None => Vec::new(),
            };
            if dst_buf.len() < tail_rem {
                dst_buf.resize(tail_rem, 0);
            }
            let copy_len = src_tail.len().min(tail_rem);
            if copy_len > 0 {
                dst_buf[..copy_len].copy_from_slice(&src_tail[..copy_len]);
            }
            if copy_len < tail_rem {
                dst_buf[copy_len..tail_rem].fill(0);
            }
            let (new_eid, _) = match put_extent(store, &dst_buf, enable_dedup) {
                Ok(pair) => pair,
                Err(e) => {
                    if !bumped_pairs.is_empty() { let _ = dec_refs_batch(store, &bumped_pairs); }
                    return Err(e);
                }
            };
            bumped_pairs.push((new_eid, 1));
            let sha_hex = hash_to_hex(&compute_sha256(&dst_buf));
            if let Some(old) = dst_blocks.insert(
                d_idx,
                BlockRef { extent_id: new_eid, len: dst_buf.len() as u32, sha256_hex: sha_hex },
            ) {
                replaced.push(old.extent_id);
            }
            copied_edge_bytes = tail_rem;
        }

        let new_size = old_size.max(dst_off + effective_len);
        let chunks = compute_all_chunk_hashes(&dst_blocks);
        let content_hash = compute_content_hash_from_chunks(new_size, &chunks);
        let kind = NodeKind::File { size: new_size, blocks: crate::tree::BlockMap::from(dst_blocks), content_hash };
        let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind);
        let node = Arc::new(FsNode {
            inode_id,
            mode,
            uid,
            gid,
            ctime_ms: now,
            mtime_ms: now,
            nlink,
            xattrs,
            kind,
            tree_hash,
            chunk_hashes: ChunkHashCache(Some(Arc::new(chunks))),
            dir_acc: Default::default(),
        });
        if let Err(e) = replace_node_at_mut(&mut tree.root, &dst_comps, Some(Arc::clone(&node)), now) {
            if !bumped_pairs.is_empty() {
                let _ = dec_refs_batch(store, &bumped_pairs);
            }
            return Err(e);
        }
        if next_inode <= inode_id {
            next_inode = inode_id + 1;
        }
        tree.next_inode_id = next_inode;
        let replaced_pairs = count_extents_slice(&replaced);
        let own_delta = finalize_own_delta_batch(store, &mut own_extents, &bumped_pairs, &replaced_pairs, need_own_delta)?;
        return Ok((
            ReflinkStats { shared_blocks, copied_edge_bytes, cloned_bytes: effective_len },
            Some(node),
            own_delta,
        ));
    }

    let bytes = read_node_range(src_node, store, src_off, effective_len as usize)?;
    let (_, delta) = write_file_cow_in_place(
        tree, store, own_extents, dst_path, dst_off, &bytes, None, true, enable_dedup, now,
    )?;
    let updated_node = lookup_node(tree, dst_path)?;
    Ok((
        ReflinkStats {
            shared_blocks: 0,
            copied_edge_bytes: bytes.len(),
            cloned_bytes: bytes.len() as u64,
        },
        Some(updated_node),
        delta.own_extents_delta,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow_io::{read_file_all, write_file_cow};
    use crate::tree::empty_tree;
    use rafs_core::DEFAULT_WAL_REGION_SIZE;
    use rafs_storage::create_container;
    use tempfile::tempdir;

    #[test]
    fn reflink_shares_extents_zero_copy_and_isolates_cow_writes() {
        let dir = tempdir().unwrap();
        let mut store = create_container(&dir.path().join("rl.rafs"), DEFAULT_WAL_REGION_SIZE).unwrap();
        let t0 = empty_tree();
        let data: Vec<u8> = (0..16384u32).map(|i| (i % 251) as u8).collect();
        let (t1, _) = write_file_cow(&t0, &mut store, "/model.bin", 0, &data, true, false, 1).unwrap();
        let extents_before = store.extents.len();
        assert_eq!(extents_before, 4);

        let (t2, stats) = clone_file_cow(&t1, &mut store, "/model.bin", "/clone.bin", 2).unwrap();
        assert_eq!(stats.shared_blocks, 4);
        assert_eq!(stats.copied_edge_bytes, 0);
        assert_eq!(store.extents.len(), extents_before);
        for rec in store.extents.values() {
            assert_eq!(rec.refcount, 2);
        }

        let (t3, _) = write_file_cow(&t2, &mut store, "/clone.bin", 4096, b"PATCH", false, false, 3).unwrap();
        assert_eq!(store.extents.len(), extents_before + 1);
        assert_eq!(read_file_all(&t3, &store, "/model.bin").unwrap(), data);
        let cloned = read_file_all(&t3, &store, "/clone.bin").unwrap();
        assert_eq!(&cloned[4096..4101], b"PATCH");
        assert_eq!(&cloned[0..4096], &data[0..4096]);
    }
}
