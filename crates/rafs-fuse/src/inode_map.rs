pub use crate::detached_fh::{
    alloc_detached_reopen_fh, detached_fh_len, get_detached_node_attr, get_detached_node_xattr, has_open_fh_for_path,
    is_detached_fh, list_detached_node_xattr, punch_hole_detached_fh, read_detached_fh,
    remove_detached_node_xattr, set_detached_node_xattr, setattr_detached_fh,
    setattr_detached_node, write_detached_fh, write_detached_fh_checked,
};
use crate::detached_fh::attach_detached_to_open_fhs;
use ahash::AHashMap;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

pub const INO_ROOT: u64 = 1;
pub const INO_MAIN_ROOT: u64 = 2;
pub const INO_BRANCHES_DIR: u64 = 3;
pub const INO_SNAPSHOTS_DIR: u64 = 4;
pub const INO_META_DIR: u64 = 5;
pub const INO_META_STATUS: u64 = 6;
pub const FIRST_DYNAMIC_INO: u64 = 100;
const FH_SHARDS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountMode {
    MultiBranch,
    SingleBranch(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeTarget {
    MultiRoot,
    BranchesDir,
    SnapshotsDir,
    MetaDir,
    MetaStatus,
    RefPath {
        ref_name: String,
        is_snapshot: bool,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EngineInoKey {
    pub ref_name: String,
    pub is_snapshot: bool,
    pub engine_inode_id: u64,
}

#[derive(Debug, Clone)]
pub struct DetachedState {
    pub blocks: std::collections::BTreeMap<u64, Vec<u8>>,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_ms: u64,
    pub xattrs: std::collections::BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
pub struct DetachedAttr {
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_ms: u64,
}

pub type DirPlusPageCache = Arc<Vec<(String, u64, rafs_engine::StatInfo)>>;

#[derive(Debug, Clone)]
pub struct OpenFileEntry {
    pub nodeid: u64,
    pub target: NodeTarget,
    pub flags: u32,
    pub detached_data: Option<Arc<RwLock<DetachedState>>>,
    pub dir_cache: Option<DirPlusPageCache>,
}

#[derive(Debug)]
pub struct InodeMaps {
    pub id_to_target: AHashMap<u64, NodeTarget>,
    pub target_to_id: AHashMap<NodeTarget, u64>,
    pub id_to_aliases: AHashMap<u64, Vec<NodeTarget>>,
    pub engine_ino_to_id: AHashMap<EngineInoKey, u64>,
    pub id_to_engine_ino: AHashMap<u64, EngineInoKey>,
    pub next_ino: u64,
}

#[derive(Debug)]
pub struct InodeTableInner {
    pub mode: MountMode,
    pub maps: RwLock<InodeMaps>,
    pub next_fh: AtomicU64,
    pub open_fh_count: AtomicUsize,
    pub open_fhs: Vec<RwLock<AHashMap<u64, OpenFileEntry>>>,
    pub open_gate: RwLock<()>,
    pub writeback_cache: AtomicBool,
}

pub type InodeTable = Arc<InodeTableInner>;

#[inline]
pub(crate) fn fh_shard(fh: u64) -> usize {
    (fh as usize) & (FH_SHARDS - 1)
}

pub fn new_inode_table(mode: MountMode) -> InodeTable {
    let mut id_to_target = AHashMap::new();
    let mut target_to_id = AHashMap::new();
    match &mode {
        MountMode::MultiBranch => {
            let entries = [
                (INO_ROOT, NodeTarget::MultiRoot),
                (
                    INO_MAIN_ROOT,
                    NodeTarget::RefPath {
                        ref_name: "main".to_string(),
                        is_snapshot: false,
                        path: "/".to_string(),
                    },
                ),
                (INO_BRANCHES_DIR, NodeTarget::BranchesDir),
                (INO_SNAPSHOTS_DIR, NodeTarget::SnapshotsDir),
                (INO_META_DIR, NodeTarget::MetaDir),
                (INO_META_STATUS, NodeTarget::MetaStatus),
            ];
            for (ino, t) in entries {
                id_to_target.insert(ino, t.clone());
                target_to_id.insert(t, ino);
            }
        }
        MountMode::SingleBranch(br) => {
            let root = NodeTarget::RefPath {
                ref_name: br.clone(),
                is_snapshot: false,
                path: "/".to_string(),
            };
            id_to_target.insert(INO_ROOT, root.clone());
            target_to_id.insert(root, INO_ROOT);
        }
    }
    let mut open_fhs = Vec::with_capacity(FH_SHARDS);
    for _ in 0..FH_SHARDS {
        open_fhs.push(RwLock::new(AHashMap::new()));
    }
    Arc::new(InodeTableInner {
        mode,
        maps: RwLock::new(InodeMaps {
            id_to_target,
            target_to_id,
            id_to_aliases: AHashMap::new(),
            engine_ino_to_id: AHashMap::new(),
            id_to_engine_ino: AHashMap::new(),
            next_ino: FIRST_DYNAMIC_INO,
        }),
        next_fh: AtomicU64::new(1),
        open_fh_count: AtomicUsize::new(0),
        open_fhs,
        open_gate: RwLock::new(()),
        writeback_cache: AtomicBool::new(false),
    })
}

pub fn get_target(table: &InodeTable, nodeid: u64) -> Option<NodeTarget> {
    table.maps.read().id_to_target.get(&nodeid).cloned()
}

fn intern_with_lock(g: &mut InodeMaps, target: NodeTarget, engine_key: Option<EngineInoKey>) -> u64 {
    if let Some(&existing) = g.target_to_id.get(&target) {
        if let Some(ekey) = engine_key {
            g.engine_ino_to_id.entry(ekey.clone()).or_insert(existing);
            g.id_to_engine_ino.entry(existing).or_insert(ekey);
        }
        return existing;
    }
    if let Some(ekey) = engine_key {
        if let Some(&existing_ino) = g.engine_ino_to_id.get(&ekey) {
            g.target_to_id.insert(target.clone(), existing_ino);
            let primary = g.id_to_target.get(&existing_ino).cloned();
            let aliases = g.id_to_aliases.entry(existing_ino).or_default();
            if let Some(p) = primary {
                if !aliases.contains(&p) {
                    aliases.push(p);
                }
            }
            if !aliases.contains(&target) {
                aliases.push(target);
            }
            return existing_ino;
        }
        let ino = g.next_ino;
        g.next_ino += 1;
        g.id_to_target.insert(ino, target.clone());
        g.target_to_id.insert(target, ino);
        g.engine_ino_to_id.insert(ekey.clone(), ino);
        g.id_to_engine_ino.insert(ino, ekey);
        return ino;
    }
    let ino = g.next_ino;
    g.next_ino += 1;
    g.id_to_target.insert(ino, target.clone());
    g.target_to_id.insert(target, ino);
    ino
}

fn make_engine_key(target: &NodeTarget, is_non_dir: bool, engine_inode_id: u64) -> Option<EngineInoKey> {
    if !is_non_dir || engine_inode_id == 0 {
        return None;
    }
    match target {
        NodeTarget::RefPath { ref_name, is_snapshot, .. } => Some(EngineInoKey {
            ref_name: ref_name.clone(),
            is_snapshot: *is_snapshot,
            engine_inode_id,
        }),
        _ => None,
    }
}

pub fn intern_target(table: &InodeTable, target: NodeTarget) -> u64 {
    if let Some(&existing) = table.maps.read().target_to_id.get(&target) {
        return existing;
    }
    let mut g = table.maps.write();
    intern_with_lock(&mut g, target, None)
}

pub fn intern_ref_target(
    table: &InodeTable,
    target: NodeTarget,
    is_non_dir: bool,
    engine_inode_id: u64,
) -> u64 {
    if let Some(&existing) = table.maps.read().target_to_id.get(&target) {
        return existing;
    }
    let ekey = make_engine_key(&target, is_non_dir, engine_inode_id);
    let mut g = table.maps.write();
    intern_with_lock(&mut g, target, ekey)
}

pub fn intern_targets_batch(table: &InodeTable, targets: &[NodeTarget]) -> Vec<u64> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u64; targets.len()];
    let mut missing = false;
    {
        let g = table.maps.read();
        for (i, t) in targets.iter().enumerate() {
            if let Some(&ino) = g.target_to_id.get(t) {
                out[i] = ino;
            } else {
                missing = true;
            }
        }
    }
    if !missing {
        return out;
    }
    let mut g = table.maps.write();
    for (i, t) in targets.iter().enumerate() {
        if out[i] == 0 {
            out[i] = intern_with_lock(&mut g, t.clone(), None);
        }
    }
    out
}

pub fn intern_ref_targets_batch(table: &InodeTable, items: &[(NodeTarget, bool, u64)]) -> Vec<u64> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u64; items.len()];
    let mut missing = false;
    {
        let g = table.maps.read();
        for (i, (t, _, _)) in items.iter().enumerate() {
            if let Some(&ino) = g.target_to_id.get(t) {
                out[i] = ino;
            } else {
                missing = true;
            }
        }
    }
    if !missing {
        return out;
    }
    let mut g = table.maps.write();
    for (i, (t, is_non_dir, eid)) in items.iter().enumerate() {
        if out[i] == 0 {
            let ekey = make_engine_key(t, *is_non_dir, *eid);
            out[i] = intern_with_lock(&mut g, t.clone(), ekey);
        }
    }
    out
}

fn path_matches_prefix(path: &str, base: &str, base_slash: &str) -> bool {
    path == base || path.starts_with(base_slash)
}

fn rewrite_prefix(path: &str, old_base: &str, new_base: &str) -> String {
    if path == old_base {
        new_base.to_string()
    } else {
        format!("{new_base}{}", &path[old_base.len()..])
    }
}

fn remove_ino_completely(g: &mut InodeMaps, ino: u64) {
    g.id_to_target.remove(&ino);
    if let Some(aliases) = g.id_to_aliases.remove(&ino) {
        for a in aliases {
            g.target_to_id.remove(&a);
        }
    }
    if let Some(ekey) = g.id_to_engine_ino.remove(&ino) {
        g.engine_ino_to_id.remove(&ekey);
    }
}

pub fn rebind_unlinked_hardlink(
    table: &InodeTable,
    ref_name: &str,
    unlinked_path: &str,
    surviving_path: &str,
) {
    let old_key = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: unlinked_path.to_string(),
    };
    let surv_key = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: surviving_path.to_string(),
    };
    {
        let mut g = table.maps.write();
        if let Some(ino) = g.target_to_id.remove(&old_key) {
            if let Some(aliases) = g.id_to_aliases.get_mut(&ino) {
                aliases.retain(|t| t != &old_key);
                if !aliases.contains(&surv_key) {
                    aliases.push(surv_key.clone());
                }
                if aliases.len() <= 1 {
                    g.id_to_aliases.remove(&ino);
                }
            }
            g.target_to_id.insert(surv_key.clone(), ino);
            if g.id_to_target.get(&ino) == Some(&old_key) {
                g.id_to_target.insert(ino, surv_key.clone());
            }
        }
    }
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = &mut entry.target {
                if r == ref_name && p == unlinked_path {
                    *p = surviving_path.to_string();
                }
            }
        }
    }
}

