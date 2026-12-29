use rafs_core::{MergeStrategy, QuotaPolicy, RetentionPolicy};
use rafs_engine::{
    create_snapshot, create_volume_image, fork_branch, inspect_branch, inspect_branch_fast,
    inspect_snapshot, inspect_snapshot_fast, open_volume_handle, open_volume_image,
    open_volume_image_readonly, persist_full_checkpoint, run_fsck_image, set_branch_quota,
    try_fast_apply_retention_v2, try_fast_create_snapshot, try_fast_fork_branch,
    try_fast_merge_branches, try_fast_write_file_v2, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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
    panic!("FUSE mount did not become ready at {}", probe.display());
}

fn with_live_mount<F: FnOnce(&Path)>(vol_path: &Path, mp: &Path, mode: MountMode, probe_rel: &str, f: F) {
    fs::create_dir_all(mp).unwrap();
    let (vol, _) = open_volume_handle(vol_path).unwrap();
    let handle = start_fuse_mount_background(vol, mp, mode).unwrap();
    wait_ready(&mp.join(probe_rel));
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(mp)));
    let _ = stop_fuse_mount(handle);
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    if mounts.contains(mp.to_str().unwrap()) {
        force_unmount(mp);
    }
    assert_not_mounted(mp);
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

fn uniq_bytes(seed: u8, blocks: usize) -> Vec<u8> {
    let mut out = vec![seed; blocks * 4096];
    for b in 0..blocks {
        let base = b * 4096;
        out[base] = seed;
        out[base + 1] = b as u8;
        out[base + 2] = (b >> 8) as u8;
    }
    out
}

fn seed_vol(vol_path: &Path, big_blocks: usize) {
    create_volume_image(vol_path, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(vol_path).unwrap();
        vol_write_file(&vol, "main", "/seed.txt", 0, b"seed-r16-content-0123456789abcdef", true, None)
            .unwrap();
        if big_blocks > 0 {
            let big = uniq_bytes(0x55, big_blocks);
            vol_write_file(&vol, "main", "/weights.bin", 0, &big, true, None).unwrap();
        }
    }
    let (mut store, mut state, _) = open_volume_image(vol_path).unwrap();
    create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts { pinned: true, ..Default::default() })
        .unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
    set_branch_quota(
        &mut store,
        &mut state,
        "ag2",
        QuotaPolicy { max_exclusive_bytes: Some(32768), max_inodes: None },
    )
    .unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
}

