use rafs_core::{GuardRule, GuardScope, HealthState};
use rafs_engine::{
    add_guardrail, create_volume_handle, run_fsck_image, vol_mkdir, vol_snapshot, vol_write_file,
    SnapshotCreateOpts, VolumeInner,
};
use rafs_fuse::abi::{
    FuseCopyFileRangeIn, FuseCreateIn, FuseFallocateIn, FuseOpenIn, FuseOpenOut, FuseSetattrIn,
    FuseSetxattrIn, FuseWriteIn, FATTR_FH, FATTR_MODE, FATTR_SIZE, FOPEN_CACHE_DIR,
    FOPEN_KEEP_CACHE,
};
use rafs_fuse::abi_util::{read_struct, struct_to_bytes};
use rafs_fuse::dispatch_read::{handle_open, handle_opendir};
use rafs_fuse::dispatch_write::{
    handle_copy_file_range, handle_create, handle_fallocate, handle_removexattr, handle_setattr,
    handle_setxattr, handle_unlink, handle_write,
};
use rafs_fuse::inode_map::{
    alloc_detached_reopen_fh, get_detached_node_attr, intern_target, new_inode_table,
    punch_hole_detached_fh, write_detached_fh, MountMode, NodeTarget, INO_MAIN_ROOT,
};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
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

fn zero_setattr(valid: u32, fh: u64, size: u64, mode: u32) -> FuseSetattrIn {
    FuseSetattrIn {
        valid,
        padding: 0,
        fh,
        size,
        lock_owner: 0,
        atime: 0,
        mtime: 0,
        ctime: 0,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode,
        unused4: 0,
        uid: 0,
        gid: 0,
        unused5: 0,
    }
}

