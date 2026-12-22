use rafs_engine::{
    create_volume_handle, run_fsck_image, set_durable_writes, vol_hardlink, vol_snapshot,
    vol_write_file, SnapshotCreateOpts,
};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount, MountMode};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn wait_for_mount(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if path.join("branches").is_dir() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount did not become ready at {}", path.display());
}

#[test]
fn live_linux_fuse_r8_hardlink_unified_inode_writeback_unlink_punch_hole_and_statfs() {
    if !Path::new("/dev/fuse").exists() {
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_fuse.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    // Pre-create a hardlink pair BEFORE mounting to also test never-looked-up sibling survival!
    let vol = create_volume_handle(&img, None, true).unwrap();
    set_durable_writes(&vol, false); // --fast-fuse (writeback cache active!)
    vol_write_file(&vol, "main", "/pre_a.txt", 0, b"PRE_INIT", true, None).unwrap();
    vol_hardlink(&vol, "main", "/pre_a.txt", "/pre_b.txt", None).unwrap();
    vol_snapshot(&vol, "main", "snap0", SnapshotCreateOpts::default()).unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    wait_for_mount(&mnt);

    let br = mnt.join("branches/main");

    // 1. R8-BUG-01: Live os.link -> identical st_ino, coherent --fast-fuse Writeback Cache,
    //    AND unlink(a) while fd_a is open and b survives keeps fd_a bound to b (no detachment)!
    let a = br.join("a.txt");
    let b = br.join("b.txt");
    fs::write(&a, b"hello-v1").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let ma = fs::metadata(&a).unwrap();
    let mb = fs::metadata(&b).unwrap();
    assert_eq!(ma.ino(), mb.ino(), "hardlinks must share identical st_ino");
    assert_eq!(ma.nlink(), 2);
    assert_eq!(mb.nlink(), 2);

    // Write via open fd_a under writeback cache WITHOUT closing fd_a -> read b must see it immediately!
    let mut fda = OpenOptions::new().read(true).write(true).open(&a).unwrap();
    fda.seek(SeekFrom::Start(0)).unwrap();
    fda.write_all(b"WRITEBACK!").unwrap();
    let b_during_open = fs::read(&b).unwrap();
    assert_eq!(b_during_open, b"WRITEBACK!", "hardlink writeback cache must be unified");

    // Unlink a while fda is open & b survives -> writes to fda MUST reach b!
    fs::remove_file(&a).unwrap();
    fda.seek(SeekFrom::Start(0)).unwrap();
    fda.write_all(b"AFTER_UNLK").unwrap();
    drop(fda);
    assert_eq!(fs::read(&b).unwrap(), b"AFTER_UNLK");
    assert_eq!(fs::metadata(&b).unwrap().nlink(), 1);

    // Pre-existing hardlink pair: open pre_a (never having looked up pre_b yet), unlink pre_a, write via fd -> pre_b sees it!
    let pre_a = br.join("pre_a.txt");
    let pre_b = br.join("pre_b.txt");
    let mut fpre = OpenOptions::new().read(true).write(true).open(&pre_a).unwrap();
    fs::remove_file(&pre_a).unwrap();
    fpre.seek(SeekFrom::Start(0)).unwrap();
    fpre.write_all(b"SURVIVED").unwrap();
    drop(fpre);
    assert_eq!(fs::read(&pre_b).unwrap(), b"SURVIVED");
    assert_eq!(fs::metadata(&pre_b).unwrap().nlink(), 1);

    // Snapshot hardlinks must also share identical st_ino!
    let snap_a = fs::metadata(mnt.join("snapshots/snap0/pre_a.txt")).unwrap();
    let snap_b = fs::metadata(mnt.join("snapshots/snap0/pre_b.txt")).unwrap();
    assert_eq!(snap_a.ino(), snap_b.ino(), "snapshot hardlinks must share st_ino");

    // 2. R8-BUG-05: FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE on regular file, hardlink, and detached fd!
    let ph = br.join("punch.bin");
    let ph_link = br.join("punch_hl.bin");
    let mut initial = vec![b'X'; 16384];
    for (i, b) in initial.iter_mut().enumerate() {
        *b = b'A' + (i % 26) as u8;
    }
    fs::write(&ph, &initial).unwrap();
    fs::hard_link(&ph, &ph_link).unwrap();
    let fph = OpenOptions::new().read(true).write(true).open(&ph).unwrap();
    let rc = unsafe {
        libc::fallocate(
            fph.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            2048,
            8192, // partial block 0 [2048..4096], full block 1 [4096..8192], partial block 2 [8192..10240]
        )
    };
    assert_eq!(rc, 0, "fallocate PUNCH_HOLE|KEEP_SIZE failed: {}", std::io::Error::last_os_error());
    drop(fph);
    let after_ph = fs::read(&ph).unwrap();
    let after_hl = fs::read(&ph_link).unwrap();
    assert_eq!(after_ph.len(), 16384, "PUNCH_HOLE must preserve file size");
    assert_eq!(after_ph, after_hl, "PUNCH_HOLE must stay coherent across hardlinks");
    assert_eq!(&after_ph[..2048], &initial[..2048]);
    assert!(after_ph[2048..10240].iter().all(|&x| x == 0), "punched region must read zeros");
    assert_eq!(&after_ph[10240..], &initial[10240..]);

    // Detached fd fallocate extend + punch_hole (uses O(1) detached_fh_len, no full-file copy)
    let det = br.join("det.bin");
    fs::write(&det, b"ABCDEFGH").unwrap();
    let mut fdet = OpenOptions::new().read(true).write(true).open(&det).unwrap();
    fs::remove_file(&det).unwrap();
    let rc1 = unsafe { libc::fallocate(fdet.as_raw_fd(), 0, 0, 16) };
    assert_eq!(rc1, 0);
    let rc2 = unsafe {
        libc::fallocate(fdet.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, 2, 4)
    };
    assert_eq!(rc2, 0);
    let mut det_buf = Vec::new();
    fdet.seek(SeekFrom::Start(0)).unwrap();
    fdet.read_to_end(&mut det_buf).unwrap();
    assert_eq!(&det_buf[..8], b"AB\0\0\0\0GH");
    assert_eq!(&det_buf[8..16], &[0u8; 8]);
    drop(fdet);

    // 3. R8-BUG-07: statvfs reflects real live_extent_bytes in 4 KiB blocks (and updates after writing 256 KiB)!
    let c_br = CString::new(br.as_os_str().as_bytes()).unwrap();
    let mut sv1: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c_br.as_ptr(), &mut sv1) }, 0);
    let big_file = br.join("statfs_256k.bin");
    let mut unique_256k = vec![0u8; 64 * 4096];
    for blk in 0..64u32 { unique_256k[(blk as usize) * 4096..(blk as usize) * 4096 + 4].copy_from_slice(&blk.to_le_bytes()); }
    fs::write(&big_file, &unique_256k).unwrap();
    let mut sv2: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c_br.as_ptr(), &mut sv2) }, 0);
    let used1 = sv1.f_blocks - sv1.f_bfree;
    let used2 = sv2.f_blocks - sv2.f_bfree;
    assert!(used2 >= used1 + 64, "statvfs used blocks should increase by >=64 after writing 256 KiB (used1={used1}, used2={used2})");

    // 4. R8-BUG-06: handle_access non-root POSIX check verified directly via dispatcher + root EROFS/X_OK live!
    let c_snap = CString::new(mnt.join("snapshots/snap0/pre_a.txt").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::access(c_snap.as_ptr(), libc::W_OK) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
    assert_eq!(unsafe { libc::access(c_snap.as_ptr(), libc::X_OK) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));

    stop_fuse_mount(running).unwrap();
    drop(vol);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after R8 FUSE test: {fsck:?}");
}

