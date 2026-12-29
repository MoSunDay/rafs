use crate::fuse_validate::{check_setattr_noop_write_access, reject_symlink_for_file_op, validate_copy_file_range_ref, validate_fuse_entry_name, validate_setattr_in};
use crate::abi::{
    FuseAttrOut, FuseCopyFileRangeIn, FuseCreateIn, FuseEntryOut, FuseFallocateIn, FuseLinkIn, FuseMkdirIn,
    FuseMknodIn, FuseOpenOut, FuseRename2In, FuseRenameIn, FuseSetattrIn, FuseSetxattrIn,
    FuseWriteIn, FuseWriteOut, FATTR_FH, FATTR_GID, FATTR_MODE, FATTR_MTIME, FATTR_MTIME_NOW,
    FATTR_SIZE, FATTR_UID, FOPEN_KEEP_CACHE, FOPEN_NOFLUSH, RENAME_EXCHANGE, RENAME_NOREPLACE,
};
use crate::abi_util::*;
use crate::dispatch_read::{attr_for_target, entry_out_ttl, FuseReply};
use crate::inode_map::{
    alloc_fh, child_path, commit_detach_file, commit_detach_path, detached_fh_len,
    get_detached_node_attr, get_fh_target_and_flags, get_target, has_open_fh_for_path, intern_ref_target, intern_target,
    is_detached_fh, punch_hole_detached_fh, read_detached_fh, rebind_renamed_file,
    rebind_renamed_target, rebind_unlinked_hardlink, remove_detached_node_xattr,
    set_detached_node_xattr, setattr_detached_fh, setattr_detached_node, swap_renamed_files,
    swap_renamed_targets, write_detached_fh_checked,
    DetachedState, InodeTable, NodeTarget,
};
use rafs_core::{error_to_errno, now_ms, RafsError};
use rafs_engine::{
    vol_append_file, vol_check_write_open, vol_create_file, vol_find_hardlink_sibling, vol_hardlink,
    vol_mkdir, vol_punch_hole, vol_reflink_range_cross_ref, vol_remove_xattr,
    vol_rename_with_outcome, vol_rmdir, vol_set_attrs, vol_set_xattr_checked, vol_snapshot_sparse_blocks, vol_stat,
    vol_symlink, vol_truncate, vol_unlink, vol_write_file, FileKind, VolumeHandle,
};
use std::mem::size_of;

fn check_not_degraded_ro(vol: &VolumeHandle) -> Result<(), i32> {
    let g = vol.read();
    if g.store.superblock.degraded_ro
        || matches!(g.state.health, rafs_core::HealthState::DegradedReadOnly { .. })
    {
        Err(libc::EROFS)
    } else {
        Ok(())
    }
}

fn require_writable_ref(target: &NodeTarget) -> Result<(String, String), i32> {
    match target {
        NodeTarget::RefPath {
            ref_name,
            is_snapshot: false,
            path,
        } => Ok((ref_name.clone(), path.clone())),
        NodeTarget::RefPath {
            is_snapshot: true, ..
        }
        | NodeTarget::SnapshotsDir
        | NodeTarget::MetaDir
        | NodeTarget::MetaStatus
        | NodeTarget::MultiRoot
        | NodeTarget::BranchesDir => Err(libc::EROFS),
    }
}

fn snapshot_open_fh_state_if_needed(
    table: &InodeTable,
    vol: &VolumeHandle,
    branch: &str,
    path: &str,
) -> Option<DetachedState> {
    if has_open_fh_for_path(table, branch, path) {
        let snap = vol_snapshot_sparse_blocks(vol, branch, path).ok()?;
        Some(DetachedState {
            blocks: snap.blocks,
            size: snap.size,
            mode: snap.mode,
            uid: snap.uid,
            gid: snap.gid,
            mtime_ms: snap.mtime_ms,
            xattrs: snap.xattrs,
        })
    } else {
        None
    }
}

