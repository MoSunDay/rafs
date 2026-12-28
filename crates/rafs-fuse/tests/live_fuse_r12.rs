use rafs_engine::{
    create_volume_handle, run_fsck_image, vol_fork_branch, vol_snapshot, vol_write_file,
    BranchForkOpts, SnapshotCreateOpts,
};
use rafs_fuse::abi::{
    FuseAccessIn, FuseCreateIn, FuseEntryOut, FuseOpenIn, FuseOpenOut, FOPEN_KEEP_CACHE,
    FOPEN_NOFLUSH,
};
use rafs_fuse::abi_util::{read_struct, struct_to_bytes};
use rafs_fuse::dispatch_read::{handle_access, handle_open, handle_read};
use rafs_fuse::dispatch_write::{handle_create, handle_unlink, handle_write};
use rafs_fuse::inode_map::{
    intern_target, new_inode_table, resolve_parent_ino, MountMode, NodeTarget, INO_BRANCHES_DIR,
    INO_MAIN_ROOT, INO_ROOT, INO_SNAPSHOTS_DIR,
};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs;
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn wait_ready(path: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount not ready at {}", path.display());
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

#[test]
fn r12_bug01_02_03_unit_create_trunc_detached_reopen_access_and_parent_ino() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r12_unit.rafs");
    let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
    vol_write_file(&vol, "main", "/cached.txt", 0, b"old-stale-payload-1234567890", true, None)
        .unwrap();

    let table = new_inode_table(MountMode::MultiBranch);

    // R12-BUG-03A: resolve_parent_ino returns INO_ROOT for /main, INO_BRANCHES_DIR for other branches, INO_SNAPSHOTS_DIR for snapshots
    let main_root = NodeTarget::RefPath {
        ref_name: "main".into(),
        is_snapshot: false,
        path: "/".into(),
    };
    assert_eq!(resolve_parent_ino(&table, &main_root), INO_ROOT);
    let ag_root = NodeTarget::RefPath {
        ref_name: "ag1".into(),
        is_snapshot: false,
        path: "/".into(),
    };
    assert_eq!(resolve_parent_ino(&table, &ag_root), INO_BRANCHES_DIR);
    let snap_root = NodeTarget::RefPath {
        ref_name: "s1".into(),
        is_snapshot: true,
        path: "/".into(),
    };
    assert_eq!(resolve_parent_ino(&table, &snap_root), INO_SNAPSHOTS_DIR);

    // R12-BUG-01: handle_create with O_CREAT | O_TRUNC on existing file MUST NOT set FOPEN_KEEP_CACHE
    let req = FuseCreateIn {
        flags: (libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC) as u32,
        mode: 0o100644,
        umask: 0,
        open_flags: 0,
    };
    let mut body = struct_to_bytes(&req);
    body.extend_from_slice(b"cached.txt\0");
    let reply = handle_create(&vol, &table, INO_MAIN_ROOT, 0, 0, &body).unwrap();
    let entry: FuseEntryOut = read_struct(&reply).unwrap();
    let open_out: FuseOpenOut = read_struct(&reply[size_of::<FuseEntryOut>()..]).unwrap();
    assert_eq!(open_out.open_flags & FOPEN_KEEP_CACHE, 0, "O_TRUNC must clear FOPEN_KEEP_CACHE");

    // Non-truncating O_RDONLY create on existing file gets KEEP_CACHE | NOFLUSH
    let ro_req = FuseCreateIn {
        flags: (libc::O_CREAT | libc::O_RDONLY) as u32,
        mode: 0o100644,
        umask: 0,
        open_flags: 0,
    };
    let mut ro_body = struct_to_bytes(&ro_req);
    ro_body.extend_from_slice(b"cached.txt\0");
    let ro_reply = handle_create(&vol, &table, INO_MAIN_ROOT, 0, 0, &ro_body).unwrap();
    let ro_open: FuseOpenOut = read_struct(&ro_reply[size_of::<FuseEntryOut>()..]).unwrap();
    assert_eq!(ro_open.open_flags, FOPEN_KEEP_CACHE | FOPEN_NOFLUSH);

    // R12-BUG-03B: handle_access rejects invalid mode bits with EINVAL
    let bad_acc = struct_to_bytes(&FuseAccessIn { mask: 0x100, padding: 0 });
    assert_eq!(handle_access(&vol, &table, entry.nodeid, 0, 0, &bad_acc), Err(libc::EINVAL));

    // R12-BUG-02: unlink open file -> detach -> reopen detached nodeid via handle_open (as /proc/self/fd/N does)
    let mut wr_body = struct_to_bytes(&rafs_fuse::abi::FuseWriteIn {
        fh: open_out.fh,
        offset: 0,
        size: 9,
        write_flags: 0,
        lock_owner: 0,
        flags: 0,
        padding: 0,
    });
    wr_body.extend_from_slice(b"live-data");
    handle_write(&vol, &table, entry.nodeid, &wr_body).unwrap();

    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"cached.txt\0").unwrap();

    // Reopen detached inode read-only -> succeeds and reads exact detached data
    let reopen_in = struct_to_bytes(&FuseOpenIn { flags: libc::O_RDONLY as u32, open_flags: 0 });
    let reopen_rep = handle_open(&vol, &table, entry.nodeid, &reopen_in).unwrap();
    let reopen_out: FuseOpenOut = read_struct(&reopen_rep).unwrap();
    let rd_in = struct_to_bytes(&rafs_fuse::abi::FuseReadIn {
        fh: reopen_out.fh,
        offset: 0,
        size: 64,
        read_flags: 0,
        lock_owner: 0,
        flags: 0,
        padding: 0,
    });
    assert_eq!(handle_read(&vol, &table, entry.nodeid, &rd_in).unwrap(), b"live-data");

    // Reopen detached inode with O_RDWR | O_TRUNC -> truncates detached state cleanly
    let trunc_in = struct_to_bytes(&FuseOpenIn {
        flags: (libc::O_RDWR | libc::O_TRUNC) as u32,
        open_flags: 0,
    });
    let trunc_rep = handle_open(&vol, &table, entry.nodeid, &trunc_in).unwrap();
    let trunc_out: FuseOpenOut = read_struct(&trunc_rep).unwrap();
    assert_eq!(trunc_out.open_flags & FOPEN_KEEP_CACHE, 0);
    assert_eq!(handle_read(&vol, &table, entry.nodeid, &rd_in).unwrap(), b"");

    // R12-BUG-03C: degraded_ro blocks W_OK on detached inode
    vol.write().store.superblock.degraded_ro = true;
    let w_acc = struct_to_bytes(&FuseAccessIn { mask: libc::W_OK as u32, padding: 0 });
    assert_eq!(handle_access(&vol, &table, entry.nodeid, 0, 0, &w_acc), Err(libc::EROFS));
    assert_eq!(
        handle_open(&vol, &table, entry.nodeid, &trunc_in),
        Err(libc::EROFS)
    );
    let _ = intern_target(&table, main_root);
}

