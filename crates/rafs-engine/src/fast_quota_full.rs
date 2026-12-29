use crate::bin_codec::{Rbin3Header, RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::{replay_wal_for_fast_write, FastWriteWalReplay};
use crate::fast_quota_inspect::{check_rc_equals, diff_overlay_nodes, MAX_FAST_DIFF_EXTENTS};
use crate::fast_wal_r10::FastTreeWalCtx;
use crate::ref_metrics::read_rbin3_tail_v2;
use crate::state::VolumeState;
use crate::tree::FsNode;
use crate::tree_reader::{read_rbin3_trees_with_head, BlkSliceMap};
use ahash::{AHashMap, AHashSet};
use rafs_core::{ExtentId, HealthState, RafsError, RafsResult, Superblock};
use rafs_storage::open_storage_rw_header;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

/// Single-pass RBIN3 + WAL context carrying checkpoint roots and exact WAL refcount state
/// so quota-guarded `merge` / `promote` never parse RBIN3 or scan WAL twice.
pub(crate) struct FastQuotaTreeWal {
    pub ctx: FastTreeWalCtx,
    pub hdr: Rbin3Header,
    pub buf: Vec<u8>,
    pub init_eid: ExtentId,
    pub wal: FastWriteWalReplay,
    pub ckpt_roots: AHashMap<String, Arc<FsNode>>,
}

pub(crate) fn load_fast_quota_tree_wal(
    path: &Path,
    tracked_branches: &[&str],
) -> RafsResult<Option<FastQuotaTreeWal>> {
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
    let mut ckpt_roots = AHashMap::with_capacity(tracked_branches.len());
    for &b in tracked_branches {
        if let Some(br) = state.branches.get(b) {
            ckpt_roots.insert(b.to_string(), Arc::clone(&br.tree.root));
        }
    }
    let Some(wal) = replay_wal_for_fast_write(
        &file, &sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved,
    )? else {
        return Ok(None);
    };
    let ctx = FastTreeWalCtx {
        file,
        sb,
        state,
        buf: Vec::new(),
        blk_slices,
        wal_cursor: wal.valid_end_offset,
        next_tx_id: wal.max_tx.saturating_add(1),
        next_commit_seq: wal.last_seq.saturating_add(1),
    };
    Ok(Some(FastQuotaTreeWal { ctx, hdr, buf, init_eid, wal, ckpt_roots }))
}

/// Exact O(|diff|) current exclusive COW bytes for either overlay or full branches
/// (e.g. `main` or post-merge `ag2`) when evaluating `--max-bytes` quota on `write` / `import-dir`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_fast_branch_exclusive_bytes(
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
) -> RafsResult<Option<u64>> {
    let Some(br) = state.branches.get(branch) else {
        return Ok(None);
    };
    if br.overlay_base_snap.is_some() {
        return crate::fast_snap_inspect::compute_fast_overlay_exclusive_bytes(
            file, sb, hdr, state, wal, branch,
        );
    }
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 || wal.rc_dec_uncertain_below_eid > 0 {
        return Ok(None);
    }
    let Some(ckpt_root) = ckpt_br_root else {
        return Ok(None);
    };
    let Some(tail) = read_rbin3_tail_v2(file, sb)? else {
        return Ok(None);
    };
    let Some(ckpt_m) = tail.branches.get(branch).and_then(|b| b.metrics.as_ref()) else {
        return Ok(None);
    };
    if ckpt_m.exclusive_bytes != 0 && !crate::fast_full_inspect::has_surviving_snap_covering_root(state, ckpt_root) {
        return Ok(None);
    }

    let mut inode_delta = 0i64;
    let mut added: AHashMap<ExtentId, u64> = AHashMap::new();
    let mut removed: AHashMap<ExtentId, u64> = AHashMap::new();
    if !diff_overlay_nodes(
        ckpt_root,
        &br.tree.root,
        buf,
        blk_slices,
        &mut inode_delta,
        &mut added,
        &mut removed,
    )? {
        return Ok(None);
    }
    let mut all_eids: AHashSet<ExtentId> = AHashSet::with_capacity(added.len() + removed.len());
    all_eids.extend(added.keys().copied());
    all_eids.extend(removed.keys().copied());
    if all_eids.len() > MAX_FAST_DIFF_EXTENTS {
        return Ok(None);
    }

    for (&eid, &delta) in &wal.wal_rc_deltas {
        if eid < init_eid && delta < 0 && !all_eids.contains(&eid) {
            return Ok(None);
        }
    }
    for &eid in &wal.wal_removed {
        if eid < init_eid && !all_eids.contains(&eid) {
            return Ok(None);
        }
    }

    let mut exclusive_bytes = 0u64;
    for eid in all_eids {
        let add_c = added.get(&eid).copied().unwrap_or(0);
        let rem_c = removed.get(&eid).copied().unwrap_or(0);
        if eid >= init_eid {
            if rem_c != 0 || add_c == 0 {
                return Ok(None);
            }
            let Some((is_excl, plen)) = check_rc_equals(file, sb, hdr, eid, add_c, wal)? else {
                return Ok(None);
            };
            if is_excl {
                exclusive_bytes = exclusive_bytes.saturating_add(plen as u64);
            }
        } else {
            let dc = add_c as i64 - rem_c as i64;
            let wd = wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
            if rem_c > 0 && add_c == 0 {
                if ckpt_m.file_blocks != ckpt_m.unique_extents
                    && (wd < dc || wal.wal_removed.contains(&eid))
                {
                    return Ok(None);
                }
            } else if wd < dc || wal.wal_removed.contains(&eid) {
                return Ok(None);
            }
        }
    }
    Ok(Some(exclusive_bytes))
}

