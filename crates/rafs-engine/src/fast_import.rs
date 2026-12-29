use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::bin_wire::{read_hash32_hex, read_string, read_u32, read_u8, take};
use crate::dedup_index_disk::{
    lookup_dedup_sha256_on_disk, probe_live_extent_for_dedup, replay_wal_for_fast_write,
    DedupProbe, RBIN3_FLAG_DEDUP_INDEX,
};
use crate::fast_export_wire::{decode_tree_v3_with_patches, TRANSFER_V3_MAGIC};
use crate::state::{open_volume_image, StorageDelta, WalMutation};
use crate::transfer::{import_stream, ImportReport};
use crate::tree::count_tree_inodes;
use crate::tree_reader::read_rbin3_trees_with_head;
use crate::wal_codec::encode_wal_mutation;
use crate::wal_replay_r12::{
    any_ref_has_hash, ImportDelta3WalOp,
};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_crc32c, compute_sha256, encode_extent_header, hash_to_hex, hex_to_hash, now_ms,
    validate_ref_name, AuditEvent, AuditOp, BranchMeta, ExtentHeader, ExtentId, Hash32,
    HealthState, QuotaPolicy, RafsError, RafsResult, SnapshotMeta, EXTENT_HEADER_SIZE,
    WAL_HEADER_SIZE,
};
use rafs_storage::{
    align_up, append_wal_record_raw, open_storage_rw_header, sync_container, write_all_at,
    ExtentRecord, EXTENT_ALIGN,
};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;

const MAX_FAST_IMPORT_EXTENTS: usize = 256;
const MAX_FAST_IMPORT_PAYLOAD_BYTES: usize = 1024 * 1024;
const MAX_FAST_IMPORT_DELTA_BYTES: usize = 512 * 1024;

