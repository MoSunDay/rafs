use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_extent_with_owner};
use crate::posix_mut::lookup_node_ref;
use crate::tree::{
    build_dir_node, build_symlink_node, collect_tree_extents, lookup_node, refresh_dir_hash_delta,
    replace_node_at_mut, validate_parent_dir_exists, FsNode, FsTree, NodeKind,
};
use crate::volume_ops::RenameOutcome;
use rafs_core::{normalize_path, split_path_components, ExtentId, InodeId, RafsError, RafsResult};
use rafs_storage::{inc_ref, StorageState};
use std::collections::BTreeMap;
use std::sync::Arc;

fn subtree_has_inode(node: &FsNode, target_inode: InodeId, new_nlink: u32) -> bool {
    match &node.kind {
        NodeKind::Dir { entries } => entries.values().any(|c| subtree_has_inode(c, target_inode, new_nlink)),
        NodeKind::File { .. } | NodeKind::Symlink { .. } => node.inode_id == target_inode && node.nlink != new_nlink,
    }
}

pub(crate) fn sync_inode_nlink_in_place(
    node_arc: &mut Arc<FsNode>,
    target_inode: InodeId,
    new_nlink: u32,
    now: u64,
) -> bool {
    if !subtree_has_inode(node_arc, target_inode, new_nlink) {
        return false;
    }
    let node = Arc::make_mut(node_arc);
    match &mut node.kind {
        NodeKind::Dir { entries } => {
            let mut changed = false;
            for child in entries.values_mut() {
                if sync_inode_nlink_in_place(child, target_inode, new_nlink, now) {
                    changed = true;
                }
            }
            if changed {
                node.mtime_ms = now;
            }
            changed
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            node.nlink = new_nlink;
            node.ctime_ms = now;
            true
        }
    }
}

pub fn mkdir_in_place(
    tree: &mut FsTree,
    norm_path: &str,
    mode: u32,
    recursive: bool,
    now: u64,
) -> RafsResult<(String, Arc<FsNode>, u64)> {
    let comps = split_path_components(norm_path)?;
    if comps.is_empty() {
        return Err(RafsError::AlreadyExists("root '/' already exists".into()));
    }
    if !recursive {
        if lookup_node_ref(&tree.root, &comps).is_ok() {
            return Err(RafsError::AlreadyExists(format!("'{norm_path}' already exists")));
        }
        validate_parent_dir_exists(&tree.root, &comps)?;
        let id = tree.next_inode_id;
        let dir = build_dir_node(id, mode & 0o7777, BTreeMap::new(), BTreeMap::new(), now);
        replace_node_at_mut(&mut tree.root, &comps, Some(Arc::clone(&dir)), now)?;
        tree.next_inode_id = id + 1;
        return Ok((norm_path.to_string(), dir, 1));
    }

    let mut first_missing: Option<usize> = None;
    for d in 1..=comps.len() {
        match lookup_node_ref(&tree.root, &comps[..d]) {
            Ok(n) => {
                if !matches!(n.kind, NodeKind::Dir { .. }) {
                    let sub = format!("/{}", comps[..d].join("/"));
                    return Err(RafsError::NotADirectory(format!("'{sub}' is not a dir")));
                }
            }
            Err(RafsError::NotFound(_)) => {
                first_missing = Some(d);
                break;
            }
            Err(e) => return Err(e),
        }
    }
    let Some(d0) = first_missing else {
        return Ok((norm_path.to_string(), Arc::clone(&tree.root), 0));
    };
    let added = (comps.len() - d0 + 1) as u64;
    let base_id = tree.next_inode_id;
    let mut cur_node = build_dir_node(base_id + added - 1, mode & 0o7777, BTreeMap::new(), BTreeMap::new(), now);
    for step in (d0..comps.len()).rev() {
        let mut entries = BTreeMap::new();
        entries.insert(comps[step].clone(), cur_node);
        let id = base_id + (step - d0) as u64;
        cur_node = build_dir_node(id, mode & 0o7777, entries, BTreeMap::new(), now);
    }
    replace_node_at_mut(&mut tree.root, &comps[..d0], Some(Arc::clone(&cur_node)), now)?;
    tree.next_inode_id = base_id + added;
    let top_path = format!("/{}", comps[..d0].join("/"));
    Ok((top_path, cur_node, added))
}

