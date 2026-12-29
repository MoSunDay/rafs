use crate::bin_codec::{Rbin3Header, EXTENT_WIRE_SIZE, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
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
    Superblock, EXTENT_HEADER_SIZE,
};
use std::fs::File;
use rafs_storage::{
    decode_verify_extent_slice_full, probe_storage_readonly_header, read_exact_at,
    scan_wal_records, ExtentRecord,
};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
fn collect_subtree_shas(
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    base_slice_nodes: &AHashMap<(usize, u32), &Arc<FsNode>>,
    counted_slices: &mut AHashSet<(usize, u32)>,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
    out: &mut AHashMap<Hash32, ExtentId>,
    skipped_pruned: &mut usize,
) -> RafsResult<()> {
    match &node.kind {
        NodeKind::File { .. } => {
            if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                let key = match lref {
                    crate::fast_large_delta::LazyBlockRef::Slice(o, c) => (*o, *c),
                    crate::fast_large_delta::LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt),
                };
                if let Some(&base_file) = base_slice_nodes.get(&key) {
                    if crate::fast_delta_r18::try_export_diff_large_file_pair_r18(
                        base_file, node, buf, slices, ext, dedup_enabled, counted_slices, deferred_runs, excluded_run_eids, out, skipped_pruned,
                    )? {
                        return Ok(());
                    }
                }
            }
            for_each_file_block(node, buf, slices, ext, |_, eid, _, sha| {
                out.entry(sha).or_insert(eid);
            })
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_shas(child, buf, slices, ext, dedup_enabled, base_slice_nodes, counted_slices, deferred_runs, excluded_run_eids, out, skipped_pruned)?;
            }
            Ok(())
        }
        NodeKind::Symlink { .. } => Ok(()),
    }
}

fn check_contiguous_slice_run(buf: &[u8], sl_off: usize, sl_cnt: u32, max_count: usize) -> Option<(u64, usize)> {
    let first_eid = u64::from_le_bytes(buf[sl_off + 8..sl_off + 16].try_into().unwrap());
    if first_eid == 0 || (first_eid as usize) + (sl_cnt as usize) - 1 > max_count {
        return None;
    }
    let mut q = sl_off + 20;
    for k in 1..sl_cnt {
        if u64::from_le_bytes(buf[q + 8..q + 16].try_into().unwrap()) != first_eid + (k as u64) {
            return None;
        }
        q += 20;
    }
    Some((first_eid, sl_cnt as usize))
}

