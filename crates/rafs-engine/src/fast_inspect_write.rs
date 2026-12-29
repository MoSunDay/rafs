use crate::bin_codec::RBIN3_HEADER_SIZE;
use crate::branch::{inspect_branch, BranchInspect};
use crate::cow_io::WriteSummary;
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::lease::LeaseReapReport;
use crate::quota::{compute_branch_usage, BranchUsage};
use crate::ref_metrics::{
    load_fast_ref_view, overlay_metrics_from_base, read_rbin3_tail_v2, BinRefMetrics,
    FastBranchView, FastRefView,
};
use crate::snapshot::{inspect_snapshot, SnapshotInspect};
use crate::state::{open_volume_image_readonly, StorageDelta, WalMutation};
use crate::tree::{compute_file_content_hash, compute_node_tree_hash_with_owner, count_tree_inodes, lookup_node, validate_parent_dir_exists, BlockMap, BlockRef, NodeKind};
use crate::tree_reader::{read_rbin3_trees_with_head, try_replay_wal_tree_only};
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use rafs_core::{compute_crc32c, compute_sha256, encode_extent_header, hash_to_hex, normalize_path, now_ms, split_path_components, AuditEvent, AuditOp, ExtentHeader, HealthState, RafsError, RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE, WAL_HEADER_SIZE};
use rafs_storage::{
    align_up, append_wal_record_raw, open_storage_rw_header, probe_storage_readonly_header, scan_wal_records, sync_container, write_all_at, ExtentRecord, GcReclaimStats, StorageDeltaRecord, EXTENT_ALIGN,
};
use std::path::Path;

fn resolve_exact_branch_metrics(view: &FastRefView, br: &FastBranchView) -> Option<BinRefMetrics> {
    if let Some(m) = br.metrics.as_ref() {
        let exact = (!view.pre_ckpt_rc_inc && !view.pre_ckpt_rc_dec)
            || (m.exclusive_bytes == 0 && !view.pre_ckpt_rc_dec);
        if exact {
            return Some(m.clone());
        }
    }
    if br.own_extents_empty {
        if let Some(base_name) = br.overlay_base_snap.as_deref() {
            if let Some(base_m) = view.snapshots.get(base_name).and_then(|s| s.metrics.as_ref()) {
                return Some(overlay_metrics_from_base(base_m));
            }
        }
    }
    None
}

pub fn compute_branch_usage_fast(path: &Path, branch: &str) -> RafsResult<BranchUsage> {
    let (file, sb, _, clean_wal) = probe_storage_readonly_header(path)?;
    if let Some((view, _, _, _)) = load_fast_ref_view(&file, &sb, clean_wal)? {
        let br = view
            .branches
            .get(branch)
            .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
        if let Some(m) = resolve_exact_branch_metrics(&view, br) {
            return Ok(BranchUsage {
                branch: branch.to_string(),
                logical_bytes: m.logical_bytes,
                shared_bytes: m.shared_bytes,
                exclusive_cow_bytes: m.exclusive_bytes,
                inode_count: m.inode_count,
                policy: br.meta.quota.clone(),
            });
        }
        if let Some(base_name) = br.overlay_base_snap.as_deref() {
            let res = if let Some(base_m) = view.snapshots.get(base_name).and_then(|s| s.metrics.as_ref()) {
                crate::fast_quota_inspect::try_fast_dirty_overlay_metrics(&file, &sb, branch, base_name, base_m)?
            } else {
                crate::fast_full_snap::try_fast_overlay_on_post_full_snap_metrics(&file, &sb, &view, branch)?
            };
            if let Some((meta, _, m)) = res {
                return Ok(BranchUsage {
                    branch: branch.to_string(),
                    logical_bytes: m.logical_bytes,
                    shared_bytes: m.shared_bytes,
                    exclusive_cow_bytes: m.exclusive_bytes,
                    inode_count: m.inode_count,
                    policy: meta.quota,
                });
            }
        } else if let Some(ckpt_m) = br.ckpt_metrics.as_ref() {
            if let Some((meta, _, m)) = crate::fast_full_inspect::try_fast_dirty_full_branch_metrics(
                &file, &sb, branch, ckpt_m,
            )? {
                return Ok(BranchUsage {
                    branch: branch.to_string(),
                    logical_bytes: m.logical_bytes,
                    shared_bytes: m.shared_bytes,
                    exclusive_cow_bytes: m.exclusive_bytes,
                    inode_count: m.inode_count,
                    policy: meta.quota,
                });
            }
        }
    }
    let (store, state, _) = open_volume_image_readonly(path)?;
    compute_branch_usage(&store, &state, branch)
}