pub(crate) fn check_rc_leq(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    eid: ExtentId,
    target: u64,
    wal: &FastWriteWalReplay,
) -> RafsResult<Option<(bool, u32)>> {
    let Some((rc_lb, is_exact, plen)) =
        crate::fast_quota_inspect::resolve_live_refcount_bound(file, sb, hdr, eid, wal)?
    else {
        return Ok(None);
    };
    if rc_lb > target {
        Ok(Some((false, plen)))
    } else if is_exact {
        Ok(Some((rc_lb <= target, plen)))
    } else {
        Ok(None)
    }
}

/// Single-pass exclusive-bytes quota check for `promote_branch` (`branch.rs:438-447`).
pub(crate) fn check_fast_promote_exclusive_quota(
    q: &FastQuotaTreeWal,
    source_branch: &str,
    target_branch: &str,
    max_bytes: u64,
) -> RafsResult<Option<()>> {
    let Some(src_excl) = compute_fast_branch_exclusive_bytes(
        &q.ctx.file, &q.ctx.sb, &q.hdr, &q.ctx.state, &q.wal,
        &q.buf, &q.ctx.blk_slices, q.init_eid, q.ckpt_roots.get(source_branch), source_branch,
    )? else {
        return Ok(None);
    };
    if src_excl > max_bytes {
        return Err(RafsError::QuotaExceeded {
            branch: target_branch.to_string(),
            limit: max_bytes,
            requested: src_excl,
        });
    }
    Ok(Some(()))
}

