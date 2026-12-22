use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_extent_with_owner};
use crate::posix_mut::{lookup_node_ref, recompute_node_tree_hash_in_place, NodeMetaSnapshot};
use crate::tree::{refresh_dir_hash_delta, replace_node_at_mut, FsNode, FsTree, NodeKind};
use rafs_core::{ExtentId, InodeId, RafsResult};
use rafs_storage::{dec_ref, inc_ref, StorageState};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) fn merge_own_deltas(base: &mut Vec<(ExtentId, i64)>, extra: Vec<(ExtentId, i64)>) {
    if extra.is_empty() {
        return;
    }
    let mut map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    for (eid, d) in base.drain(..) {
        *map.entry(eid).or_insert(0) += d;
    }
    for (eid, d) in extra {
        *map.entry(eid).or_insert(0) += d;
    }
    for (eid, d) in map {
        if d != 0 {
            base.push((eid, d));
        }
    }
}

fn collect_sibling_paths_rec(
    node: &FsNode,
    target_inode: InodeId,
    skip_comps: &[String],
    cur: &mut Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for (name, child) in entries {
                cur.push(name.clone());
                collect_sibling_paths_rec(child, target_inode, skip_comps, cur, out);
                cur.pop();
            }
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            if node.inode_id == target_inode && cur.as_slice() != skip_comps {
                out.push(cur.clone());
            }
        }
    }
}

fn collect_sibling_paths(root: &FsNode, target_inode: InodeId, skip_comps: &[String]) -> Vec<Vec<String>> {
    let mut cur = Vec::new();
    let mut out = Vec::new();
    collect_sibling_paths_rec(root, target_inode, skip_comps, &mut cur, &mut out);
    out
}

fn apply_meta_to_path_mut(
    node_arc: &mut Arc<FsNode>,
    comps: &[String],
    snap: &NodeMetaSnapshot,
) {
    let node = Arc::make_mut(node_arc);
    if comps.is_empty() {
        node.mode = snap.mode;
        node.uid = snap.uid;
        node.gid = snap.gid;
        node.ctime_ms = snap.ctime_ms;
        node.mtime_ms = snap.mtime_ms;
        node.xattrs = snap.xattrs.clone();
        recompute_node_tree_hash_in_place(node);
        return;
    }
    let head = &comps[0];
    let old_h = match &node.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    if let NodeKind::Dir { entries } = &mut node.kind {
        if let Some(child) = entries.get_mut(head) {
            apply_meta_to_path_mut(child, &comps[1..], snap);
        }
    }
    let new_h = match &node.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    let parent_mtime = node.mtime_ms;
    refresh_dir_hash_delta(node, head, old_h.as_deref(), new_h.as_deref(), parent_mtime);
}

pub(crate) fn sync_hardlink_meta_siblings(
    root: &mut Arc<FsNode>,
    updated_comps: &[String],
    target_inode: InodeId,
    snap: &NodeMetaSnapshot,
) {
    let siblings = collect_sibling_paths(root, target_inode, updated_comps);
    for sib in siblings {
        apply_meta_to_path_mut(root, &sib, snap);
    }
}

pub(crate) fn sync_hardlink_content_siblings(
    tree: &mut FsTree,
    store: &mut StorageState,
    own_extents: &mut Option<&mut OwnExtentMap>,
    updated_comps: &[String],
    updated_node: &Arc<FsNode>,
    now: u64,
) -> RafsResult<Vec<(ExtentId, i64)>> {
    if updated_node.nlink <= 1 || matches!(updated_node.kind, NodeKind::Dir { .. }) {
        return Ok(Vec::new());
    }
    let siblings = collect_sibling_paths(&tree.root, updated_node.inode_id, updated_comps);
    if siblings.is_empty() {
        return Ok(Vec::new());
    }

    let mut new_counts = OwnExtentMap::new();
    crate::tree::collect_tree_extents_fast(updated_node, &mut new_counts);

    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let track_own = own_extents.is_some();

    for sib in siblings {
        let mut old_counts = OwnExtentMap::new();
        if let Ok(old_sib) = lookup_node_ref(&tree.root, &sib) {
            crate::tree::collect_tree_extents_fast(old_sib, &mut old_counts);
        }
        let mut bumped: Vec<ExtentId> = Vec::new();
        for (&eid, &nc) in &new_counts {
            let oc = old_counts.get(&eid).copied().unwrap_or(0);
            if nc > oc {
                for _ in 0..(nc - oc) {
                    if let Err(e) = inc_ref(store, eid) {
                        for prev in bumped {
                            let _ = dec_ref(store, prev);
                        }
                        return Err(e);
                    }
                    bumped.push(eid);
                }
            }
        }
        for &eid in &bumped {
            record_own_acquire(own_extents, eid);
            if track_own {
                *own_delta_map.entry(eid).or_insert(0) += 1;
            }
        }
        for (&eid, &oc) in &old_counts {
            let nc = new_counts.get(&eid).copied().unwrap_or(0);
            if oc > nc {
                for _ in 0..(oc - nc) {
                    let was_owned = own_extents.as_deref().map(|m| m.contains_key(&eid)).unwrap_or(false);
                    let _ = release_extent_with_owner(store, own_extents, eid)?;
                    if track_own && was_owned {
                        *own_delta_map.entry(eid).or_insert(0) -= 1;
                    }
                }
            }
        }
        replace_node_at_mut(&mut tree.root, &sib, Some(Arc::clone(updated_node)), now)?;
    }

    Ok(own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect())
}