#[test]
fn r13_bug01_02_03_unit_handlers() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r13_fuse_unit.rafs");
    let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/det.bin", 0, &[0x41u8; 8192], true, None).unwrap();
    vol_write_file(&vol, "main", "/src.bin", 0, b"source-bytes", true, None).unwrap();
    vol_snapshot(&vol, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let table = new_inode_table(MountMode::MultiBranch);

    // R13-BUG-02A: opendir on writable branch MUST NOT set FOPEN_CACHE_DIR|FOPEN_KEEP_CACHE,
    // whereas immutable snapshot directory MAY set FOPEN_CACHE_DIR|FOPEN_KEEP_CACHE.
    let main_od: FuseOpenOut = read_struct(&handle_opendir(&vol, &table, INO_MAIN_ROOT).unwrap()).unwrap();
    assert_eq!(main_od.open_flags & (FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE), 0);
    let snap_dir_ino = intern_target(
        &table,
        NodeTarget::RefPath {
            ref_name: "s1".into(),
            is_snapshot: true,
            path: "/".into(),
        },
    );
    let snap_od: FuseOpenOut = read_struct(&handle_opendir(&vol, &table, snap_dir_ino).unwrap()).unwrap();
    assert_eq!(
        snap_od.open_flags & (FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE),
        FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE
    );

    // R13-BUG-02B: handle_create on existing guardrailed directory MUST return EISDIR (not EROFS)
    let create_req = FuseCreateIn {
        flags: (libc::O_CREAT | libc::O_RDWR) as u32,
        mode: 0o100644,
        umask: 0,
        open_flags: 0,
    };
    let mut create_body = struct_to_bytes(&create_req);
    create_body.extend_from_slice(b"eval\0");
    assert_eq!(
        handle_create(&vol, &table, INO_MAIN_ROOT, 0, 0, &create_body).unwrap_err(),
        libc::EISDIR
    );

    // Open /det.bin and /src.bin, then unlink /det.bin so it becomes detached
    let det_ino = intern_target(
        &table,
        NodeTarget::RefPath {
            ref_name: "main".into(),
            is_snapshot: false,
            path: "/det.bin".into(),
        },
    );
    let src_ino = intern_target(
        &table,
        NodeTarget::RefPath {
            ref_name: "main".into(),
            is_snapshot: false,
            path: "/src.bin".into(),
        },
    );
    let open_rw = FuseOpenIn {
        flags: libc::O_RDWR as u32,
        open_flags: 0,
    };
    let det_open: FuseOpenOut =
        read_struct(&handle_open(&vol, &table, det_ino, &struct_to_bytes(&open_rw)).unwrap())
            .unwrap();
    let src_open: FuseOpenOut =
        read_struct(&handle_open(&vol, &table, src_ino, &struct_to_bytes(&open_rw)).unwrap())
            .unwrap();
    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"det.bin\0").unwrap();

    // R13-BUG-03A: detached write, punch_hole, and O_TRUNC reopen MUST advance mtime_ms
    let m0 = get_detached_node_attr(&table, det_ino).unwrap().mtime_ms;
    thread::sleep(Duration::from_millis(15));
    assert_eq!(write_detached_fh(&table, det_open.fh, 0, b"xyz", false), Some(3));
    let m1 = get_detached_node_attr(&table, det_ino).unwrap().mtime_ms;
    assert!(m1 > m0, "detached write must advance mtime_ms ({m1} vs {m0})");

    thread::sleep(Duration::from_millis(15));
    assert!(punch_hole_detached_fh(&table, det_open.fh, 0, 4096));
    let m2 = get_detached_node_attr(&table, det_ino).unwrap().mtime_ms;
    assert!(m2 > m1, "detached punch_hole must advance mtime_ms ({m2} vs {m1})");

    thread::sleep(Duration::from_millis(15));
    let _reopen_fh = alloc_detached_reopen_fh(&table, det_ino, libc::O_RDWR as u32, true).unwrap();
    let m3 = get_detached_node_attr(&table, det_ino).unwrap().mtime_ms;
    assert!(m3 > m2, "detached O_TRUNC reopen must advance mtime_ms ({m3} vs {m2})");

    // R13-BUG-03B: fallocate negative offset or negative length MUST return EINVAL
    let neg_off = FuseFallocateIn {
        fh: src_open.fh,
        offset: (-1i64) as u64,
        length: 64,
        mode: 0,
        padding: 0,
    };
    assert_eq!(
        handle_fallocate(&vol, &table, src_ino, &struct_to_bytes(&neg_off)).unwrap_err(),
        libc::EINVAL
    );
    let neg_len = FuseFallocateIn {
        fh: src_open.fh,
        offset: 0,
        length: (-16i64) as u64,
        mode: 0,
        padding: 0,
    };
    assert_eq!(
        handle_fallocate(&vol, &table, src_ino, &struct_to_bytes(&neg_len)).unwrap_err(),
        libc::EINVAL
    );

    // Set an xattr on detached node BEFORE entering degraded_ro so removexattr can be tested
    let sx_hdr = FuseSetxattrIn { size: 3, flags: 0 };
    let mut sx_body = struct_to_bytes(&sx_hdr);
    sx_body.extend_from_slice(b"user.k\0val");
    handle_setxattr(&vol, &table, det_ino, &sx_body).unwrap();

    // Latch degraded_ro -> R13-BUG-01: ALL 6 detached mutating handlers MUST return EROFS!
    {
        let mut g = vol.write();
        g.store.superblock.degraded_ro = true;
        g.state.health = HealthState::DegradedReadOnly {
            reason: "injected test corruption".into(),
            detected_at_ms: 1,
        };
    }

    let wr_req = FuseWriteIn {
        fh: det_open.fh,
        offset: 0,
        size: 4,
        write_flags: 0,
        lock_owner: 0,
        flags: 0,
        padding: 0,
    };
    let mut wr_body = struct_to_bytes(&wr_req);
    wr_body.extend_from_slice(b"boom");
    assert_eq!(
        handle_write(&vol, &table, det_ino, &wr_body).unwrap_err(),
        libc::EROFS
    );

    let sa_fh = zero_setattr(FATTR_FH | FATTR_SIZE, det_open.fh, 12, 0);
    assert_eq!(
        handle_setattr(&vol, &table, det_ino, &struct_to_bytes(&sa_fh)).unwrap_err(),
        libc::EROFS
    );
    let sa_node = zero_setattr(FATTR_MODE, 0, 0, 0o600);
    assert_eq!(
        handle_setattr(&vol, &table, det_ino, &struct_to_bytes(&sa_node)).unwrap_err(),
        libc::EROFS
    );

    let mut sx_body2 = struct_to_bytes(&FuseSetxattrIn { size: 2, flags: 0 });
    sx_body2.extend_from_slice(b"user.k2\0v2");
    assert_eq!(
        handle_setxattr(&vol, &table, det_ino, &sx_body2).unwrap_err(),
        libc::EROFS
    );
    assert_eq!(
        handle_removexattr(&vol, &table, det_ino, b"user.k\0").unwrap_err(),
        libc::EROFS
    );

    let cfr = FuseCopyFileRangeIn {
        fh_in: src_open.fh,
        off_in: 0,
        nodeid_out: det_ino,
        fh_out: det_open.fh,
        off_out: 0,
        len: 6,
        flags: 0,
    };
    assert_eq!(
        handle_copy_file_range(&vol, &table, src_ino, &struct_to_bytes(&cfr)).unwrap_err(),
        libc::EROFS
    );

    let fa_det = FuseFallocateIn {
        fh: det_open.fh,
        offset: 0,
        length: 4096,
        mode: 0,
        padding: 0,
    };
    assert_eq!(
        handle_fallocate(&vol, &table, det_ino, &struct_to_bytes(&fa_det)).unwrap_err(),
        libc::EROFS
    );
}