pub fn commit_detach_file(
    table: &InodeTable,
    ref_name: &str,
    path: &str,
    detached_state: Option<DetachedState>,
) {
    if detached_state.is_some() {
        attach_detached_to_open_fhs(table, ref_name, path, detached_state);
    }
    let key = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: path.to_string(),
    };
    let mut g = table.maps.write();
    if let Some(ino) = g.target_to_id.remove(&key) {
        remove_ino_completely(&mut g, ino);
    }
}

pub fn commit_detach_path(
    table: &InodeTable,
    ref_name: &str,
    path: &str,
    detached_state: Option<DetachedState>,
) {
    if detached_state.is_some() || table.open_fh_count.load(Ordering::SeqCst) > 0 {
        attach_detached_to_open_fhs(table, ref_name, path, detached_state);
    }
    let mut g = table.maps.write();
    let prefix = format!("{path}/");
    let stale: Vec<(u64, NodeTarget)> = g
        .target_to_id
        .iter()
        .filter_map(|(t, &ino)| match t {
            NodeTarget::RefPath {
                ref_name: r,
                is_snapshot: false,
                path: p,
            } if r == ref_name && path_matches_prefix(p, path, &prefix) => Some((ino, t.clone())),
            _ => None,
        })
        .collect();
    for (ino, t) in stale {
        g.target_to_id.remove(&t);
        let surviving = g.id_to_aliases.get_mut(&ino).and_then(|aliases| {
            aliases.retain(|a| a != &t);
            aliases.first().cloned().map(|next_primary| (next_primary, aliases.len() <= 1))
        });
        if let Some((next_primary, drop_aliases)) = surviving {
            if g.id_to_target.get(&ino) == Some(&t) {
                g.id_to_target.insert(ino, next_primary);
            }
            if drop_aliases {
                g.id_to_aliases.remove(&ino);
            }
            continue;
        }
        remove_ino_completely(&mut g, ino);
    }
}