/// Single L2-hot 256 KiB pass over RBIN3 extents table that simultaneously:
/// (a) finds all records whose 32-byte SHA-256 is in `need`, and
/// (b) counts unique 128-bit SHA-256 prefixes for any contiguous unchanged large files.
fn single_pass_nodedup_extent_scan(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    need: &AHashSet<Hash32>,
    contiguous_runs: &[(u64, usize)],
    excluded_run_eids: &AHashSet<ExtentId>,
) -> RafsResult<(Vec<(ExtentId, Hash32, u32, u64)>, Option<Vec<usize>>)> {
    let count = hdr.extent_count as usize;
    let table_bytes = (count as u64).saturating_mul(EXTENT_WIRE_SIZE as u64);
    if count == 0 || (hdr.extents_off as u64) + 4 + table_bytes > hdr.nodes_off as u64 {
        return Ok((Vec::new(), None));
    }
    let targets_small: Vec<(u64, Hash32)> = if need.len() <= 8 {
        need.iter().map(|h| (u64::from_ne_bytes(h[0..8].try_into().unwrap()), *h)).collect()
    } else {
        Vec::new()
    };
    struct RunState {
        start: u64,
        end: u64,
        mask: usize,
        slots: Vec<(u64, u64)>,
        uniq: usize,
        saw_zero: bool,
    }
    let mut runs: Vec<RunState> = contiguous_runs
        .iter()
        .map(|&(start, len)| {
            let cap = (len * 2).next_power_of_two().max(16);
            RunState { start, end: start + len as u64, mask: cap - 1, slots: vec![(0, 0); cap], uniq: 0, saw_zero: false }
        })
        .collect();
    let mut runs_ok = !runs.is_empty();
    let mut hits = Vec::new();
    const CHUNK_RECS: usize = 3584;
    let mut chunk = vec![0u8; CHUNK_RECS * EXTENT_WIRE_SIZE];
    let base_off = sb.checkpoint_offset + hdr.extents_off as u64 + 4;
    let mut done = 0usize;
    while done < count {
        let take = (count - done).min(CHUNK_RECS);
        let bytes = take * EXTENT_WIRE_SIZE;
        read_exact_at(file, base_off + (done as u64) * (EXTENT_WIRE_SIZE as u64), &mut chunk[..bytes])?;
        let chunk_first_id = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let last_o = (take - 1) * EXTENT_WIRE_SIZE;
        let chunk_last_id = u64::from_le_bytes(chunk[last_o..last_o + 8].try_into().unwrap());
        let chunk_dense = chunk_first_id == (done as u64) + 1 && chunk_last_id == (done + take) as u64;
        if runs_ok && !chunk_dense {
            runs_ok = false;
        }
        let mut p = 0usize;
        for local_i in 0..take {
            let lo = u64::from_ne_bytes(chunk[p + 32..p + 40].try_into().unwrap());
            if !targets_small.is_empty() {
                for &(tlo, ref th) in &targets_small {
                    if lo == tlo && &chunk[p + 32..p + 64] == th.as_slice() {
                        let id = u64::from_le_bytes(chunk[p..p + 8].try_into().unwrap());
                        let plen = u32::from_le_bytes(chunk[p + 24..p + 28].try_into().unwrap());
                        let rc = u64::from_le_bytes(chunk[p + 64..p + 72].try_into().unwrap());
                        hits.push((id, *th, plen, rc));
                        break;
                    }
                }
            } else if !need.is_empty() {
                let sha: Hash32 = chunk[p + 32..p + 64].try_into().unwrap();
                if need.contains(&sha) {
                    let id = u64::from_le_bytes(chunk[p..p + 8].try_into().unwrap());
                    let plen = u32::from_le_bytes(chunk[p + 24..p + 28].try_into().unwrap());
                    let rc = u64::from_le_bytes(chunk[p + 64..p + 72].try_into().unwrap());
                    hits.push((id, sha, plen, rc));
                }
            }
            if runs_ok {
                let eid = (done + local_i) as u64 + 1;
                for r in &mut runs {
                    if eid >= r.start && eid < r.end && !excluded_run_eids.contains(&eid) {
                        let hi = u64::from_ne_bytes(chunk[p + 40..p + 48].try_into().unwrap());
                        if lo == 0 && hi == 0 {
                            if !r.saw_zero { r.saw_zero = true; r.uniq += 1; }
                        } else {
                            let mut idx = (lo as usize) & r.mask;
                            loop {
                                let s = r.slots[idx];
                                if s.0 == 0 && s.1 == 0 { r.slots[idx] = (lo, hi); r.uniq += 1; break; }
                                if s.0 == lo && s.1 == hi { break; }
                                idx = (idx + 1) & r.mask;
                            }
                        }
                    }
                }
            }
            p += EXTENT_WIRE_SIZE;
        }
        done += take;
    }
    let counts = if runs_ok { Some(runs.into_iter().map(|r| r.uniq).collect()) } else { None };
    Ok((hits, counts))
}

