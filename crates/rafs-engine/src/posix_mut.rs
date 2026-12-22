use crate::dir_hash::{compute_dir_acc_full, compute_dir_tree_hash_from_acc_with_owner};
use crate::tree::{compute_node_tree_hash_with_owner, refresh_dir_hash_delta, FsNode, FsTree, NodeKind};
use rafs_core::{split_path_components, RafsError, RafsResult};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct NodeMetaSnapshot {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ctime_ms: u64,
    pub mtime_ms: u64,
    pub xattrs: BTreeMap<String, Vec<u8>>,
    pub tree_hash: String,
}

#[derive(Debug, Clone)]
pub enum XattrPatch {
    None,
    Set { key: String, val: Vec<u8>, create_only: bool, replace_only: bool },
    Remove { key: String },
}

pub(crate) fn lookup_node_ref<'a>(root: &'a FsNode, comps: &[String]) -> RafsResult<&'a FsNode> {
    let mut cur = root;
    for seg in comps {
        match &cur.kind {
            NodeKind::Dir { entries } => {
                cur = entries
                    .get(seg)
                    .map(Arc::as_ref)
                    .ok_or_else(|| RafsError::NotFound(format!("missing segment '{seg}'")))?;
            }
            _ => return Err(RafsError::NotADirectory(format!("non-dir segment before '{seg}'"))),
        }
    }
    Ok(cur)
}

pub(crate) fn recompute_node_tree_hash_in_place(node: &mut FsNode) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            let acc = match node.dir_acc.0 {
                Some(a) => a,
                None => {
                    let computed = compute_dir_acc_full(entries);
                    node.dir_acc.0 = Some(computed);
                    computed
                }
            };
            node.tree_hash = compute_dir_tree_hash_from_acc_with_owner(
                node.mode,
                node.uid,
                node.gid,
                &node.xattrs,
                entries.len() as u64,
                &acc,
            );
        }
        _ => {
            node.tree_hash = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &node.kind);
        }
    }
}