pub fn rebind_renamed_file(
    table: &InodeTable,
    ref_name: &str,
    old_path: &str,
    new_path: &str,
) {
    let old_key = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: old_path.to_string(),
    };
    let new_key = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: new_path.to_string(),
    };
    {
        let mut g = table.maps.write();
        if let Some(ino) = g.target_to_id.remove(&old_key) {
            g.target_to_id.insert(new_key.clone(), ino);
            if g.id_to_target.get(&ino) == Some(&old_key) {
                g.id_to_target.insert(ino, new_key.clone());
            }
            if let Some(aliases) = g.id_to_aliases.get_mut(&ino) {
                for a in aliases.iter_mut() {
                    if a == &old_key {
                        *a = new_key.clone();
                    }
                }
            }
        }
    }
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = &mut entry.target {
                if r == ref_name && p == old_path {
                    *p = new_path.to_string();
                }
            }
        }
    }
}

pub fn swap_renamed_files(table: &InodeTable, ref_name: &str, path_a: &str, path_b: &str) {
    let key_a = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: path_a.to_string(),
    };
    let key_b = NodeTarget::RefPath {
        ref_name: ref_name.to_string(),
        is_snapshot: false,
        path: path_b.to_string(),
    };
    {
        let mut g = table.maps.write();
        let ino_a = g.target_to_id.remove(&key_a);
        let ino_b = g.target_to_id.remove(&key_b);
        if ino_a.is_some() && ino_a == ino_b {
            let ino = ino_a.unwrap();
            g.target_to_id.insert(key_a, ino);
            g.target_to_id.insert(key_b, ino);
        } else {
            if let Some(ia) = ino_a {
                g.target_to_id.insert(key_b.clone(), ia);
                if g.id_to_target.get(&ia) == Some(&key_a) {
                    g.id_to_target.insert(ia, key_b.clone());
                }
                if let Some(aliases) = g.id_to_aliases.get_mut(&ia) {
                    for a in aliases.iter_mut() {
                        if a == &key_a { *a = key_b.clone(); }
                    }
                }
            }
            if let Some(ib) = ino_b {
                g.target_to_id.insert(key_a.clone(), ib);
                if g.id_to_target.get(&ib) == Some(&key_b) {
                    g.id_to_target.insert(ib, key_a.clone());
                }
                if let Some(aliases) = g.id_to_aliases.get_mut(&ib) {
                    for a in aliases.iter_mut() {
                        if a == &key_b { *a = key_a.clone(); }
                    }
                }
            }
        }
    }
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = &mut entry.target {
                if r == ref_name && p == path_a {
                    *p = path_b.to_string();
                } else if r == ref_name && p == path_b {
                    *p = path_a.to_string();
                }
            }
        }
    }
}

