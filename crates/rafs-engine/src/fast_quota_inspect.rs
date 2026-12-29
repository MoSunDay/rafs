use crate::bin_codec::{Rbin3Header, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::{
    bsearch_extent_record_on_disk, lookup_dedup_sha256_on_disk, probe_live_extent_for_dedup,
    replay_wal_for_fast_write_opts, DedupProbe, FastWriteWalReplay,
};
use crate::ref_metrics::BinRefMetrics;
use crate::state::VolumeState;
use crate::tree::{BlockRef, FsNode, NodeKind};
use crate::tree_reader::{read_rbin3_trees_with_head, resolve_node_blocks, BlkSliceMap};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_sha256, hash_to_hex, BranchMeta, ExtentId, RafsError, RafsResult, SnapSeq, Superblock,
    BLOCK_SIZE,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

pub(crate) const MAX_FAST_OWN_EXTENTS: usize = 256;
pub(crate) const MAX_FAST_DIFF_EXTENTS: usize = 256;
pub(crate) fn resolve_live_refcount_bound(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<(u64, bool, u32)>> {
    if eid < wal.rc_dec_uncertain_below_eid {
        return Ok(None);
    }
    let is_exact = eid >= wal.rc_inc_uncertain_below_eid;
    if wal.wal_removed.contains(&eid) {
        return Ok(Some((0, is_exact, 0)));
    }
    let delta = wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
    if let Some(up) = wal.wal_upserted.get(&eid) {
        let rc = (up.refcount as i64 + delta).max(0) as u64;
        return Ok(Some((rc, is_exact, up.payload_len)));
    }
    match bsearch_extent_record_on_disk(file, sb, hdr, eid)? {
        Some(rec) => {
            let rc = (rec.refcount as i64 + delta).max(0) as u64;
            Ok(Some((rc, is_exact, rec.payload_len)))
        }
        None => Ok(Some((0, is_exact, 0))),
    }
}

pub(crate) fn check_rc_equals(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    target: u64,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<(bool, u32)>> {
    let Some((rc_lb, is_exact, plen)) = resolve_live_refcount_bound(file, sb, hdr, eid, wal)? else {
        return Ok(None);
    };
    if rc_lb > target {
        Ok(Some((false, plen)))
    } else if is_exact {
        Ok(Some((rc_lb == target, plen)))
    } else {
        Ok(None)
    }
}

pub(crate) fn resolve_extent_len(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<u32>> {
    if let Some(up) = wal.wal_upserted.get(&eid) {
        return Ok(Some(up.payload_len));
    }
    Ok(bsearch_extent_record_on_disk(file, sb, hdr, eid)?.map(|r| r.payload_len))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_fast_overlay_exclusive_quota(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    state: &VolumeState,
    wal: &FastWriteWalReplay,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    init_eid: ExtentId,
    ckpt_br_root: Option<&Arc<FsNode>>,
    branch: &str,
    old_blocks: &BTreeMap<u64, BlockRef>,
    offset: u64,
    data: &[u8],
) -> RafsResult<Option<()>> {
    let br = &state.branches[branch];
    let Some(limit) = br.meta.quota.max_exclusive_bytes else {
        return Ok(Some(()));
    };
    let Some(cur_excl) = crate::fast_quota_full::compute_fast_branch_exclusive_bytes(
        file, sb, hdr, state, wal, buf, blk_slices, init_eid, ckpt_br_root, branch,
    )? else {
        return Ok(None);
    };
    let mut add_bytes = 0u64;
    let mut pos = 0usize;
    while pos < data.len() {
        let cur_off = offset + pos as u64;
        let blk_idx = cur_off / BLOCK_SIZE as u64;
        let blk_off = (cur_off % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - blk_off).min(data.len() - pos);
        let slice = &data[pos..pos + chunk];
        let existing_ref = old_blocks.get(&blk_idx);
        let full_overwrite = blk_off == 0
            && (chunk == BLOCK_SIZE
                || existing_ref.map(|b| (b.len as usize) <= chunk).unwrap_or(true));
        if state.dedup_enabled && full_overwrite {
            let sha = compute_sha256(slice);
            let sha_hex = hash_to_hex(&sha);
            let cand = if let Some(&eid) = wal.wal_dedup.get(&sha_hex) {
                Some(eid)
            } else {
                lookup_dedup_sha256_on_disk(file, sb, hdr, &sha)?
            };
            let mut hit = false;
            if let Some(eid) = cand {
                match probe_live_extent_for_dedup(file, sb, hdr, eid, wal)? {
                    DedupProbe::Live(rec)
                        if rec.sha256_hex == sha_hex && rec.payload_len == slice.len() as u32 =>
                    {
                        hit = true;
                    }
                    DedupProbe::Uncertain => return Ok(None),
                    _ => {}
                }
            }
            if hit {
                pos += chunk;
                continue;
            }
        }
        let target_len = existing_ref
            .map(|b| (b.len as usize).max(blk_off + chunk))
            .unwrap_or(blk_off + chunk) as u64;
        if let Some(bref) = existing_ref {
            let Some((is_solo, _)) = check_rc_equals(file, sb, hdr, bref.extent_id, 1, wal)? else {
                return Ok(None);
            };
            if is_solo {
                add_bytes = add_bytes.saturating_add(target_len.saturating_sub(bref.len as u64));
                pos += chunk;
                continue;
            }
        }
        add_bytes = add_bytes.saturating_add(target_len);
        pos += chunk;
    }
    let requested = cur_excl.saturating_add(add_bytes);
    if requested > limit {
        return Err(RafsError::QuotaExceeded {
            branch: branch.to_string(),
            limit,
            requested,
        });
    }
    Ok(Some(()))
}

#[allow(clippy::too_many_arguments)]
fn collect_subtree_diff(
    node: &Arc<FsNode>, sign: i64, buf: &[u8], blk_slices: &BlkSliceMap,
    init_eid: ExtentId, base_covers_all_pre: bool,
    inode_delta: &mut i64, extra_blocks: &mut i64, extra_logical: &mut i64,
    ext_map: &mut AHashMap<ExtentId, u64>,
) -> RafsResult<bool> {
    *inode_delta += sign;
    match &node.kind {
        NodeKind::File { .. } => {
            if crate::fast_clone_large::try_collect_added_large_clone_diff(
                node, sign, buf, blk_slices, init_eid, base_covers_all_pre, extra_blocks, extra_logical, ext_map,
            )? {
                return Ok(true);
            }
            let blks = resolve_node_blocks(node, buf, blk_slices)?;
            for bref in blks.values() {
                *ext_map.entry(bref.extent_id).or_insert(0) += 1;
                if ext_map.len() > MAX_FAST_DIFF_EXTENTS { return Ok(false); }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                if !collect_subtree_diff(child, sign, buf, blk_slices, init_eid, base_covers_all_pre, inode_delta, extra_blocks, extra_logical, ext_map)? {
                    return Ok(false);
                }
            }
        }
        NodeKind::Symlink { .. } => {}
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn diff_overlay_nodes_ex(
    base: &Arc<FsNode>, cur: &Arc<FsNode>, buf: &[u8], blk_slices: &BlkSliceMap,
    init_eid: ExtentId, base_covers_all_pre: bool,
    inode_delta: &mut i64, extra_blocks: &mut i64, extra_logical: &mut i64,
    added: &mut AHashMap<ExtentId, u64>, removed: &mut AHashMap<ExtentId, u64>,
) -> RafsResult<bool> {
    if Arc::ptr_eq(base, cur) { return Ok(true); }
    if let (NodeKind::Dir { entries: be }, NodeKind::Dir { entries: ce }) = (&base.kind, &cur.kind) {
        for (name, bchild) in be {
            match ce.get(name) {
                Some(cchild) => if !diff_overlay_nodes_ex(bchild, cchild, buf, blk_slices, init_eid, base_covers_all_pre, inode_delta, extra_blocks, extra_logical, added, removed)? { return Ok(false); },
                None => if !collect_subtree_diff(bchild, -1, buf, blk_slices, init_eid, false, inode_delta, extra_blocks, extra_logical, removed)? { return Ok(false); },
            }
        }
        for (name, cchild) in ce {
            if !be.contains_key(name)
                && !collect_subtree_diff(cchild, 1, buf, blk_slices, init_eid, base_covers_all_pre, inode_delta, extra_blocks, extra_logical, added)?
            {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if let Some(ok) = crate::fast_large_delta::try_diff_large_file_pair(base, cur, buf, blk_slices, added, removed)? {
        return Ok(ok);
    }
    if !collect_subtree_diff(base, -1, buf, blk_slices, init_eid, false, inode_delta, extra_blocks, extra_logical, removed)? {
        return Ok(false);
    }
    collect_subtree_diff(cur, 1, buf, blk_slices, init_eid, base_covers_all_pre, inode_delta, extra_blocks, extra_logical, added)
}

pub(crate) fn diff_overlay_nodes(
    base: &Arc<FsNode>, cur: &Arc<FsNode>, buf: &[u8], blk_slices: &BlkSliceMap,
    inode_delta: &mut i64, added: &mut AHashMap<ExtentId, u64>, removed: &mut AHashMap<ExtentId, u64>,
) -> RafsResult<bool> {
    let (mut eb, mut el) = (0i64, 0i64);
    diff_overlay_nodes_ex(base, cur, buf, blk_slices, 0, false, inode_delta, &mut eb, &mut el, added, removed)
}

pub(crate) fn try_fast_dirty_overlay_metrics(
    file: &File,
    sb: &Superblock,
    branch: &str,
    base_name: &str,
    base_m: &BinRefMetrics,
) -> RafsResult<Option<(BranchMeta, Vec<SnapSeq>, BinRefMetrics)>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else {
        return Ok(None);
    };
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else {
        return Ok(None);
    };
    let Some(br) = state.branches.get(branch) else { return Ok(None); };
    let Some(base_sn) = state.snapshots.get(base_name) else { return Ok(None); };
    if br.overlay_base_snap.as_deref() != Some(base_name)
        || wal.uncertain_own_branches.contains(branch)
        || br.own_extents.len() > MAX_FAST_OWN_EXTENTS
    {
        return Ok(None);
    }
    let Some(metrics) = compute_dirty_overlay_metrics_for_tree(
        file, sb, &hdr, &wal, &base_sn.tree.root, &br.tree.root, &br.own_extents, init_eid, base_m, &buf, &blk_slices,
    )? else {
        return Ok(None);
    };
    Ok(Some((br.meta.clone(), br.ancestor_snapshots.clone(), metrics)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_dirty_overlay_metrics_for_tree(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    wal: &FastWriteWalReplay,
    base_root: &Arc<FsNode>,
    target_root: &Arc<FsNode>,
    own_extents: &crate::branch_accounting::OwnExtentMap,
    init_eid: ExtentId,
    base_m: &BinRefMetrics,
    buf: &[u8],
    blk_slices: &BlkSliceMap,
) -> RafsResult<Option<BinRefMetrics>> {
    let mut exclusive_bytes = 0u64;
    for (&eid, &own_cnt) in own_extents {
        if own_cnt == 0 { continue; }
        let Some((is_excl, plen)) = check_rc_equals(file, sb, hdr, eid, own_cnt, wal)? else {
            return Ok(None);
        };
        if is_excl { exclusive_bytes = exclusive_bytes.saturating_add(plen as u64); }
    }
    let (mut inode_delta, mut extra_blocks, mut extra_logical) = (0i64, 0i64, 0i64);
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    let base_covers = base_m.unique_extents == hdr.extent_count as usize;
    if !diff_overlay_nodes_ex(
        base_root, target_root, buf, blk_slices, init_eid, base_covers,
        &mut inode_delta, &mut extra_blocks, &mut extra_logical, &mut added, &mut removed,
    )? {
        return Ok(None);
    }
    let mut all_eids: AHashSet<ExtentId> = AHashSet::with_capacity(added.len() + removed.len());
    all_eids.extend(added.keys().copied());
    all_eids.extend(removed.keys().copied());
    if all_eids.len() > MAX_FAST_DIFF_EXTENTS { return Ok(None); }
    let (mut file_blocks_delta, mut logical_delta, mut uniq_ext_delta, mut uniq_bytes_delta) = (extra_blocks, extra_logical, 0i64, 0i64);
    for eid in all_eids {
        let add_c = added.get(&eid).copied().unwrap_or(0);
        let rem_c = removed.get(&eid).copied().unwrap_or(0);
        if add_c == rem_c { continue; }
        let Some(plen) = resolve_extent_len(file, sb, hdr, eid, wal)? else { return Ok(None); };
        let dc = add_c as i64 - rem_c as i64;
        file_blocks_delta += dc;
        logical_delta += dc * (plen as i64);
        if eid >= init_eid {
            if rem_c != 0 { return Ok(None); }
            uniq_ext_delta += 1;
            uniq_bytes_delta += plen as i64;
        } else if rem_c > 0 && add_c > 0 {
        } else if rem_c > 0 && add_c == 0 {
            let held_by_added_clone = extra_blocks > 0
                && crate::fast_clone_large::added_large_clone_holds_pre_eid(
                    base_root, target_root, buf, blk_slices, eid,
                );
            if held_by_added_clone {
                // Still present via an added large clone; unique extent count unchanged.
            } else if base_m.file_blocks == base_m.unique_extents {
                uniq_ext_delta -= 1;
                uniq_bytes_delta -= plen as i64;
            } else {
                return Ok(None);
            }
        } else if base_m.unique_extents == hdr.extent_count as usize {
            // Pigeonhole #2: base_sn contains every pre-checkpoint extent (eid < init_eid).
        } else {
            return Ok(None);
        }
    }
    let unique_bytes = (base_m.unique_bytes as i64 + uniq_bytes_delta).max(0) as u64;
    if exclusive_bytes > unique_bytes { return Ok(None); }
    Ok(Some(BinRefMetrics {
        inode_count: (base_m.inode_count as i64 + inode_delta).max(0) as u64,
        file_blocks: (base_m.file_blocks as i64 + file_blocks_delta).max(0) as usize,
        unique_extents: (base_m.unique_extents as i64 + uniq_ext_delta).max(0) as usize,
        logical_bytes: (base_m.logical_bytes as i64 + logical_delta).max(0) as u64,
        unique_bytes,
        shared_bytes: unique_bytes - exclusive_bytes,
        exclusive_bytes,
    }))
}

