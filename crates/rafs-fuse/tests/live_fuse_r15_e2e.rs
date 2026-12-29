use rafs_core::{MergeStrategy, QuotaPolicy};
use rafs_engine::{
    create_snapshot, create_volume_image, fork_branch, inspect_branch, inspect_branch_fast,
    open_volume_handle, open_volume_image, open_volume_image_readonly, persist_full_checkpoint,
    read_file_all, rollback_branch_to_snapshot, run_fsck_image, set_branch_quota,
    try_fast_merge_branches, try_fast_write_file_v2, write_file_cow, BranchForkOpts,
    SnapshotCreateOpts,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn force_unmount(mp: &Path) {
    for _ in 0..8 {
        if Command::new("fusermount3")
            .args(["-u", mp.to_str().unwrap()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = Command::new("fusermount3").args(["-uz", mp.to_str().unwrap()]).status();
}

fn assert_not_mounted(mp: &Path) {
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let needle = mp.to_str().unwrap();
    assert!(!mounts.contains(needle), "lingering FUSE mount detected: {needle}");
}

fn wait_ready(probe: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if probe.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount not ready: {}", probe.display());
}

fn with_live_mount<F>(vol_path: &Path, mp: &Path, mode: MountMode, probe_rel: &str, body: F)
where
    F: FnOnce(&Path) + std::panic::UnwindSafe,
{
    fs::create_dir_all(mp).unwrap();
    let (vol, _) = open_volume_handle(vol_path).unwrap();
    let handle = start_fuse_mount_background(vol, mp, mode).unwrap();
    let probe = if probe_rel.is_empty() { mp.to_path_buf() } else { mp.join(probe_rel) };
    wait_ready(&probe);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(mp)));
    let _ = stop_fuse_mount(handle);
    if fs::read_to_string("/proc/mounts").unwrap_or_default().contains(mp.to_str().unwrap()) {
        force_unmount(mp);
    }
    thread::sleep(Duration::from_millis(50));
    assert_not_mounted(mp);
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

fn seed_vol(vol_path: &Path) {
    create_volume_image(vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let (mut store, mut state, _) = open_volume_image(vol_path).unwrap();
    let (t1, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/seed.txt", 0, b"r15-seed-v0", true, true, 1).unwrap();
    state.branches.get_mut("main").unwrap().tree = t1;
    create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
    set_branch_quota(
        &mut store,
        &mut state,
        "main",
        QuotaPolicy { max_exclusive_bytes: Some(16384), max_inodes: None },
    )
    .unwrap();
    set_branch_quota(
        &mut store,
        &mut state,
        "ag2",
        QuotaPolicy { max_exclusive_bytes: Some(16384), max_inodes: None },
    )
    .unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
}

#[test]
fn live_fuse_r15_fallocate_modes_permissions_overflow_and_persistence() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r15_falloc.rafs");
    let mp = dir.path().join("mnt");
    seed_vol(&vol_path);

    with_live_mount(&vol_path, &mp, MountMode::SingleBranch("ag1".into()), "seed.txt", |m| {
        let fpath = m.join("alloc.bin");
        fs::write(&fpath, b"ABCDEFGH").unwrap();

        // 1. O_RDONLY fallocate must return EBADF (R15-BUG-01)
        let ro = OpenOptions::new().read(true).open(&fpath).unwrap();
        let rc_ro = unsafe { libc::fallocate(ro.as_raw_fd(), 0, 0, 16) };
        assert_eq!(rc_ro, -1, "O_RDONLY fallocate must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        drop(ro);

        // 2. i64::MAX overflow fallocate must return EFBIG (R15-BUG-01)
        let rw = OpenOptions::new().read(true).write(true).open(&fpath).unwrap();
        let rc_ovf = unsafe { libc::fallocate(rw.as_raw_fd(), 0, i64::MAX - 4, 16) };
        assert_eq!(rc_ovf, -1, "overflow fallocate must fail");
        let err_ovf = std::io::Error::last_os_error().raw_os_error();
        assert!(
            matches!(err_ovf, Some(libc::EFBIG) | Some(libc::EINVAL)),
            "unexpected overflow errno: {err_ovf:?}"
        );

        // 3. mode=0 extend (8 -> 24), KEEP_SIZE (stays 24), PUNCH_HOLE ([2..6]), ZERO_RANGE ([6..10])
        assert_eq!(unsafe { libc::fallocate(rw.as_raw_fd(), 0, 8, 16) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 24);

        assert_eq!(unsafe { libc::fallocate(rw.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 24, 16) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 24);

        let punch = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        assert_eq!(unsafe { libc::fallocate(rw.as_raw_fd(), punch, 2, 4) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 24);

        assert_eq!(unsafe { libc::fallocate(rw.as_raw_fd(), libc::FALLOC_FL_ZERO_RANGE, 6, 4) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 24);
        drop(rw);
    });

    // Verify persistence after unmount + fsck ok
    let (store, state, _) = open_volume_image_readonly(&vol_path).unwrap();
    let got = read_file_all(&state.branches["ag1"].tree, &store, "/alloc.bin").unwrap();
    let mut expected = vec![0u8; 24];
    expected[0] = b'A';
    expected[1] = b'B';
    assert_eq!(got, expected, "fallocate modes must persist across unmount");
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r15_empty_xattr_and_detached_fd_ftruncate_mtime_and_fallocate_ebadf() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r15_det.rafs");
    let mp = dir.path().join("mnt");
    seed_vol(&vol_path);

    with_live_mount(&vol_path, &mp, MountMode::SingleBranch("ag1".into()), "seed.txt", |m| {
        let fpath = m.join("det.bin");
        fs::write(&fpath, vec![0x5Au8; 64]).unwrap();

        // 1. Empty xattr key rejected (EINVAL/ERANGE from VFS/FUSE) while valid user.r15 works
        let cp = cstr(&fpath);
        let empty = CString::new("").unwrap();
        let mut xbuf = [0u8; 32];
        let gx = unsafe { libc::getxattr(cp.as_ptr(), empty.as_ptr(), xbuf.as_mut_ptr().cast(), xbuf.len()) };
        assert_eq!(gx, -1);
        let ge = std::io::Error::last_os_error().raw_os_error();
        assert!(matches!(ge, Some(libc::EINVAL) | Some(libc::ERANGE)), "unexpected empty getxattr errno: {ge:?}");

        let valid_k = CString::new("user.r15").unwrap();
        let val = b"ok-v15";
        assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), valid_k.as_ptr(), val.as_ptr().cast(), val.len(), 0) }, 0);
        let n = unsafe { libc::getxattr(cp.as_ptr(), valid_k.as_ptr(), xbuf.as_mut_ptr().cast(), xbuf.len()) };
        assert_eq!(n, val.len() as isize);
        assert_eq!(&xbuf[..val.len()], val);

        // 2. Open rd_fd + rw_fd, unlink to detach, verify O_RDONLY fallocate -> EBADF & ftruncate advances mtime
        let rd_fd = OpenOptions::new().read(true).open(&fpath).unwrap();
        let mut rw_fd = OpenOptions::new().read(true).write(true).open(&fpath).unwrap();
        fs::remove_file(&fpath).unwrap();
        assert!(!fpath.exists());

        let rc_det_ro = unsafe { libc::fallocate(rd_fd.as_raw_fd(), 0, 0, 16) };
        assert_eq!(rc_det_ro, -1, "detached O_RDONLY fallocate must fail with EBADF");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));

        let mut st_before: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(rw_fd.as_raw_fd(), &mut st_before) }, 0);
        assert_eq!(st_before.st_size, 64);

        thread::sleep(Duration::from_millis(1100));
        assert_eq!(unsafe { libc::ftruncate(rw_fd.as_raw_fd(), 16) }, 0);

        let mut st_after: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(rw_fd.as_raw_fd(), &mut st_after) }, 0);
        assert_eq!(st_after.st_size, 16);
        assert!(
            st_after.st_mtime > st_before.st_mtime,
            "R15-BUG-02: detached ftruncate must advance mtime ({} -> {})",
            st_before.st_mtime,
            st_after.st_mtime
        );

        let mut buf = Vec::new();
        rw_fd.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, vec![0x5Au8; 16]);
        drop(rw_fd);
        drop(rd_fd);
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r15_multi_branch_fuse_cli_rollback_merge_quota_remount() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r15_multi.rafs");
    let mp = dir.path().join("mnt");
    seed_vol(&vol_path);

    let payload_ag1: Vec<u8> = (0..4096usize).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    let payload_ag2: Vec<u8> = (0..4096usize).map(|i| ((i * 13 + 5) & 0xFF) as u8).collect();

    // Phase 1: Write via live MultiBranch FUSE3 mount
    let p1 = payload_ag1.clone();
    let p2 = payload_ag2.clone();
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/seed.txt", move |m| {
        let mut f1 = OpenOptions::new().create(true).write(true).truncate(true).open(m.join("branches/ag1/work.bin")).unwrap();
        f1.write_all(&p1).unwrap();
        f1.sync_all().unwrap();

        let mut f2 = OpenOptions::new().create(true).write(true).truncate(true).open(m.join("branches/ag2/note.bin")).unwrap();
        f2.write_all(&p2).unwrap();
        f2.sync_all().unwrap();

        assert_eq!(fs::read(m.join("branches/ag1/work.bin")).unwrap(), p1);
        assert_eq!(fs::read(m.join("branches/ag2/note.bin")).unwrap(), p2);
    });

    // Phase 2: Unmounted snapshot -> extra write -> rollback ag1 -> quota-guarded fast merge ag1 -> main
    {
        let (mut store, mut state, _) = open_volume_image(&vol_path).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_ag1", SnapshotCreateOpts::default()).unwrap();
    }
    assert!(try_fast_write_file_v2(&vol_path, "ag1", "/discard.bin", 0, &[0xEEu8; 4096], true, None).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&vol_path).unwrap();
        rollback_branch_to_snapshot(&mut store, &mut state, "ag1", "s_ag1", None).unwrap();
    }
    assert!(try_fast_merge_branches(&vol_path, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());

    // Verify fast vs slow inspect parity & fsck
    let bi_fast = inspect_branch_fast(&vol_path, "main").unwrap();
    let (store, state, _) = open_volume_image_readonly(&vol_path).unwrap();
    let bi_slow = inspect_branch(&store, &state, "main").unwrap();
    assert_eq!(bi_fast, bi_slow);
    assert!(run_fsck_image(&vol_path).unwrap().ok);

    // Phase 3: Remount MultiBranch FUSE3 and verify rolled-back & merged views
    let p1_chk = payload_ag1.clone();
    let p2_chk = payload_ag2.clone();
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/seed.txt", move |m| {
        assert_eq!(fs::read(m.join("main/work.bin")).unwrap(), p1_chk);
        assert!(!m.join("branches/ag1/discard.bin").exists(), "rolled-back file must stay absent");
        assert_eq!(fs::read(m.join("branches/ag2/note.bin")).unwrap(), p2_chk);
    });
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}
