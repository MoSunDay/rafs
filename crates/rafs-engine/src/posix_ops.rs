use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{acquire_node_with_owner, release_node_with_owner};
use crate::tree::{
    build_dir_node, build_file_node, build_symlink_node, compute_node_tree_hash_with_owner, lookup_node, collect_tree_extents_fast, replace_node_at, replace_node_at_mut, FsNode, FsTree, NodeKind,
};
use rafs_core::{normalize_path, split_path_components, ExtentId, InodeId, RafsError, RafsResult};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatInfo {
    pub inode_id: InodeId,
    pub kind: FileKind,
    pub mode: u32,
    pub size: u64,
    pub uid: u32,
    pub gid: u32,
    pub ctime_ms: u64,
    pub mtime_ms: u64,
    pub nlink: u32,
    pub tree_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub inode_id: InodeId,
    pub kind: FileKind,
    pub size: u64,
}

pub fn node_file_kind(node: &FsNode) -> FileKind {
    match &node.kind {
        NodeKind::File { .. } => FileKind::File,
        NodeKind::Dir { .. } => FileKind::Dir,
        NodeKind::Symlink { .. } => FileKind::Symlink,
    }
}

pub fn stat_node(node: &FsNode) -> StatInfo {
    let size = match &node.kind {
        NodeKind::File { size, .. } => *size,
        NodeKind::Dir { entries } => entries.len() as u64,
        NodeKind::Symlink { target } => target.len() as u64,
    };
    StatInfo {
        inode_id: node.inode_id,
        kind: node_file_kind(node),
        mode: node.mode,
        size,
        uid: node.uid,
        gid: node.gid,
        ctime_ms: node.ctime_ms,
        mtime_ms: node.mtime_ms,
        nlink: node.nlink,
        tree_hash: node.tree_hash.clone(),
    }
}

pub fn stat_path(tree: &FsTree, path: &str) -> RafsResult<StatInfo> {
    let node = lookup_node(tree, path)?;
    Ok(stat_node(&node))
}

pub fn readdir_entries(tree: &FsTree, path: &str) -> RafsResult<Vec<DirEntryInfo>> {
    let node = lookup_node(tree, path)?;
    let NodeKind::Dir { entries } = &node.kind else {
        return Err(RafsError::NotADirectory(format!("'{path}' is not a directory")));
    };
    Ok(entries
        .iter()
        .map(|(name, child)| {
            let st = stat_node(child);
            DirEntryInfo {
                name: name.clone(),
                inode_id: st.inode_id,
                kind: st.kind,
                size: st.size,
            }
        })
        .collect())
}

pub fn create_file(tree: &FsTree, path: &str, mode: u32, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    if comps.is_empty() {
        return Err(RafsError::AlreadyExists("root '/' already exists".into()));
    }
    if lookup_node(tree, path).is_ok() {
        return Err(RafsError::AlreadyExists(format!("'{path}' already exists")));
    }
    let id = tree.next_inode_id;
    let node = build_file_node(id, mode & 0o7777, 0, BTreeMap::new(), BTreeMap::new(), now);
    let new_root = replace_node_at(&tree.root, &comps, Some(node), now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: id + 1,
    })
}

pub fn mkdir_at(
    tree: &FsTree,
    path: &str,
    mode: u32,
    recursive: bool,
    now: u64,
) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    if comps.is_empty() {
        return if recursive {
            Ok(tree.clone())
        } else {
            Err(RafsError::AlreadyExists("root '/' already exists".into()))
        };
    }
    let mut cur = tree.clone();
    if recursive {
        for depth in 1..=comps.len() {
            let sub = format!("/{}", comps[..depth].join("/"));
            match lookup_node(&cur, &sub) {
                Ok(n) => {
                    if !matches!(n.kind, NodeKind::Dir { .. }) {
                        return Err(RafsError::NotADirectory(format!("'{sub}' is not a dir")));
                    }
                }
                Err(RafsError::NotFound(_)) => {
                    let id = cur.next_inode_id;
                    let dir = build_dir_node(id, mode & 0o7777, BTreeMap::new(), BTreeMap::new(), now);
                    let root = replace_node_at(&cur.root, &comps[..depth], Some(dir), now)?;
                    cur = FsTree {
                        root,
                        next_inode_id: id + 1,
                    };
                }
                Err(e) => return Err(e),
            }
        }
        Ok(cur)
    } else {
        if lookup_node(&cur, path).is_ok() {
            return Err(RafsError::AlreadyExists(format!("'{path}' already exists")));
        }
        let id = cur.next_inode_id;
        let dir = build_dir_node(id, mode & 0o7777, BTreeMap::new(), BTreeMap::new(), now);
        let root = replace_node_at(&cur.root, &comps, Some(dir), now)?;
        Ok(FsTree {
            root,
            next_inode_id: id + 1,
        })
    }
}

