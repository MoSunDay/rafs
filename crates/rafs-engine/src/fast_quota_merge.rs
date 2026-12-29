use crate::bin_codec::RBIN3_FLAG_EXTENTS_SORTED;
use crate::fast_quota_full::{check_rc_leq, FastQuotaTreeWal};
use crate::fast_quota_inspect::{diff_overlay_nodes, MAX_FAST_DIFF_EXTENTS, MAX_FAST_OWN_EXTENTS};
use crate::ref_metrics::read_rbin3_tail_v2;
use crate::tree::{lookup_node, FsNode, FsTree, NodeKind};
use crate::tree_reader::{resolve_node_blocks, BlkSliceMap};
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsError, RafsResult};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Checks whether all target paths in `import-dir` are safe for fast WAL import,
/// allowing overwriting existing regular files (`nlink == 1`, `size <= max_bytes`, no xattrs/non-root owner)
/// and collecting their old extent IDs for release after new extents are written.
pub(crate) fn collect_fast_import_replaced_extents(
    tree: &FsTree,
    dirs: &[(Vec<String>, Option<u32>)],
    files: &[(Vec<String>, PathBuf)],
    symlinks: &[(Vec<String>, String)],
    buf: &[u8],
    blk_slices: &BlkSliceMap,
    allow_overwrite: bool,
    max_old_bytes: u64,
) -> RafsResult<Option<Vec<ExtentId>>> {
    for (comps, _) in dirs {
        for d in 1..=comps.len() {
            let sub = format!("/{}", comps[..d].join("/"));
            if let Ok(n) = lookup_node(tree, &sub) {
                if !matches!(n.kind, NodeKind::Dir { .. }) {
                    return Ok(None);
                }
            }
        }
    }
    let mut replaced = Vec::new();
    let mut old_bytes_total = 0u64;
    for (is_sym, comps) in files
        .iter()
        .map(|(c, _)| (false, c))
        .chain(symlinks.iter().map(|(c, _)| (true, c)))
    {
        for d in 1..comps.len() {
            let sub = format!("/{}", comps[..d].join("/"));
            if let Ok(n) = lookup_node(tree, &sub) {
                if !matches!(n.kind, NodeKind::Dir { .. }) {
                    return Ok(None);
                }
            }
        }
        let full = format!("/{}", comps.join("/"));
        if let Ok(n) = lookup_node(tree, &full) {
            if is_sym || n.nlink > 1 || !n.xattrs.is_empty() || n.uid != 0 || n.gid != 0 {
                return Ok(None);
            }
            match &n.kind {
                NodeKind::File { size: 0, .. } => {}
                NodeKind::File { size, .. } if allow_overwrite => {
                    old_bytes_total = old_bytes_total.saturating_add(*size);
                    if old_bytes_total > max_old_bytes {
                        return Ok(None);
                    }
                    let old_blks = resolve_node_blocks(&n, buf, blk_slices)?;
                    for bref in old_blks.values() {
                        replaced.push(bref.extent_id);
                    }
                }
                _ => return Ok(None),
            }
        }
    }
    Ok(Some(replaced))
}

/// Applies replaced old extents from overwritten files during `try_fast_import_host_dir`.
pub(crate) fn release_fast_import_replaced_extents(
    is_overlay: bool,
    local_own: &mut crate::branch_accounting::OwnExtentMap,
    own_delta_map: &mut BTreeMap<ExtentId, i64>,
    refcount_delta_map: &mut BTreeMap<ExtentId, i64>,
    replaced: &[ExtentId],
) {
    for &old_eid in replaced {
        let should_dec = if is_overlay {
            if let Some(cur) = local_own.get_mut(&old_eid) {
                if *cur <= 1 {
                    local_own.remove(&old_eid);
                } else {
                    *cur -= 1;
                }
                *own_delta_map.entry(old_eid).or_insert(0) -= 1;
                true
            } else {
                false
            }
        } else {
            true
        };
        if should_dec {
            *refcount_delta_map.entry(old_eid).or_insert(0) -= 1;
        }
    }
}