pub fn handle_create(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, uid: u32, gid: u32, body: &[u8]) -> FuseReply {
    let _open_guard = table.open_gate.read();
    let req: FuseCreateIn = read_struct(body).ok_or(libc::EINVAL)?;
    let (name, _) = parse_cstr(&body[size_of::<FuseCreateIn>()..]).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    let is_excl = (req.flags as i32 & libc::O_EXCL) != 0;
    let is_trunc = (req.flags as i32 & libc::O_TRUNC) != 0;
    let acc = (req.flags as i32) & libc::O_ACCMODE;
    let wants_write = acc == libc::O_WRONLY || acc == libc::O_RDWR || is_trunc;

    match vol_create_file(vol, &branch, &cp, req.mode & 0o7777, None) {
        Ok(()) => {
            if uid != 0 || gid != 0 {
                vol_set_attrs(vol, &branch, &cp, None, Some(uid), Some(gid), None, None)
                    .map_err(|e| error_to_errno(&e))?;
            }
        }
        Err(RafsError::AlreadyExists(_)) if !is_excl => {
            let st0 = vol_stat(vol, &branch, &cp).map_err(|e| error_to_errno(&e))?;
            if st0.kind == FileKind::Dir {
                return Err(libc::EISDIR);
            }
            if st0.kind == FileKind::Symlink {
                return Err(libc::ELOOP);
            }
            if wants_write {
                if is_trunc {
                    vol_truncate(vol, &branch, &cp, 0, None).map_err(|e| error_to_errno(&e))?;
                } else {
                    vol_check_write_open(vol, &branch, &cp).map_err(|e| error_to_errno(&e))?;
                }
            }
        }
        Err(e) => return Err(error_to_errno(&e)),
    }

    let st = vol_stat(vol, &branch, &cp).map_err(|e| error_to_errno(&e))?;
    if st.kind == FileKind::Dir {
        return Err(libc::EISDIR);
    }
    let target = NodeTarget::RefPath {
        ref_name: branch,
        is_snapshot: false,
        path: cp,
    };
    let ino = intern_ref_target(table, target.clone(), st.kind != FileKind::Dir, st.inode_id);
    let attr = stat_to_fuse_attr(ino, &st, false);
    let fh = alloc_fh(table, ino, target, req.flags);
    let entry = FuseEntryOut {
        nodeid: ino,
        generation: 1,
        entry_valid: 1,
        attr_valid: 1,
        entry_valid_nsec: 0,
        attr_valid_nsec: 0,
        attr,
    };
    let open_flags = if is_trunc {
        0
    } else if !wants_write {
        FOPEN_KEEP_CACHE | FOPEN_NOFLUSH
    } else {
        FOPEN_KEEP_CACHE
    };
    let open_out = FuseOpenOut {
        fh,
        open_flags,
        padding: 0,
    };
    let mut out = struct_to_bytes(&entry);
    out.extend_from_slice(&struct_to_bytes(&open_out));
    Ok(out)
}

pub fn handle_mknod(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, uid: u32, gid: u32, body: &[u8]) -> FuseReply {
    let req: FuseMknodIn = read_struct(body).ok_or(libc::EINVAL)?;
    let ftype = req.mode & libc::S_IFMT;
    if ftype != 0 && ftype != libc::S_IFREG {
        return Err(libc::EOPNOTSUPP);
    }
    let (name, _) = parse_cstr(&body[size_of::<FuseMknodIn>()..]).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    vol_create_file(vol, &branch, &cp, req.mode & 0o7777, None).map_err(|e| error_to_errno(&e))?;
    if uid != 0 || gid != 0 {
        vol_set_attrs(vol, &branch, &cp, None, Some(uid), Some(gid), None, None)
            .map_err(|e| error_to_errno(&e))?;
    }
    let st = vol_stat(vol, &branch, &cp).map_err(|e| error_to_errno(&e))?;
    let target = NodeTarget::RefPath {
        ref_name: branch,
        is_snapshot: false,
        path: cp,
    };
    let ino = intern_ref_target(table, target.clone(), true, st.inode_id);
    let attr = stat_to_fuse_attr(ino, &st, false);
    entry_out_ttl(ino, attr, 1)
}

