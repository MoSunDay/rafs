use crate::posix_ops::{node_file_kind, FileKind};
use crate::state::{resolve_ref_tree, VolumeState};
use crate::tree::{FsNode, FsTree, NodeKind};
use rafs_core::RafsResult;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffKind {
    Added,
    Deleted,
    Modified,
    TypeChanged,
    MetadataChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub kind: DiffKind,
    pub old_kind: Option<FileKind>,
    pub new_kind: Option<FileKind>,
    pub old_size: Option<u64>,
    pub new_size: Option<u64>,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
    pub changed_blocks: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDiff {
    pub from_ref: String,
    pub to_ref: String,
    pub entries: Vec<DiffEntry>,
    pub visited_nodes: usize,
    pub pruned_subtrees: usize,
    pub added: usize,
    pub deleted: usize,
    pub modified: usize,
    pub metadata_changed: usize,
}

fn node_size(node: &FsNode) -> u64 {
    match &node.kind {
        NodeKind::File { size, .. } => *size,
        NodeKind::Dir { entries } => entries.len() as u64,
        NodeKind::Symlink { target } => target.len() as u64,
    }
}

fn emit_subtree(node: &FsNode, path: &str, is_added: bool, out: &mut TreeDiff) {
    out.visited_nodes += 1;
    let fk = node_file_kind(node);
    let sz = node_size(node);
    if is_added {
        out.added += 1;
        out.entries.push(DiffEntry {
            path: path.to_string(),
            kind: DiffKind::Added,
            old_kind: None,
            new_kind: Some(fk),
            old_size: None,
            new_size: Some(sz),
            old_hash: None,
            new_hash: Some(node.tree_hash.clone()),
            changed_blocks: match &node.kind {
                NodeKind::File { blocks, .. } => blocks.keys().copied().collect(),
                _ => Vec::new(),
            },
        });
    } else {
        out.deleted += 1;
        out.entries.push(DiffEntry {
            path: path.to_string(),
            kind: DiffKind::Deleted,
            old_kind: Some(fk),
            new_kind: None,
            old_size: Some(sz),
            new_size: None,
            old_hash: Some(node.tree_hash.clone()),
            new_hash: None,
            changed_blocks: match &node.kind {
                NodeKind::File { blocks, .. } => blocks.keys().copied().collect(),
                _ => Vec::new(),
            },
        });
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for (name, child) in entries {
            let cp = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            emit_subtree(child, &cp, is_added, out);
        }
    }
}

fn diff_nodes(base: &Arc<FsNode>, target: &Arc<FsNode>, path: &str, out: &mut TreeDiff) {
    if Arc::ptr_eq(base, target) || base.tree_hash == target.tree_hash {
        out.pruned_subtrees += 1;
        return;
    }
    out.visited_nodes += 1;
    match (&base.kind, &target.kind) {
        (
            NodeKind::Dir { entries: be },
            NodeKind::Dir { entries: te },
        ) => {
            if path != "/" && (base.mode != target.mode || base.uid != target.uid || base.gid != target.gid || base.xattrs != target.xattrs) {
                out.metadata_changed += 1;
                out.entries.push(DiffEntry {
                    path: path.to_string(),
                    kind: DiffKind::MetadataChanged,
                    old_kind: Some(FileKind::Dir),
                    new_kind: Some(FileKind::Dir),
                    old_size: Some(be.len() as u64),
                    new_size: Some(te.len() as u64),
                    old_hash: Some(base.tree_hash.clone()),
                    new_hash: Some(target.tree_hash.clone()),
                    changed_blocks: Vec::new(),
                });
            }
            let names: BTreeSet<&String> = be.keys().chain(te.keys()).collect();
            for name in names {
                let cp = if path == "/" {
                    format!("/{name}")
                } else {
                    format!("{path}/{name}")
                };
                match (be.get(name), te.get(name)) {
                    (Some(bc), Some(tc)) => diff_nodes(bc, tc, &cp, out),
                    (None, Some(tc)) => emit_subtree(tc, &cp, true, out),
                    (Some(bc), None) => emit_subtree(bc, &cp, false, out),
                    (None, None) => {}
                }
            }
        }
        (
            NodeKind::File {
                size: bs,
                blocks: bb,
                content_hash: bh,
            },
            NodeKind::File {
                size: ts,
                blocks: tb,
                content_hash: th,
            },
        ) => {
            if bh != th || bs != ts {
                let mut changed = Vec::new();
                let all_blks: BTreeSet<u64> = bb.keys().chain(tb.keys()).copied().collect();
                for idx in all_blks {
                    let eq = match (bb.get(&idx), tb.get(&idx)) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            a.len == b.len
                                && if !a.sha256_hex.is_empty() && !b.sha256_hex.is_empty() {
                                    a.sha256_hex == b.sha256_hex
                                } else {
                                    a.extent_id == b.extent_id
                                }
                        }
                        _ => false,
                    };
                    if !eq {
                        changed.push(idx);
                    }
                }
                out.modified += 1;
                out.entries.push(DiffEntry {
                    path: path.to_string(),
                    kind: DiffKind::Modified,
                    old_kind: Some(FileKind::File),
                    new_kind: Some(FileKind::File),
                    old_size: Some(*bs),
                    new_size: Some(*ts),
                    old_hash: Some(bh.clone()),
                    new_hash: Some(th.clone()),
                    changed_blocks: changed,
                });
            } else {
                out.metadata_changed += 1;
                out.entries.push(DiffEntry {
                    path: path.to_string(),
                    kind: DiffKind::MetadataChanged,
                    old_kind: Some(FileKind::File),
                    new_kind: Some(FileKind::File),
                    old_size: Some(*bs),
                    new_size: Some(*ts),
                    old_hash: Some(base.tree_hash.clone()),
                    new_hash: Some(target.tree_hash.clone()),
                    changed_blocks: Vec::new(),
                });
            }
        }
        (NodeKind::Symlink { target: bt }, NodeKind::Symlink { target: tt }) => {
            let kind = if bt != tt {
                out.modified += 1;
                DiffKind::Modified
            } else {
                out.metadata_changed += 1;
                DiffKind::MetadataChanged
            };
            out.entries.push(DiffEntry {
                path: path.to_string(),
                kind,
                old_kind: Some(FileKind::Symlink),
                new_kind: Some(FileKind::Symlink),
                old_size: Some(bt.len() as u64),
                new_size: Some(tt.len() as u64),
                old_hash: Some(base.tree_hash.clone()),
                new_hash: Some(target.tree_hash.clone()),
                changed_blocks: Vec::new(),
            });
        }
        _ => {
            out.modified += 1;
            out.entries.push(DiffEntry {
                path: path.to_string(),
                kind: DiffKind::TypeChanged,
                old_kind: Some(node_file_kind(base)),
                new_kind: Some(node_file_kind(target)),
                old_size: Some(node_size(base)),
                new_size: Some(node_size(target)),
                old_hash: Some(base.tree_hash.clone()),
                new_hash: Some(target.tree_hash.clone()),
                changed_blocks: Vec::new(),
            });
        }
    }
}

