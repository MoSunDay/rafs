use crate::abi::{
    FuseInHeader, FuseOutHeader, FUSE_ACCESS, FUSE_BATCH_FORGET, FUSE_COPY_FILE_RANGE, FUSE_CREATE,
    FUSE_DESTROY, FUSE_FALLOCATE, FUSE_FLUSH, FUSE_FORGET, FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETATTR, FUSE_GETXATTR,
    FUSE_INIT, FUSE_LINK, FUSE_LISTXATTR, FUSE_LOOKUP, FUSE_MKDIR, FUSE_MKNOD, FUSE_OPEN,
    FUSE_OPENDIR, FUSE_READ, FUSE_READDIR, FUSE_READDIRPLUS, FUSE_READLINK, FUSE_RELEASE, FUSE_RELEASEDIR,
    FUSE_REMOVEXATTR, FUSE_RENAME, FUSE_RENAME2, FUSE_RMDIR, FUSE_SETATTR, FUSE_SETXATTR,
    FUSE_STATFS, FUSE_SYMLINK, FUSE_SYNCFS, FUSE_UNLINK, FUSE_WRITE,
};
use crate::abi_util::*;
use crate::dispatch_read::{
    handle_access, handle_fsync, handle_getattr, handle_getxattr, handle_init, handle_listxattr, handle_lookup,
    handle_open, handle_opendir, handle_read, handle_readdir, handle_readdirplus, handle_readlink, handle_release,
    handle_statfs, handle_syncfs, ok_empty, FuseReply,
};
use crate::dispatch_write::{
    handle_copy_file_range, handle_create, handle_fallocate, handle_link, handle_mkdir, handle_mknod,
    handle_removexattr, handle_rename, handle_rmdir, handle_setattr, handle_setxattr,
    handle_symlink, handle_unlink, handle_write,
};
use crate::inode_map::{new_inode_table, InodeTable, MountMode};
use crate::mount::{mount_fuse_dev, unmount_fuse};
use rafs_core::RafsResult;
use rafs_engine::{vol_fsync_durable, VolumeHandle};
use std::mem::size_of;
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub struct RunningFuseMount {
    pub mountpoint: PathBuf,
    pub stop_flag: Arc<AtomicBool>,
    pub workers: Vec<JoinHandle<()>>,
    pub vol: VolumeHandle,
}

fn fuse_worker_count() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 32)
}

fn write_fuse_reply(fd: i32, unique: u64, reply: FuseReply) {
    const HDR_SZ: usize = size_of::<FuseOutHeader>();
    const STACK_CAP: usize = HDR_SZ + 4096;
    match reply {
        Ok(payload) => {
            let total = HDR_SZ + payload.len();
            let hdr = FuseOutHeader { len: total as u32, error: 0, unique };
            if total <= STACK_CAP {
                let mut stack = [0u8; STACK_CAP];
                stack[..HDR_SZ].copy_from_slice(&struct_to_bytes(&hdr));
                stack[HDR_SZ..total].copy_from_slice(&payload);
                unsafe {
                    let _ = libc::write(fd, stack.as_ptr() as *const libc::c_void, total);
                }
            } else {
                let hdr_bytes = struct_to_bytes(&hdr);
                let iov = [
                    libc::iovec {
                        iov_base: hdr_bytes.as_ptr() as *mut libc::c_void,
                        iov_len: hdr_bytes.len(),
                    },
                    libc::iovec {
                        iov_base: payload.as_ptr() as *mut libc::c_void,
                        iov_len: payload.len(),
                    },
                ];
                unsafe {
                    let _ = libc::writev(fd, iov.as_ptr(), 2);
                }
            }
        }
        Err(errno) => {
            let hdr = FuseOutHeader { len: HDR_SZ as u32, error: -errno.abs(), unique };
            let bytes = struct_to_bytes(&hdr);
            unsafe {
                let _ = libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
            }
        }
    }
}