pub fn handle_write(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseWriteIn = read_struct(body).ok_or(libc::EINVAL)?;
    let hdr_sz = size_of::<FuseWriteIn>();
    if body.len() < hdr_sz + req.size as usize {
        return Err(libc::EINVAL);
    }
    if (req.offset as i64) < 0 {
        return Err(libc::EINVAL);
    }
    let payload = &body[hdr_sz..hdr_sz + req.size as usize];
    let fh_info = get_fh_target_and_flags(table, req.fh);
    let fh_flags = fh_info.as_ref().map(|(_, f)| *f).unwrap_or(0);
    let wb = table.writeback_cache.load(std::sync::atomic::Ordering::Relaxed);
    if !wb {
        if let Some((_, f)) = fh_info.as_ref() {
            if ((*f as i32) & libc::O_ACCMODE) == libc::O_RDONLY {
                return Err(libc::EBADF);
            }
        }
    }
    let is_append = !wb
        && (((fh_flags as i32) & libc::O_APPEND) != 0 || ((req.flags as i32) & libc::O_APPEND) != 0);
    if !is_append && req.offset.checked_add(payload.len() as u64).map_or(true, |e| e > i64::MAX as u64) {
        return Err(libc::EFBIG);
    }

    if is_detached_fh(table, req.fh) {
        check_not_degraded_ro(vol)?;
        if let Some(written) = write_detached_fh_checked(table, req.fh, req.offset, payload, is_append)? {
            return Ok(struct_to_bytes(&FuseWriteOut {
                size: written as u32,
                padding: 0,
            }));
        }
    }

    let target = fh_info
        .map(|(t, _)| t)
        .or_else(|| get_target(table, nodeid))
        .ok_or(libc::ENOENT)?;
    let (branch, path) = require_writable_ref(&target)?;
    let sum = if is_append {
        vol_append_file(vol, &branch, &path, payload, false, None)
    } else {
        vol_write_file(vol, &branch, &path, req.offset, payload, false, None)
    }
    .map_err(|e| error_to_errno(&e))?;
    Ok(struct_to_bytes(&FuseWriteOut {
        size: sum.bytes_written as u32,
        padding: 0,
    }))
}

pub fn handle_setattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseSetattrIn = read_struct(body).ok_or(libc::EINVAL)?;
    validate_setattr_in(&req)?;
    let new_size = if (req.valid & FATTR_SIZE) != 0 {
        if req.size > i64::MAX as u64 { return Err(libc::EFBIG); }
        Some(req.size)
    } else {
        None
    };
    if !table.writeback_cache.load(std::sync::atomic::Ordering::Relaxed)
        && new_size.is_some()
        && (req.valid & FATTR_FH) != 0
    {
        if let Some((_, f)) = get_fh_target_and_flags(table, req.fh) {
            if ((f as i32) & libc::O_ACCMODE) == libc::O_RDONLY {
                return Err(libc::EINVAL);
            }
        }
    }
    let mode = if (req.valid & FATTR_MODE) != 0 { Some(req.mode & 0o7777) } else { None };
    let uid = if (req.valid & FATTR_UID) != 0 { Some(req.uid) } else { None };
    let gid = if (req.valid & FATTR_GID) != 0 { Some(req.gid) } else { None };
    let mtime_ms = if (req.valid & FATTR_MTIME_NOW) != 0 {
        Some(now_ms())
    } else if (req.valid & FATTR_MTIME) != 0 {
        Some(
            req.mtime
                .saturating_mul(1000)
                .saturating_add((req.mtimensec / 1_000_000) as u64),
        )
    } else {
        None
    };
    let is_det = if (req.valid & FATTR_FH) != 0 {
        is_detached_fh(table, req.fh)
    } else {
        get_target(table, nodeid).is_none() && get_detached_node_attr(table, nodeid).is_some()
    };
    if is_det {
        check_not_degraded_ro(vol)?;
    }
    let detached_attr = if (req.valid & FATTR_FH) != 0 {
        setattr_detached_fh(table, req.fh, new_size, mode, uid, gid, mtime_ms)
    } else if get_target(table, nodeid).is_none() {
        setattr_detached_node(table, nodeid, new_size, mode, uid, gid, mtime_ms)
    } else {
        None
    };
    if let Some(d) = detached_attr {
        let mut attr = make_file_attr_raw(nodeid, d.size, d.mode);
        attr.nlink = 0;
        attr.uid = d.uid;
        attr.gid = d.gid;
        attr.mtime = d.mtime_ms / 1000;
        attr.mtimensec = ((d.mtime_ms % 1000) * 1_000_000) as u32;
        return Ok(struct_to_bytes(&FuseAttrOut {
            attr_valid: 0,
            attr_valid_nsec: 0,
            dummy: 0,
            attr,
        }));
    }
    let target = if (req.valid & FATTR_FH) != 0 {
        get_fh_target_and_flags(table, req.fh)
            .map(|(t, _)| t)
            .or_else(|| get_target(table, nodeid))
    } else {
        get_target(table, nodeid)
    }
    .ok_or(libc::ENOENT)?;
    let (branch, path) = require_writable_ref(&target)?;
    let has_meta = mode.is_some() || uid.is_some() || gid.is_some() || mtime_ms.is_some();
    if let Some(sz) = new_size {
        reject_symlink_for_file_op(vol, &branch, &path, libc::EINVAL)?;
        vol_truncate(vol, &branch, &path, sz, None).map_err(|e| error_to_errno(&e))?;
    }
    if has_meta {
        vol_set_attrs(vol, &branch, &path, mode, uid, gid, mtime_ms, None)
            .map_err(|e| error_to_errno(&e))?;
    }
    check_setattr_noop_write_access(vol, &branch, &path, new_size.is_some() || has_meta)?;
    let attr = attr_for_target(vol, nodeid, &target)?;
    let attr_valid = 1;
    Ok(struct_to_bytes(&FuseAttrOut {
        attr_valid,
        attr_valid_nsec: 0,
        dummy: 0,
        attr,
    }))
}