pub(crate) fn sync_hardlink_content_siblings_wal(
    root: &mut Arc<FsNode>,
    updated_comps: &[String],
    updated_node: &Arc<FsNode>,
    now: u64,
) -> RafsResult<()> {
    if updated_node.nlink <= 1 || matches!(updated_node.kind, NodeKind::Dir { .. }) {
        return Ok(());
    }
    let siblings = collect_sibling_paths(root, updated_node.inode_id, updated_comps);
    for sib in siblings {
        replace_node_at_mut(root, &sib, Some(Arc::clone(updated_node)), now)?;
    }
    Ok(())
}

pub(crate) fn apply_node_hardlink_post_wal(
    root: &mut Arc<FsNode>,
    comps: &[String],
    old_hl: Option<(InodeId, u32)>,
    new_node: Option<&Arc<FsNode>>,
    now: u64,
) -> RafsResult<()> {
    if let Some((old_ino, old_nl)) = old_hl {
        let same_ino = new_node.map(|n| n.inode_id == old_ino).unwrap_or(false);
        if !same_ino {
            crate::posix_dir_mut::sync_inode_nlink_in_place(
                root,
                old_ino,
                old_nl.saturating_sub(1).max(1),
                now,
            );
        }
    }
    if let Some(n) = new_node {
        sync_hardlink_content_siblings_wal(root, comps, n, now)?;
    }
    Ok(())
}

pub fn vol_find_hardlink_sibling(
    handle: &crate::volume::VolumeHandle,
    branch: &str,
    path: &str,
) -> Option<String> {
    let norm = rafs_core::normalize_path(path).ok()?;
    let comps = rafs_core::split_path_components(&norm).ok()?;
    let g = handle.read();
    let br = g.state.branches.get(branch)?;
    let node = lookup_node_ref(&br.tree.root, &comps).ok()?;
    if node.nlink <= 1 || matches!(node.kind, NodeKind::Dir { .. }) {
        return None;
    }
    let sibs = collect_sibling_paths(&br.tree.root, node.inode_id, &comps);
    sibs.into_iter().next().map(|c| format!("/{}", c.join("/")))
}

fn count_non_dir_inodes_rec(node: &FsNode, counts: &mut ahash::AHashMap<InodeId, u32>) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for c in entries.values() {
                count_non_dir_inodes_rec(c, counts);
            }
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            *counts.entry(node.inode_id).or_insert(0) += 1;
        }
    }
}

fn apply_recalibrated_nlinks_rec(
    node_arc: &mut Arc<FsNode>,
    updates: &ahash::AHashMap<InodeId, u32>,
) {
    match &node_arc.kind {
        NodeKind::Dir { entries } => {
            let keys: Vec<String> = entries.keys().cloned().collect();
            for k in keys {
                let needs = {
                    let NodeKind::Dir { entries } = &node_arc.kind else { unreachable!() };
                    has_mismatch_rec(&entries[&k], updates)
                };
                if needs {
                    let dir_mut = Arc::make_mut(node_arc);
                    if let NodeKind::Dir { entries } = &mut dir_mut.kind {
                        if let Some(child) = entries.get_mut(&k) {
                            apply_recalibrated_nlinks_rec(child, updates);
                        }
                    }
                }
            }
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            if let Some(&want) = updates.get(&node_arc.inode_id) {
                if node_arc.nlink != want {
                    let n = Arc::make_mut(node_arc);
                    n.nlink = want;
                }
            }
        }
    }
}

fn has_mismatch_rec(node: &FsNode, updates: &ahash::AHashMap<InodeId, u32>) -> bool {
    match &node.kind {
        NodeKind::Dir { entries } => entries.values().any(|c| has_mismatch_rec(c, updates)),
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            updates.get(&node.inode_id).map(|&w| node.nlink != w).unwrap_or(false)
        }
    }
}

pub(crate) fn recalibrate_nlinks_for_inodes(root: &mut Arc<FsNode>, target_inodes: &[InodeId], _now: u64) {
    if target_inodes.is_empty() {
        return;
    }
    let mut counts = ahash::AHashMap::new();
    count_non_dir_inodes_rec(root, &mut counts);
    let mut updates = ahash::AHashMap::new();
    for &ino in target_inodes {
        if let Some(&cnt) = counts.get(&ino) {
            updates.insert(ino, cnt.max(1));
        }
    }
    if !updates.is_empty() && has_mismatch_rec(root, &updates) {
        apply_recalibrated_nlinks_rec(root, &updates);
    }
}

pub(crate) fn recalibrate_all_hardlink_nlinks(root: &mut Arc<FsNode>) {
    let mut counts = ahash::AHashMap::new();
    count_non_dir_inodes_rec(root, &mut counts);
    if has_mismatch_rec(root, &counts) {
        apply_recalibrated_nlinks_rec(root, &counts);
    }
}