pub fn rmdir_in_place(tree: &mut FsTree, norm_path: &str, now: u64) -> RafsResult<()> {
    let comps = split_path_components(norm_path)?;
    if comps.is_empty() {
        return Err(RafsError::Busy("cannot remove root '/'".into()));
    }
    match &lookup_node_ref(&tree.root, &comps)?.kind {
        NodeKind::Dir { entries } => {
            if !entries.is_empty() {
                return Err(RafsError::DirectoryNotEmpty(format!("'{norm_path}' is not empty")));
            }
        }
        _ => return Err(RafsError::NotADirectory(format!("'{norm_path}' is not a directory"))),
    }
    replace_node_at_mut(&mut tree.root, &comps, None, now)
}

pub fn symlink_in_place(
    tree: &mut FsTree,
    norm_path: &str,
    target: &str,
    now: u64,
) -> RafsResult<Arc<FsNode>> {
    if target.is_empty() {
        return Err(RafsError::NotFound("symlink target cannot be empty".into()));
    }
    let comps = split_path_components(norm_path)?;
    if comps.is_empty() {
        return Err(RafsError::AlreadyExists("root '/' already exists".into()));
    }
    if lookup_node_ref(&tree.root, &comps).is_ok() {
        return Err(RafsError::AlreadyExists(format!("'{norm_path}' already exists")));
    }
    validate_parent_dir_exists(&tree.root, &comps)?;
    let id = tree.next_inode_id;
    let node = build_symlink_node(id, target.to_string(), BTreeMap::new(), now);
    replace_node_at_mut(&mut tree.root, &comps, Some(Arc::clone(&node)), now)?;
    tree.next_inode_id = id + 1;
    Ok(node)
}

pub fn apply_wal_hardlink_mut(
    tree: &mut FsTree,
    norm_src: &str,
    norm_dst: &str,
    now: u64,
) -> RafsResult<()> {
    let src_comps = split_path_components(norm_src)?;
    let dst_comps = split_path_components(norm_dst)?;
    let src_node = lookup_node(tree, norm_src)?;
    let new_nlink = src_node.nlink.saturating_add(1);
    let mut linked = (*src_node).clone();
    linked.nlink = new_nlink;
    linked.ctime_ms = now;
    let linked_arc = Arc::new(linked);
    if src_node.nlink > 1 {
        sync_inode_nlink_in_place(&mut tree.root, src_node.inode_id, new_nlink, now);
    } else {
        replace_node_at_mut(&mut tree.root, &src_comps, Some(Arc::clone(&linked_arc)), now)?;
    }
    replace_node_at_mut(&mut tree.root, &dst_comps, Some(linked_arc), now)?;
    Ok(())
}

pub fn hardlink_file_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    norm_src: &str,
    norm_dst: &str,
    now: u64,
) -> RafsResult<Vec<(ExtentId, i64)>> {
    let dst_comps = split_path_components(norm_dst)?;
    if dst_comps.is_empty() {
        return Err(RafsError::AlreadyExists("root '/' already exists".into()));
    }
    let src_node = lookup_node(tree, norm_src)?;
    if matches!(src_node.kind, NodeKind::Dir { .. }) {
        return Err(RafsError::PermissionDenied("cannot hardlink directory".into()));
    }
    if lookup_node_ref(&tree.root, &dst_comps).is_ok() {
        return Err(RafsError::AlreadyExists(format!("'{norm_dst}' already exists")));
    }
    validate_parent_dir_exists(&tree.root, &dst_comps)?;

    let mut counts = BTreeMap::new();
    collect_tree_extents(&src_node, &mut counts);
    let mut bumped: Vec<ExtentId> = Vec::new();
    for (&eid, &cnt) in &counts {
        for _ in 0..cnt {
            if let Err(e) = inc_ref(store, eid) {
                for prev in bumped { let _ = rafs_storage::dec_ref(store, prev); }
                return Err(e);
            }
            bumped.push(eid);
        }
    }
    let track_own = own_extents.is_some();
    let mut own_delta = Vec::new();
    for (&eid, &cnt) in &counts {
        for _ in 0..cnt { record_own_acquire(&mut own_extents, eid); }
        if track_own && cnt > 0 { own_delta.push((eid, cnt as i64)); }
    }
    drop(src_node);
    apply_wal_hardlink_mut(tree, norm_src, norm_dst, now)?;
    Ok(own_delta)
}