pub fn handle_mkdir(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, uid: u32, gid: u32, body: &[u8]) -> FuseReply {
    let req: FuseMkdirIn = read_struct(body).ok_or(libc::EINVAL)?;
    let (name, _) = parse_cstr(&body[size_of::<FuseMkdirIn>()..]).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    vol_mkdir(vol, &branch, &cp, req.mode & 0o7777, false, None).map_err(|e| error_to_errno(&e))?;
    if uid != 0 || gid != 0 {
        vol_set_attrs(vol, &branch, &cp, None, Some(uid), Some(gid), None, None)
            .map_err(|e| error_to_errno(&e))?;
    }
    let target = NodeTarget::RefPath {
        ref_name: branch,
        is_snapshot: false,
        path: cp,
    };
    let ino = intern_target(table, target.clone());
    let attr = attr_for_target(vol, ino, &target)?;
    entry_out_ttl(ino, attr, 1)
}

pub fn handle_unlink(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, body: &[u8]) -> FuseReply {
    let (name, _) = parse_cstr(body).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    let _detach_guard = table.open_gate.write();
    let surviving_hl = vol_find_hardlink_sibling(vol, &branch, &cp);
    let snap = if surviving_hl.is_none() {
        snapshot_open_fh_state_if_needed(table, vol, &branch, &cp)
    } else {
        None
    };
    vol_unlink(vol, &branch, &cp, None).map_err(|e| error_to_errno(&e))?;
    if let Some(surv) = surviving_hl {
        rebind_unlinked_hardlink(table, &branch, &cp, &surv);
    } else {
        commit_detach_file(table, &branch, &cp, snap);
    }
    Ok(Vec::new())
}

pub fn handle_rmdir(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, body: &[u8]) -> FuseReply {
    let (name, _) = parse_cstr(body).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    let _detach_guard = table.open_gate.write();
    vol_rmdir(vol, &branch, &cp, None).map_err(|e| error_to_errno(&e))?;
    commit_detach_file(table, &branch, &cp, None);
    Ok(Vec::new())
}