#[test]
fn r13_bug01_02_03_live_fuse_mount() {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping live FUSE R13 test: /dev/fuse unavailable");
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("r13_live.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, Some(16 * 1024 * 1024), true).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "ro-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let handle = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch)
        .expect("mount live FUSE3");
    let main_dir = mnt.join("main");
    wait_ready(&main_dir);

    // 1. Live R13-BUG-02A: readdir on writable branch immediately reflects newly created/unlinked files
    let f1 = main_dir.join("dyn_a.txt");
    fs::write(&f1, b"a").unwrap();
    let entries1: Vec<String> = fs::read_dir(&main_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries1.contains(&"dyn_a.txt".to_string()));
    fs::remove_file(&f1).unwrap();
    let entries2: Vec<String> = fs::read_dir(&main_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!entries2.contains(&"dyn_a.txt".to_string()));

    // 2. Live R13-BUG-02B: O_CREAT|O_RDWR on guardrailed directory returns EISDIR
    let eval_c = cpath(&main_dir.join("eval"));
    let fd_err = unsafe { libc::open(eval_c.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o644) };
    assert_eq!(fd_err, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EISDIR));

    // 3. Live R13-BUG-03A + R13-BUG-01: open, unlink (detached), write advances mtime, then degraded_ro -> EROFS
    let det_path = main_dir.join("unlinked_live.bin");
    fs::write(&det_path, &[0x33u8; 8192]).unwrap();
    let det_c = cpath(&det_path);
    let fd = unsafe { libc::open(det_c.as_ptr(), libc::O_RDWR) };
    assert!(fd >= 0);
    fs::remove_file(&det_path).unwrap();

    let mut st0: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut st0) }, 0);
    thread::sleep(Duration::from_millis(1100));
    let n = unsafe { libc::pwrite(fd, b"hello".as_ptr() as *const _, 5, 0) };
    assert_eq!(n, 5);
    let mut st1: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut st1) }, 0);
    assert!(
        (st1.st_mtime, st1.st_mtime_nsec) > (st0.st_mtime, st0.st_mtime_nsec),
        "live detached pwrite must advance mtime"
    );

    // Live R13-BUG-03B: negative fallocate returns EINVAL
    assert_eq!(unsafe { libc::fallocate(fd, 0, -1, 4096) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));

    // Latch degraded_ro on live mount -> detached ftruncate & fallocate return EROFS
    {
        let mut g = vol.write();
        g.store.superblock.degraded_ro = true;
        g.state.health = HealthState::DegradedReadOnly {
            reason: "live degraded ro test".into(),
            detected_at_ms: 1,
        };
    }
    assert_eq!(unsafe { libc::ftruncate(fd, 16) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
    assert_eq!(unsafe { libc::fallocate(fd, 0, 0, 16384) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
    assert!(fs::metadata(&main_dir).unwrap().is_dir());
    unsafe { libc::close(fd) };

    // Restore clean health before unmount so stop_fuse_mount closes cleanly
    {
        let mut g = vol.write();
        g.store.superblock.degraded_ro = false;
        g.state.health = HealthState::Healthy;
    }
    stop_fuse_mount(handle).unwrap();
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}
