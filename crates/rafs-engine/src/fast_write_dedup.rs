use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::cow_io::WriteSummary;
use crate::dedup_index_disk::{
    bsearch_extent_record_on_disk, lookup_dedup_sha256_on_disk, probe_live_extent_for_dedup,
    read_verified_extent_payload_from_file, replay_wal_for_fast_write,
    DedupProbe, RBIN3_FLAG_DEDUP_INDEX,
};
use crate::fast_quota_inspect::check_fast_overlay_exclusive_quota;
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::state::{StorageDelta, WalMutation};
use crate::tree::{
    compute_file_content_hash, compute_node_tree_hash_with_owner, count_tree_inodes, lookup_node,
    validate_parent_dir_exists, BlockMap, BlockRef, NodeKind,
};
use crate::tree_reader::{read_rbin3_trees_with_head, resolve_node_blocks};
use crate::wal_codec::encode_wal_mutation;
use ahash::AHashMap;
use rafs_core::{
    compute_crc32c, compute_sha256, encode_extent_header, hash_to_hex, normalize_path, now_ms,
    split_path_components, AuditEvent, AuditOp, ExtentHeader, ExtentId, HealthState, RafsError,
    RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE, WAL_HEADER_SIZE,
};
use rafs_storage::{
    align_up, append_wal_record_raw, open_storage_rw_header, sync_container, write_all_at,
    ExtentRecord, EXTENT_ALIGN,
};
use std::collections::BTreeMap;
use std::path::Path;

const MAX_FAST_WRITE_BYTES: usize = 256 * 1024;
const MAX_FAST_OVERWRITE_OLD_SIZE: u64 = 256 * 1024;