pub fn handle_rename(
    vol: &VolumeHandle,
    table: &InodeTable,
    old_parent_id: u64,
    body: &[u8],
    is_v2: bool,
) -> FuseReply {
    let (new_parent_id, flags, rest) = if is_v2 {
        let req: FuseRename2In = read_struct(body).ok_or(libc::EINVAL)?;
        (req.newdir, req.flags, &body[size_of::<FuseRename2In>()..])
    } else {
        let req: FuseRenameIn = read_struct(body).ok_or(libc::EINVAL)?;
        (req.newdir, 0u32, &body[size_of::<FuseRenameIn>()..])
    };
    if (flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE)) != 0 {
        return Err(libc::EINVAL);
    }
    let noreplace = (flags & RENAME_NOREPLACE) != 0;
    let exchange = (flags & RENAME_EXCHANGE) != 0;
    if noreplace && exchange {
        return Err(libc::EINVAL);
    }
    let (old_name, after_old) = parse_cstr(rest).ok_or(libc::EINVAL)?;
    let (new_name, _) = parse_cstr(after_old).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(old_name)?;
    validate_fuse_entry_name(new_name)?;
    let old_parent = get_target(table, old_parent_id).ok_or(libc::ENOENT)?;
    let new_parent = get_target(table, new_parent_id).ok_or(libc::ENOENT)?;
    let (br_a, pa) = require_writable_ref(&old_parent)?;
    let (br_b, pb) = require_writable_ref(&new_parent)?;
    if br_a != br_b {
        return Err(libc::EXDEV);
    }
    let from = child_path(&pa, old_name);
    let to = child_path(&pb, new_name);
    if from == to {
        let _ = vol_rename_with_outcome(vol, &br_a, &from, &to, noreplace, exchange, None)
            .map_err(|e| error_to_errno(&e))?;
        return Ok(Vec::new());
    }
    let _detach_guard = table.open_gate.write();
    let surv_to = if !exchange {
        vol_find_hardlink_sibling(vol, &br_a, &to)
    } else {
        None
    };
    let snap_to = if !exchange && surv_to.is_none() {
        snapshot_open_fh_state_if_needed(table, vol, &br_a, &to)
    } else {
        None
    };
    let outcome = vol_rename_with_outcome(vol, &br_a, &from, &to, noreplace, exchange, None)
        .map_err(|e| error_to_errno(&e))?;
    if !outcome.applied {
        return Ok(Vec::new());
    }
    if exchange {
        if !outcome.src_is_dir && !outcome.dst_is_dir {
            swap_renamed_files(table, &br_a, &from, &to);
        } else {
            swap_renamed_targets(table, &br_a, &from, &to);
        }
    } else {
        if let Some(surv) = surv_to {
            rebind_unlinked_hardlink(table, &br_a, &to, &surv);
        } else if !outcome.dst_is_dir {
            commit_detach_file(table, &br_a, &to, snap_to);
        } else {
            commit_detach_path(table, &br_a, &to, snap_to);
        }
        if !outcome.src_is_dir {
            rebind_renamed_file(table, &br_a, &from, &to);
        } else {
            rebind_renamed_target(table, &br_a, &from, &to);
        }
    }
    Ok(Vec::new())
}

pub fn handle_symlink(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, uid: u32, gid: u32, body: &[u8]) -> FuseReply {
    let (name, after_name) = parse_cstr(body).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let (link_target, _) = parse_cstr(after_name).ok_or(libc::EINVAL)?;
    if link_target.is_empty() { return Err(libc::ENOENT); }
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let (branch, ppath) = require_writable_ref(&parent)?;
    let cp = child_path(&ppath, name);
    vol_symlink(vol, &branch, &cp, link_target, None).map_err(|e| error_to_errno(&e))?;
    if uid != 0 || gid != 0 {
        vol_set_attrs(vol, &branch, &cp, None, Some(uid), Some(gid), None, None)
            .map_err(|e| error_to_errno(&e))?;
    }
    let st = vol_stat(vol, &branch, &cp).map_err(|e| error_to_errno(&e))?;
    let target = NodeTarget::RefPath {
        ref_name: branch,
        is_snapshot: false,
        path: cp,
    };
    let ino = intern_ref_target(table, target.clone(), true, st.inode_id);
    let attr = stat_to_fuse_attr(ino, &st, false);
    entry_out_ttl(ino, attr, 1)
}

pub fn handle_link(vol: &VolumeHandle, table: &InodeTable, new_parent_id: u64, body: &[u8]) -> FuseReply {
    let req: FuseLinkIn = read_struct(body).ok_or(libc::EINVAL)?;
    let (new_name, _) = parse_cstr(&body[size_of::<FuseLinkIn>()..]).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(new_name)?;
    let src_t = get_target(table, req.oldnodeid).ok_or(libc::ENOENT)?;
    let dst_p = get_target(table, new_parent_id).ok_or(libc::ENOENT)?;
    let (br_s, src_path) = require_writable_ref(&src_t)?;
    let (br_d, dst_parent) = require_writable_ref(&dst_p)?;
    if br_s != br_d {
        return Err(libc::EXDEV);
    }
    let dst_path = child_path(&dst_parent, new_name);
    vol_hardlink(vol, &br_s, &src_path, &dst_path, None).map_err(|e| error_to_errno(&e))?;
    let st = vol_stat(vol, &br_s, &dst_path).map_err(|e| error_to_errno(&e))?;
    let target = NodeTarget::RefPath {
        ref_name: br_s,
        is_snapshot: false,
        path: dst_path,
    };
    let ino = intern_ref_target(table, target, st.kind != FileKind::Dir, st.inode_id);
    let attr = stat_to_fuse_attr(ino, &st, false);
    entry_out_ttl(ino, attr, 1)
}