pub fn unlink_file(tree: &FsTree, store: &mut StorageState, path: &str, now: u64) -> RafsResult<FsTree> {
    unlink_file_owned(tree, store, None, path, now)
}

fn sync_inode_nlink_in_tree(
    node: &Arc<FsNode>,
    target_inode: InodeId,
    new_nlink: u32,
    now: u64,
) -> (Arc<FsNode>, bool) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            let mut changed = false;
            let mut new_entries = entries.clone();
            for (name, child) in entries {
                let (updated, c) = sync_inode_nlink_in_tree(child, target_inode, new_nlink, now);
                if c {
                    changed = true;
                    new_entries.insert(name.clone(), updated);
                }
            }
            if !changed {
                return (Arc::clone(node), false);
            }
            let kind = NodeKind::Dir { entries: new_entries };
            let tree_hash = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &kind);
            (
                Arc::new(FsNode {
                    mtime_ms: now,
                    kind,
                    tree_hash,
                    ..(**node).clone()
                }),
                true,
            )
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            if node.inode_id == target_inode && node.nlink != new_nlink {
                let mut updated = (**node).clone();
                updated.nlink = new_nlink;
                updated.ctime_ms = now;
                (Arc::new(updated), true)
            } else {
                (Arc::clone(node), false)
            }
        }
    }
}

pub fn unlink_file_in_place(
    tree: &mut FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    now: u64,
) -> RafsResult<(String, Vec<(ExtentId, i64)>)> {
    let comps = split_path_components(path)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot unlink root '/'".into()));
    }
    let (old_hash, old_ino, old_nlink, extents_to_release) = {
        let node = lookup_node(tree, path)?;
        if matches!(node.kind, NodeKind::Dir { .. }) {
            return Err(RafsError::IsADirectory(format!("'{path}' is a directory; use rmdir")));
        }
        let mut exts = ahash::AHashMap::new();
        collect_tree_extents_fast(&node, &mut exts);
        (node.tree_hash.clone(), node.inode_id, node.nlink, exts)
    };
    replace_node_at_mut(&mut tree.root, &comps, None, now)?;
    if old_nlink > 1 {
        crate::posix_dir_mut::sync_inode_nlink_in_place(
            &mut tree.root, old_ino, old_nlink.saturating_sub(1).max(1), now,
        );
    }
    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let track_own = own_extents.is_some();
    for (eid, cnt) in extents_to_release {
        for _ in 0..cnt {
            let was_owned = own_extents.as_deref().map(|m| m.contains_key(&eid)).unwrap_or(false);
            let _ = crate::branch_accounting::release_extent_with_owner(store, &mut own_extents, eid)?;
            if was_owned {
                *own_delta_map.entry(eid).or_insert(0) -= 1;
            }
        }
    }
    let own_delta = if track_own {
        own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect()
    } else {
        Vec::new()
    };
    Ok((old_hash, own_delta))
}

pub fn unlink_file_owned(
    tree: &FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    path: &str,
    now: u64,
) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    let target = lookup_node(tree, path)?;
    if matches!(target.kind, NodeKind::Dir { .. }) {
        return Err(RafsError::IsADirectory(format!("'{path}' is a directory")));
    }
    let mut new_root = replace_node_at(&tree.root, &comps, None, now)?;
    if target.nlink > 1 {
        let (synced, _) = sync_inode_nlink_in_tree(&new_root, target.inode_id, target.nlink - 1, now);
        new_root = synced;
    }
    release_node_with_owner(store, &mut own_extents, &target)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: tree.next_inode_id,
    })
}

