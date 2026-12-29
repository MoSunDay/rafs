use crate::abi::{FuseSetattrIn, FATTR_ATIME, FATTR_MTIME};
use crate::inode_map::{get_detached_node_attr, get_target, InodeTable, NodeTarget};
use rafs_core::error_to_errno;
use rafs_engine::{vol_check_write_access, vol_check_write_open, vol_stat, FileKind, VolumeHandle};

/// Validates a single FUSE directory entry name against path traversal (`""`, `"."`, `".."`, `'/'`).
#[inline]
pub fn validate_fuse_entry_name(name: &str) -> Result<(), i32> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(libc::EINVAL);
    }
    Ok(())
}

/// Enforces `O_DIRECTORY` semantics on `handle_open` for virtual, snapshot, and live nodes.
pub fn check_open_o_directory(
    vol: &VolumeHandle,
    target: &NodeTarget,
    req_flags: u32,
) -> Result<(), i32> {
    if ((req_flags as i32) & libc::O_DIRECTORY) == 0 {
        return Ok(());
    }
    match target {
        NodeTarget::MultiRoot
        | NodeTarget::BranchesDir
        | NodeTarget::SnapshotsDir
        | NodeTarget::MetaDir => Ok(()),
        NodeTarget::MetaStatus => Err(libc::ENOTDIR),
        NodeTarget::RefPath { ref_name, path, .. } => {
            let st = vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
            if st.kind == FileKind::Dir {
                Ok(())
            } else {
                Err(libc::ENOTDIR)
            }
        }
    }
}

/// Rejects symlink targets for file-only operations (`open`, `create`, `fallocate`, `truncate`).
pub fn reject_symlink_for_file_op(
    vol: &VolumeHandle,
    branch: &str,
    path: &str,
    symlink_errno: i32,
) -> Result<(), i32> {
    let st = vol_stat(vol, branch, path).map_err(|e| error_to_errno(&e))?;
    if st.kind == FileKind::Symlink {
        return Err(symlink_errno);
    }
    Ok(())
}

/// Rejects opening a symlink inode directly via `FUSE_OPEN` on both branches and snapshots (`ELOOP`).
pub fn reject_symlink_open(vol: &VolumeHandle, target: &NodeTarget) -> Result<(), i32> {
    if let NodeTarget::RefPath { ref_name, path, .. } = target {
        reject_symlink_for_file_op(vol, ref_name, path, libc::ELOOP)?;
    }
    Ok(())
}