pub fn inspect_branch_fast(path: &Path, name: &str) -> RafsResult<BranchInspect> {
    let (file, sb, _, clean_wal) = probe_storage_readonly_header(path)?;
    if let Some((view, _, _, _)) = load_fast_ref_view(&file, &sb, clean_wal)? {
        let br = view
            .branches
            .get(name)
            .ok_or_else(|| RafsError::NotFound(format!("branch '{name}' not found")))?;
        if let Some(m) = resolve_exact_branch_metrics(&view, br) {
            return Ok(BranchInspect {
                meta: br.meta.clone(),
                inode_count: m.inode_count,
                logical_bytes: m.logical_bytes,
                shared_bytes: m.shared_bytes,
                exclusive_cow_bytes: m.exclusive_bytes,
                unique_extents: m.unique_extents,
                ancestor_snapshots: br.ancestor_snapshots.clone(),
            });
        }
        if let Some(base_name) = br.overlay_base_snap.as_deref() {
            let res = if let Some(base_m) = view.snapshots.get(base_name).and_then(|s| s.metrics.as_ref()) {
                crate::fast_quota_inspect::try_fast_dirty_overlay_metrics(&file, &sb, name, base_name, base_m)?
            } else {
                crate::fast_full_snap::try_fast_overlay_on_post_full_snap_metrics(&file, &sb, &view, name)?
            };
            if let Some((meta, ancestors, m)) = res {
                return Ok(BranchInspect {
                    meta,
                    inode_count: m.inode_count,
                    logical_bytes: m.logical_bytes,
                    shared_bytes: m.shared_bytes,
                    exclusive_cow_bytes: m.exclusive_bytes,
                    unique_extents: m.unique_extents,
                    ancestor_snapshots: ancestors,
                });
            }
        } else if let Some(ckpt_m) = br.ckpt_metrics.as_ref() {
            if let Some((meta, ancestors, m)) = crate::fast_full_inspect::try_fast_dirty_full_branch_metrics(
                &file, &sb, name, ckpt_m,
            )? {
                return Ok(BranchInspect {
                    meta,
                    inode_count: m.inode_count,
                    logical_bytes: m.logical_bytes,
                    shared_bytes: m.shared_bytes,
                    exclusive_cow_bytes: m.exclusive_bytes,
                    unique_extents: m.unique_extents,
                    ancestor_snapshots: ancestors,
                });
            }
        }
    }
    let (store, state, _) = open_volume_image_readonly(path)?;
    inspect_branch(&store, &state, name)
}

pub fn inspect_snapshot_fast(path: &Path, name: &str) -> RafsResult<SnapshotInspect> {
    let (file, sb, _, clean_wal) = probe_storage_readonly_header(path)?;
    if let Some((view, _, _, _)) = load_fast_ref_view(&file, &sb, clean_wal)? {
        let sn = view
            .snapshots
            .get(name)
            .ok_or_else(|| RafsError::NotFound(format!("snapshot '{name}' not found")))?;
        if let Some(m) = sn.metrics.as_ref() {
            let exact = (!view.pre_ckpt_rc_inc && !view.pre_ckpt_rc_dec)
                || (m.exclusive_bytes == 0 && !view.pre_ckpt_rc_dec);
            if exact {
                return Ok(SnapshotInspect {
                    meta: sn.meta.clone(),
                    file_blocks: m.file_blocks,
                    unique_extents: m.unique_extents,
                    logical_bytes: m.logical_bytes,
                    exclusive_bytes: m.exclusive_bytes,
                });
            }
        }
        if let Some(base_name) = sn.overlay_base_snap.as_deref() {
            if let Some(base_m) = view.snapshots.get(base_name).and_then(|s| s.metrics.as_ref()) {
                if sn.own_extents_empty {
                    let m = overlay_metrics_from_base(base_m);
                    return Ok(SnapshotInspect {
                        meta: sn.meta.clone(),
                        file_blocks: m.file_blocks,
                        unique_extents: m.unique_extents,
                        logical_bytes: m.logical_bytes,
                        exclusive_bytes: m.exclusive_bytes,
                    });
                }
                if let Some(insp) = crate::fast_snap_inspect::try_fast_inspect_dirty_snapshot(
                    &file, &sb, name, base_name, base_m,
                )? {
                    return Ok(insp);
                }
            } else if let Some(insp) = crate::fast_full_snap::try_fast_inspect_post_ckpt_snapshot(
                &file, &sb, &view, name,
            )? {
                return Ok(insp);
            }
        } else if let Some(ckpt_m) = sn.metrics.as_ref() {
            if let Some(insp) = crate::fast_clone_reset::try_fast_inspect_dirty_full_snapshot(
                &file, &sb, name, ckpt_m,
            )? {
                return Ok(insp);
            }
        } else if let Some(insp) = crate::fast_full_snap::try_fast_inspect_post_ckpt_snapshot(
            &file, &sb, &view, name,
        )? {
            return Ok(insp);
        }
    }
    let (store, state, _) = open_volume_image_readonly(path)?;
    inspect_snapshot(&store, &state, name)
}