/// Single-pass exclusive-bytes quota check for `merge_branches` (`merge.rs:463-501`).
pub(crate) fn check_fast_merge_exclusive_quota(
    q: &FastQuotaTreeWal,
    source_branch: &str,
    target_branch: &str,
    merged_root: &Arc<FsNode>,
    max_bytes: u64,
) -> RafsResult<Option<()>> {
    if (q.hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(t_rec) = q.ctx.state.branches.get(target_branch) else { return Ok(None); };
    let Some(s_rec) = q.ctx.state.branches.get(source_branch) else { return Ok(None); };
    if s_rec.overlay_base_snap.is_none() {
        return crate::fast_quota_merge::check_fast_full_source_merge_exclusive_quota(
            q, source_branch, target_branch, merged_root, max_bytes,
        );
    }
    if q.wal.uncertain_own_branches.contains(source_branch) {
        return Ok(None);
    }
    if s_rec.own_extents.len() > crate::fast_quota_inspect::MAX_FAST_OWN_EXTENTS {
        return Ok(None);
    }

    let req_exclusive = if let Some(t_base_name) = t_rec.overlay_base_snap.as_deref() {
        if q.wal.uncertain_own_branches.contains(target_branch)
            || t_rec.own_extents.len() > crate::fast_quota_inspect::MAX_FAST_OWN_EXTENTS
        {
            return Ok(None);
        }
        let Some(base_sn) = q.ctx.state.snapshots.get(t_base_name) else { return Ok(None); };
        if base_sn.overlay_base_snap.is_some() {
            return Ok(None);
        }
        let mut inode_delta = 0i64;
        let mut m_added: AHashMap<ExtentId, u64> = AHashMap::new();
        let mut m_removed: AHashMap<ExtentId, u64> = AHashMap::new();
        if !diff_overlay_nodes(
            &base_sn.tree.root, merged_root, &q.buf, &q.ctx.blk_slices,
            &mut inode_delta, &mut m_added, &mut m_removed,
        )? {
            return Ok(None);
        }
        let mut cand: AHashSet<ExtentId> =
            AHashSet::with_capacity(t_rec.own_extents.len() + s_rec.own_extents.len());
        cand.extend(t_rec.own_extents.keys().copied());
        cand.extend(s_rec.own_extents.keys().copied());
        let mut excl = 0u64;
        for eid in cand {
            if !m_added.contains_key(&eid) {
                continue;
            }
            let lim = t_rec.own_extents.get(&eid).copied().unwrap_or(0)
                .saturating_add(s_rec.own_extents.get(&eid).copied().unwrap_or(0));
            if lim == 0 {
                continue;
            }
            let Some((is_excl, plen)) = check_rc_leq(&q.ctx.file, &q.ctx.sb, &q.hdr, eid, lim, &q.wal)? else {
                return Ok(None);
            };
            if is_excl {
                excl = excl.saturating_add(plen as u64);
            }
        }
        excl
    } else {
        if q.wal.rc_dec_uncertain_below_eid > 0 {
            return Ok(None);
        }
        let Some(ckpt_root) = q.ckpt_roots.get(target_branch) else { return Ok(None); };
        let Some(tail) = read_rbin3_tail_v2(&q.ctx.file, &q.ctx.sb)? else { return Ok(None); };
        let Some(ckpt_m) = tail.branches.get(target_branch).and_then(|b| b.metrics.as_ref()) else {
            return Ok(None);
        };
        if ckpt_m.exclusive_bytes != 0 && !crate::fast_full_inspect::has_surviving_snap_covering_root(&q.ctx.state, ckpt_root) {
            return Ok(None);
        }
        let (mut d1, mut d2) = (0i64, 0i64);
        let (mut t_added, mut t_removed) = (AHashMap::new(), AHashMap::new());
        let (mut m_added, mut m_removed) = (AHashMap::new(), AHashMap::new());
        if !diff_overlay_nodes(ckpt_root, &t_rec.tree.root, &q.buf, &q.ctx.blk_slices, &mut d1, &mut t_added, &mut t_removed)?
            || !diff_overlay_nodes(ckpt_root, merged_root, &q.buf, &q.ctx.blk_slices, &mut d2, &mut m_added, &mut m_removed)?
        {
            return Ok(None);
        }
        let mut cand: AHashSet<ExtentId> = AHashSet::new();
        cand.extend(t_added.keys().copied());
        cand.extend(t_removed.keys().copied());
        cand.extend(m_added.keys().copied());
        cand.extend(m_removed.keys().copied());
        cand.extend(s_rec.own_extents.keys().copied());
        if cand.len() > MAX_FAST_DIFF_EXTENTS {
            return Ok(None);
        }
        for (&eid, &delta) in &q.wal.wal_rc_deltas {
            if eid < q.init_eid && delta < 0 && !cand.contains(&eid) {
                return Ok(None);
            }
        }
        for &eid in &q.wal.wal_removed {
            if eid < q.init_eid && !cand.contains(&eid) {
                return Ok(None);
            }
        }
        let mut excl = 0u64;
        for eid in cand {
            if eid >= q.init_eid {
                if t_removed.contains_key(&eid) || m_removed.contains_key(&eid) {
                    return Ok(None);
                }
                if m_added.get(&eid).copied().unwrap_or(0) == 0 {
                    continue;
                }
                let lim = t_added.get(&eid).copied().unwrap_or(0)
                    .saturating_add(s_rec.own_extents.get(&eid).copied().unwrap_or(0));
                if lim == 0 {
                    continue;
                }
                let Some((is_excl, plen)) = check_rc_leq(&q.ctx.file, &q.ctx.sb, &q.hdr, eid, lim, &q.wal)? else {
                    return Ok(None);
                };
                if is_excl {
                    excl = excl.saturating_add(plen as u64);
                }
            } else {
                let t_dc = t_added.get(&eid).copied().unwrap_or(0) as i64
                    - t_removed.get(&eid).copied().unwrap_or(0) as i64;
                let s_own = s_rec.own_extents.get(&eid).copied().unwrap_or(0) as i64;
                let wd = q.wal.wal_rc_deltas.get(&eid).copied().unwrap_or(0);
                let m_add = m_added.get(&eid).copied().unwrap_or(0);
                let m_rem = m_removed.get(&eid).copied().unwrap_or(0);
                if m_rem > 0 && m_add == 0 && ckpt_m.file_blocks == ckpt_m.unique_extents {
                    continue;
                }
                if wd < t_dc + s_own || q.wal.wal_removed.contains(&eid) {
                    return Ok(None);
                }
            }
        }
        excl
    };

    if req_exclusive > max_bytes {
        return Err(RafsError::QuotaExceeded {
            branch: target_branch.to_string(),
            limit: max_bytes,
            requested: req_exclusive,
        });
    }
    Ok(Some(()))
}