#[allow(clippy::too_many_arguments)]
pub fn try_fast_write_file_v2(
    path: &Path,
    branch: &str,
    file_path: &str,
    offset: u64,
    data: &[u8],
    create_if_missing: bool,
    agent_id: Option<String>,
) -> RafsResult<Option<WriteSummary>> {
    if data.len() > MAX_FAST_WRITE_BYTES {
        return Ok(None);
    }
    if offset.checked_add(data.len() as u64).map_or(true, |e| e > i64::MAX as u64) {
        return Err(RafsError::FileTooLarge("write range exceeds i64::MAX".into()));
    }
    let norm = normalize_path(file_path)?;
    let comps = split_path_components(&norm)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot write to root directory '/'".into()));
    }
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(&file, &sb, false, None)?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) {
        return Ok(None);
    }
    if state.dedup_enabled
        && ((hdr.flags & RBIN3_FLAG_DEDUP_INDEX) == 0 || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0)
    {
        return Ok(None);
    }
    let ckpt_br_root = state.branches.get(branch).map(|b| std::sync::Arc::clone(&b.tree.root));
    let Some(mut wal) = replay_wal_for_fast_write(
        &file, &sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved,
    )? else {
        return Ok(None);
    };
    if !state.branches.contains_key(branch) {
        return Ok(None);
    }
    enforce_guardrails(&mut state, branch, GuardOp::Write, &norm, agent_id.clone())?;
    let br = &state.branches[branch];
    validate_parent_dir_exists(&br.tree.root, &comps)?;

    let (inode_id, next_inode_id, mode, uid, gid, xattrs, add_ino, old_size, old_blocks, old_hash, large_slice) =
        match lookup_node(&br.tree, &norm) {
            Ok(node) => match &node.kind {
                NodeKind::File { size, .. } if node.nlink == 1 && *size <= MAX_FAST_OVERWRITE_OLD_SIZE => {
                    let blks = if *size == 0 {
                        BTreeMap::new()
                    } else {
                        if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 { return Ok(None); }
                        if br.overlay_base_snap.is_some() && wal.uncertain_own_branches.contains(branch) { return Ok(None); }
                        resolve_node_blocks(&node, &buf, &blk_slices)?
                    };
                    (
                        node.inode_id, br.tree.next_inode_id, node.mode, node.uid, node.gid,
                        node.xattrs.clone(), 0u64, *size, blks, Some(node.tree_hash.clone()), None,
                    )
                }
                NodeKind::File { size, blocks, content_hash } if node.nlink == 1 && blocks.is_empty() && data.len() as u64 <= MAX_FAST_OVERWRITE_OLD_SIZE => {
                    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 { return Ok(None); }
                    if br.overlay_base_snap.is_some() && wal.uncertain_own_branches.contains(branch) { return Ok(None); }
                    let Some((blks, lbase)) = crate::fast_large_delta::prepare_large_write_base(&node, content_hash, &buf, &blk_slices, offset, data.len())? else { return Ok(None); };
                    (
                        node.inode_id, br.tree.next_inode_id, node.mode, node.uid, node.gid,
                        node.xattrs.clone(), 0u64, *size, blks, Some(node.tree_hash.clone()), Some(lbase),
                    )
                }
                NodeKind::Dir { .. } => return Err(RafsError::IsADirectory(format!("'{norm}' is a directory"))),
                NodeKind::Symlink { .. } => return Err(RafsError::InvalidArgument(format!("'{norm}' is a symlink"))),
                _ => return Ok(None),
            },
            Err(RafsError::NotFound(_)) if create_if_missing => (
                br.tree.next_inode_id, br.tree.next_inode_id + 1, 0o644, 0, 0,
                BTreeMap::new(), 1u64, 0u64, BTreeMap::new(), None, None,
            ),
            Err(e) => return Err(e),
        };

    if br.meta.quota.max_exclusive_bytes.is_some()
        && check_fast_overlay_exclusive_quota(
            &file, &sb, &hdr, &state, &wal, &buf, &blk_slices, init_eid, ckpt_br_root.as_ref(), branch, &old_blocks, offset, data,
        )?
        .is_none()
    {
        return Ok(None);
    }
    if let Some(max_inodes) = br.meta.quota.max_inodes {
        let req = count_tree_inodes(&br.tree.root).saturating_add(add_ino);
        if req > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: branch.to_string(),
                limit: max_inodes,
                requested: req,
            });
        }
    }

    let is_overlay = br.overlay_base_snap.is_some();
    let mut local_own = br.own_extents.clone();
    let mut new_extents: AHashMap<ExtentId, ExtentRecord> = AHashMap::new();
    let mut new_extent_order: Vec<ExtentId> = Vec::new();
    let mut local_dedup: AHashMap<String, ExtentId> = AHashMap::new();
    let mut refcount_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let mut blocks_map = old_blocks;
    let mut updated_blocks: Vec<(u64, BlockRef)> = Vec::new();
    let mut replaced_extents: Vec<ExtentId> = Vec::new();
    let mut local_dedup_hits = 0usize;

    let first_off = align_up(wal.next_off, EXTENT_ALIGN);
    let mut batch_buf: Vec<u8> = Vec::new();
    let mut pos = 0usize;

    while pos < data.len() {
        let cur = offset + pos as u64;
        let blk_idx = cur / BLOCK_SIZE as u64;
        let in_blk = (cur % BLOCK_SIZE as u64) as usize;
        let take = (BLOCK_SIZE - in_blk).min(data.len() - pos);

        let mut blk_buf = if !(in_blk == 0 && take == BLOCK_SIZE) {
            if let Some(old_ref) = blocks_map.get(&blk_idx) {
                let old_rec_opt = if wal.wal_removed.contains(&old_ref.extent_id) {
                    None
                } else if let Some(up) = wal.wal_upserted.get(&old_ref.extent_id) {
                    Some(up.clone())
                } else {
                    bsearch_extent_record_on_disk(&file, &sb, &hdr, old_ref.extent_id)?
                };
                let Some(old_rec) = old_rec_opt else {
                    return Ok(None);
                };
                let mut prev = read_verified_extent_payload_from_file(&file, &old_rec)?;
                if prev.len() < in_blk + take {
                    prev.resize(in_blk + take, 0);
                }
                prev
            } else {
                vec![0u8; in_blk + take]
            }
        } else {
            vec![0u8; BLOCK_SIZE]
        };
        blk_buf[in_blk..in_blk + take].copy_from_slice(&data[pos..pos + take]);

        let sha = compute_sha256(&blk_buf);
        let sha_hex = hash_to_hex(&sha);
        let crc = compute_crc32c(&blk_buf);

        let new_eid = if state.dedup_enabled {
            if let Some(&eid) = local_dedup.get(&sha_hex) {
                if let Some(rec) = new_extents.get_mut(&eid) {
                    rec.refcount = rec.refcount.saturating_add(1);
                }
                wal.dedup_hits = wal.dedup_hits.saturating_add(1);
                wal.dedup_saved = wal.dedup_saved.saturating_add(blk_buf.len() as u64);
                local_dedup_hits += 1;
                eid
            } else {
                let cand_eid = if let Some(&eid) = wal.wal_dedup.get(&sha_hex) {
                    Some(eid)
                } else {
                    lookup_dedup_sha256_on_disk(&file, &sb, &hdr, &sha)?
                };
                let mut existing_hit = None;
                if let Some(eid) = cand_eid {
                    match probe_live_extent_for_dedup(&file, &sb, &hdr, eid, &wal)? {
                        DedupProbe::Live(rec)
                            if rec.sha256_hex == sha_hex && rec.payload_len == blk_buf.len() as u32 =>
                        {
                            existing_hit = Some(eid);
                        }
                        DedupProbe::Uncertain => return Ok(None),
                        _ => {}
                    }
                }
                if let Some(eid) = existing_hit {
                    *refcount_delta_map.entry(eid).or_insert(0) += 1;
                    wal.dedup_hits = wal.dedup_hits.saturating_add(1);
                    wal.dedup_saved = wal.dedup_saved.saturating_add(blk_buf.len() as u64);
                    local_dedup_hits += 1;
                    eid
                } else {
                    let eid = wal.next_eid;
                    wal.next_eid = wal.next_eid.saturating_add(1);
                    let off = align_up(wal.next_off, EXTENT_ALIGN);
                    let alloc_len = align_up((EXTENT_HEADER_SIZE + blk_buf.len()) as u64, EXTENT_ALIGN);
                    let rel = (off - first_off) as usize;
                    if batch_buf.len() < rel { batch_buf.resize(rel, 0); }
                    let eh = ExtentHeader {
                        extent_id: eid, payload_len: blk_buf.len() as u32, crc32c: crc, sha256: sha, flags: 0,
                    };
                    batch_buf.extend_from_slice(&encode_extent_header(&eh));
                    batch_buf.extend_from_slice(&blk_buf);
                    wal.next_off = off + alloc_len;
                    new_extents.insert(eid, ExtentRecord {
                        id: eid, offset: off, alloc_len, payload_len: blk_buf.len() as u32,
                        crc32c: crc, sha256_hex: sha_hex.clone(), refcount: 1,
                    });
                    new_extent_order.push(eid);
                    local_dedup.insert(sha_hex.clone(), eid);
                    eid
                }
            }
        } else {
            let eid = wal.next_eid;
            wal.next_eid = wal.next_eid.saturating_add(1);
            let off = align_up(wal.next_off, EXTENT_ALIGN);
            let alloc_len = align_up((EXTENT_HEADER_SIZE + blk_buf.len()) as u64, EXTENT_ALIGN);
            let rel = (off - first_off) as usize;
            if batch_buf.len() < rel { batch_buf.resize(rel, 0); }
            let eh = ExtentHeader {
                extent_id: eid, payload_len: blk_buf.len() as u32, crc32c: crc, sha256: sha, flags: 0,
            };
            batch_buf.extend_from_slice(&encode_extent_header(&eh));
            batch_buf.extend_from_slice(&blk_buf);
            wal.next_off = off + alloc_len;
            new_extents.insert(eid, ExtentRecord {
                id: eid, offset: off, alloc_len, payload_len: blk_buf.len() as u32,
                crc32c: crc, sha256_hex: sha_hex.clone(), refcount: 1,
            });
            new_extent_order.push(eid);
            eid
        };

        if is_overlay {
            *local_own.entry(new_eid).or_insert(0) += 1;
            *own_delta_map.entry(new_eid).or_insert(0) += 1;
        }
        let bref = BlockRef { extent_id: new_eid, len: blk_buf.len() as u32, sha256_hex: sha_hex };
        if let Some(old_ref) = blocks_map.insert(blk_idx, bref.clone()) {
            replaced_extents.push(old_ref.extent_id);
        }
        updated_blocks.push((blk_idx, bref));
        pos += take;
    }

    if crate::fast_clone_large::apply_replaced_extents_with_clones(
        is_overlay, branch, init_eid, &replaced_extents,
        &mut local_own, &mut own_delta_map, &mut refcount_delta_map, &wal.large_clones,
    ).is_none() {
        return Ok(None);
    }

    let new_size = if data.is_empty() {
        old_size
    } else {
        old_size.max(offset.saturating_add(data.len() as u64))
    };
    let content_hash = match large_slice {
        Some(ref lbase) => match crate::fast_large_delta::compute_large_file_content_hash_with_overlay(
            &file, &sb, &hdr, &buf, lbase, new_size, &updated_blocks,
        )? {
            Some(h) => h,
            None => return Ok(None),
        },
        None => {
            if !crate::fast_bugfix_r18::hydrate_missing_block_shas(&mut blocks_map, &file, &sb, &hdr, &wal)? { return Ok(None); }
            compute_file_content_hash(new_size, &blocks_map)
        }
    };
    let kind_for_hash = NodeKind::File {
        size: new_size, blocks: BlockMap::from(blocks_map), content_hash: content_hash.clone(),
    };
    let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind_for_hash);
    let ts = now_ms();
    let cseq = state.content_seq.saturating_add(1);
    let cow_blocks_written = updated_blocks.len();

    let upserted_extents: Vec<ExtentRecord> = new_extent_order
        .into_iter()
        .filter_map(|eid| new_extents.remove(&eid))
        .collect();
    let refcount_deltas: Vec<(ExtentId, i64)> = refcount_delta_map
        .into_iter()
        .filter(|&(_, d)| d != 0)
        .collect();
    let storage_delta = if upserted_extents.is_empty() && refcount_deltas.is_empty() && local_dedup_hits == 0 {
        None
    } else {
        Some(StorageDelta {
            upserted_extents,
            removed_extents: Vec::new(),
            free_slots: None,
            next_extent_id: wal.next_eid,
            dedup_hits: wal.dedup_hits,
            dedup_saved_bytes: wal.dedup_saved,
            refcount_deltas,
        })
    };
    let own_extents_delta: Vec<(ExtentId, i64)> = own_delta_map
        .into_iter()
        .filter(|&(_, d)| d != 0)
        .collect();
    let audit = AuditEvent {
        seq: state.next_audit_seq,
        ts_ms: ts,
        branch: branch.to_string(),
        agent_id,
        op: AuditOp::Write,
        path: Some(norm.clone()),
        old_hash,
        new_hash: Some(tree_hash.clone()),
        detail: format!("wrote {} bytes ({cow_blocks_written} blocks)", data.len()),
    };
    let wal_mut = WalMutation::WriteFileBlocks {
        branch: branch.to_string(),
        path: norm,
        inode_id, mode, uid, gid,
        ctime_ms: ts, mtime_ms: ts, nlink: 1, xattrs,
        size: new_size,
        updated_blocks,
        content_hash: content_hash.clone(),
        tree_hash,
        next_inode_id,
        updated_at_ms: ts,
        content_seq: cseq,
        audit: Some(audit),
        storage_delta,
        own_extents_delta,
    };
    let payload = encode_wal_mutation(&wal_mut)?;
    let frame_size = WAL_HEADER_SIZE as u64 + payload.len() as u64 + 4;
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal.valid_end_offset.saturating_add(frame_size).saturating_add(4) > wal_end {
        return Ok(None);
    }
    if !batch_buf.is_empty() {
        write_all_at(&file, first_off, &batch_buf)?;
        sync_container(&file)?;
    }
    match append_wal_record_raw(
        &file, &sb, wal.valid_end_offset, wal.max_tx.saturating_add(1), wal.last_seq.saturating_add(1), &payload,
    ) {
        Ok(Some(_)) => Ok(Some(WriteSummary {
            bytes_written: data.len(),
            new_size,
            cow_blocks_written,
            dedup_hits: local_dedup_hits,
            content_hash,
        })),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(None),
        Err(e) => Err(e),
    }
}