fn rename_same_parent_mut(
    dir_arc: &mut Arc<FsNode>,
    parent_comps: &[String],
    from_name: &str,
    to_name: &str,
    exchange: bool,
    now: u64,
) -> Option<Arc<FsNode>> {
    let dir = Arc::make_mut(dir_arc);
    if parent_comps.is_empty() {
        if exchange {
            let (a, b, ha, hb) = {
                let NodeKind::Dir { entries } = &mut dir.kind else { unreachable!() };
                let a = entries.remove(from_name).expect("validated from");
                let b = entries.get(to_name).cloned().expect("validated to");
                let ha = a.tree_hash.clone();
                let hb = b.tree_hash.clone();
                entries.insert(from_name.to_string(), Arc::clone(&b));
                (a, b, ha, hb)
            };
            let _ = b;
            refresh_dir_hash_delta(dir, from_name, Some(&ha), Some(&hb), now);
            {
                let NodeKind::Dir { entries } = &mut dir.kind else { unreachable!() };
                entries.insert(to_name.to_string(), a);
            }
            refresh_dir_hash_delta(dir, to_name, Some(&hb), Some(&ha), now);
            return None;
        }
        let (src, h_src) = {
            let NodeKind::Dir { entries } = &mut dir.kind else { unreachable!() };
            let src = entries.remove(from_name).expect("validated from");
            let h_src = src.tree_hash.clone();
            (src, h_src)
        };
        refresh_dir_hash_delta(dir, from_name, Some(&h_src), None, now);
        let (overwritten, h_old_dst) = {
            let NodeKind::Dir { entries } = &mut dir.kind else { unreachable!() };
            let ov = entries.insert(to_name.to_string(), src);
            let hod = ov.as_ref().map(|d| d.tree_hash.clone());
            (ov, hod)
        };
        refresh_dir_hash_delta(dir, to_name, h_old_dst.as_deref(), Some(&h_src), now);
        return overwritten;
    }
    let head = &parent_comps[0];
    let old_h = match &dir.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    let ov = {
        let NodeKind::Dir { entries } = &mut dir.kind else { unreachable!() };
        let child = entries.get_mut(head).expect("validated parent");
        rename_same_parent_mut(child, &parent_comps[1..], from_name, to_name, exchange, now)
    };
    let new_h = match &dir.kind {
        NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
        _ => None,
    };
    refresh_dir_hash_delta(dir, head, old_h.as_deref(), new_h.as_deref(), now);
    ov
}

pub fn apply_wal_rename_mut(
    tree: &mut FsTree,
    norm_from: &str,
    norm_to: &str,
    exchange: bool,
    now: u64,
) -> RafsResult<Option<Arc<FsNode>>> {
    let src_comps = split_path_components(norm_from)?;
    let dst_comps = split_path_components(norm_to)?;
    let same_parent = src_comps.len() == dst_comps.len()
        && src_comps[..src_comps.len() - 1] == dst_comps[..dst_comps.len() - 1];
    let overwritten = if same_parent {
        let p = &src_comps[..src_comps.len() - 1];
        let fnm = &src_comps[src_comps.len() - 1];
        let tnm = &dst_comps[dst_comps.len() - 1];
        rename_same_parent_mut(&mut tree.root, p, fnm, tnm, exchange, now)
    } else if exchange {
        let a_node = lookup_node(tree, norm_from)?;
        let b_node = lookup_node(tree, norm_to)?;
        replace_node_at_mut(&mut tree.root, &src_comps, Some(b_node), now)?;
        replace_node_at_mut(&mut tree.root, &dst_comps, Some(a_node), now)?;
        None
    } else {
        let src_node = lookup_node(tree, norm_from)?;
        let ov = lookup_node(tree, norm_to).ok();
        replace_node_at_mut(&mut tree.root, &src_comps, None, now)?;
        replace_node_at_mut(&mut tree.root, &dst_comps, Some(src_node), now)?;
        ov
    };
    if let Some(ref ov) = overwritten {
        if ov.nlink > 1 {
            let new_nlink = ov.nlink.saturating_sub(1).max(1);
            sync_inode_nlink_in_place(&mut tree.root, ov.inode_id, new_nlink, now);
        }
    }
    Ok(overwritten)
}