pub fn try_fast_reap_expired_branches(
    path: &Path,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<LeaseReapReport>> {
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced {
        return Ok(None);
    }
    let Some(tail_check) = read_rbin3_tail_v2(&file, &sb)? else {
        return Ok(None);
    };
    if !matches!(tail_check.health, HealthState::Healthy) {
        return Ok(None);
    }
    let Some((view, mut wal_cursor, mut next_tx, mut next_seq)) =
        load_fast_ref_view(&file, &sb, false)?
    else {
        return Ok(None);
    };
    let now = now_override_ms.unwrap_or_else(now_ms);
    let mut to_reap = Vec::new();
    let mut skipped_pinned = Vec::new();
    for (name, br) in &view.branches {
        if name == "main" { continue; }
        let expired = br.meta.lease.as_ref().map(|l| l.expires_at_ms <= now).unwrap_or(false);
        if !expired { continue; }
        if br.meta.pinned {
            skipped_pinned.push(name.clone());
            continue;
        }
        if !(br.overlay_base_snap.is_some() && br.own_extents_empty) {
            return Ok(None);
        }
        to_reap.push(name.clone());
    }
    if to_reap.is_empty() {
        return Ok(Some(LeaseReapReport {
            reaped_branches: Vec::new(),
            skipped_pinned,
            gc: GcReclaimStats::default(),
        }));
    }
    let wal_used = wal_cursor.saturating_sub(sb.wal_region_offset);
    if wal_used >= (sb.wal_region_size * 3) / 4 {
        return Ok(None);
    }
    let mut next_audit = view.next_audit_seq;
    let mut payloads = Vec::with_capacity(to_reap.len());
    let mut total_wal_bytes = 0u64;
    for name in &to_reap {
        let audit = AuditEvent {
            seq: next_audit,
            ts_ms: now,
            branch: name.clone(),
            agent_id: None,
            op: AuditOp::LeaseExpiredReap,
            path: None,
            old_hash: None,
            new_hash: None,
            detail: format!("auto-reaped expired branch '{name}'"),
        };
        next_audit = next_audit.saturating_add(1);
        let wal_mut = WalMutation::DeleteBranch { name: name.clone(), audit: Some(audit) };
        let payload = encode_wal_mutation(&wal_mut)?;
        total_wal_bytes = total_wal_bytes.saturating_add(WAL_HEADER_SIZE as u64 + payload.len() as u64 + 4);
        payloads.push(payload);
    }
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal_cursor.saturating_add(total_wal_bytes).saturating_add(4) > wal_end {
        return Ok(None);
    }
    let mut reaped = Vec::with_capacity(to_reap.len());
    for (name, payload) in to_reap.into_iter().zip(payloads.iter()) {
        match append_wal_record_raw(&file, &sb, wal_cursor, next_tx, next_seq, payload)? {
            Some(new_cursor) => {
                wal_cursor = new_cursor;
                next_tx = next_tx.saturating_add(1);
                next_seq = next_seq.saturating_add(1);
                reaped.push(name);
            }
            None => return Ok(None),
        }
    }
    Ok(Some(LeaseReapReport {
        reaped_branches: reaped,
        skipped_pinned,
        gc: GcReclaimStats::default(),
    }))
}

fn track_delta_head(
    d: &StorageDeltaRecord,
    next_eid: &mut u64,
    next_off: &mut u64,
    dedup_hits: &mut u64,
    dedup_saved: &mut u64,
) {
    for rec in &d.upserted_extents {
        *next_off = (*next_off).max(rec.offset.saturating_add(rec.alloc_len));
    }
    *next_eid = (*next_eid).max(d.next_extent_id);
    *dedup_hits = d.dedup_hits;
    *dedup_saved = d.dedup_saved_bytes;
}

pub fn try_fast_write_file(
    path: &Path,
    branch: &str,
    file_path: &str,
    offset: u64,
    data: &[u8],
    create_if_missing: bool,
    agent_id: Option<String>,
) -> RafsResult<Option<WriteSummary>> {
    if data.len() > 256 * 1024 {
        return Ok(None);
    }
    if offset.checked_add(data.len() as u64).map_or(true, |e| e > i64::MAX as u64) {
        return Err(RafsError::FileTooLarge("write range exceeds i64::MAX".into()));
    }
    let norm = normalize_path(file_path)?;
    let comps = split_path_components(&norm)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot write to root '/'".into()));
    }
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((_, mut state, _, _, (mut next_eid, mut dedup_hits, mut dedup_saved))) =
        read_rbin3_trees_with_head(&file, &sb, false, Some(false))?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) {
        return Ok(None);
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    let wal_used = scan.valid_end_offset.saturating_sub(sb.wal_region_offset);
    if wal_used >= (sb.wal_region_size * 3) / 4 {
        return Ok(None);
    }
    let mut next_off = sb.next_write_offset;
    let (mut last_seq, mut max_tx) = (sb.commit_seq, 0u64);
    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx = max_tx.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else { return Ok(None); };
        match &mutation {
            WalMutation::WriteFileBlocks { storage_delta: Some(d), .. }
            | WalMutation::ApplyNode { storage_delta: Some(d), .. }
            | WalMutation::RenamePath { storage_delta: Some(d), .. }
            | WalMutation::Hardlink { storage_delta: Some(d), .. }
            | WalMutation::TruncateFile { tail_delta: Some(d), .. }
            | WalMutation::PunchHole { edge_delta: Some(d), .. } => {
                track_delta_head(d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved);
            }
            WalMutation::ImportDirBatch(op) => {
                if let Some(ref d) = op.storage_delta {
                    track_delta_head(d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved);
                }
            }
            WalMutation::ImportDelta3(op) => {
                if let Some(ref d) = op.storage_delta {
                    track_delta_head(d, &mut next_eid, &mut next_off, &mut dedup_hits, &mut dedup_saved);
                }
            }
            WalMutation::ReflinkRange { .. } => return Ok(None),
            _ => {}
        }
        if !try_replay_wal_tree_only(&mut state, mutation, None)? {
            return Ok(None);
        }
    }
    if !state.branches.contains_key(branch) {
        return Ok(None);
    }
    enforce_guardrails(&mut state, branch, GuardOp::Write, &norm, agent_id.clone())?;
    let br = &state.branches[branch];
    if br.meta.quota.max_exclusive_bytes.is_some() {
        return Ok(None);
    }
    validate_parent_dir_exists(&br.tree.root, &comps)?;
    let (inode_id, next_inode_id, mode, uid, gid, xattrs, add_ino) = match lookup_node(&br.tree, &norm) {
        Ok(node) => match &node.kind {
            NodeKind::File { size: 0, .. } if node.nlink == 1 => {
                (node.inode_id, br.tree.next_inode_id, node.mode, node.uid, node.gid, node.xattrs.clone(), 0u64)
            }
            NodeKind::Dir { .. } => return Err(RafsError::IsADirectory(format!("'{norm}' is a directory"))),
            NodeKind::Symlink { .. } => return Err(RafsError::InvalidArgument(format!("'{norm}' is a symlink"))),
            _ => return Ok(None),
        },
        Err(RafsError::NotFound(_)) if create_if_missing => {
            (br.tree.next_inode_id, br.tree.next_inode_id + 1, 0o644, 0, 0, std::collections::BTreeMap::new(), 1u64)
        }
        Err(e) => return Err(e),
    };
    if let Some(max_inodes) = br.meta.quota.max_inodes {
        let req = count_tree_inodes(&br.tree.root).saturating_add(add_ino);
        if req > max_inodes {
            return Err(RafsError::QuotaExceeded { branch: branch.to_string(), limit: max_inodes, requested: req });
        }
    }
    let is_overlay = br.overlay_base_snap.is_some();
    let mut updated_blocks: Vec<(u64, BlockRef)> = Vec::new();
    let mut blocks_map = std::collections::BTreeMap::new();
    let mut upserted_extents: Vec<ExtentRecord> = Vec::new();
    let mut own_extents_delta: Vec<(u64, i64)> = Vec::new();
    let first_off = align_up(next_off, EXTENT_ALIGN);
    let mut batch_buf: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let cur = offset + pos as u64;
        let blk_idx = cur / BLOCK_SIZE as u64;
        let in_blk = (cur % BLOCK_SIZE as u64) as usize;
        let take = (BLOCK_SIZE - in_blk).min(data.len() - pos);
        let blk_len = in_blk + take;
        let mut blk_buf = vec![0u8; blk_len];
        blk_buf[in_blk..blk_len].copy_from_slice(&data[pos..pos + take]);
        let sha = compute_sha256(&blk_buf);
        let sha_hex = hash_to_hex(&sha);
        let crc = compute_crc32c(&blk_buf);
        let eid = next_eid;
        next_eid = next_eid.saturating_add(1);
        let off = align_up(next_off, EXTENT_ALIGN);
        let alloc_len = align_up((EXTENT_HEADER_SIZE + blk_buf.len()) as u64, EXTENT_ALIGN);
        let rel = (off - first_off) as usize;
        if batch_buf.len() < rel {
            batch_buf.resize(rel, 0);
        }
        let hdr = ExtentHeader { extent_id: eid, payload_len: blk_buf.len() as u32, crc32c: crc, sha256: sha, flags: 0 };
        batch_buf.extend_from_slice(&encode_extent_header(&hdr));
        batch_buf.extend_from_slice(&blk_buf);
        next_off = off + alloc_len;
        upserted_extents.push(ExtentRecord {
            id: eid, offset: off, alloc_len, payload_len: blk_buf.len() as u32,
            crc32c: crc, sha256_hex: sha_hex.clone(), refcount: 1,
        });
        let bref = BlockRef { extent_id: eid, len: blk_buf.len() as u32, sha256_hex: sha_hex };
        updated_blocks.push((blk_idx, bref.clone()));
        blocks_map.insert(blk_idx, bref);
        if is_overlay {
            own_extents_delta.push((eid, 1));
        }
        pos += take;
    }
    let new_size = if data.is_empty() { 0 } else { offset.saturating_add(data.len() as u64) };
    let content_hash = compute_file_content_hash(new_size, &blocks_map);
    let kind_for_hash = NodeKind::File { size: new_size, blocks: BlockMap::from(blocks_map), content_hash: content_hash.clone() };
    let tree_hash = compute_node_tree_hash_with_owner(mode, uid, gid, &xattrs, &kind_for_hash);
    let ts = now_ms();
    let cseq = state.content_seq.saturating_add(1);
    let cow_blocks_written = updated_blocks.len();
    let storage_delta = if upserted_extents.is_empty() {
        None
    } else {
        Some(StorageDelta {
            upserted_extents,
            removed_extents: Vec::new(),
            free_slots: None,
            next_extent_id: next_eid,
            dedup_hits,
            dedup_saved_bytes: dedup_saved,
            refcount_deltas: Vec::new(),
        })
    };
    let audit = AuditEvent {
        seq: state.next_audit_seq,
        ts_ms: ts,
        branch: branch.to_string(),
        agent_id,
        op: AuditOp::Write,
        path: Some(norm.clone()),
        old_hash: None,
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
    if scan.valid_end_offset.saturating_add(frame_size).saturating_add(4) > wal_end {
        return Ok(None);
    }
    if !batch_buf.is_empty() {
        write_all_at(&file, first_off, &batch_buf)?;
        sync_container(&file)?;
    }
    match append_wal_record_raw(&file, &sb, scan.valid_end_offset, max_tx.saturating_add(1), last_seq.saturating_add(1), &payload) {
        Ok(Some(_)) => Ok(Some(WriteSummary {
            bytes_written: data.len(),
            new_size,
            cow_blocks_written,
            dedup_hits: 0,
            content_hash,
        })),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(None),
        Err(e) => Err(e),
    }
}
