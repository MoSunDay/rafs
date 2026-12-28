use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::bin_wire::{push_bytes, push_hash32, push_u32};
use crate::fast_export_wire::{
    encode_tree_v3_delta, for_each_file_block, lookup_extent_record, FastExtLookup,
    TRANSFER_V3_MAGIC,
};
use crate::state::{open_volume_image_readonly, resolve_ref_tree, StorageDelta, WalMutation};
use crate::transfer::{export_stream, ExportReport};
use crate::tree::{FsNode, NodeKind};
use crate::tree_reader::{
    read_rbin3_trees_with_header, try_replay_wal_tree_only, BlkSliceMap,
};
use crate::wal_codec::decode_wal_mutation;
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_sha256, hash_to_hex, hex_to_hash, ExtentId, Hash32, HealthState, RafsResult,
    EXTENT_HEADER_SIZE,
};
use rafs_storage::{
    decode_verify_extent_slice_full, probe_storage_readonly_header, read_exact_at,
    scan_wal_records, ExtentRecord,
};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

fn collect_subtree_shas(
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    out: &mut AHashMap<Hash32, ExtentId>,
) -> RafsResult<()> {
    match &node.kind {
        NodeKind::File { .. } => for_each_file_block(node, buf, slices, ext, |_, eid, _, sha| {
            out.entry(sha).or_insert(eid);
        }),
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_shas(child, buf, slices, ext, out)?;
            }
            Ok(())
        }
        NodeKind::Symlink { .. } => Ok(()),
    }
}

fn collect_diff_extents(
    base: &Arc<FsNode>,
    target: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    candidates: &mut AHashMap<Hash32, ExtentId>,
    skipped_pruned: &mut usize,
) -> RafsResult<()> {
    if Arc::ptr_eq(base, target) || base.tree_hash == target.tree_hash {
        match &target.kind {
            NodeKind::File { blocks, .. } => {
                *skipped_pruned += slices
                    .get(&Arc::as_ptr(target))
                    .map(|&(_, cnt)| cnt as usize)
                    .unwrap_or_else(|| blocks.len());
            }
            NodeKind::Dir { entries } => *skipped_pruned += entries.len(),
            NodeKind::Symlink { .. } => {}
        }
        return Ok(());
    }
    match (&base.kind, &target.kind) {
        (NodeKind::Dir { entries: b_ent }, NodeKind::Dir { entries: t_ent }) => {
            for (name, t_child) in t_ent {
                if let Some(b_child) = b_ent.get(name) {
                    collect_diff_extents(b_child, t_child, buf, slices, ext, candidates, skipped_pruned)?;
                } else {
                    collect_subtree_shas(t_child, buf, slices, ext, candidates)?;
                }
            }
            Ok(())
        }
        (NodeKind::File { .. }, NodeKind::File { .. }) => {
            let mut b_shas: AHashSet<Hash32> = AHashSet::new();
            for_each_file_block(base, buf, slices, ext, |_, _, _, sha| {
                b_shas.insert(sha);
            })?;
            let mut local_skipped: AHashSet<Hash32> = AHashSet::new();
            for_each_file_block(target, buf, slices, ext, |_, eid, _, sha| {
                if b_shas.contains(&sha) {
                    local_skipped.insert(sha);
                } else {
                    candidates.entry(sha).or_insert(eid);
                }
            })?;
            *skipped_pruned += local_skipped.len();
            Ok(())
        }
        _ => collect_subtree_shas(target, buf, slices, ext, candidates),
    }
}