pub fn rebind_renamed_target(table: &InodeTable, ref_name: &str, old_path: &str, new_path: &str) {
    let old_prefix = format!("{old_path}/");
    {
        let mut g = table.maps.write();
        let updates: Vec<(u64, NodeTarget, NodeTarget)> = g
            .target_to_id
            .iter()
            .filter_map(|(t, &ino)| match t {
                NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p }
                    if r == ref_name && path_matches_prefix(p, old_path, &old_prefix) =>
                {
                    Some((
                        ino,
                        t.clone(),
                        NodeTarget::RefPath {
                            ref_name: r.clone(),
                            is_snapshot: false,
                            path: rewrite_prefix(p, old_path, new_path),
                        },
                    ))
                }
                _ => None,
            })
            .collect();
        for (_, old_t, _) in &updates {
            g.target_to_id.remove(old_t);
        }
        for (ino, old_t, new_t) in updates {
            g.target_to_id.insert(new_t.clone(), ino);
            if g.id_to_target.get(&ino) == Some(&old_t) {
                g.id_to_target.insert(ino, new_t.clone());
            }
            if let Some(aliases) = g.id_to_aliases.get_mut(&ino) {
                for a in aliases.iter_mut() {
                    if a == &old_t { *a = new_t.clone(); }
                }
            }
        }
    }
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = &mut entry.target {
                if r == ref_name && path_matches_prefix(p, old_path, &old_prefix) {
                    *p = rewrite_prefix(p, old_path, new_path);
                }
            }
        }
    }
}