fn unique_unchanged_file_extents(
    node: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
) -> RafsResult<usize> {
    if let Some(crate::fast_large_delta::LazyBlockRef::Slice(sl_off, sl_cnt)) = slices.get(&Arc::as_ptr(node)) {
        let (sl_off, sl_cnt) = (*sl_off, *sl_cnt);
        if sl_cnt <= 1 {
            return Ok(sl_cnt as usize);
        }
        if dedup_enabled {
            let first = u64::from_le_bytes(buf[sl_off + 8..sl_off + 16].try_into().unwrap());
            let mut all_same = true;
            let mut p = sl_off + 20;
            for _ in 1..sl_cnt {
                if u64::from_le_bytes(buf[p + 8..p + 16].try_into().unwrap()) != first {
                    all_same = false;
                    break;
                }
                p += 20;
            }
            if all_same {
                return Ok(1);
            }
            let mut uniq: AHashSet<ExtentId> = AHashSet::with_capacity(sl_cnt as usize);
            let mut q = sl_off;
            for _ in 0..sl_cnt {
                uniq.insert(u64::from_le_bytes(buf[q + 8..q + 16].try_into().unwrap()));
                q += 20;
            }
            return Ok(uniq.len());
        }
        if let Some(run) = check_contiguous_slice_run(buf, sl_off, sl_cnt, ext.hdr.extent_count as usize) {
            deferred_runs.push((Arc::clone(node), run));
            return Ok(0);
        }
        let mut uniq: AHashSet<Hash32> = AHashSet::with_capacity(sl_cnt as usize);
        for_each_file_block(node, buf, slices, ext, |_, _, _, sha| {
            uniq.insert(sha);
        })?;
        return Ok(uniq.len());
    }
    if let Some(crate::fast_large_delta::LazyBlockRef::Overlay(ov)) = slices.get(&Arc::as_ptr(node)) {
        return crate::fast_delta_r18::count_unchanged_overlay_extents_r18(
            node, ov, buf, ext, dedup_enabled, deferred_runs, excluded_run_eids,
        );
    }
    let NodeKind::File { blocks, .. } = &node.kind else {
        return Ok(0);
    };
    if blocks.len() <= 1 {
        return Ok(blocks.len());
    }
    let mut uniq: AHashSet<&str> = AHashSet::with_capacity(blocks.len());
    for b in blocks.values() {
        uniq.insert(b.sha256_hex.as_str());
    }
    Ok(uniq.len())
}

