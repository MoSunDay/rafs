use crate::branch_accounting::OwnExtentMap;
use crate::fast_summary_dirty::{apply_own_rc_vec, ExactDirtyState};
use crate::state::VolumeState;
use crate::tree::{FsNode, NodeKind};
use crate::tree_reader::BlkSliceMap;
use ahash::{AHashMap, AHashSet};
use rafs_core::{ExtentId, RafsResult};
use std::sync::Arc;

/// Exact post-checkpoint (`eid >= init_eid`) extent counts for full (non-overlay) branches.
/// - Absent key: 0 post-ckpt extents (clean since checkpoint).
/// - `Some(map)`: exact multiset of all `eid >= init_eid` extents in the branch tree.
/// - `None`: unknown (must fall back conservatively on subsequent full-branch copies).
pub(crate) type FullPostMap = AHashMap<String, Option<OwnExtentMap>>;

fn collect_subtree_post_ckpt(
    node: &Arc<FsNode>,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    out: &mut OwnExtentMap,
) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            if blocks.is_empty()
                && crate::fast_large_delta::try_collect_large_overlay_post_ckpt(node, slices, init_eid, out)
            {
                return;
            }
            for bref in blocks.values() {
                if bref.extent_id >= init_eid {
                    *out.entry(bref.extent_id).or_insert(0) += 1;
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_post_ckpt(child, slices, init_eid, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

/// Merkle-pruned O(|diff|) delta of post-checkpoint extents between two trees.
pub(crate) fn collect_diff_post_ckpt_delta(
    old_node: &Arc<FsNode>,
    new_node: &Arc<FsNode>,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    added: &mut OwnExtentMap,
    removed: &mut OwnExtentMap,
) {
    if Arc::ptr_eq(old_node, new_node) || old_node.tree_hash == new_node.tree_hash {
        return;
    }
    match (&old_node.kind, &new_node.kind) {
        (NodeKind::Dir { entries: oe }, NodeKind::Dir { entries: ne }) => {
            for (k, nv) in ne {
                match oe.get(k) {
                    Some(ov) => collect_diff_post_ckpt_delta(ov, nv, slices, init_eid, added, removed),
                    None => collect_subtree_post_ckpt(nv, slices, init_eid, added),
                }
            }
            for (k, ov) in oe {
                if !ne.contains_key(k) {
                    collect_subtree_post_ckpt(ov, slices, init_eid, removed);
                }
            }
        }
        _ => {
            collect_subtree_post_ckpt(old_node, slices, init_eid, removed);
            collect_subtree_post_ckpt(new_node, slices, init_eid, added);
        }
    }
}

fn apply_post_diff(base: &mut OwnExtentMap, added: &OwnExtentMap, removed: &OwnExtentMap) {
    for (&eid, &cnt) in added {
        if cnt > 0 {
            *base.entry(eid).or_insert(0) += cnt;
        }
    }
    for (&eid, &cnt) in removed {
        if cnt > 0 {
            if let Some(cur) = base.get_mut(&eid) {
                if *cur > cnt {
                    *cur -= cnt;
                } else {
                    base.remove(&eid);
                }
            }
        }
    }
}

/// Incrementally updates `full_post[branch]` in O(|diff|) after a full-branch mutation.
pub(crate) fn update_full_branch_post_from_diff(
    full_post: &mut FullPostMap,
    branch: &str,
    old_root: &Arc<FsNode>,
    new_root: &Arc<FsNode>,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
) {
    if let Some(None) = full_post.get(branch) {
        return;
    }
    let mut added = OwnExtentMap::new();
    let mut removed = OwnExtentMap::new();
    collect_diff_post_ckpt_delta(old_root, new_root, slices, init_eid, &mut added, &mut removed);
    if added.is_empty() && removed.is_empty() {
        return;
    }
    let entry = full_post.entry(branch.to_string()).or_insert_with(|| Some(OwnExtentMap::new()));
    if let Some(map) = entry.as_mut() {
        apply_post_diff(map, &added, &removed);
    }
}

/// Extract exact post-checkpoint extents of a branch if known (either pre-ckpt overlay or known full).
pub(crate) fn known_branch_post_extents(
    state: &VolumeState,
    branch: &str,
    init_eid: ExtentId,
    pre_ckpt_full_snaps: &AHashSet<String>,
    uncertain_own_branches: &AHashSet<String>,
    full_post: &FullPostMap,
) -> Option<OwnExtentMap> {
    let br = state.branches.get(branch)?;
    if let Some(base) = br.overlay_base_snap.as_deref() {
        if pre_ckpt_full_snaps.contains(base) && !uncertain_own_branches.contains(branch) {
            let post: OwnExtentMap = br
                .own_extents
                .iter()
                .filter(|(&e, &c)| e >= init_eid && c > 0)
                .map(|(&e, &c)| (e, c))
                .collect();
            return Some(post);
        }
        return None;
    }
    match full_post.get(branch) {
        None => Some(OwnExtentMap::new()),
        Some(Some(m)) => Some(m.clone()),
        Some(None) => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_promote_post_to_wal_maps(
    state: &VolumeState,
    source_branch: &str,
    target_branch: &str,
    init_eid: ExtentId,
    next_eid: ExtentId,
    pre_ckpt_full_snaps: &AHashSet<String>,
    uncertain_own_branches: &mut AHashSet<String>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    full_post: &mut FullPostMap,
) {
    let src_post = known_branch_post_extents(
        state, source_branch, init_eid, pre_ckpt_full_snaps, uncertain_own_branches, full_post,
    );
    if let Some(post_map) = src_post {
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
        for (&eid, &cnt) in &post_map {
            if cnt > 0 && !wal_removed.contains(&eid) {
                *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
            }
        }
        full_post.insert(target_branch.to_string(), Some(post_map));
    } else {
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        full_post.insert(target_branch.to_string(), None);
    }
    uncertain_own_branches.remove(target_branch);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_merge_post_to_wal_maps(
    tgt_name: &str,
    old_tgt_post: Option<OwnExtentMap>,
    src_known: bool,
    old_root: Option<Arc<FsNode>>,
    new_root: Option<&Arc<FsNode>>,
    slices: &BlkSliceMap,
    init_eid: ExtentId,
    next_eid: ExtentId,
    uncertain_own_branches: &mut AHashSet<String>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    full_post: &mut FullPostMap,
) {
    uncertain_own_branches.remove(tgt_name);
    if src_known {
        if let (Some(mut post_map), Some(oroot), Some(nroot)) = (old_tgt_post, old_root, new_root) {
            let mut added = OwnExtentMap::new();
            let mut removed = OwnExtentMap::new();
            collect_diff_post_ckpt_delta(&oroot, nroot, slices, init_eid, &mut added, &mut removed);
            apply_post_diff(&mut post_map, &added, &removed);
            *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
            for (&eid, &cnt) in &post_map {
                if cnt > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                }
            }
            full_post.insert(tgt_name.to_string(), Some(post_map));
            return;
        }
    }
    *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
    full_post.insert(tgt_name.to_string(), None);
}

/// Exact WAL refcount/ownership tracking for `MetaPolicyOp::RollbackBranch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_rollback_branch_to_wal_maps(
    state: &VolumeState,
    branch: &str,
    target_snapshot: &str,
    safety_snap_name: &str,
    init_eid: ExtentId,
    next_eid: ExtentId,
    pre_ckpt_full_snaps: &AHashSet<String>,
    uncertain_own_branches: &mut AHashSet<String>,
    uncertain_own_snaps: &mut AHashSet<String>,
    wal_removed: &AHashSet<ExtentId>,
    wal_rc_deltas: &mut AHashMap<ExtentId, i64>,
    rc_inc_uncertain_below_eid: &mut ExtentId,
    full_post: &mut FullPostMap,
) {
    if uncertain_own_branches.contains(branch) {
        uncertain_own_snaps.insert(safety_snap_name.to_string());
    } else {
        uncertain_own_snaps.remove(safety_snap_name);
    }

    let Some(target_sn) = state.snapshots.get(target_snapshot) else {
        uncertain_own_branches.insert(branch.to_string());
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        full_post.insert(branch.to_string(), None);
        return;
    };

    if branch == "main" {
        uncertain_own_branches.remove(branch);
        if target_sn.overlay_base_snap.is_none() && pre_ckpt_full_snaps.contains(target_snapshot) {
            *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
            full_post.insert(branch.to_string(), Some(OwnExtentMap::new()));
            return;
        }
        let ov_pre_ok = target_sn
            .overlay_base_snap
            .as_deref()
            .map(|rb| pre_ckpt_full_snaps.contains(rb))
            .unwrap_or(false)
            && !uncertain_own_snaps.contains(target_snapshot);
        if ov_pre_ok {
            *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(init_eid);
            let mut post_map = OwnExtentMap::new();
            for (&eid, &cnt) in &target_sn.own_extents {
                if cnt > 0 && !wal_removed.contains(&eid) {
                    *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                    if eid >= init_eid {
                        *post_map.entry(eid).or_insert(0) += cnt;
                    }
                }
            }
            full_post.insert(branch.to_string(), Some(post_map));
            return;
        }
        *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
        full_post.insert(branch.to_string(), None);
        return;
    }

    match target_sn.overlay_base_snap.as_deref() {
        None => {
            uncertain_own_branches.remove(branch);
            full_post.remove(branch);
        }
        Some(root_base) if state.snapshots.contains_key(root_base) => {
            if !uncertain_own_snaps.contains(target_snapshot) {
                for (&eid, &cnt) in &target_sn.own_extents {
                    if cnt > 0 && !wal_removed.contains(&eid) {
                        *wal_rc_deltas.entry(eid).or_insert(0) += cnt as i64;
                    }
                }
                uncertain_own_branches.remove(branch);
            } else {
                uncertain_own_branches.insert(branch.to_string());
                *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
            }
            full_post.remove(branch);
        }
        Some(_) => {
            uncertain_own_branches.remove(branch);
            *rc_inc_uncertain_below_eid = (*rc_inc_uncertain_below_eid).max(next_eid);
            full_post.insert(branch.to_string(), None);
        }
    }
}

/// Exact `ExactDirtyState` step for `MetaPolicyOp::RollbackBranch`.
pub(crate) fn step_exact_dirty_rollback(
    st: &mut ExactDirtyState<'_>,
    br_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    sn_ov: &mut AHashMap<String, (Option<String>, OwnExtentMap)>,
    branch: &str,
    target_snapshot: &str,
    safety_snap_name: &str,
) -> RafsResult<bool> {
    let Some((old_ov, old_own)) = br_ov.get(branch).cloned() else {
        return Ok(false);
    };
    let Some((t_ov, t_own)) = sn_ov.get(target_snapshot).cloned() else {
        return Ok(false);
    };
    crate::fast_full_cancel::register_safety_full_snap_dirty(st, branch, safety_snap_name, &old_ov);
    sn_ov.insert(safety_snap_name.to_string(), (old_ov, old_own));

    if branch == "main" {
        if t_ov.is_none() && st.pre_ckpt_full_snaps.contains(target_snapshot) {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
            st.full_branch_post_counts.remove(branch);
            st.full_branch_post_unknown.remove(branch);
        } else if t_ov.as_deref().map(|rb| st.pre_ckpt_full_snaps.contains(rb)).unwrap_or(false) {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.init_eid);
            if !apply_own_rc_vec(st, &t_own, 1)? {
                return Ok(false);
            }
            let pe: OwnExtentMap = t_own.iter().filter(|(&e, &c)| e >= st.init_eid && c > 0).map(|(&e, &c)| (e, c)).collect();
            st.full_branch_post_counts.insert(branch.to_string(), pe);
            st.full_branch_post_unknown.remove(branch);
        } else {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
            st.full_branch_post_unknown.insert(branch.to_string());
        }
        br_ov.insert(branch.to_string(), (None, OwnExtentMap::new()));
        return Ok(true);
    }

    match t_ov.as_deref() {
        None => {
            br_ov.insert(branch.to_string(), (Some(target_snapshot.to_string()), OwnExtentMap::new()));
            st.full_branch_post_counts.remove(branch);
            st.full_branch_post_unknown.remove(branch);
            Ok(true)
        }
        Some(root_base) if sn_ov.contains_key(root_base) => {
            if !apply_own_rc_vec(st, &t_own, 1)? {
                return Ok(false);
            }
            br_ov.insert(branch.to_string(), (Some(root_base.to_string()), t_own));
            st.full_branch_post_counts.remove(branch);
            st.full_branch_post_unknown.remove(branch);
            Ok(true)
        }
        Some(_) => {
            st.rc_inc_uncertain_below = st.rc_inc_uncertain_below.max(st.next_eid);
            st.full_branch_post_unknown.insert(branch.to_string());
            br_ov.insert(branch.to_string(), (None, OwnExtentMap::new()));
            Ok(true)
        }
    }
}