fn find_eids_in_base_tree(
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    need: &AHashSet<ExtentId>,
    found: &mut AHashSet<ExtentId>,
) {
    if found.len() >= need.len() {
        return;
    }
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            if let Some(&(sl_off, sl_cnt)) = slices.get(&Arc::as_ptr(node)) {
                let mut p = sl_off;
                for _ in 0..sl_cnt {
                    let eid = u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap());
                    p += 20;
                    if need.contains(&eid) {
                        found.insert(eid);
                        if found.len() >= need.len() {
                            return;
                        }
                    }
                }
            } else {
                for bref in blocks.values() {
                    if need.contains(&bref.extent_id) {
                        found.insert(bref.extent_id);
                        if found.len() >= need.len() {
                            return;
                        }
                    }
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                find_eids_in_base_tree(child, buf, slices, need, found);
                if found.len() >= need.len() {
                    return;
                }
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

fn record_delta(
    delta: &Option<StorageDelta>,
    wal: &mut AHashMap<ExtentId, Option<ExtentRecord>>,
    wal_sha: &mut AHashMap<ExtentId, Hash32>,
    bumped: &mut AHashSet<ExtentId>,
) -> RafsResult<()> {
    if let Some(d) = delta {
        for &eid in &d.removed_extents {
            wal.insert(eid, None);
            wal_sha.remove(&eid);
        }
        for rec in &d.upserted_extents {
            wal_sha.insert(rec.id, hex_to_hash(&rec.sha256_hex)?);
            wal.insert(rec.id, Some(rec.clone()));
        }
        for &(eid, rd) in &d.refcount_deltas {
            if rd != 0 {
                bumped.insert(eid);
            }
        }
    }
    Ok(())
}

pub fn try_export_stream_fast(
    path: &Path,
    target_ref: &str,
    base_ref: Option<&str>,
    out_path: &Path,
) -> RafsResult<Option<ExportReport>> {
    let Some(bname) = base_ref else {
        return Ok(None);
    };
    let (file, sb, _, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices)) =
        read_rbin3_trees_with_header(&file, &sb, false, false)?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }

    let mut wal_extents: AHashMap<ExtentId, Option<ExtentRecord>> = AHashMap::new();
    let mut wal_sha: AHashMap<ExtentId, Hash32> = AHashMap::new();
    let mut bumped: AHashSet<ExtentId> = AHashSet::new();
    let mut snap_after_write = false;
    let mut saw_wal_write = false;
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
                    record_delta(storage_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::TruncateFile { tail_delta, .. } => {
                    record_delta(tail_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::PunchHole { edge_delta, .. } => {
                    record_delta(edge_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::ImportDelta3(op) => {
                    record_delta(&op.storage_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::ImportDirBatch(op) => {
                    record_delta(&op.storage_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::CreateSnapshot { .. } | WalMutation::CreateCheckpoint { .. } => {
                    if saw_wal_write { snap_after_write = true; }
                }
                _ => {}
            }
            if !try_replay_wal_tree_only(&mut state, mutation, Some((buf.as_slice(), &mut blk_slices)))? {
                return Ok(None);
            }
        }
    }

    let target_tree = resolve_ref_tree(&state, target_ref)?;
    let base_tree = resolve_ref_tree(&state, bname)?;
    let mut ext = FastExtLookup {
        file: &file,
        sb: &sb,
        hdr: &hdr,
        wal: &wal_extents,
        wal_sha: &wal_sha,
        disk_cache: AHashMap::new(),
    };

    let mut candidates: AHashMap<Hash32, ExtentId> = AHashMap::new();
    let mut skipped_base = 0usize;
    collect_diff_extents(
        &base_tree.root, &target_tree.root, &buf, &blk_slices, &mut ext, &mut candidates, &mut skipped_base,
    )?;

    let mut ambiguous_eids: AHashSet<ExtentId> = AHashSet::new();
    let mut resolved: Vec<(Hash32, ExtentRecord)> = Vec::with_capacity(candidates.len());
    for (sha, eid) in candidates {
        let rec = lookup_extent_record(&mut ext, eid)?;
        let is_fresh_wal = wal_extents.contains_key(&eid)
            && !bumped.contains(&eid)
            && !snap_after_write
            && rec.refcount == 1;
        if !state.dedup_enabled {
            return Ok(None);
        }
        if !is_fresh_wal {
            ambiguous_eids.insert(eid);
        }
        resolved.push((sha, rec));
    }
    let mut present_eids: AHashSet<ExtentId> = AHashSet::new();
    if !ambiguous_eids.is_empty() {
        find_eids_in_base_tree(&base_tree.root, &buf, &blk_slices, &ambiguous_eids, &mut present_eids);
    }
    let mut to_export: Vec<(Hash32, ExtentRecord)> = Vec::with_capacity(resolved.len());
    for (sha, rec) in resolved {
        if present_eids.contains(&rec.id) {
            skipped_base += 1;
        } else {
            to_export.push((sha, rec));
        }
    }
    to_export.sort_unstable_by(|a, b| a.1.offset.cmp(&b.1.offset).then_with(|| a.0.cmp(&b.0)));

    let mut manifest = Vec::with_capacity(256 + to_export.len() * 40);
    push_bytes(&mut manifest, target_ref.as_bytes());
    push_hash32(&mut manifest, &target_tree.root.tree_hash)?;
    manifest.push(1);
    push_hash32(&mut manifest, &base_tree.root.tree_hash)?;
    manifest.push(1);
    encode_tree_v3_delta(&mut manifest, target_tree, base_tree, &buf, &blk_slices, &mut ext)?;
    push_u32(&mut manifest, to_export.len() as u32);
    let mut total_payload = 0usize;
    for (sha, rec) in &to_export {
        manifest.extend_from_slice(sha);
        push_u32(&mut manifest, rec.payload_len);
        push_u32(&mut manifest, rec.crc32c);
        total_payload += rec.payload_len as usize;
    }

    let payload_start = 14 + manifest.len() + 32;
    let mut stream = vec![0u8; payload_start + total_payload];
    stream[..10].copy_from_slice(TRANSFER_V3_MAGIC);
    stream[10..14].copy_from_slice(&(manifest.len() as u32).to_le_bytes());
    stream[14..14 + manifest.len()].copy_from_slice(&manifest);
    let seal = compute_sha256(&stream[..14 + manifest.len()]);
    let seal_hex = hash_to_hex(&seal);
    stream[14 + manifest.len()..payload_start].copy_from_slice(&seal);

    const MAX_EXPORT_RUN: u64 = 256 * 1024;
    let mut runs: Vec<(u64, u64, u64, Vec<(&ExtentRecord, &mut [u8])>)> = Vec::new();
    let mut rem = &mut stream[payload_start..];
    for (_, rec) in &to_export {
        let (head, tail) = rem.split_at_mut(rec.payload_len as usize);
        rem = tail;
        let rec_read_end = rec.offset + EXTENT_HEADER_SIZE as u64 + rec.payload_len as u64;
        let can_merge = runs.last().map(|(rs, ae, re, _)| {
            rec.offset <= *ae && rec.offset >= *rs && (*re).max(rec_read_end) - *rs <= MAX_EXPORT_RUN
        }).unwrap_or(false);
        if can_merge {
            let last = runs.last_mut().unwrap();
            last.1 = last.1.max(rec.offset + rec.alloc_len);
            last.2 = last.2.max(rec_read_end);
            last.3.push((rec, head));
        } else {
            runs.push((rec.offset, rec.offset + rec.alloc_len, rec_read_end, vec![(rec, head)]));
        }
    }
    let exec_run = |run_buf: &mut Vec<u8>, (run_start, _, read_end, items): (u64, u64, u64, Vec<(&ExtentRecord, &mut [u8])>)| -> RafsResult<()> {
        let need = (read_end - run_start) as usize;
        if run_buf.len() < need { run_buf.resize(need, 0); }
        read_exact_at(&file, run_start, &mut run_buf[..need])?;
        for (rec, dst) in items {
            let rel = (rec.offset - run_start) as usize;
            let used = EXTENT_HEADER_SIZE + rec.payload_len as usize;
            let payload = decode_verify_extent_slice_full(&run_buf[rel..rel + used], rec)?;
            dst.copy_from_slice(payload);
        }
        Ok(())
    };
    if runs.len() <= 2 {
        let mut run_buf = Vec::new();
        for r in runs { exec_run(&mut run_buf, r)?; }
    } else {
        runs.into_par_iter().try_for_each_init(|| vec![0u8; MAX_EXPORT_RUN as usize], exec_run)?;
    }

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &stream)?;
    Ok(Some(ExportReport {
        source_ref: target_ref.to_string(),
        base_ref: Some(bname.to_string()),
        is_incremental: true,
        exported_extents: to_export.len(),
        skipped_base_extents: skipped_base,
        archive_bytes: stream.len() as u64,
        archive_sha256: seal_hex,
    }))
}

pub fn export_stream_fast(
    path: &Path,
    target_ref: &str,
    base_ref: Option<&str>,
    out_path: &Path,
) -> RafsResult<ExportReport> {
    if let Some(rep) = try_export_stream_fast(path, target_ref, base_ref, out_path)? {
        return Ok(rep);
    }
    let (store, mut state, _) = open_volume_image_readonly(path)?;
    export_stream(&store, &mut state, target_ref, base_ref, out_path)
}