fn dispatch_request(
    vol: &VolumeHandle,
    table: &InodeTable,
    hdr: &FuseInHeader,
    body: &[u8],
) -> Option<FuseReply> {
    match hdr.opcode {
        FUSE_INIT => Some(handle_init(vol, table, body)),
        FUSE_FORGET | FUSE_BATCH_FORGET => None,
        FUSE_LOOKUP => Some(handle_lookup(vol, table, hdr.nodeid, body)),
        FUSE_GETATTR => Some(handle_getattr(vol, table, hdr.nodeid)),
        FUSE_SETATTR => Some(handle_setattr(vol, table, hdr.nodeid, body)),
        FUSE_READLINK => Some(handle_readlink(vol, table, hdr.nodeid)),
        FUSE_SYMLINK => Some(handle_symlink(vol, table, hdr.nodeid, hdr.uid, hdr.gid, body)),
        FUSE_MKNOD => Some(handle_mknod(vol, table, hdr.nodeid, hdr.uid, hdr.gid, body)),
        FUSE_MKDIR => Some(handle_mkdir(vol, table, hdr.nodeid, hdr.uid, hdr.gid, body)),
        FUSE_UNLINK => Some(handle_unlink(vol, table, hdr.nodeid, body)),
        FUSE_RMDIR => Some(handle_rmdir(vol, table, hdr.nodeid, body)),
        FUSE_RENAME => Some(handle_rename(vol, table, hdr.nodeid, body, false)),
        FUSE_RENAME2 => Some(handle_rename(vol, table, hdr.nodeid, body, true)),
        FUSE_LINK => Some(handle_link(vol, table, hdr.nodeid, body)),
        FUSE_OPEN => Some(handle_open(vol, table, hdr.nodeid, body)),
        FUSE_OPENDIR => Some(handle_opendir(vol, table, hdr.nodeid)),
        FUSE_CREATE => Some(handle_create(vol, table, hdr.nodeid, hdr.uid, hdr.gid, body)),
        FUSE_READ => Some(handle_read(vol, table, hdr.nodeid, body)),
        FUSE_READDIR => Some(handle_readdir(vol, table, hdr.nodeid, body)),
        FUSE_READDIRPLUS => Some(handle_readdirplus(vol, table, hdr.nodeid, body)),
        FUSE_WRITE => Some(handle_write(vol, table, hdr.nodeid, body)),
        FUSE_STATFS => Some(handle_statfs(vol)),
        FUSE_RELEASE | FUSE_RELEASEDIR => Some(handle_release(table, body)),
        FUSE_FLUSH => Some(Err(libc::ENOSYS)),
        FUSE_ACCESS => Some(handle_access(vol, table, hdr.nodeid, hdr.uid, hdr.gid, body)),
        FUSE_FALLOCATE => Some(handle_fallocate(vol, table, hdr.nodeid, body)),
        FUSE_DESTROY => {
            let _ = vol_fsync_durable(vol);
            Some(ok_empty())
        }
        FUSE_FSYNC | FUSE_FSYNCDIR => Some(handle_fsync(vol)),
        FUSE_SYNCFS => Some(handle_syncfs(vol)),
        FUSE_SETXATTR => Some(handle_setxattr(vol, table, hdr.nodeid, body)),
        FUSE_GETXATTR => Some(handle_getxattr(vol, table, hdr.nodeid, body)),
        FUSE_LISTXATTR => Some(handle_listxattr(vol, table, hdr.nodeid, body)),
        FUSE_REMOVEXATTR => Some(handle_removexattr(vol, table, hdr.nodeid, body)),
        FUSE_COPY_FILE_RANGE => Some(handle_copy_file_range(vol, table, hdr.nodeid, body)),
        _ => Some(Err(libc::ENOSYS)),
    }
}

pub fn serve_fuse_worker(
    fd: Arc<OwnedFd>,
    vol: VolumeHandle,
    table: InodeTable,
    stop: Arc<AtomicBool>,
) {
    let raw_fd = fd.as_raw_fd();
    let mut buf = vec![0u8; 1024 * 1024 + 4096];
    let hdr_sz = size_of::<FuseInHeader>();

    while !stop.load(Ordering::Relaxed) {
        let n = unsafe {
            libc::read(
                raw_fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) | Some(libc::EAGAIN) | Some(libc::ENOENT) => continue,
                Some(libc::ENODEV) => {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                _ => break,
            }
        }
        let n = n as usize;
        if n < hdr_sz {
            continue;
        }
        let Some(hdr) = read_struct::<FuseInHeader>(&buf[..hdr_sz]) else {
            continue;
        };
        let body = &buf[hdr_sz..n.min(hdr.len as usize)];
        let is_destroy = hdr.opcode == FUSE_DESTROY;
        if let Some(reply) = dispatch_request(&vol, &table, &hdr, body) {
            write_fuse_reply(raw_fd, hdr.unique, reply);
        }
        if is_destroy {
            stop.store(true, Ordering::SeqCst);
            break;
        }
    }
}

pub fn start_fuse_mount_background(
    vol: VolumeHandle,
    mountpoint: &Path,
    mode: MountMode,
) -> RafsResult<RunningFuseMount> {
    let fd = Arc::new(mount_fuse_dev(mountpoint)?);
    let table = new_inode_table(mode);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let n_workers = fuse_worker_count();
    let mut workers = Vec::with_capacity(n_workers);
    for _ in 0..n_workers {
        let fd_c = Arc::clone(&fd);
        let vol_c = Arc::clone(&vol);
        let tab_c = Arc::clone(&table);
        let stop_c = Arc::clone(&stop_flag);
        workers.push(thread::spawn(move || serve_fuse_worker(fd_c, vol_c, tab_c, stop_c)));
    }
    Ok(RunningFuseMount {
        mountpoint: mountpoint.to_path_buf(),
        stop_flag,
        workers,
        vol,
    })
}

pub fn stop_fuse_mount(mut handle: RunningFuseMount) -> RafsResult<()> {
    handle.stop_flag.store(true, Ordering::SeqCst);
    let res = unmount_fuse(&handle.mountpoint);
    for w in handle.workers.drain(..) {
        let _ = w.join();
    }
    let flush_res = vol_fsync_durable(&handle.vol);
    res?;
    flush_res
}

pub fn run_fuse_foreground(
    vol: VolumeHandle,
    mountpoint: &Path,
    mode: MountMode,
) -> RafsResult<()> {
    let fd = Arc::new(mount_fuse_dev(mountpoint)?);
    let table = new_inode_table(mode);
    let stop = Arc::new(AtomicBool::new(false));
    let n_workers = fuse_worker_count();
    let mut helpers = Vec::with_capacity(n_workers.saturating_sub(1));
    for _ in 1..n_workers {
        let fd_c = Arc::clone(&fd);
        let vol_c = Arc::clone(&vol);
        let tab_c = Arc::clone(&table);
        let stop_c = Arc::clone(&stop);
        helpers.push(thread::spawn(move || serve_fuse_worker(fd_c, vol_c, tab_c, stop_c)));
    }
    let vol_end = Arc::clone(&vol);
    serve_fuse_worker(fd, vol, table, stop);
    let _ = unmount_fuse(mountpoint);
    for h in helpers {
        let _ = h.join();
    }
    vol_fsync_durable(&vol_end)?;
    Ok(())
}