pub fn handle_setxattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseSetxattrIn = read_struct(body).ok_or(libc::EINVAL)?;
    let flags = req.flags as i32;
    let create_only = (flags & libc::XATTR_CREATE) != 0;
    let replace_only = (flags & libc::XATTR_REPLACE) != 0;
    if (flags & !(libc::XATTR_CREATE | libc::XATTR_REPLACE)) != 0 || (create_only && replace_only) {
        return Err(libc::EINVAL);
    }
    let (key, val_bytes) = parse_cstr(&body[size_of::<FuseSetxattrIn>()..]).ok_or(libc::EINVAL)?;
    if key.is_empty() || val_bytes.len() < req.size as usize {
        return Err(libc::EINVAL);
    }
    let val = val_bytes[..req.size as usize].to_vec();
    let Some(target) = get_target(table, nodeid) else {
        if get_detached_node_attr(table, nodeid).is_none() {
            return Err(libc::ENOENT);
        }
        check_not_degraded_ro(vol)?;
        set_detached_node_xattr(table, nodeid, key, val, create_only, replace_only).ok_or(libc::ENOENT)??;
        return Ok(Vec::new());
    };
    let (branch, path) = require_writable_ref(&target)?;
    vol_set_xattr_checked(vol, &branch, &path, key, val, create_only, replace_only, None)
        .map_err(|e| match e {
            RafsError::NotFound(ref msg) if replace_only && msg.contains("xattr") => libc::ENODATA,
            other => error_to_errno(&other),
        })?;
    Ok(Vec::new())
}

pub fn handle_removexattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let (key, _) = parse_cstr(body).ok_or(libc::EINVAL)?;
    if key.is_empty() {
        return Err(libc::EINVAL);
    }
    let Some(target) = get_target(table, nodeid) else {
        if get_detached_node_attr(table, nodeid).is_none() {
            return Err(libc::ENOENT);
        }
        check_not_degraded_ro(vol)?;
        remove_detached_node_xattr(table, nodeid, key).ok_or(libc::ENOENT)??;
        return Ok(Vec::new());
    };
    let (branch, path) = require_writable_ref(&target)?;
    vol_remove_xattr(vol, &branch, &path, key).map_err(|e| match e {
        RafsError::NotFound(ref msg) if msg.contains("xattr") => libc::ENODATA,
        other => error_to_errno(&other),
    })?;
    Ok(Vec::new())
}