pub fn diff_trees(from_ref: &str, base: &FsTree, to_ref: &str, target: &FsTree) -> TreeDiff {
    let mut out = TreeDiff {
        from_ref: from_ref.to_string(),
        to_ref: to_ref.to_string(),
        ..Default::default()
    };
    diff_nodes(&base.root, &target.root, "/", &mut out);
    out
}

pub fn diff_refs(state: &VolumeState, from_ref: &str, to_ref: &str) -> RafsResult<TreeDiff> {
    let base = resolve_ref_tree(state, from_ref)?;
    let target = resolve_ref_tree(state, to_ref)?;
    Ok(diff_trees(from_ref, base, to_ref, target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow_io::write_file_cow;
    use crate::posix_ops::{chmod_path, create_symlink, mkdir_at, unlink_file};
    use crate::tree::empty_tree;
    use rafs_core::DEFAULT_WAL_REGION_SIZE;
    use rafs_storage::create_container;
    use tempfile::tempdir;

    #[test]
    fn merkle_pruned_diff_skips_unchanged_subtrees_on_5000_files() {
        let dir = tempdir().unwrap();
        let mut store = create_container(&dir.path().join("diff.rafs"), DEFAULT_WAL_REGION_SIZE).unwrap();
        let mut base = empty_tree();
        // 50 dirs * 100 files = 5,000 files
        for d in 0..50u32 {
            base = mkdir_at(&base, &format!("/d{d:02}"), 0o755, true, 1).unwrap();
            for f in 0..100u32 {
                let (nt, _) = write_file_cow(
                    &base,
                    &mut store,
                    &format!("/d{d:02}/f{f:03}.txt"),
                    0,
                    b"shared-content-block",
                    true,
                    true,
                    1,
                )
                .unwrap();
                base = nt;
            }
        }
        // Mutate only 2 dirs out of 50
        let mut target = base.clone();
        let (t, _) = write_file_cow(&target, &mut store, "/d03/f007.txt", 4096, b"second-blk", false, true, 2).unwrap();
        target = t;
        target = chmod_path(&target, "/d03/f008.txt", 0o755, 3).unwrap();
        let (t, _) = write_file_cow(&target, &mut store, "/d42/new.txt", 0, b"added", true, true, 4).unwrap();
        target = t;
        target = unlink_file(&target, &mut store, "/d42/f099.txt", 5).unwrap();
        target = create_symlink(&target, "/d42/f099.txt", "/d03/f007.txt", 6).unwrap();

        let d = diff_trees("base", &base, "target", &target);
        assert!(d.pruned_subtrees >= 48, "expected >=48 pruned dirs, got {}", d.pruned_subtrees);
        assert!(d.visited_nodes < 20, "expected O(changed) visits, got {}", d.visited_nodes);
        let mod_entry = d.entries.iter().find(|e| e.path == "/d03/f007.txt").unwrap();
        assert_eq!(mod_entry.kind, DiffKind::Modified);
        assert_eq!(mod_entry.changed_blocks, vec![1]);
        assert!(d.entries.iter().any(|e| e.path == "/d03/f008.txt" && e.kind == DiffKind::MetadataChanged));
        assert!(d.entries.iter().any(|e| e.path == "/d42/new.txt" && e.kind == DiffKind::Added));
        assert!(d.entries.iter().any(|e| e.path == "/d42/f099.txt" && e.kind == DiffKind::TypeChanged));
        println!("5000-file diff: visited_nodes={}, pruned_subtrees={}, entries={}", d.visited_nodes, d.pruned_subtrees, d.entries.len());
    }
}