pub fn set_node_meta_in_place(
    tree: &mut FsTree,
    path: &str,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
    xattr: XattrPatch,
    now: u64,
) -> RafsResult<NodeMetaSnapshot> {
    let comps = split_path_components(path)?;
    // Phase 1: read-only validation BEFORE any Arc::make_mut mutation.
    let hl_inode = {
        let target = lookup_node_ref(&tree.root, &comps)?;
        match &xattr {
            XattrPatch::None => {}
            XattrPatch::Set { key, create_only, replace_only, .. } => {
                let has = target.xattrs.contains_key(key);
                if *create_only && has {
                    return Err(RafsError::AlreadyExists(format!("xattr '{key}' already exists")));
                }
                if *replace_only && !has {
                    return Err(RafsError::NotFound(format!("xattr '{key}' not found")));
                }
            }
            XattrPatch::Remove { key } => {
                if !target.xattrs.contains_key(key) {
                    return Err(RafsError::NotFound(format!("xattr '{key}' not found")));
                }
            }
        }
        (target.nlink > 1 && !matches!(target.kind, NodeKind::Dir { .. })).then_some(target.inode_id)
    };

    // Phase 2: infallible O(depth) zero-clone in-place update + O(1) LtHash512 ancestor refresh.
    fn apply_rec(
        node_arc: &mut Arc<FsNode>,
        comps: &[String],
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        mtime_ms: Option<u64>,
        xattr: XattrPatch,
        now: u64,
    ) -> NodeMetaSnapshot {
        let node = Arc::make_mut(node_arc);
        if comps.is_empty() {
            if let Some(m) = mode { node.mode = m & 0o7777; }
            if let Some(u) = uid { node.uid = u; }
            if let Some(g) = gid { node.gid = g; }
            if let Some(mt) = mtime_ms { node.mtime_ms = mt; }
            node.ctime_ms = now;
            match xattr {
                XattrPatch::None => {}
                XattrPatch::Set { key, val, .. } => { node.xattrs.insert(key, val); }
                XattrPatch::Remove { key } => { node.xattrs.remove(&key); }
            }
            recompute_node_tree_hash_in_place(node);
            return NodeMetaSnapshot {
                mode: node.mode,
                uid: node.uid,
                gid: node.gid,
                ctime_ms: node.ctime_ms,
                mtime_ms: node.mtime_ms,
                xattrs: node.xattrs.clone(),
                tree_hash: node.tree_hash.clone(),
            };
        }
        let head = &comps[0];
        let old_child_hash = match &node.kind {
            NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
            _ => None,
        };
        let snap = {
            let NodeKind::Dir { entries } = &mut node.kind else { unreachable!("validated dir") };
            let child = entries.get_mut(head).expect("validated child");
            apply_rec(child, &comps[1..], mode, uid, gid, mtime_ms, xattr, now)
        };
        let new_child_hash = match &node.kind {
            NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
            _ => None,
        };
        let parent_mtime = node.mtime_ms;
        refresh_dir_hash_delta(node, head, old_child_hash.as_deref(), new_child_hash.as_deref(), parent_mtime);
        snap
    }

    let snap = apply_rec(&mut tree.root, &comps, mode, uid, gid, mtime_ms, xattr, now);
    if let Some(ino) = hl_inode {
        crate::hardlink_sync::sync_hardlink_meta_siblings(&mut tree.root, &comps, ino, &snap);
    }
    Ok(snap)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_wal_set_node_meta_mut(
    root: &mut Arc<FsNode>,
    comps: &[String],
    mode: u32,
    uid: u32,
    gid: u32,
    ctime_ms: u64,
    mtime_ms: u64,
    xattrs: BTreeMap<String, Vec<u8>>,
    tree_hash: String,
    updated_at_ms: u64,
) -> RafsResult<()> {
    let hl_inode = {
        let t = lookup_node_ref(root, comps)?;
        (t.nlink > 1 && !matches!(t.kind, NodeKind::Dir { .. })).then_some(t.inode_id)
    };
    let hl_snap = hl_inode.map(|_| NodeMetaSnapshot {
        mode, uid, gid, ctime_ms, mtime_ms, xattrs: xattrs.clone(), tree_hash: tree_hash.clone(),
    });
    fn rec(
        node_arc: &mut Arc<FsNode>,
        comps: &[String],
        mode: u32,
        uid: u32,
        gid: u32,
        ctime_ms: u64,
        mtime_ms: u64,
        xattrs: BTreeMap<String, Vec<u8>>,
        tree_hash: String,
        updated_at_ms: u64,
    ) {
        let node = Arc::make_mut(node_arc);
        if comps.is_empty() {
            node.mode = mode;
            node.uid = uid;
            node.gid = gid;
            node.ctime_ms = ctime_ms;
            node.mtime_ms = mtime_ms;
            node.xattrs = xattrs;
            node.tree_hash = tree_hash;
            return;
        }
        let head = &comps[0];
        let old_child_hash = match &node.kind {
            NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
            _ => None,
        };
        {
            let NodeKind::Dir { entries } = &mut node.kind else { unreachable!() };
            let child = entries.get_mut(head).expect("validated child");
            rec(child, &comps[1..], mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash, updated_at_ms);
        }
        let new_child_hash = match &node.kind {
            NodeKind::Dir { entries } => entries.get(head).map(|c| c.tree_hash.clone()),
            _ => None,
        };
        let parent_mtime = node.mtime_ms;
        refresh_dir_hash_delta(node, head, old_child_hash.as_deref(), new_child_hash.as_deref(), parent_mtime);
    }
    rec(root, comps, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash, updated_at_ms);
    if let (Some(ino), Some(ref snap)) = (hl_inode, hl_snap) {
        crate::hardlink_sync::sync_hardlink_meta_siblings(root, comps, ino, snap);
    }
    Ok(())
}