#[test]
fn live_linux_fuse_r12_create_trunc_cache_proc_fd_reopen_and_parent_dotdot() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r12_live.rafs");
    let mnt = dir.path().join("mnt");

    let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
    vol_write_file(&vol, "main", "/hello.txt", 0, b"initial-long-cached-content-0123456789", true, None)
        .unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag1", BranchForkOpts::default()).unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    wait_ready(&mnt.join("main/hello.txt"));

    // 1. Prime kernel page cache on /main/hello.txt, then reopen with O_CREAT|O_TRUNC and write shorter text
    let p_hello = mnt.join("main/hello.txt");
    assert_eq!(fs::read(&p_hello).unwrap(), b"initial-long-cached-content-0123456789");
    let c_hello = cpath(&p_hello);
    let fd_tr = unsafe {
        libc::open(c_hello.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC, 0o644)
    };
    assert!(fd_tr >= 0, "open O_CREAT|O_TRUNC failed: {}", std::io::Error::last_os_error());
    let new_data = b"short!";
    let n = unsafe { libc::write(fd_tr, new_data.as_ptr() as *const libc::c_void, new_data.len()) };
    assert_eq!(n, new_data.len() as isize);
    unsafe { libc::close(fd_tr); }
    assert_eq!(fs::read(&p_hello).unwrap(), b"short!");

    // 2. Real Linux open -> unlink -> open("/proc/self/fd/<fd>", O_RDONLY / O_RDWR) -> read/write/trunc
    let p_det = mnt.join("branches/ag1/ghost.bin");
    let c_det = cpath(&p_det);
    let fd1 = unsafe { libc::open(c_det.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o644) };
    assert!(fd1 >= 0);
    let payload = b"detached-ghost-bytes";
    assert_eq!(
        unsafe { libc::write(fd1, payload.as_ptr() as *const libc::c_void, payload.len()) },
        payload.len() as isize
    );
    fs::remove_file(&p_det).unwrap();
    assert!(!p_det.exists());

    let proc_fd = CString::new(format!("/proc/self/fd/{fd1}")).unwrap();
    let fd2 = unsafe { libc::open(proc_fd.as_ptr(), libc::O_RDONLY) };
    assert!(fd2 >= 0, "reopening detached /proc/self/fd failed: {}", std::io::Error::last_os_error());
    let mut rbuf = vec![0u8; 64];
    let rn = unsafe { libc::pread(fd2, rbuf.as_mut_ptr() as *mut libc::c_void, rbuf.len(), 0) };
    assert_eq!(rn, payload.len() as isize);
    assert_eq!(&rbuf[..rn as usize], payload);

    // Write via fd1 and verify visible immediately through reopened fd2
    let extra = b"-plus";
    assert_eq!(
        unsafe { libc::pwrite(fd1, extra.as_ptr() as *const libc::c_void, extra.len(), payload.len() as i64) },
        extra.len() as isize
    );
    let rn2 = unsafe { libc::pread(fd2, rbuf.as_mut_ptr() as *mut libc::c_void, rbuf.len(), 0) };
    assert_eq!(&rbuf[..rn2 as usize], b"detached-ghost-bytes-plus");
    unsafe {
        libc::close(fd2);
        libc::close(fd1);
    }

    // 3. Verify /main/.. resolves to mount root (INO_ROOT) and /branches/ag1/.. resolves to /branches
    let root_ino = fs::metadata(&mnt).unwrap().ino();
    let main_parent_ino = fs::metadata(mnt.join("main/..")).unwrap().ino();
    assert_eq!(main_parent_ino, root_ino);
    let branches_ino = fs::metadata(mnt.join("branches")).unwrap().ino();
    let ag_parent_ino = fs::metadata(mnt.join("branches/ag1/..")).unwrap().ino();
    assert_eq!(ag_parent_ino, branches_ino);

    stop_fuse_mount(running).unwrap();
    drop(vol);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed: {fsck:?}");
}
