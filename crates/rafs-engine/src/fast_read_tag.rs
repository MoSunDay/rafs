use crate::bin_codec::{Rbin3Header, EXTENT_WIRE_SIZE, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::bin_wire::read_extent_wire;
use crate::cow_io::read_file_all;
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::posix_mut::{set_node_meta_in_place, XattrPatch};
use crate::query::{extract_node_tags, TAG_XATTR_PREFIX};
use crate::state::{open_volume_image_readonly, resolve_ref_tree, StorageDelta, WalMutation};
use crate::tree::{lookup_node, NodeKind};
use crate::tree_reader::{
    open_volume_trees_readonly, read_rbin3_trees_with_header, resolve_node_blocks,
    try_replay_wal_tree_only,
};
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use ahash::AHashMap;
use rafs_core::{
    normalize_path, now_ms, AuditEvent, AuditOp, ExtentId, HealthState, RafsError,
    RafsResult, Superblock, BLOCK_SIZE, EXTENT_HEADER_SIZE,
};
use rafs_storage::{
    append_wal_record_raw, decode_verify_extent_slice_crc, open_storage_rw_header,
    probe_storage_readonly_header, read_exact_at, scan_wal_records, ExtentRecord,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;

const MAX_COALESCE_BYTES: u64 = 256 * 1024;
const DIRECT_BSEARCH_LIMIT: usize = 512;

fn record_wal_storage_delta(
    delta: &Option<StorageDelta>,
    wal_extents: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
) {
    if let Some(d) = delta {
        for &eid in &d.removed_extents {
            wal_extents.insert(eid, None);
        }
        for rec in &d.upserted_extents {
            wal_extents.insert(rec.id, Some(rec.clone()));
        }
    }
}

fn bsearch_extent_file(
    file: &File,
    ext_base: u64,
    count: u64,
    target_id: ExtentId,
) -> RafsResult<Option<ExtentRecord>> {
    let mut lo = 0u64;
    let mut hi = count;
    let mut raw = [0u8; EXTENT_WIRE_SIZE];
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = ext_base + mid * (EXTENT_WIRE_SIZE as u64);
        read_exact_at(file, off, &mut raw)?;
        let mid_id = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        if mid_id == target_id {
            let mut pos = 0usize;
            return Ok(Some(read_extent_wire(&raw, &mut pos)?));
        } else if mid_id < target_id {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(None)
}

fn bsearch_extent_slice(
    table: &[u8],
    count: usize,
    target_id: ExtentId,
) -> RafsResult<Option<ExtentRecord>> {
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let start = mid * EXTENT_WIRE_SIZE;
        let mid_id = u64::from_le_bytes(table[start..start + 8].try_into().unwrap());
        if mid_id == target_id {
            let mut pos = start;
            return Ok(Some(read_extent_wire(table, &mut pos)?));
        } else if mid_id < target_id {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(None)
}

fn resolve_extents_sorted(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    needed_eids: &[ExtentId],
    wal_extents: &AHashMap<ExtentId, Option<ExtentRecord>>,
) -> RafsResult<Option<AHashMap<ExtentId, ExtentRecord>>> {
    let mut resolved: AHashMap<ExtentId, ExtentRecord> = AHashMap::with_capacity(needed_eids.len());
    let mut disk_eids: Vec<ExtentId> = Vec::new();
    for &eid in needed_eids {
        if let Some(opt_rec) = wal_extents.get(&eid) {
            match opt_rec {
                Some(rec) => {
                    resolved.insert(eid, rec.clone());
                }
                None => return Ok(None),
            }
        } else {
            disk_eids.push(eid);
        }
    }
    if disk_eids.is_empty() {
        return Ok(Some(resolved));
    }
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let count = hdr.extent_count as usize;
    let ext_base = sb.checkpoint_offset + hdr.extents_off as u64 + 4;
    let table_bytes = (count as u64).saturating_mul(EXTENT_WIRE_SIZE as u64);
    if (hdr.extents_off as u64) + 4 + table_bytes > hdr.nodes_off as u64 {
        return Ok(None);
    }
    if disk_eids.len() <= DIRECT_BSEARCH_LIMIT {
        for eid in disk_eids {
            let Some(rec) = bsearch_extent_file(file, ext_base, count as u64, eid)? else {
                return Ok(None);
            };
            resolved.insert(eid, rec);
        }
    } else {
        let mut table = vec![0u8; table_bytes as usize];
        read_exact_at(file, ext_base, &mut table)?;
        for eid in disk_eids {
            let Some(rec) = bsearch_extent_slice(&table, count, eid)? else {
                return Ok(None);
            };
            resolved.insert(eid, rec);
        }
    }
    Ok(Some(resolved))
}

fn read_coalesced_into_file_buf(
    file: &File,
    size: u64,
    blocks: &BTreeMap<u64, crate::tree::BlockRef>,
    ext_map: &AHashMap<ExtentId, ExtentRecord>,
) -> RafsResult<Vec<u8>> {
    let mut out = vec![0u8; size as usize];
    let mut eid_to_blks: AHashMap<ExtentId, Vec<u64>> = AHashMap::with_capacity(ext_map.len());
    for (&blk_idx, bref) in blocks {
        eid_to_blks.entry(bref.extent_id).or_default().push(blk_idx);
    }
    let mut recs: Vec<&ExtentRecord> = ext_map.values().collect();
    recs.sort_unstable_by_key(|r| r.offset);

    let mut run_buf: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < recs.len() {
        let run_start = recs[i].offset;
        let mut alloc_end = run_start + recs[i].alloc_len;
        let mut read_end = run_start + EXTENT_HEADER_SIZE as u64 + recs[i].payload_len as u64;
        let mut j = i + 1;
        while j < recs.len() {
            let next = recs[j];
            let next_read_end = next.offset + EXTENT_HEADER_SIZE as u64 + next.payload_len as u64;
            let cand_read_end = read_end.max(next_read_end);
            if next.offset <= alloc_end && cand_read_end - run_start <= MAX_COALESCE_BYTES {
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
        read_exact_at(file, run_start, &mut run_buf[..run_len])?;
        for rec in &recs[i..j] {
            let rel = (rec.offset - run_start) as usize;
            let used = EXTENT_HEADER_SIZE + rec.payload_len as usize;
            let payload = decode_verify_extent_slice_crc(&run_buf[rel..rel + used], rec)?;
            if let Some(blks) = eid_to_blks.get(&rec.id) {
                for &blk_idx in blks {
                    let start = (blk_idx as usize) * BLOCK_SIZE;
                    let end = (start + payload.len()).min(out.len());
                    if start < end {
                        out[start..end].copy_from_slice(&payload[..end - start]);
                    }
                }
            }
        }
        i = j;
    }
    Ok(out)
}

fn try_read_file_fast(path: &Path, ref_name: &str, file_path: &str) -> RafsResult<Option<Vec<u8>>> {
    let (file, sb, _, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices)) =
        read_rbin3_trees_with_header(&file, &sb, false, false)?
    else {
        return Ok(None);
    };
    let mut wal_extents: AHashMap<ExtentId, Option<ExtentRecord>> = AHashMap::new();
    if !has_clean_empty_wal {
        let scan = scan_wal_records(&file, &sb)?;
        if scan.bad_tail_detected {
            return Ok(None);
        }
        for rec in scan.records {
            let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
                return Ok(None);
            };
            match &mutation {
                WalMutation::WriteFileBlocks { storage_delta, .. }
                | WalMutation::ApplyNode { storage_delta, .. }
                | WalMutation::RenamePath { storage_delta, .. }
                | WalMutation::Hardlink { storage_delta, .. } => {
                    record_wal_storage_delta(storage_delta, &mut wal_extents);
                }
                WalMutation::TruncateFile { tail_delta, .. } => {
                    record_wal_storage_delta(tail_delta, &mut wal_extents);
                }
                WalMutation::PunchHole { edge_delta, .. } => {
                    record_wal_storage_delta(edge_delta, &mut wal_extents);
                }
                WalMutation::ImportDelta3(op) => {
                    record_wal_storage_delta(&op.storage_delta, &mut wal_extents);
                }
                WalMutation::ImportDirBatch(op) => {
                    record_wal_storage_delta(&op.storage_delta, &mut wal_extents);
                }
                _ => {}
            }
            if !try_replay_wal_tree_only(&mut state, mutation, Some((buf.as_slice(), &mut blk_slices)))? {
                return Ok(None);
            }
        }
    }
    let tree = resolve_ref_tree(&state, ref_name)?;
    let node = lookup_node(tree, file_path)?;
    let NodeKind::File { size, .. } = &node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&node.kind, file_path));
    };
    if *size == 0 {
        return Ok(Some(Vec::new()));
    }
    let blocks = resolve_node_blocks(&node, &buf, &blk_slices)?;
    if blocks.is_empty() {
        return Ok(Some(vec![0u8; *size as usize]));
    }
    let mut needed: Vec<ExtentId> = blocks.values().map(|b| b.extent_id).collect();
    needed.sort_unstable();
    needed.dedup();
    let Some(ext_map) = resolve_extents_sorted(&file, &sb, &hdr, &needed, &wal_extents)? else {
        return Ok(None);
    };
    Ok(Some(read_coalesced_into_file_buf(&file, *size, &blocks, &ext_map)?))
}

pub fn read_file_fast(path: &Path, ref_name: &str, file_path: &str) -> RafsResult<Vec<u8>> {
    if let Some(bytes) = try_read_file_fast(path, ref_name, file_path)? {
        return Ok(bytes);
    }
    let (store, state, _) = open_volume_image_readonly(path)?;
    read_file_all(resolve_ref_tree(&state, ref_name)?, &store, file_path)
}

pub fn get_tags_fast(
    path: &Path,
    ref_name: &str,
    file_path: &str,
) -> RafsResult<BTreeMap<String, String>> {
    let (state, _) = open_volume_trees_readonly(path, false)?;
    let tree = resolve_ref_tree(&state, ref_name)?;
    let node = lookup_node(tree, file_path)?;
    Ok(extract_node_tags(&node))
}

pub fn try_fast_set_tag(
    path: &Path,
    branch: &str,
    file_path: &str,
    tag_key: &str,
    tag_value: &str,
    agent_id: Option<String>,
) -> RafsResult<Option<()>> {
    crate::fast_bugfix_r19::validate_tag_key(tag_key)?;
    let norm = normalize_path(file_path)?;
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((_, mut state, _, _)) = read_rbin3_trees_with_header(&file, &sb, false, false)? else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) {
        return Ok(None);
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    let mut last_seq = sb.commit_seq;
    let mut max_tx_id = 0u64;
    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx_id = max_tx_id.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        if !try_replay_wal_tree_only(&mut state, mutation, None)? {
            return Ok(None);
        }
    }
    let wal_used = scan.valid_end_offset.saturating_sub(sb.wal_region_offset);
    if wal_used >= (sb.wal_region_size * 3) / 4 {
        return Ok(None);
    }
    if !state.branches.contains_key(branch) {
        return Err(RafsError::NotFound(format!("branch '{branch}' not found")));
    }
    enforce_guardrails(&mut state, branch, GuardOp::Write, &norm, agent_id.clone())?;
    let full_key = format!("{TAG_XATTR_PREFIX}{tag_key}");
    let ts = now_ms();
    let snap = {
        let br = state
            .branches
            .get_mut(branch)
            .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
        set_node_meta_in_place(
            &mut br.tree,
            &norm,
            None,
            None,
            None,
            None,
            XattrPatch::Set {
                key: full_key.clone(),
                val: tag_value.as_bytes().to_vec(),
                create_only: false,
                replace_only: false,
            },
            ts,
        )?
    };
    let audit = Some(AuditEvent {
        seq: state.next_audit_seq,
        ts_ms: ts,
        branch: branch.to_string(),
        agent_id,
        op: AuditOp::SetXattr,
        path: Some(norm.clone()),
        old_hash: None,
        new_hash: Some(snap.tree_hash.clone()),
        detail: format!("setxattr {full_key}"),
    });
    let wal_mut = WalMutation::SetNodeMeta {
        branch: branch.to_string(),
        path: norm,
        mode: snap.mode,
        uid: snap.uid,
        gid: snap.gid,
        ctime_ms: snap.ctime_ms,
        mtime_ms: snap.mtime_ms,
        xattrs: snap.xattrs,
        tree_hash: snap.tree_hash,
        updated_at_ms: ts,
        content_seq: state.content_seq,
        audit,
    };
    let payload = encode_wal_mutation(&wal_mut)?;
    match append_wal_record_raw(
        &file,
        &sb,
        scan.valid_end_offset,
        max_tx_id.saturating_add(1),
        last_seq.saturating_add(1),
        &payload,
    ) {
        Ok(Some(_)) => Ok(Some(())),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(None),
        Err(e) => Err(e),
    }
}