pub fn swap_renamed_targets(table: &InodeTable, ref_name: &str, path_a: &str, path_b: &str) {
    let pref_a = format!("{path_a}/");
    let pref_b = format!("{path_b}/");
    {
        let mut g = table.maps.write();
        let updates: Vec<(u64, NodeTarget, NodeTarget)> = g
            .target_to_id
            .iter()
            .filter_map(|(t, &ino)| match t {
                NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p }
                    if r == ref_name && path_matches_prefix(p, path_a, &pref_a) =>
                {
                    Some((
                        ino,
                        t.clone(),
                        NodeTarget::RefPath {
                            ref_name: r.clone(),
                            is_snapshot: false,
                            path: rewrite_prefix(p, path_a, path_b),
                        },
                    ))
                }
                NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p }
                    if r == ref_name && path_matches_prefix(p, path_b, &pref_b) =>
                {
                    Some((
                        ino,
                        t.clone(),
                        NodeTarget::RefPath {
                            ref_name: r.clone(),
                            is_snapshot: false,
                            path: rewrite_prefix(p, path_b, path_a),
                        },
                    ))
                }
                _ => None,
            })
            .collect();
        let mut touched_inos: Vec<u64> = Vec::with_capacity(updates.len());
        for &(ino, ref old_t, _) in &updates {
            g.target_to_id.remove(old_t);
            touched_inos.push(ino);
        }
        for (ino, _, new_t) in updates {
            g.target_to_id.insert(new_t, ino);
        }
        touched_inos.sort_unstable();
        touched_inos.dedup();
        let rewrite_one = |t: &mut NodeTarget| {
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = t {
                if r == ref_name {
                    if path_matches_prefix(p, path_a, &pref_a) {
                        *p = rewrite_prefix(p, path_a, path_b);
                    } else if path_matches_prefix(p, path_b, &pref_b) {
                        *p = rewrite_prefix(p, path_b, path_a);
                    }
                }
            }
        };
        for ino in touched_inos {
            if let Some(t) = g.id_to_target.get_mut(&ino) { rewrite_one(t); }
            if let Some(aliases) = g.id_to_aliases.get_mut(&ino) {
                for a in aliases.iter_mut() { rewrite_one(a); }
            }
        }
    }
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath { ref_name: r, is_snapshot: false, path: p } = &mut entry.target {
                if r == ref_name && path_matches_prefix(p, path_a, &pref_a) {
                    *p = rewrite_prefix(p, path_a, path_b);
                } else if r == ref_name && path_matches_prefix(p, path_b, &pref_b) {
                    *p = rewrite_prefix(p, path_b, path_a);
                }
            }
        }
    }
}

pub fn resolve_parent_ino(table: &InodeTable, target: &NodeTarget) -> u64 {
    match target {
        NodeTarget::MultiRoot => INO_ROOT,
        NodeTarget::BranchesDir | NodeTarget::SnapshotsDir | NodeTarget::MetaDir => INO_ROOT,
        NodeTarget::MetaStatus => INO_META_DIR,
        NodeTarget::RefPath { ref_name, is_snapshot, path } => {
            if path == "/" {
                match &table.mode {
                    MountMode::SingleBranch(_) => INO_ROOT,
                    MountMode::MultiBranch => {
                        if *is_snapshot {
                            INO_SNAPSHOTS_DIR
                        } else if ref_name == "main" {
                            INO_ROOT
                        } else {
                            INO_BRANCHES_DIR
                        }
                    }
                }
            } else {
                let parent = parent_dir_path(path);
                intern_target(
                    table,
                    NodeTarget::RefPath {
                        ref_name: ref_name.clone(),
                        is_snapshot: *is_snapshot,
                        path: parent,
                    },
                )
            }
        }
    }
}

pub fn alloc_fh(table: &InodeTable, nodeid: u64, target: NodeTarget, flags: u32) -> u64 {
    let fh = table.next_fh.fetch_add(1, Ordering::SeqCst);
    table.open_fhs[fh_shard(fh)].write().insert(
        fh,
        OpenFileEntry {
            nodeid,
            target,
            flags,
            detached_data: None,
            dir_cache: None,
        },
    );
    table.open_fh_count.fetch_add(1, Ordering::SeqCst);
    fh
}

pub fn get_fh_dir_cache(table: &InodeTable, fh: u64) -> Option<DirPlusPageCache> {
    if fh == 0 {
        return None;
    }
    table.open_fhs[fh_shard(fh)]
        .read()
        .get(&fh)
        .and_then(|e| e.dir_cache.as_ref().map(Arc::clone))
}

pub fn set_fh_dir_cache(table: &InodeTable, fh: u64, cache: DirPlusPageCache) {
    if fh == 0 {
        return;
    }
    if let Some(e) = table.open_fhs[fh_shard(fh)].write().get_mut(&fh) {
        e.dir_cache = Some(cache);
    }
}

pub fn release_fh(table: &InodeTable, fh: u64) {
    if fh == 0 {
        return;
    }
    if table.open_fhs[fh_shard(fh)].write().remove(&fh).is_some() {
        table.open_fh_count.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn get_fh_target_and_flags(table: &InodeTable, fh: u64) -> Option<(NodeTarget, u32)> {
    table.open_fhs[fh_shard(fh)]
        .read()
        .get(&fh)
        .map(|e| (e.target.clone(), e.flags))
}

pub fn parent_dir_path(path: &str) -> String {
    if path == "/" {
        return "/".to_string();
    }
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((p, _)) => p.to_string(),
    }
}

pub fn child_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}