#[test]
fn live_fuse_r16_rdonly_ftruncate_and_copy_file_range_boundaries() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r16_trunc_cfr.rafs");
    let mp = dir.path().join("mnt");
    seed_vol(&vol_path, 0);

    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/seed.txt", |m| {
        let fpath = m.join("branches/ag1/target.bin");
        fs::write(&fpath, vec![0x42u8; 64]).unwrap();

        // 1. R16-BUG-01: O_RDONLY fd ftruncate must fail with EINVAL
        let ro = OpenOptions::new().read(true).open(&fpath).unwrap();
        let rc_ro = unsafe { libc::ftruncate(ro.as_raw_fd(), 8) };
        assert_eq!(rc_ro, -1, "O_RDONLY ftruncate must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 64);
        drop(ro);

        // Path-based truncate(2) and O_RDWR ftruncate(2) must still succeed
        let cp = cstr(&fpath);
        assert_eq!(unsafe { libc::truncate(cp.as_ptr(), 32) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 32);

        let rw = OpenOptions::new().read(true).write(true).open(&fpath).unwrap();
        assert_eq!(unsafe { libc::ftruncate(rw.as_raw_fd(), 16) }, 0);
        assert_eq!(fs::metadata(&fpath).unwrap().len(), 16);
        drop(rw);

        // 2. R16-BUG-01b: copy_file_range boundaries (len=0, detached empty src, ro snapshot, valid copy)
        let src_path = m.join("branches/ag1/cfr_src.bin");
        let dst_path = m.join("branches/ag1/cfr_dst.bin");
        fs::write(&src_path, b"0123456789ABCDEF").unwrap();
        fs::write(&dst_path, b"________________").unwrap();

        // Snapshot target cannot be opened O_RDWR (EROFS)
        let snap_err = OpenOptions::new().read(true).write(true).open(m.join("snapshots/s_base/seed.txt")).unwrap_err();
        assert_eq!(snap_err.raw_os_error(), Some(libc::EROFS));

        // copy_file_range len=0 into O_RDONLY snapshot fd must fail with EBADF (not silently return 0)
        let src_fd = OpenOptions::new().read(true).open(&src_path).unwrap();
        let snap_ro = OpenOptions::new().read(true).open(m.join("snapshots/s_base/seed.txt")).unwrap();
        let rc_ro_cfr = unsafe {
            libc::copy_file_range(src_fd.as_raw_fd(), std::ptr::null_mut(), snap_ro.as_raw_fd(), std::ptr::null_mut(), 0, 0)
        };
        assert_eq!(rc_ro_cfr, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        drop(snap_ro);

        // Valid copy_file_range into O_RDWR dst copies bytes & len=0 returns 0
        let dst_rw = OpenOptions::new().read(true).write(true).open(&dst_path).unwrap();
        let n0 = unsafe {
            libc::copy_file_range(src_fd.as_raw_fd(), std::ptr::null_mut(), dst_rw.as_raw_fd(), std::ptr::null_mut(), 0, 0)
        };
        assert_eq!(n0, 0);
        let n8 = unsafe {
            libc::copy_file_range(src_fd.as_raw_fd(), std::ptr::null_mut(), dst_rw.as_raw_fd(), std::ptr::null_mut(), 8, 0)
        };
        assert_eq!(n8, 8);
        drop(src_fd);

        // Detached empty src file copy_file_range into writable dst returns 0 cleanly
        let det_empty = m.join("branches/ag1/det_empty.bin");
        fs::write(&det_empty, b"").unwrap();
        let det_fd = OpenOptions::new().read(true).open(&det_empty).unwrap();
        fs::remove_file(&det_empty).unwrap();
        let nd = unsafe {
            libc::copy_file_range(det_fd.as_raw_fd(), std::ptr::null_mut(), dst_rw.as_raw_fd(), std::ptr::null_mut(), 16, 0)
        };
        assert_eq!(nd, 0);
        drop(det_fd);
        drop(dst_rw);

        assert_eq!(fs::read(&dst_path).unwrap(), b"01234567________");
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r16_empty_symlink_enoent_and_opendir_non_dir_enotdir() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r16_sym_opendir.rafs");
    let mp = dir.path().join("mnt");
    seed_vol(&vol_path, 0);

    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/seed.txt", |m| {
        // 1. R16-BUG-02: empty symlink target must fail with ENOENT
        let bad_link = m.join("branches/ag1/bad_empty_link");
        let empty = CString::new("").unwrap();
        let c_bad = cstr(&bad_link);
        let rc_sym = unsafe { libc::symlink(empty.as_ptr(), c_bad.as_ptr()) };
        assert_eq!(rc_sym, -1, "empty symlink target must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOENT));
        assert!(!bad_link.exists());

        // Valid symlink works and resolves
        let ok_link = m.join("branches/ag1/ok_link");
        let target = CString::new("seed.txt").unwrap();
        let c_ok = cstr(&ok_link);
        assert_eq!(unsafe { libc::symlink(target.as_ptr(), c_ok.as_ptr()) }, 0);
        assert_eq!(fs::read_link(&ok_link).unwrap(), Path::new("seed.txt"));
        assert_eq!(fs::read(&ok_link).unwrap(), b"seed-r16-content-0123456789abcdef");

        // 2. R16-BUG-03: opendir on regular file, symlink-to-file, and .rafs/status.json -> ENOTDIR
        for non_dir in [
            m.join("main/seed.txt"),
            ok_link.clone(),
            m.join(".rafs/status.json"),
        ] {
            let c_nd = cstr(&non_dir);
            let dp = unsafe { libc::opendir(c_nd.as_ptr()) };
            assert!(dp.is_null(), "opendir must fail on non-dir {}", non_dir.display());
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOTDIR),
                "expected ENOTDIR for {}",
                non_dir.display()
            );
        }

        // Real directories enumerate cleanly
        for real_dir in [m.join("main"), m.join("branches/ag1"), m.join(".rafs"), m.join("snapshots/s_base")] {
            let entries: Vec<_> = fs::read_dir(&real_dir).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert!(!entries.is_empty(), "expected entries in {}", real_dir.display());
        }
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r16_large_file_rch1_write_full_snap_cancel_quota_merge_remount() {
    let dir = tempdir().unwrap();
    let vol_path = dir.path().join("r16_rch1_full.rafs");
    let mp = dir.path().join("mnt");
    // 768 blocks (3 MiB >= 512 blocks) ensures RCH1 chunk-hash trailer is persisted in RBIN3
    seed_vol(&vol_path, 768);

    let patch_ag1 = uniq_bytes(0xA1, 1);
    let patch_main = uniq_bytes(0xB2, 1);

    // Phase 1: Live FUSE3 4 KiB partial write into 3 MiB ag1/weights.bin + new file on main
    {
        let p_ag1 = patch_ag1.clone();
        with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/weights.bin", move |m| {
            let mut f = OpenOptions::new().read(true).write(true).open(m.join("branches/ag1/weights.bin")).unwrap();
            f.seek(SeekFrom::Start(4096)).unwrap();
            f.write_all(&p_ag1).unwrap();
            f.sync_all().unwrap();
            let mut fm = OpenOptions::new().create(true).write(true).truncate(true).open(m.join("main/fuse_new.bin")).unwrap();
            fm.write_all(&uniq_bytes(0xD4, 1)).unwrap();
            fm.sync_all().unwrap();
        });
    }

    // Phase 2a: Paired post-ckpt full snap cancellation via dirty retention on a copy before main overwrite
    let vol_ret = dir.path().join("r16_ret_copy.rafs");
    fs::copy(&vol_path, &vol_ret).unwrap();
    assert!(try_fast_create_snapshot(&vol_ret, "main", "s_ephem", SnapshotCreateOpts::default()).unwrap().is_some());
    let ret = try_fast_apply_retention_v2(
        &vol_ret,
        &RetentionPolicy { keep_last_n: Some(0), max_age_secs: None },
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(ret.deleted_snapshots, vec!["s_ephem".to_string()]);
    assert!(run_fsck_image(&vol_ret).unwrap().ok);

    // Phase 2b: FULL-source quota merge main -> ag2, then RCH1 fast 4 KiB partial write into 3 MiB main/weights.bin + full snap & fork
    assert!(try_fast_write_file_v2(&vol_path, "main", "/from_main.bin", 0, &uniq_bytes(0xC3, 2), true, None)
        .unwrap()
        .is_some());
    assert!(try_fast_merge_branches(&vol_path, "main", "ag2", MergeStrategy::Theirs, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&vol_path, "main", "/weights.bin", 4096, &patch_main, false, None)
        .unwrap()
        .is_some());
    assert!(try_fast_create_snapshot(&vol_path, "main", "s_main_new", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(try_fast_fork_branch(&vol_path, "s_main_new", "br_from_m", BranchForkOpts::default()).unwrap().is_some());
    {
        let (st, vs, _) = open_volume_image_readonly(&vol_path).unwrap();
        let sf = inspect_snapshot_fast(&vol_path, "s_main_new").unwrap();
        let ss = inspect_snapshot(&st, &vs, "s_main_new").unwrap();
        assert_eq!(sf.unique_extents, ss.unique_extents);
        assert_eq!(sf.exclusive_bytes, ss.exclusive_bytes);
        let bf = inspect_branch_fast(&vol_path, "br_from_m").unwrap();
        let bs = inspect_branch(&st, &vs, "br_from_m").unwrap();
        assert_eq!(bf.unique_extents, bs.unique_extents);
        assert_eq!(bf.exclusive_cow_bytes, bs.exclusive_cow_bytes);
    }

    // Phase 3: Remount live FUSE3 and verify byte-level persistence across ag1, main, ag2, br_from_m
    {
        let p_ag1 = patch_ag1.clone();
        let p_main = patch_main.clone();
        let orig_b0 = uniq_bytes(0x55, 1);
        let orig_b1 = uniq_bytes(0x55, 2)[4096..8192].to_vec();
        with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "main/weights.bin", move |m| {
            for (rel, exp_b1) in [
                ("branches/ag1/weights.bin", &p_ag1),
                ("main/weights.bin", &p_main),
                ("branches/ag2/weights.bin", &orig_b1),
                ("branches/br_from_m/weights.bin", &p_main),
            ] {
                let mut f = OpenOptions::new().read(true).open(m.join(rel)).unwrap();
                assert_eq!(f.metadata().unwrap().len(), 768 * 4096);
                let mut b0 = vec![0u8; 4096];
                let mut b1 = vec![0u8; 4096];
                f.read_exact(&mut b0).unwrap();
                f.read_exact(&mut b1).unwrap();
                assert_eq!(b0, orig_b0, "block 0 mismatch for {rel}");
                assert_eq!(b1, *exp_b1, "patched block 1 mismatch for {rel}");
            }
            assert_eq!(fs::read(m.join("branches/ag2/from_main.bin")).unwrap(), uniq_bytes(0xC3, 2));
            assert_eq!(fs::read(m.join("branches/br_from_m/fuse_new.bin")).unwrap(), uniq_bytes(0xD4, 1));
        });
    }

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}