pub fn try_fast_import_stream_v3(
    path: &Path,
    in_path: &Path,
    import_as_name: &str,
    as_branch: bool,
) -> RafsResult<Option<ImportReport>> {
    validate_ref_name(import_as_name)?;
    let raw = std::fs::read(in_path)?;
    if !raw.starts_with(TRANSFER_V3_MAGIC) {
        return Ok(None);
    }
    if raw.len() < 14 + 32 {
        return Err(RafsError::Corruption("truncated delta3 archive".into()));
    }
    let mlen = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
    let sig_start = 14usize.checked_add(mlen).ok_or_else(|| RafsError::Corruption("delta3 overflow".into()))?;
    let payload_start = sig_start.checked_add(32).ok_or_else(|| RafsError::Corruption("delta3 overflow".into()))?;
    if payload_start > raw.len() {
        return Err(RafsError::Corruption("truncated delta3 manifest".into()));
    }
    if &raw[sig_start..payload_start] != compute_sha256(&raw[..sig_start]).as_slice() {
        return Err(RafsError::Corruption("delta3 manifest SHA-256 verification failed".into()));
    }

    let mbuf = &raw[14..sig_start];
    let mut pos = 0usize;
    let source_ref = read_string(mbuf, &mut pos)?;
    let target_root_hash = read_hash32_hex(mbuf, &mut pos)?;
    let base_root_hash = if read_u8(mbuf, &mut pos)? != 0 { Some(read_hash32_hex(mbuf, &mut pos)?) } else { None };
    if read_u8(mbuf, &mut pos)? == 0 {
        return Ok(None);
    }
    let bh = base_root_hash.as_deref().ok_or_else(|| RafsError::Corruption("delta3 missing base_root_hash".into()))?;
    let tree_delta_start = pos;

    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(&file, &sb, false, None)?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    if state.dedup_enabled && (hdr.flags & RBIN3_FLAG_DEDUP_INDEX) == 0 {
        return Ok(None);
    }
    let Some(mut wal) = replay_wal_for_fast_write(
        &file, &sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved,
    )? else {
        return Ok(None);
    };
    if state.branches.contains_key(import_as_name) || state.snapshots.contains_key(import_as_name) {
        return Err(RafsError::AlreadyExists(format!("ref '{import_as_name}' already exists")));
    }
    let Some((base_snap_name, base_root, base_is_overlay)) =
        crate::fast_import_r19::find_base_snap_for_fast_import(&state, &wal, bh)
    else {
        if !any_ref_has_hash(&state, bh) {
            return Err(RafsError::Conflict(format!(
                "broken incremental chain: required base root_hash '{bh}' not found on destination volume"
            )));
        }
        return Ok(None);
    };

    let (tree, inline_ptrs, patched_map) = decode_tree_v3_with_patches(mbuf, &mut pos, &base_root, false)?;
    let tree_delta_bytes = mbuf[tree_delta_start..pos].to_vec();
    if tree_delta_bytes.len() > MAX_FAST_IMPORT_DELTA_BYTES {
        return Ok(None);
    }
    let ext_cnt = read_u32(mbuf, &mut pos)? as usize;
    if ext_cnt > MAX_FAST_IMPORT_EXTENTS {
        return Ok(None);
    }
    let mut ext_specs: Vec<(Hash32, u32, u32, usize)> = Vec::with_capacity(ext_cnt);
    let mut data_off = payload_start;
    let mut total_payload = 0usize;
    for _ in 0..ext_cnt {
        let mut sha = [0u8; 32];
        sha.copy_from_slice(take(mbuf, &mut pos, 32)?);
        let plen = read_u32(mbuf, &mut pos)?;
        let crc = read_u32(mbuf, &mut pos)?;
        let end = data_off.checked_add(plen as usize).ok_or_else(|| RafsError::Corruption("delta3 payload overflow".into()))?;
        if end > raw.len() {
            return Err(RafsError::Corruption("delta3 truncated extent payload".into()));
        }
        ext_specs.push((sha, plen, crc, data_off));
        data_off = end;
        total_payload += plen as usize;
    }
    if pos != mbuf.len() {
        return Err(RafsError::Corruption("delta3 manifest trailing bytes".into()));
    }
    if data_off != raw.len() {
        return Err(RafsError::Corruption(format!("delta3 trailing bytes: {} bytes", raw.len() - data_off)));
    }
    if total_payload > MAX_FAST_IMPORT_PAYLOAD_BYTES {
        return Ok(None);
    }

    let verify_one = |&(sha, plen, crc, off): &(Hash32, u32, u32, usize)| -> RafsResult<(Hash32, String, u32, &[u8])> {
        let slice = &raw[off..off + plen as usize];
        if compute_crc32c(slice) != crc {
            return Err(RafsError::Corruption(format!("delta3 extent CRC mismatch for {}", hash_to_hex(&sha))));
        }
        if compute_sha256(slice) != sha {
            return Err(RafsError::Corruption(format!("delta3 extent SHA-256 mismatch for {}", hash_to_hex(&sha))));
        }
        Ok((sha, hash_to_hex(&sha), crc, slice))
    };
    let verified = if ext_specs.len() > 4 {
        ext_specs.par_iter().map(verify_one).collect::<RafsResult<Vec<_>>>()?
    } else {
        ext_specs.iter().map(verify_one).collect::<RafsResult<Vec<_>>>()?
    };

    let mut inline_blocks: AHashMap<String, (u32, u64)> = AHashMap::new();
    crate::fast_delta_patch::collect_inline_or_patched_block_counts(&tree.root, &inline_ptrs, &patched_map, &mut inline_blocks)?;

    let mut payload_by_sha: AHashMap<String, (Hash32, u32, &[u8])> = AHashMap::with_capacity(verified.len());
    for (sha, sha_hex, crc, slice) in verified {
        payload_by_sha.entry(sha_hex).or_insert((sha, crc, slice));
    }

    let mut bindings: AHashMap<String, (ExtentId, u32)> = AHashMap::with_capacity(inline_blocks.len());
    let mut own_extents: BTreeMap<ExtentId, u64> = BTreeMap::new();
    let mut refcount_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let mut upserted_extents: Vec<ExtentRecord> = Vec::new();
    let (mut imported_cnt, mut reused_cnt) = (0usize, 0usize);
    let first_off = align_up(wal.next_off, EXTENT_ALIGN);
    let mut batch_buf: Vec<u8> = Vec::new();

    let mut nodedup_reused: AHashMap<String, ExtentId> = AHashMap::new();
    if !state.dedup_enabled {
        let mut missing_shas: AHashSet<Hash32> = AHashSet::new();
        for (sha_hex, &(expected_len, _)) in &inline_blocks {
            if !payload_by_sha.contains_key(sha_hex) {
                if let Some(&eid) = wal.wal_dedup.get(sha_hex) {
                    match probe_live_extent_for_dedup(&file, &sb, &hdr, eid, &wal)? {
                        DedupProbe::Live(rec) if rec.sha256_hex == *sha_hex && rec.payload_len == expected_len => {
                            nodedup_reused.insert(sha_hex.clone(), eid);
                            continue;
                        }
                        DedupProbe::Uncertain => return Ok(None),
                        _ => {}
                    }
                }
                missing_shas.insert(hex_to_hash(sha_hex)?);
            }
        }
        if !missing_shas.is_empty() {
            for (eid, sha, plen, _) in crate::fast_export::scan_rbin3_extents_by_shas(&file, &sb, &hdr, &missing_shas)? {
                let sh = hash_to_hex(&sha);
                if nodedup_reused.contains_key(&sh) { continue; }
                let Some(&(expected_len, _)) = inline_blocks.get(&sh) else { continue; };
                if plen != expected_len { continue; }
                match probe_live_extent_for_dedup(&file, &sb, &hdr, eid, &wal)? {
                    DedupProbe::Live(rec) if rec.sha256_hex == sh && rec.payload_len == expected_len => {
                        nodedup_reused.insert(sh, eid);
                    }
                    DedupProbe::Uncertain => return Ok(None),
                    _ => {}
                }
            }
        }
    }

    for (sha_hex, &(expected_len, ref_cnt)) in &inline_blocks {
        let existing_hit = if state.dedup_enabled {
            let sha = hex_to_hash(sha_hex)?;
            let cand_eid = match wal.wal_dedup.get(sha_hex) {
                Some(&eid) => Some(eid),
                None => lookup_dedup_sha256_on_disk(&file, &sb, &hdr, &sha)?,
            };
            let mut hit = None;
            if let Some(eid) = cand_eid {
                match probe_live_extent_for_dedup(&file, &sb, &hdr, eid, &wal)? {
                    DedupProbe::Live(rec) if rec.sha256_hex == *sha_hex && rec.payload_len == expected_len => {
                        hit = Some(eid);
                    }
                    DedupProbe::Uncertain => return Ok(None),
                    _ => {}
                }
            }
            hit
        } else if payload_by_sha.contains_key(sha_hex) {
            None
        } else {
            nodedup_reused.get(sha_hex).copied()
        };
        let eid = if let Some(eid) = existing_hit {
            *refcount_delta_map.entry(eid).or_insert(0) += ref_cnt as i64;
            if payload_by_sha.contains_key(sha_hex) {
                if state.dedup_enabled {
                    wal.dedup_hits = wal.dedup_hits.saturating_add(1);
                    wal.dedup_saved = wal.dedup_saved.saturating_add(expected_len as u64);
                }
                reused_cnt += 1;
            } else {
                reused_cnt += ref_cnt as usize;
            }
            eid
        } else if let Some(&(psha, crc, slice)) = payload_by_sha.get(sha_hex) {
            if slice.len() as u32 != expected_len {
                return Err(RafsError::Corruption(format!("delta3 payload length mismatch for {sha_hex}")));
            }
            let eid = wal.next_eid;
            wal.next_eid = wal.next_eid.saturating_add(1);
            let off = align_up(wal.next_off, EXTENT_ALIGN);
            let alloc_len = align_up((EXTENT_HEADER_SIZE + slice.len()) as u64, EXTENT_ALIGN);
            let rel = (off - first_off) as usize;
            if batch_buf.len() < rel { batch_buf.resize(rel, 0); }
            let eh = ExtentHeader { extent_id: eid, payload_len: slice.len() as u32, crc32c: crc, sha256: psha, flags: 0 };
            batch_buf.extend_from_slice(&encode_extent_header(&eh));
            batch_buf.extend_from_slice(slice);
            wal.next_off = off + alloc_len;
            upserted_extents.push(ExtentRecord {
                id: eid, offset: off, alloc_len, payload_len: slice.len() as u32,
                crc32c: crc, sha256_hex: sha_hex.clone(), refcount: ref_cnt,
            });
            imported_cnt += 1;
            eid
        } else {
            return Err(RafsError::NotFound(format!("delta3 missing extent {sha_hex} on destination")));
        };
        bindings.insert(sha_hex.clone(), (eid, expected_len));
        *own_extents.entry(eid).or_insert(0) += ref_cnt;
    }

    let Some(rebound_root) = crate::fast_delta_patch::rebind_and_verify_delta3_fast(&tree.root, &inline_ptrs, &patched_map, &bindings, &file, &sb, &hdr, &buf, &blk_slices)? else { return Ok(None); };
    if rebound_root.tree_hash != target_root_hash {
        return Err(RafsError::Corruption(format!(
            "imported delta3 tree failed Merkle check: target={} actual={}", target_root_hash, rebound_root.tree_hash
        )));
    }
    if base_is_overlay {
        let base_sn = &state.snapshots[&base_snap_name];
        if !crate::fast_import_r19::merge_inherited_overlay_own_extents(
            base_sn, &tree.root, &patched_map, &blk_slices, init_eid, &wal, &mut own_extents, &mut refcount_delta_map,
        )? {
            return Ok(None);
        }
    }
    let root_hash = rebound_root.tree_hash.clone();
    let cached_inode_count = if as_branch { 0 } else { count_tree_inodes(&rebound_root) };
    let ts = now_ms();
    let (branch_meta, snapshot_meta) = if as_branch {
        (Some(BranchMeta {
            name: import_as_name.to_string(), parent_branch: None, base_snapshot_seq: 0,
            base_tree_hash: root_hash.clone(), created_at_ms: ts, updated_at_ms: ts,
            quota: QuotaPolicy::default(), lease: None, pinned: false,
            labels: BTreeMap::from([("imported_from".into(), source_ref)]),
        }), None)
    } else {
        (None, Some(SnapshotMeta {
            name: import_as_name.to_string(), snapshot_seq: state.next_snapshot_seq,
            root_content_seq: state.content_seq, created_at_ms: ts, source_branch: source_ref,
            root_hash: root_hash.clone(), pinned: false, is_safety_snapshot: false,
            application_consistent: false, labels: BTreeMap::from([("imported".into(), "true".into())]),
        }))
    };
    let audit = AuditEvent {
        seq: state.next_audit_seq, ts_ms: ts, branch: import_as_name.to_string(), agent_id: None,
        op: AuditOp::Import, path: Some(in_path.display().to_string()), old_hash: None,
        new_hash: Some(root_hash.clone()),
        detail: format!("imported '{}' (v3-fast, as_branch={}, incremental=true, new_extents={}, reused={})",
            import_as_name, as_branch, imported_cnt, reused_cnt),
    };
    let refcount_deltas: Vec<(ExtentId, i64)> = refcount_delta_map.into_iter().filter(|&(_, d)| d != 0).collect();
    let storage_delta = if upserted_extents.is_empty() && refcount_deltas.is_empty() {
        None
    } else {
        Some(StorageDelta {
            upserted_extents, removed_extents: Vec::new(), free_slots: None,
            next_extent_id: wal.next_eid, dedup_hits: wal.dedup_hits,
            dedup_saved_bytes: wal.dedup_saved, refcount_deltas,
        })
    };
    let wal_mut = WalMutation::ImportDelta3(Box::new(ImportDelta3WalOp {
        import_name: import_as_name.to_string(), as_branch, base_snap_name,
        base_root_hash: bh.to_string(), tree_delta_bytes,
        sha_bindings: bindings.into_iter().map(|(s, (e, l))| (s, e, l)).collect(),
        own_extents: own_extents.into_iter().collect(), branch_meta, snapshot_meta,
        cached_inode_count, updated_at_ms: ts, content_seq: state.content_seq,
        audit: Some(audit), storage_delta,
    }));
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
        Ok(Some(_)) => Ok(Some(ImportReport {
            imported_name: import_as_name.to_string(), as_branch, is_incremental: true,
            root_hash, imported_extents: imported_cnt, reused_extents: reused_cnt,
        })),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn import_stream_fast(
    path: &Path,
    in_path: &Path,
    import_as_name: &str,
    as_branch: bool,
) -> RafsResult<ImportReport> {
    if let Some(rep) = try_fast_import_stream_v3(path, in_path, import_as_name, as_branch)? {
        return Ok(rep);
    }
    let (mut store, mut state, _) = open_volume_image(path)?;
    import_stream(&mut store, &mut state, in_path, import_as_name, as_branch)
}
