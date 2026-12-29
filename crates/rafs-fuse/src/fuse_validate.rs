use crate::abi::{FuseSetattrIn, FATTR_ATIME, FATTR_MTIME};
use crate::inode_map::NodeTarget;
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