#[allow(clippy::too_many_arguments)]
fn collect_diff_extents(
    base: &Arc<FsNode>,
    target: &Arc<FsNode>,
    buf: &[u8],
    slices: &BlkSliceMap,
    ext: &mut FastExtLookup<'_>,
    dedup_enabled: bool,
    base_slice_nodes: &AHashMap<(usize, u32), &Arc<FsNode>>,
    counted_slices: &mut AHashSet<(usize, u32)>,
    deferred_runs: &mut Vec<(Arc<FsNode>, (u64, usize))>,
    excluded_run_eids: &mut AHashSet<ExtentId>,
    candidates: &mut AHashMap<Hash32, ExtentId>,
    skipped_pruned: &mut usize,
) -> RafsResult<()> {
    if Arc::ptr_eq(base, target) || base.tree_hash == target.tree_hash {
        match &target.kind {
            NodeKind::File { .. } => {
                let first_count = match slices.get(&Arc::as_ptr(target)) {
                    Some(crate::fast_large_delta::LazyBlockRef::Slice(o, c)) => counted_slices.insert((*o, *c)),
                    Some(crate::fast_large_delta::LazyBlockRef::Overlay(ov)) => counted_slices.insert((ov.base_sl_off, ov.base_sl_cnt)),
                    None => true,
                };
                if first_count {
                    *skipped_pruned += unique_unchanged_file_extents(target, buf, slices, ext, dedup_enabled, deferred_runs, excluded_run_eids)?;
                }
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
                    collect_diff_extents(b_child, t_child, buf, slices, ext, dedup_enabled, base_slice_nodes, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned)?;
                } else {
                    collect_subtree_shas(t_child, buf, slices, ext, dedup_enabled, base_slice_nodes, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned)?;
                }
            }
            Ok(())
        }
        (NodeKind::File { .. }, NodeKind::File { .. }) => {
            if crate::fast_delta_r18::try_export_diff_large_file_pair_r18(
                base, target, buf, slices, ext, dedup_enabled, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned,
            )? {
                return Ok(());
            }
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
        _ => collect_subtree_shas(target, buf, slices, ext, dedup_enabled, base_slice_nodes, counted_slices, deferred_runs, excluded_run_eids, candidates, skipped_pruned),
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
            if let Some(lref) = slices.get(&Arc::as_ptr(node)) {
                if let crate::fast_large_delta::LazyBlockRef::Overlay(ov) = lref {
                    for bref in ov.delta_blocks.values() { if need.contains(&bref.extent_id) { found.insert(bref.extent_id); } }
                }
                let (sl_off, sl_cnt) = match lref { crate::fast_large_delta::LazyBlockRef::Slice(o, c) => (*o, *c), crate::fast_large_delta::LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt) };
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

pub(crate) fn scan_rbin3_extents_by_shas(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    need: &AHashSet<Hash32>,
) -> RafsResult<Vec<(ExtentId, Hash32, u32, u64)>> {
    if need.is_empty() || hdr.extent_count == 0 {
        return Ok(Vec::new());
    }
    let count = hdr.extent_count as usize;
    let table_bytes = (count as u64).saturating_mul(EXTENT_WIRE_SIZE as u64);
    if (hdr.extents_off as u64) + 4 + table_bytes > hdr.nodes_off as u64 {
        return Ok(Vec::new());
    }
    const CHUNK_RECS: usize = 3584; // ~252 KiB L2-hot chunk
    let mut chunk = vec![0u8; CHUNK_RECS * EXTENT_WIRE_SIZE];
    let base_off = sb.checkpoint_offset + hdr.extents_off as u64 + 4;
    let mut hits = Vec::new();
    let targets_small: Vec<(u64, Hash32)> = if need.len() <= 8 {
        need.iter().map(|h| (u64::from_ne_bytes(h[0..8].try_into().unwrap()), *h)).collect()
    } else {
        Vec::new()
    };
    let mut done = 0usize;
    while done < count {
        let take = (count - done).min(CHUNK_RECS);
        let bytes = take * EXTENT_WIRE_SIZE;
        read_exact_at(file, base_off + (done as u64) * (EXTENT_WIRE_SIZE as u64), &mut chunk[..bytes])?;
        let mut p = 0usize;
        if !targets_small.is_empty() {
            for _ in 0..take {
                let lo = u64::from_ne_bytes(chunk[p + 32..p + 40].try_into().unwrap());
                for &(tlo, ref th) in &targets_small {
                    if lo == tlo && &chunk[p + 32..p + 64] == th.as_slice() {
                        let id = u64::from_le_bytes(chunk[p..p + 8].try_into().unwrap());
                        let plen = u32::from_le_bytes(chunk[p + 24..p + 28].try_into().unwrap());
                        let rc = u64::from_le_bytes(chunk[p + 64..p + 72].try_into().unwrap());
                        hits.push((id, *th, plen, rc));
                        break;
                    }
                }
                p += EXTENT_WIRE_SIZE;
            }
        } else {
            for _ in 0..take {
                let sha: Hash32 = chunk[p + 32..p + 64].try_into().unwrap();
                if need.contains(&sha) {
                    let id = u64::from_le_bytes(chunk[p..p + 8].try_into().unwrap());
                    let plen = u32::from_le_bytes(chunk[p + 24..p + 28].try_into().unwrap());
                    let rc = u64::from_le_bytes(chunk[p + 64..p + 72].try_into().unwrap());
                    hits.push((id, sha, plen, rc));
                }
                p += EXTENT_WIRE_SIZE;
            }
        }
        done += take;
    }
    Ok(hits)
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
                    if saw_wal_write { snap_after_write = true; }
                    saw_wal_write = true;
                }
                WalMutation::ImportDirBatch(op) => {
                    record_delta(&op.storage_delta, &mut wal_extents, &mut wal_sha, &mut bumped)?;
                    saw_wal_write = true;
                }
                WalMutation::CreateSnapshot { .. }
                | WalMutation::CreateCheckpoint { .. }
                | WalMutation::ForkBranch { .. }
                | WalMutation::ReflinkRange { .. } => {
                    if saw_wal_write { snap_after_write = true; }
                }
                WalMutation::MetaPolicy { op, .. } => match op {
                    crate::state::MetaPolicyOp::ForkBranchBatch { .. }
                    | crate::state::MetaPolicyOp::PromoteBranch(_)
                    | crate::state::MetaPolicyOp::MergeBranch(_)
                    | crate::state::MetaPolicyOp::RollbackBranch { .. }
                    | crate::state::MetaPolicyOp::CloneFile { .. } => {
                        if saw_wal_write { snap_after_write = true; }
                    }
                    _ => {}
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

    let mut base_slice_nodes: AHashMap<(usize, u32), &Arc<FsNode>> = AHashMap::new();
    crate::fast_delta_r18::build_base_slice_node_index(&base_tree.root, &blk_slices, &mut base_slice_nodes);
    let mut counted_slices: AHashSet<(usize, u32)> = AHashSet::new();
    let mut candidates: AHashMap<Hash32, ExtentId> = AHashMap::new();
    let mut deferred_runs: Vec<(Arc<FsNode>, (u64, usize))> = Vec::new();
    let mut excluded_run_eids: AHashSet<ExtentId> = AHashSet::new();
    let mut skipped_base = 0usize;
    collect_diff_extents(
        &base_tree.root, &target_tree.root, &buf, &blk_slices, &mut ext, state.dedup_enabled, &base_slice_nodes, &mut counted_slices, &mut deferred_runs, &mut excluded_run_eids, &mut candidates, &mut skipped_base,
    )?;

    let mut resolved: Vec<(Hash32, ExtentRecord)> = Vec::with_capacity(candidates.len());
    let mut to_export: Vec<(Hash32, ExtentRecord)> = Vec::with_capacity(candidates.len());
    if state.dedup_enabled {
        let mut ambiguous_eids: AHashSet<ExtentId> = AHashSet::new();
        for (sha, eid) in candidates {
            let rec = lookup_extent_record(&mut ext, eid)?;
            let is_fresh_wal = wal_extents.contains_key(&eid)
                && !bumped.contains(&eid)
                && !snap_after_write
                && rec.refcount == 1;
            if !is_fresh_wal {
                ambiguous_eids.insert(eid);
            }
            resolved.push((sha, rec));
        }
        let mut present_eids: AHashSet<ExtentId> = AHashSet::new();
        if !ambiguous_eids.is_empty() {
            find_eids_in_base_tree(&base_tree.root, &buf, &blk_slices, &ambiguous_eids, &mut present_eids);
        }
        for (sha, rec) in resolved {
            if present_eids.contains(&rec.id) {
                skipped_base += 1;
            } else {
                to_export.push((sha, rec));
            }
        }
    } else {
        let mut need_shas: AHashSet<Hash32> = AHashSet::with_capacity(candidates.len());
        let mut fresh_wal_eids: AHashSet<ExtentId> = AHashSet::new();
        for (sha, eid) in candidates {
            let rec = lookup_extent_record(&mut ext, eid)?;
            let is_fresh_wal = wal_extents.contains_key(&eid)
                && !bumped.contains(&eid)
                && !snap_after_write
                && rec.refcount == 1;
            if is_fresh_wal {
                fresh_wal_eids.insert(eid);
            }
            need_shas.insert(sha);
            resolved.push((sha, rec));
        }
        let mut cand_eid_to_sha: AHashMap<ExtentId, Hash32> = AHashMap::new();
        let run_specs: Vec<(u64, usize)> = deferred_runs.iter().map(|(_, r)| *r).collect();
        let (scan_hits, run_counts_opt) =
            single_pass_nodedup_extent_scan(&file, &sb, &hdr, &need_shas, &run_specs, &excluded_run_eids)?;
        if let Some(counts) = run_counts_opt {
            for c in counts {
                skipped_base += c;
            }
        } else {
            for (node, _) in &deferred_runs {
                let mut uniq: AHashSet<Hash32> = AHashSet::new();
                for_each_file_block(node, &buf, &blk_slices, &mut ext, |_, _, _, sha| {
                    uniq.insert(sha);
                })?;
                skipped_base += uniq.len();
            }
        }
        for (id, sha, _, rc) in scan_hits {
            if rc > 0 {
                cand_eid_to_sha.insert(id, sha);
            }
        }
        for (&weid, &wsha) in &wal_sha {
            if need_shas.contains(&wsha) && !fresh_wal_eids.contains(&weid) {
                cand_eid_to_sha.insert(weid, wsha);
            }
        }
        let mut present_shas: AHashSet<Hash32> = AHashSet::new();
        if !cand_eid_to_sha.is_empty() {
            let check_eids: AHashSet<ExtentId> = cand_eid_to_sha.keys().copied().collect();
            let mut present_eids: AHashSet<ExtentId> = AHashSet::new();
            find_eids_in_base_tree(&base_tree.root, &buf, &blk_slices, &check_eids, &mut present_eids);
            for peid in present_eids {
                if let Some(&sha) = cand_eid_to_sha.get(&peid) {
                    present_shas.insert(sha);
                }
            }
        }
        for (sha, rec) in resolved {
            if present_shas.contains(&sha) {
                skipped_base += 1;
            } else {
                to_export.push((sha, rec));
            }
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