pub fn handle_copy_file_range(
    vol: &VolumeHandle,
    table: &InodeTable,
    nodeid_in: u64,
    body: &[u8],
) -> FuseReply {
    let req: FuseCopyFileRangeIn = read_struct(body).ok_or(libc::EINVAL)?;
    if req.flags != 0 || (req.off_in as i64) < 0 || (req.off_out as i64) < 0 {
        return Err(libc::EINVAL);
    }
    let req_len = req.len.min(u32::MAX as u64);
    if req.off_in.checked_add(req_len).map_or(true, |e| e > i64::MAX as u64)
        || req.off_out.checked_add(req_len).map_or(true, |e| e > i64::MAX as u64)
    {
        return Err(libc::EFBIG);
    }
    if let Some((_, in_flags)) = get_fh_target_and_flags(table, req.fh_in) {
        if ((in_flags as i32) & libc::O_ACCMODE) == libc::O_WRONLY {
            return Err(libc::EBADF);
        }
    }
    if let Some((_, out_flags)) = get_fh_target_and_flags(table, req.fh_out) {
        let of = out_flags as i32;
        if (of & libc::O_APPEND) != 0 || (of & libc::O_ACCMODE) == libc::O_RDONLY {
            return Err(libc::EBADF);
        }
    }
    let src_detached = is_detached_fh(table, req.fh_in);
    let dst_detached = is_detached_fh(table, req.fh_out);
    let dst_live = if dst_detached {
        check_not_degraded_ro(vol)?;
        None
    } else {
        let dst_t = get_fh_target_and_flags(table, req.fh_out)
            .map(|(t, _)| t)
            .or_else(|| get_target(table, req.nodeid_out))
            .ok_or(libc::ENOENT)?;
        Some(validate_copy_file_range_ref(vol, &dst_t, true)?)
    };
    let src_live = if src_detached {
        None
    } else {
        let src_t = get_fh_target_and_flags(table, req.fh_in)
            .map(|(t, _)| t)
            .or_else(|| get_target(table, nodeid_in))
            .ok_or(libc::ENOENT)?;
        Some(validate_copy_file_range_ref(vol, &src_t, false)?)
    };
    if req_len == 0 {
        return Ok(struct_to_bytes(&FuseWriteOut { size: 0, padding: 0 }));
    }
    if src_detached || dst_detached {
        let bytes = if src_detached {
            read_detached_fh(table, req.fh_in, req.off_in, req_len as usize).ok_or(libc::ENOENT)?
        } else {
            let (br_in, src_path) = src_live.as_ref().ok_or(libc::ENOENT)?;
            rafs_engine::vol_read_file_range(vol, br_in, src_path, req.off_in, req_len as usize)
                .map_err(|e| error_to_errno(&e))?
        };
        if bytes.is_empty() {
            return Ok(struct_to_bytes(&FuseWriteOut { size: 0, padding: 0 }));
        }
        let written = if dst_detached {
            write_detached_fh_checked(table, req.fh_out, req.off_out, &bytes, false)?.ok_or(libc::ENOENT)?
        } else {
            let (br_out, dst_path) = dst_live.as_ref().ok_or(libc::ENOENT)?;
            vol_write_file(vol, br_out, dst_path, req.off_out, &bytes, false, None)
                .map_err(|e| error_to_errno(&e))?
                .bytes_written
        };
        return Ok(struct_to_bytes(&FuseWriteOut { size: written as u32, padding: 0 }));
    }
    let (br_in, src_path) = src_live.ok_or(libc::ENOENT)?;
    let (br_out, dst_path) = dst_live.ok_or(libc::ENOENT)?;
    let stats = vol_reflink_range_cross_ref(
        vol,
        &br_in,
        &src_path,
        req.off_in,
        &br_out,
        &dst_path,
        req.off_out,
        req_len,
        None,
    )
    .map_err(|e| error_to_errno(&e))?;
    Ok(struct_to_bytes(&FuseWriteOut {
        size: stats.cloned_bytes as u32,
        padding: 0,
    }))
}

pub fn handle_fallocate(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseFallocateIn = read_struct(body).ok_or(libc::EINVAL)?;
    if (req.offset as i64) < 0 || (req.length as i64) <= 0 {
        return Err(libc::EINVAL);
    }
    let keep_size = libc::FALLOC_FL_KEEP_SIZE as u32;
    let punch_hole = (libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE) as u32;
    let zero_range = libc::FALLOC_FL_ZERO_RANGE as u32;
    let zero_keep = (libc::FALLOC_FL_ZERO_RANGE | libc::FALLOC_FL_KEEP_SIZE) as u32;
    if req.mode != 0 && req.mode != keep_size && req.mode != punch_hole && req.mode != zero_range && req.mode != zero_keep {
        return Err(libc::EOPNOTSUPP);
    }
    let end = req
        .offset
        .checked_add(req.length)
        .filter(|&e| e <= i64::MAX as u64)
        .ok_or(libc::EFBIG)?;
    if let Some((_, f)) = get_fh_target_and_flags(table, req.fh) {
        if ((f as i32) & libc::O_ACCMODE) == libc::O_RDONLY {
            return Err(libc::EBADF);
        }
    }
    if is_detached_fh(table, req.fh) {
        check_not_degraded_ro(vol)?;
        if req.mode == punch_hole || req.mode == zero_range || req.mode == zero_keep {
            let _ = punch_hole_detached_fh(table, req.fh, req.offset, req.length);
        }
        if req.mode == 0 || req.mode == zero_range {
            let cur = detached_fh_len(table, req.fh).unwrap_or(0);
            if end > cur {
                let _ = setattr_detached_fh(table, req.fh, Some(end), None, None, None, None);
            }
        }
        return Ok(Vec::new());
    }
    let target = get_fh_target_and_flags(table, req.fh)
        .map(|(t, _)| t)
        .or_else(|| get_target(table, nodeid))
        .ok_or(libc::ENOENT)?;
    let (branch, path) = require_writable_ref(&target)?;
    vol_check_write_open(vol, &branch, &path).map_err(|e| error_to_errno(&e))?;
    reject_symlink_for_file_op(vol, &branch, &path, libc::ENODEV)?;
    if req.mode == punch_hole || req.mode == zero_range || req.mode == zero_keep {
        vol_punch_hole(vol, &branch, &path, req.offset, req.length, None)
            .map_err(|e| error_to_errno(&e))?;
    }
    if req.mode == 0 || req.mode == zero_range {
        let st = vol_stat(vol, &branch, &path).map_err(|e| error_to_errno(&e))?;
        if end > st.size {
            vol_truncate(vol, &branch, &path, end, None).map_err(|e| error_to_errno(&e))?;
        }
    }
    Ok(Vec::new())
}