pub fn rmdir_at(tree: &FsTree, path: &str, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    if comps.is_empty() {
        return Err(RafsError::Busy("cannot remove root '/'".into()));
    }
    let target = lookup_node(tree, path)?;
    let NodeKind::Dir { entries } = &target.kind else {
        return Err(RafsError::NotADirectory(format!("'{path}' is not a directory")));
    };
    if !entries.is_empty() {
        return Err(RafsError::DirectoryNotEmpty(format!("'{path}' is not empty")));
    }
    let new_root = replace_node_at(&tree.root, &comps, None, now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: tree.next_inode_id,
    })
}

pub fn rename_path(tree: &FsTree, store: &mut StorageState, from: &str, to: &str, now: u64) -> RafsResult<FsTree> {
    rename_path_owned(tree, store, None, from, to, now)
}

pub fn rename_path_owned(
    tree: &FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    from: &str,
    to: &str,
    now: u64,
) -> RafsResult<FsTree> {
    let norm_from = normalize_path(from)?;
    let norm_to = normalize_path(to)?;
    if norm_from == norm_to {
        let _ = lookup_node(tree, &norm_from)?;
        return Ok(tree.clone());
    }
    if norm_from == "/" || norm_to == "/" {
        return Err(RafsError::Busy("cannot rename root '/'".into()));
    }
    if norm_to.starts_with(&format!("{norm_from}/")) {
        return Err(RafsError::InvalidArgument(
            "cannot move directory inside itself".into(),
        ));
    }
    let src_comps = split_path_components(&norm_from)?;
    let dst_comps = split_path_components(&norm_to)?;
    let src_node = lookup_node(tree, &norm_from)?;
    let existing_dst = lookup_node(tree, &norm_to).ok();
    if let Some(ref dst_node) = existing_dst {
        // R6-BUG-01: POSIX rename(2) between two hardlinks to the same inode is a no-op.
        if dst_node.inode_id == src_node.inode_id {
            return Ok(tree.clone());
        }
        match (&src_node.kind, &dst_node.kind) {
            (NodeKind::Dir { .. }, NodeKind::Dir { entries }) => {
                if !entries.is_empty() {
                    return Err(RafsError::DirectoryNotEmpty(format!(
                        "rename target dir '{norm_to}' is not empty"
                    )));
                }
            }
            (NodeKind::Dir { .. }, _) => {
                return Err(RafsError::NotADirectory(format!(
                    "cannot replace non-dir '{norm_to}' with dir"
                )));
            }
            (_, NodeKind::Dir { .. }) => {
                return Err(RafsError::IsADirectory(format!(
                    "cannot replace dir '{norm_to}' with non-dir"
                )));
            }
            _ => {}
        }
    }
    let removed = replace_node_at(&tree.root, &src_comps, None, now)?;
    let mut placed = replace_node_at(&removed, &dst_comps, Some(src_node), now)?;
    if let Some(dst_node) = existing_dst {
        if dst_node.nlink > 1 {
            let new_nlink = dst_node.nlink.saturating_sub(1).max(1);
            let (synced, _) = sync_inode_nlink_in_tree(&placed, dst_node.inode_id, new_nlink, now);
            placed = synced;
        }
        release_node_with_owner(store, &mut own_extents, &dst_node)?;
    }
    Ok(FsTree {
        root: placed,
        next_inode_id: tree.next_inode_id,
    })
}

pub fn create_symlink(tree: &FsTree, path: &str, target: &str, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    if lookup_node(tree, path).is_ok() {
        return Err(RafsError::AlreadyExists(format!("'{path}' already exists")));
    }
    let id = tree.next_inode_id;
    let node = build_symlink_node(id, target.to_string(), BTreeMap::new(), now);
    let new_root = replace_node_at(&tree.root, &comps, Some(node), now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: id + 1,
    })
}

pub fn read_symlink(tree: &FsTree, path: &str) -> RafsResult<String> {
    let node = lookup_node(tree, path)?;
    match &node.kind {
        NodeKind::Symlink { target } => Ok(target.clone()),
        _ => Err(RafsError::InvalidArgument(format!("'{path}' is not a symlink"))),
    }
}

pub fn rename_path_with_flags(
    tree: &FsTree,
    store: &mut StorageState,
    from: &str,
    to: &str,
    noreplace: bool,
    exchange: bool,
    now: u64,
) -> RafsResult<FsTree> {
    rename_path_with_flags_owned(tree, store, None, from, to, noreplace, exchange, now)
}