#[test]
fn r8_bug06_handle_access_enforces_non_root_posix_mode_bits() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_access.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/secret.txt", 0, b"topsecret", true, None).unwrap();
    rafs_engine::vol_set_attrs(&vol, "main", "/secret.txt", Some(0o640), Some(1000), Some(2000), None, None).unwrap();

    let table = rafs_fuse::inode_map::new_inode_table(MountMode::MultiBranch);
    let st = rafs_engine::vol_stat(&vol, "main", "/secret.txt").unwrap();
    let ino = rafs_fuse::inode_map::intern_ref_target(
        &table,
        rafs_fuse::inode_map::NodeTarget::RefPath {
            ref_name: "main".into(),
            is_snapshot: false,
            path: "/secret.txt".into(),
        },
        true,
        st.inode_id,
    );
    let mk_acc = |mask: u32| rafs_fuse::abi_util::struct_to_bytes(&rafs_fuse::abi::FuseAccessIn { mask, padding: 0 });

    // Owner (uid=1000): R_OK & W_OK allowed, X_OK denied
    assert!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1000, 9999, &mk_acc(libc::R_OK as u32)).is_ok());
    assert!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1000, 9999, &mk_acc(libc::W_OK as u32)).is_ok());
    assert_eq!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1000, 9999, &mk_acc(libc::X_OK as u32)), Err(libc::EACCES));
    // Group (gid=2000): R_OK allowed, W_OK denied
    assert!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1001, 2000, &mk_acc(libc::R_OK as u32)).is_ok());
    assert_eq!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1001, 2000, &mk_acc(libc::W_OK as u32)), Err(libc::EACCES));
    // Other (uid=1001, gid=2001): R_OK & W_OK denied
    assert_eq!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1001, 2001, &mk_acc(libc::R_OK as u32)), Err(libc::EACCES));
    assert_eq!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 1001, 2001, &mk_acc(libc::W_OK as u32)), Err(libc::EACCES));
    // Root (uid=0): R_OK & W_OK allowed via CAP_DAC_OVERRIDE, X_OK still denied on non-exec file
    assert!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 0, 0, &mk_acc(libc::R_OK as u32)).is_ok());
    assert!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 0, 0, &mk_acc(libc::W_OK as u32)).is_ok());
    assert_eq!(rafs_fuse::dispatch_read::handle_access(&vol, &table, ino, 0, 0, &mk_acc(libc::X_OK as u32)), Err(libc::EACCES));
}