#[cfg(test)]
mod r14_dispatch_tests {
    use super::*;
    use crate::inode_map::{alloc_fh, intern_target, new_inode_table, MountMode, NodeTarget};
    use rafs_engine::{create_volume_image, open_volume_handle, vol_mkdir, vol_write_file};

    fn setup_vol(name: &str) -> (std::path::PathBuf, VolumeHandle, InodeTable) {
        let p = std::env::temp_dir().join(format!("rafs_r14_fuse_{name}_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&p);
        create_volume_image(&p, Some(32 * 1024 * 1024), true).unwrap();
        let (vol, _) = open_volume_handle(&p).unwrap();
        let table = new_inode_table(MountMode::SingleBranch("main".into()));
        (p, vol, table)
    }

    #[test]
    fn r14_bug01_copy_file_range_rejects_o_append_readonly_and_bad_offsets() {
        let (p, vol, table) = setup_vol("bug01");
        vol_write_file(&vol, "main", "/src.bin", 0, b"hello world", true, None).unwrap();
        vol_write_file(&vol, "main", "/dst.bin", 0, b"00000", true, None).unwrap();
        let src_t = NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/src.bin".into() };
        let dst_t = NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/dst.bin".into() };
        let src_ino = intern_target(&table, src_t.clone());
        let dst_ino = intern_target(&table, dst_t.clone());
        let fh_in = alloc_fh(&table, src_ino, src_t.clone(), libc::O_RDONLY as u32);
        let fh_out_append = alloc_fh(&table, dst_ino, dst_t.clone(), (libc::O_WRONLY | libc::O_APPEND) as u32);
        let fh_out_ro = alloc_fh(&table, dst_ino, dst_t.clone(), libc::O_RDONLY as u32);
        let fh_out_rw = alloc_fh(&table, dst_ino, dst_t, libc::O_RDWR as u32);

        let mk = |fh_in, off_in, fh_out, off_out, len| {
            struct_to_bytes(&FuseCopyFileRangeIn { fh_in, off_in, nodeid_out: dst_ino, fh_out, off_out, len, flags: 0 })
        };
        assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, 0, fh_out_append, 0, 5)), Err(libc::EBADF));
        assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, 0, fh_out_append, 0, 0)), Err(libc::EBADF));
        assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, 0, fh_out_ro, 0, 5)), Err(libc::EBADF));
        assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, u64::MAX, fh_out_rw, 0, 5)), Err(libc::EINVAL));
        assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, 0, fh_out_rw, i64::MAX as u64, 5)), Err(libc::EFBIG));
        assert!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_in, 0, fh_out_rw, 0, 5)).is_ok());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn r14_bug02_empty_xattr_rejected_and_rmdir_works_under_open_gate() {
        let (p, vol, table) = setup_vol("bug02");
        vol_write_file(&vol, "main", "/f.txt", 0, b"abc", true, None).unwrap();
        vol_mkdir(&vol, "main", "/d", 0o755, false, None).unwrap();
        let f_t = NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/f.txt".into() };
        let f_ino = intern_target(&table, f_t);
        let mut set_body = struct_to_bytes(&FuseSetxattrIn { size: 3, flags: 0 });
        set_body.push(0); // empty key ""
        set_body.extend_from_slice(b"val");
        assert_eq!(handle_setxattr(&vol, &table, f_ino, &set_body), Err(libc::EINVAL));
        assert_eq!(handle_removexattr(&vol, &table, f_ino, b"\x00"), Err(libc::EINVAL));
        let root_t = NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() };
        let root_ino = intern_target(&table, root_t);
        assert!(handle_rmdir(&vol, &table, root_ino, b"d\x00").is_ok());
        let _ = std::fs::remove_file(&p);
    }
}