pub fn rename_path_with_flags_owned(
    tree: &FsTree,
    store: &mut StorageState,
    own_extents: Option<&mut OwnExtentMap>,
    from: &str,
    to: &str,
    noreplace: bool,
    exchange: bool,
    now: u64,
) -> RafsResult<FsTree> {
    if noreplace && exchange {
        return Err(RafsError::InvalidArgument("RENAME_NOREPLACE and RENAME_EXCHANGE are mutually exclusive".into()));
    }
    let norm_from = normalize_path(from)?;
    let norm_to = normalize_path(to)?;
    if norm_from == "/" || norm_to == "/" {
        return Err(RafsError::Busy("cannot rename root '/'".into()));
    }
    if exchange {
        if norm_from == norm_to {
            let _ = lookup_node(tree, &norm_from)?;
            return Ok(tree.clone());
        }
        if norm_to.starts_with(&format!("{norm_from}/")) || norm_from.starts_with(&format!("{norm_to}/")) {
            return Err(RafsError::InvalidArgument("cannot exchange ancestor with descendant".into()));
        }
        let a_node = lookup_node(tree, &norm_from)?;
        let b_node = lookup_node(tree, &norm_to)?;
        let a_comps = split_path_components(&norm_from)?;
        let b_comps = split_path_components(&norm_to)?;
        let r1 = replace_node_at(&tree.root, &a_comps, Some(b_node), now)?;
        let r2 = replace_node_at(&r1, &b_comps, Some(a_node), now)?;
        return Ok(FsTree { root: r2, next_inode_id: tree.next_inode_id });
    }
    if noreplace && lookup_node(tree, &norm_to).is_ok() {
        return Err(RafsError::AlreadyExists(format!("rename target '{norm_to}' already exists")));
    }
    rename_path_owned(tree, store, own_extents, from, to, now)
}

pub fn set_attrs_path(
    tree: &FsTree,
    path: &str,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
    now: u64,
) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    let node = lookup_node(tree, path)?;
    let new_mode = mode.map(|m| m & 0o7777).unwrap_or(node.mode);
    let new_uid = uid.unwrap_or(node.uid);
    let new_gid = gid.unwrap_or(node.gid);
    let updated = Arc::new(FsNode {
        mode: new_mode,
        uid: new_uid,
        gid: new_gid,
        mtime_ms: mtime_ms.unwrap_or(node.mtime_ms),
        ctime_ms: now,
        tree_hash: compute_node_tree_hash_with_owner(new_mode, new_uid, new_gid, &node.xattrs, &node.kind),
        ..(*node).clone()
    });
    let new_root = replace_node_at(&tree.root, &comps, Some(updated), now)?;
    Ok(FsTree { root: new_root, next_inode_id: tree.next_inode_id })
}

pub fn hardlink_file(tree: &FsTree, store: &mut StorageState, src: &str, dst: &str, now: u64) -> RafsResult<FsTree> {
    hardlink_file_owned(tree, store, None, src, dst, now)
}

pub fn hardlink_file_owned(
    tree: &FsTree,
    store: &mut StorageState,
    mut own_extents: Option<&mut OwnExtentMap>,
    src: &str,
    dst: &str,
    now: u64,
) -> RafsResult<FsTree> {
    let src_node = lookup_node(tree, src)?;
    if matches!(src_node.kind, NodeKind::Dir { .. }) {
        return Err(RafsError::PermissionDenied("cannot hardlink directory".into()));
    }
    if lookup_node(tree, dst).is_ok() {
        return Err(RafsError::AlreadyExists(format!("'{dst}' already exists")));
    }
    let src_comps = split_path_components(src)?;
    let dst_comps = split_path_components(dst)?;
    let new_nlink = src_node.nlink.saturating_add(1);
    let mut linked = (*src_node).clone();
    linked.nlink = new_nlink;
    linked.ctime_ms = now;
    let linked_arc = Arc::new(linked);
    acquire_node_with_owner(store, &mut own_extents, &linked_arc)?;
    let root_with_src = if src_node.nlink > 1 {
        sync_inode_nlink_in_tree(&tree.root, src_node.inode_id, new_nlink, now).0
    } else {
        match replace_node_at(&tree.root, &src_comps, Some(linked_arc.clone()), now) {
            Ok(r) => r,
            Err(e) => {
                let _ = release_node_with_owner(store, &mut own_extents, &linked_arc);
                return Err(e);
            }
        }
    };
    let new_root = match replace_node_at(&root_with_src, &dst_comps, Some(linked_arc.clone()), now) {
        Ok(r) => r,
        Err(e) => {
            let _ = release_node_with_owner(store, &mut own_extents, &linked_arc);
            return Err(e);
        }
    };
    Ok(FsTree { root: new_root, next_inode_id: tree.next_inode_id })
}

