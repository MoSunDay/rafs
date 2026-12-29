use crate::tree::{FsNode, NodeKind};
use ahash::AHashMap;
use rafs_core::{ExtentId, InodeId, RafsError, RafsResult};
use std::path::Path;

/// Validates semantic tag keys for `vol_set_tag` and `try_fast_set_tag` (R19-BUG-07).
#[inline]
pub(crate) fn validate_tag_key(tag_key: &str) -> RafsResult<()> {
    if tag_key.is_empty() || tag_key.contains('\0') {
        return Err(RafsError::InvalidArgument(
            "tag key must be non-empty and must not contain NUL".into(),
        ));
    }
    Ok(())
}

/// Validates host directory existence and type for `vol_import_host_dir` (R19-BUG-06).
pub(crate) fn validate_import_host_dir(host_dir: &Path) -> RafsResult<()> {
    if !host_dir.exists() {
        return Err(RafsError::NotFound(format!(
            "host dir '{}' not found",
            host_dir.display()
        )));
    }
    if !host_dir.is_dir() {
        return Err(RafsError::NotADirectory(format!(
            "'{}' is not a directory",
            host_dir.display()
        )));
    }
    Ok(())
}

/// Recursively collects non-directory hardlink inode IDs (`nlink > 1`) in a deleted/replaced subtree (R19-BUG-05).
pub(crate) fn collect_subtree_hardlink_inodes(node: &FsNode, out: &mut Vec<InodeId>) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_hardlink_inodes(child, out);
            }
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            if node.nlink > 1 {
                out.push(node.inode_id);
            }
        }
    }
}

/// Recursively collects extent counts from solo (`nlink == 1`) files inside a node/subtree
/// about to be overwritten during `vol_import_host_dir` quota estimation (R19-BUG-06).
pub(crate) fn collect_subtree_replaced_extents(
    node: &FsNode,
    out: &mut AHashMap<ExtentId, u64>,
) {
    match &node.kind {
        NodeKind::File { blocks, .. } if node.nlink == 1 => {
            for bref in blocks.values() {
                *out.entry(bref.extent_id).or_insert(0) += 1;
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_replaced_extents(child, out);
            }
        }
        _ => {}
    }
}