/// Exact single-pass exclusive-bytes quota check for `merge_branches` when `source_branch`
/// is a FULL branch (`s_rec.overlay_base_snap.is_none()`) and `target_branch` is either
/// an overlay branch (Case 3) or a FULL branch (Case 4).
///
/// Uses the Pigeonhole invariant: if a surviving pre-checkpoint full snapshot `s_base` holds
/// all `hdr.extent_count` pre-checkpoint extents, then every pre-checkpoint extent has at least
/// 1 reference in `s_base` outside both `source_branch` and `target_branch`, so
/// `ext.refcount >= s_own + t_own + 1 > s_own + t_own`. Thus only post-checkpoint extents
/// (`eid >= q.init_eid`) in `merged_root` can satisfy `ext.refcount <= t_own + s_own`.
pub(crate) fn check_fast_full_source_merge_exclusive_quota(
    q: &FastQuotaTreeWal,
    source_branch: &str,
    target_branch: &str,
    merged_root: &Arc<FsNode>,
    max_bytes: u64,
) -> RafsResult<Option<()>> {
    if (q.hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 || q.wal.rc_dec_uncertain_below_eid > 0 {
        return Ok(None);
    }
    let Some(t_rec) = q.ctx.state.branches.get(target_branch) else { return Ok(None); };
    let Some(s_rec) = q.ctx.state.branches.get(source_branch) else { return Ok(None); };
    if s_rec.overlay_base_snap.is_some() {
        return Ok(None);
    }
    let Some(tail) = read_rbin3_tail_v2(&q.ctx.file, &q.ctx.sb)? else { return Ok(None); };
    let s_base_name = tail.snapshots.iter().find_map(|(sname, ps)| {
        let covers_all = ps.overlay_base_snap.is_none()
            && ps.metrics.as_ref().map(|m| m.unique_extents == q.hdr.extent_count as usize).unwrap_or(false)
            && q.ctx.state.snapshots.contains_key(sname);
        if covers_all { Some(sname.as_str()) } else { None }
    }).or_else(|| {
        tail.branches.iter().find_map(|(bname, pb)| {
            let covers_all = pb.overlay_base_snap.is_none()
                && pb.metrics.as_ref().map(|m| m.unique_extents == q.hdr.extent_count as usize).unwrap_or(false);
            let Some(ckpt_root) = covers_all.then(|| q.ckpt_roots.get(bname)).flatten() else { return None; };
            q.ctx.state.snapshots.iter().find_map(|(sname, sn)| {
                if sn.overlay_base_snap.is_none() && Arc::ptr_eq(&sn.tree.root, ckpt_root) {
                    Some(sname.as_str())
                } else { None }
            })
        })
    });
    let Some(s_base_name) = s_base_name else { return Ok(None); };
    let s_base_root = &q.ctx.state.snapshots[s_base_name].tree.root;

    let (mut d_m, mut d_s) = (0i64, 0i64);
    let (mut m_added, mut m_removed) = (AHashMap::new(), AHashMap::new());
    let (mut s_added, mut s_removed) = (AHashMap::new(), AHashMap::new());
    if !diff_overlay_nodes(
        s_base_root, merged_root, &q.buf, &q.ctx.blk_slices, &mut d_m, &mut m_added, &mut m_removed,
    )? || !diff_overlay_nodes(
        s_base_root, &s_rec.tree.root, &q.buf, &q.ctx.blk_slices, &mut d_s, &mut s_added, &mut s_removed,
    )? {
        return Ok(None);
    }
    let m_post_cnt = m_added.iter().filter(|(&e, &c)| e >= q.init_eid && c > 0).count();
    if m_post_cnt > MAX_FAST_DIFF_EXTENTS {
        return Ok(None);
    }

    let t_post: AHashMap<ExtentId, u64> = if t_rec.overlay_base_snap.is_some() {
        if q.wal.uncertain_own_branches.contains(target_branch)
            || t_rec.own_extents.len() > MAX_FAST_OWN_EXTENTS
        {
            return Ok(None);
        }
        t_rec
            .own_extents
            .iter()
            .filter(|(&e, &c)| e >= q.init_eid && c > 0)
            .map(|(&e, &c)| (e, c))
            .collect()
    } else {
        let mut d_t = 0i64;
        let (mut t_added, mut t_removed) = (AHashMap::new(), AHashMap::new());
        if !diff_overlay_nodes(
            s_base_root, &t_rec.tree.root, &q.buf, &q.ctx.blk_slices, &mut d_t, &mut t_added, &mut t_removed,
        )? {
            return Ok(None);
        }
        t_added
            .into_iter()
            .filter(|&(e, c)| e >= q.init_eid && c > 0)
            .collect()
    };

    let mut req_exclusive = 0u64;
    for (&eid, &mc) in &m_added {
        if eid < q.init_eid || mc == 0 {
            continue;
        }
        let lim = t_post
            .get(&eid)
            .copied()
            .unwrap_or(0)
            .saturating_add(s_added.get(&eid).copied().unwrap_or(0));
        if lim == 0 {
            continue;
        }
        let Some((is_excl, plen)) =
            check_rc_leq(&q.ctx.file, &q.ctx.sb, &q.hdr, eid, lim, &q.wal)?
        else {
            return Ok(None);
        };
        if is_excl {
            req_exclusive = req_exclusive.saturating_add(plen as u64);
        }
    }
    if req_exclusive > max_bytes {
        return Err(RafsError::QuotaExceeded {
            branch: target_branch.to_string(),
            limit: max_bytes,
            requested: req_exclusive,
        });
    }
    Ok(Some(()))
}

/// Computes exact freed exclusive bytes from `replaced_extents` whose net refcount delta
/// is strictly negative and matches the extent's entire live refcount (`rc == net_dec`).
pub(crate) fn compute_freed_solo_bytes_for_import(
    file: &std::fs::File,
    sb: &rafs_core::Superblock,
    hdr: &crate::bin_codec::Rbin3Header,
    wal: &crate::dedup_index_disk::FastWriteWalReplay,
    refcount_delta_map: &BTreeMap<ExtentId, i64>,
    replaced_extents: &[ExtentId],
) -> RafsResult<Option<u64>> {
    if replaced_extents.is_empty() {
        return Ok(Some(0));
    }
    let mut seen: ahash::AHashSet<ExtentId> = ahash::AHashSet::with_capacity(replaced_extents.len());
    let mut freed = 0u64;
    for &eid in replaced_extents {
        if !seen.insert(eid) {
            continue;
        }
        let net_d = refcount_delta_map.get(&eid).copied().unwrap_or(0);
        if net_d >= 0 {
            continue;
        }
        let dec = (-net_d) as u64;
        let Some((is_excl, plen)) =
            crate::fast_quota_inspect::check_rc_equals(file, sb, hdr, eid, dec, wal)?
        else {
            return Ok(None);
        };
        if is_excl {
            freed = freed.saturating_add(plen as u64);
        }
    }
    Ok(Some(freed))
}