pub fn chmod_path(tree: &FsTree, path: &str, mode: u32, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    let node = lookup_node(tree, path)?;
    let new_mode = mode & 0o7777;
    let updated = Arc::new(FsNode {
        mode: new_mode,
        ctime_ms: now,
        tree_hash: compute_node_tree_hash_with_owner(new_mode, node.uid, node.gid, &node.xattrs, &node.kind),
        ..(*node).clone()
    });
    let new_root = replace_node_at(&tree.root, &comps, Some(updated), now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: tree.next_inode_id,
    })
}

pub fn set_xattr_path(tree: &FsTree, path: &str, key: &str, val: Vec<u8>, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    let node = lookup_node(tree, path)?;
    let mut xattrs = node.xattrs.clone();
    xattrs.insert(key.to_string(), val);
    let tree_hash = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &xattrs, &node.kind);
    let updated = Arc::new(FsNode {
        ctime_ms: now,
        xattrs,
        tree_hash,
        ..(*node).clone()
    });
    let new_root = replace_node_at(&tree.root, &comps, Some(updated), now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: tree.next_inode_id,
    })
}

pub fn remove_xattr_path(tree: &FsTree, path: &str, key: &str, now: u64) -> RafsResult<FsTree> {
    let comps = split_path_components(path)?;
    let node = lookup_node(tree, path)?;
    let mut xattrs = node.xattrs.clone();
    if xattrs.remove(key).is_none() {
        return Err(RafsError::NotFound(format!("xattr '{key}' not found")));
    }
    let tree_hash = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &xattrs, &node.kind);
    let updated = Arc::new(FsNode {
        ctime_ms: now,
        xattrs,
        tree_hash,
        ..(*node).clone()
    });
    let new_root = replace_node_at(&tree.root, &comps, Some(updated), now)?;
    Ok(FsTree {
        root: new_root,
        next_inode_id: tree.next_inode_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow_io::{read_file_all, write_file_cow};
    use crate::tree::empty_tree;
    use rafs_core::DEFAULT_WAL_REGION_SIZE;
    use rafs_storage::create_container;
    use tempfile::tempdir;

    #[test]
    fn posix_dir_rename_symlink_xattr_and_unlink_release_extents() {
        let dir = tempdir().unwrap();
        let mut store = create_container(&dir.path().join("p.rafs"), DEFAULT_WAL_REGION_SIZE).unwrap();
        let t = empty_tree();
        let t = mkdir_at(&t, "/src/sub", 0o755, true, 1).unwrap();
        let (t, _) = write_file_cow(&t, &mut store, "/src/sub/a.rs", 0, b"fn main(){}", true, true, 2).unwrap();
        let t = create_symlink(&t, "/src/link", "/src/sub/a.rs", 3).unwrap();
        assert_eq!(read_symlink(&t, "/src/link").unwrap(), "/src/sub/a.rs");
        let t = set_xattr_path(&t, "/src/sub/a.rs", "user.rafs.tag.lang", b"rust".to_vec(), 4).unwrap();
        let t = rename_path(&t, &mut store, "/src/sub/a.rs", "/src/b.rs", 5).unwrap();
        assert_eq!(read_file_all(&t, &store, "/src/b.rs").unwrap(), b"fn main(){}");
        assert!(lookup_node(&t, "/src/sub/a.rs").is_err());
        let t = rmdir_at(&t, "/src/sub", 6).unwrap();
        let t = unlink_file(&t, &mut store, "/src/b.rs", 7).unwrap();
        assert!(store.extents.is_empty());
        assert_eq!(readdir_entries(&t, "/src").unwrap().len(), 1);
    }
}