/// Validates a non-detached source or destination target for `copy_file_range` (including `len == 0`).
pub fn validate_copy_file_range_ref(
    vol: &VolumeHandle,
    target: &NodeTarget,
    is_dst: bool,
) -> Result<(String, String), i32> {
    if is_dst {
        let NodeTarget::RefPath { ref_name, is_snapshot: false, path } = target else {
            return Err(libc::EROFS);
        };
        vol_check_write_open(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
        reject_symlink_for_file_op(vol, ref_name, path, libc::EINVAL)?;
        return Ok((ref_name.clone(), path.clone()));
    }
    match target {
        NodeTarget::RefPath { ref_name, path, .. } => {
            let st = vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
            match st.kind {
                FileKind::File => Ok((ref_name.clone(), path.clone())),
                FileKind::Dir => Err(libc::EISDIR),
                FileKind::Symlink => Err(libc::EINVAL),
            }
        }
        NodeTarget::MultiRoot
        | NodeTarget::BranchesDir
        | NodeTarget::SnapshotsDir
        | NodeTarget::MetaDir => Err(libc::EISDIR),
        NodeTarget::MetaStatus => Err(libc::EINVAL),
    }
}

/// Validates `FuseSetattrIn` timestamp nanoseconds (`< 1_000_000_000`).
#[inline]
pub fn validate_setattr_in(req: &FuseSetattrIn) -> Result<(), i32> {
    if ((req.valid & FATTR_ATIME) != 0 && req.atimensec >= 1_000_000_000)
        || ((req.valid & FATTR_MTIME) != 0 && req.mtimensec >= 1_000_000_000)
    {
        return Err(libc::EINVAL);
    }
    Ok(())
}

/// Enforces write/guardrail/degraded-RO access checks on no-op or atime-only `setattr` requests.
pub fn check_setattr_noop_write_access(
    vol: &VolumeHandle,
    branch: &str,
    path: &str,
    has_mutation: bool,
) -> Result<(), i32> {
    if !has_mutation {
        vol_check_write_access(vol, branch, path).map_err(|e| error_to_errno(&e))?;
    }
    Ok(())
}

/// Validates a detached inode open (checking existence BEFORE `O_DIRECTORY` and `degraded_ro`).
pub fn validate_detached_open(
    vol: &VolumeHandle,
    table: &InodeTable,
    nodeid: u64,
    req_flags: u32,
    wants_write: bool,
) -> Result<(), i32> {
    if get_detached_node_attr(table, nodeid).is_none() {
        return Err(libc::ENOENT);
    }
    if ((req_flags as i32) & libc::O_DIRECTORY) != 0 {
        return Err(libc::ENOTDIR);
    }
    if wants_write {
        let g = vol.read();
        if g.store.superblock.degraded_ro
            || matches!(g.state.health, rafs_core::HealthState::DegradedReadOnly { .. })
        {
            return Err(libc::EROFS);
        }
    }
    Ok(())
}

/// Validates snapshot write-open error precedence (`EISDIR` on snapshot directories, `EROFS` on files).
pub fn check_snapshot_write_open(
    vol: &VolumeHandle,
    ref_name: &str,
    path: &str,
) -> Result<(), i32> {
    let st = vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
    if st.kind == FileKind::Dir {
        Err(libc::EISDIR)
    } else {
        Err(libc::EROFS)
    }
}

/// Resolves and validates a directory target for `handle_readdir` and `handle_readdirplus` (R19-BUG-01).
pub fn resolve_readdir_target(
    vol: &VolumeHandle,
    table: &InodeTable,
    nodeid: u64,
) -> Result<NodeTarget, i32> {
    let target = match get_target(table, nodeid) {
        Some(t) => t,
        None if get_detached_node_attr(table, nodeid).is_some() => return Err(libc::ENOTDIR),
        None => return Err(libc::ENOENT),
    };
    match &target {
        NodeTarget::MetaStatus => return Err(libc::ENOTDIR),
        NodeTarget::RefPath { ref_name, path, .. } => {
            if vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?.kind != FileKind::Dir {
                return Err(libc::ENOTDIR);
            }
        }
        _ => {}
    }
    Ok(target)
}

/// Validates `handle_create` flags when the target entry already exists and `!O_EXCL` (R19-BUG-02).
#[inline]
pub fn validate_create_existing_flags(kind: FileKind, req_flags: u32) -> Result<(), i32> {
    match kind {
        FileKind::Dir => Err(libc::EISDIR),
        FileKind::Symlink => Err(libc::ELOOP),
        FileKind::File if ((req_flags as i32) & libc::O_DIRECTORY) != 0 => Err(libc::ENOTDIR),
        FileKind::File => Ok(()),
    }
}

/// Validates `handle_link` source & destination parent targets (R19-BUG-03: snapshot->branch returns `EXDEV`).
pub fn resolve_link_targets(
    src_t: &NodeTarget,
    dst_p: &NodeTarget,
) -> Result<(String, String, String), i32> {
    let NodeTarget::RefPath { ref_name: br_d, is_snapshot: false, path: dst_parent } = dst_p else {
        return Err(libc::EROFS);
    };
    match src_t {
        NodeTarget::RefPath { ref_name: br_s, is_snapshot: false, path: src_path } => {
            if br_s != br_d {
                return Err(libc::EXDEV);
            }
            Ok((br_s.clone(), src_path.clone(), dst_parent.clone()))
        }
        _ => Err(libc::EXDEV),
    }
}