#[allow(clippy::too_many_arguments)]
pub fn rename_path_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    from: &str,
    to: &str,
    noreplace: bool,
    exchange: bool,
    now: u64,
) -> RafsResult<(RenameOutcome, Vec<(ExtentId, i64)>, i64)> {
    if noreplace && exchange {
        return Err(RafsError::InvalidArgument(
            "RENAME_NOREPLACE and RENAME_EXCHANGE are mutually exclusive".into(),
        ));
    }
    let norm_from = normalize_path(from)?;
    let norm_to = normalize_path(to)?;
    if norm_from == "/" || norm_to == "/" {
        return Err(RafsError::Busy("cannot rename root '/'".into()));
    }
    let src_comps = split_path_components(&norm_from)?;
    let dst_comps = split_path_components(&norm_to)?;

    // Phase 1: full read-only validation BEFORE any Arc::make_mut mutation!
    let (src_is_dir, dst_is_dir) = {
        let src_ref = lookup_node_ref(&tree.root, &src_comps)?;
        let dst_opt = lookup_node_ref(&tree.root, &dst_comps).ok();
        let sid = matches!(src_ref.kind, NodeKind::Dir { .. });
        let did = dst_opt.map(|d| matches!(d.kind, NodeKind::Dir { .. })).unwrap_or(false);
        let same_ino = dst_opt.map(|d| d.inode_id == src_ref.inode_id).unwrap_or(false);
        if exchange {
            if norm_from == norm_to {
                return Ok((RenameOutcome { applied: false, src_is_dir: sid, dst_is_dir: did }, Vec::new(), 0));
            }
            if norm_to.starts_with(&format!("{norm_from}/")) || norm_from.starts_with(&format!("{norm_to}/")) {
                return Err(RafsError::InvalidArgument("cannot exchange ancestor with descendant".into()));
            }
            let _ = lookup_node_ref(&tree.root, &dst_comps)?;
        } else {
            if noreplace && dst_opt.is_some() {
                return Err(RafsError::AlreadyExists(format!("rename target '{norm_to}' already exists")));
            }
            if norm_from == norm_to || same_ino {
                return Ok((RenameOutcome { applied: false, src_is_dir: sid, dst_is_dir: did }, Vec::new(), 0));
            }
            if norm_to.starts_with(&format!("{norm_from}/")) {
                return Err(RafsError::InvalidArgument("cannot move directory inside itself".into()));
            }
            validate_parent_dir_exists(&tree.root, &dst_comps)?;
            if let Some(d) = dst_opt {
                match (&src_ref.kind, &d.kind) {
                    (NodeKind::Dir { .. }, NodeKind::Dir { entries }) if !entries.is_empty() => {
                        return Err(RafsError::DirectoryNotEmpty(format!("rename target dir '{norm_to}' is not empty")));
                    }
                    (NodeKind::Dir { .. }, NodeKind::File { .. } | NodeKind::Symlink { .. }) => {
                        return Err(RafsError::NotADirectory(format!("cannot replace non-dir '{norm_to}' with dir")));
                    }
                    (NodeKind::File { .. } | NodeKind::Symlink { .. }, NodeKind::Dir { .. }) => {
                        return Err(RafsError::IsADirectory(format!("cannot replace dir '{norm_to}' with non-dir")));
                    }
                    _ => {}
                }
            }
        }
        (sid, did)
    };

    // Phase 2: infallible in-place mutation + exact O(k) extent release & own_delta.
    let overwritten = apply_wal_rename_mut(tree, &norm_from, &norm_to, exchange, now)?;
    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let track_own = own_extents.is_some();
    let inode_delta = if overwritten.is_some() { -1 } else { 0 };
    if let Some(ov) = overwritten {
        let mut counts = BTreeMap::new();
        collect_tree_extents(&ov, &mut counts);
        for (eid, cnt) in counts {
            for _ in 0..cnt {
                let was_owned = own_extents.as_deref().map(|m| m.contains_key(&eid)).unwrap_or(false);
                let _ = release_extent_with_owner(store, &mut own_extents, eid)?;
                if track_own && was_owned { *own_delta_map.entry(eid).or_insert(0) -= 1; }
            }
        }
    }
    let own_delta = own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect();
    Ok((RenameOutcome { applied: true, src_is_dir, dst_is_dir }, own_delta, inode_delta))
}
