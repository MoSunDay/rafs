use rafs_core::{GuardRule, GuardScope, MergeStrategy, RafsError, RetentionPolicy};
use rafs_engine::{
    add_guardrail, apply_retention, create_snapshot, create_volume_image, diff_refs_fast, export_stream_fast,
    fork_branch, import_stream_fast, inspect_branch, inspect_branch_fast, inspect_snapshot,
    inspect_snapshot_fast, open_volume_handle, open_volume_image, open_volume_image_readonly,
    persist_full_checkpoint, read_file_fast, run_fsck_image, try_fast_apply_retention_v2,
    try_fast_clone_file, try_fast_create_snapshot, try_fast_delete_branch,
    try_fast_merge_branches, try_fast_set_snapshot_pin, vol_hardlink, vol_mkdir, vol_symlink,
    vol_truncate, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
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
        out[base + 3] = (b >> 16) as u8;
    }
    out
}

#[test]
fn live_fuse_r18_1_bug01_02_03_07_kernel_syscalls_and_guardrail_atime() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("v1.rafs");
    let mp = td.path().join("mp1");

    create_volume_image(&vol_path, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_mkdir(&vol, "main", "/ro", 0o755, true, None).unwrap();
        vol_write_file(&vol, "main", "/ro/a.txt", 0, b"guardrailed-r18", true, None).unwrap();
        vol_write_file(&vol, "main", "/target.txt", 0, b"live-target-bytes", true, None).unwrap();
        vol_symlink(&vol, "main", "/sym_ok", "/target.txt", None).unwrap();
        // R18-BUG-07: engine vol_truncate on symlink must return InvalidArgument, not IsADirectory
        let tr_err = vol_truncate(&vol, "main", "/sym_ok", 0, None).unwrap_err();
        assert!(matches!(tr_err, RafsError::InvalidArgument(_)), "expected InvalidArgument, got {tr_err:?}");
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            add_guardrail(
                store,
                state,
                GuardRule {
                    id: "r18-ro".into(),
                    scope: GuardScope::Volume,
                    pattern: "/ro/**".into(),
                    deny_write: true,
                    deny_delete: true,
                    deny_rename: true,
                },
            )
            .unwrap();
        }
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }

    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/main/target.txt", |m| {
        // R18-BUG-01: open(symlink, O_NOFOLLOW) -> ELOOP on writable branch and immutable snapshot
        for (rel, flags) in [
            ("branches/main/sym_ok", libc::O_RDONLY | libc::O_NOFOLLOW),
            ("branches/main/sym_ok", libc::O_WRONLY | libc::O_TRUNC | libc::O_NOFOLLOW),
            ("snapshots/s_base/sym_ok", libc::O_RDONLY | libc::O_NOFOLLOW),
        ] {
            let cp = cstr(&m.join(rel));
            let fd = unsafe { libc::open(cp.as_ptr(), flags) };
            assert_eq!(fd, -1, "open({rel}, O_NOFOLLOW) must fail");
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ELOOP), "expected ELOOP for {rel}");
        }
        // Target file must not have been truncated by O_NOFOLLOW|O_TRUNC open attempt
        assert_eq!(fs::read(m.join("branches/main/target.txt")).unwrap(), b"live-target-bytes");

        // R18-BUG-02: copy_file_range(len=0) with directory or O_PATH symlink fd must fail
        let dir_fd = unsafe { libc::open(cstr(&m.join("branches/main/ro")).as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert!(dir_fd >= 0);
        let reg = OpenOptions::new().read(true).write(true).open(m.join("branches/main/target.txt")).unwrap();
        let rc_dir = unsafe {
            libc::syscall(libc::SYS_copy_file_range, dir_fd, std::ptr::null_mut::<i64>(), reg.as_raw_fd(), std::ptr::null_mut::<i64>(), 0usize, 0u32)
        };
        assert_eq!(rc_dir, -1, "copy_file_range(len=0) from dir must fail");
        let dir_errno = std::io::Error::last_os_error().raw_os_error();
        assert!(matches!(dir_errno, Some(libc::EISDIR | libc::EINVAL | libc::EBADF)), "unexpected errno {dir_errno:?}");
        unsafe { libc::close(dir_fd) };

        let sym_fd = unsafe { libc::open(cstr(&m.join("branches/main/sym_ok")).as_ptr(), libc::O_PATH | libc::O_NOFOLLOW) };
        assert!(sym_fd >= 0);
        let rc_sym = unsafe {
            libc::syscall(libc::SYS_copy_file_range, sym_fd, std::ptr::null_mut::<i64>(), reg.as_raw_fd(), std::ptr::null_mut::<i64>(), 0usize, 0u32)
        };
        assert_eq!(rc_sym, -1, "copy_file_range(len=0) from symlink fd must fail");
        let ftr = unsafe { libc::ftruncate(sym_fd, 0) };
        assert_eq!(ftr, -1, "ftruncate on symlink fd must fail");
        unsafe { libc::close(sym_fd) };

        // R18-BUG-03: utimensat atime-only on guardrailed /ro/a.txt must return EROFS; invalid nsec -> EINVAL
        let ro_c = cstr(&m.join("branches/main/ro/a.txt"));
        let atime_only = [
            libc::timespec { tv_sec: 1_700_000_000, tv_nsec: 123 },
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        ];
        let rc_at = unsafe { libc::utimensat(libc::AT_FDCWD, ro_c.as_ptr(), atime_only.as_ptr(), 0) };
        assert_eq!(rc_at, -1, "atime-only utimensat on guardrailed file must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));

        let tgt_c = cstr(&m.join("branches/main/target.txt"));
        let bad_ns = [
            libc::timespec { tv_sec: 1_700_000_000, tv_nsec: 1_000_000_000 },
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        ];
        let rc_bad = unsafe { libc::utimensat(libc::AT_FDCWD, tgt_c.as_ptr(), bad_ns.as_ptr(), 0) };
        assert_eq!(rc_bad, -1, "out-of-range tv_nsec must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));
    });
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r18_2_bug04_05_small_merkle_and_hardlink_lazy_write_persistence() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("v2.rafs");
    let mp = td.path().join("mp2");

    create_volume_image(&vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let mut expect_small = uniq_bytes(0x31, 4); // 16 KiB <= 64 KiB multi-block
    let mut expect_big = uniq_bytes(0x42, 520); // > 2 MiB lazy-slice file
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_write_file(&vol, "main", "/small.bin", 0, &expect_small, true, None).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &expect_big, true, None).unwrap();
        vol_hardlink(&vol, "main", "/big.bin", "/big_hl.bin", None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }

    let p_small = vec![0xE5u8; 256];
    let p_big = vec![0x99u8; 4096];
    with_live_mount(&vol_path, &mp, MountMode::SingleBranch("main".into()), "small.bin", |m| {
        let mut fs_s = OpenOptions::new().read(true).write(true).open(m.join("small.bin")).unwrap();
        fs_s.seek(SeekFrom::Start(4096)).unwrap();
        fs_s.write_all(&p_small).unwrap();
        fs_s.sync_all().unwrap();

        let mut fs_b = OpenOptions::new().read(true).write(true).open(m.join("big.bin")).unwrap();
        fs_b.seek(SeekFrom::Start(8192)).unwrap();
        fs_b.write_all(&p_big).unwrap();
        fs_b.sync_all().unwrap();

        expect_small[4096..4096 + 256].copy_from_slice(&p_small);
        expect_big[8192..8192 + 4096].copy_from_slice(&p_big);
        assert_eq!(fs::read(m.join("small.bin")).unwrap(), expect_small);
        assert_eq!(fs::read(m.join("big_hl.bin")).unwrap(), expect_big, "hardlink sibling must observe live write");
    });

    // Offline fsck + fast readback after unmount
    assert!(run_fsck_image(&vol_path).unwrap().ok, "fsck must pass after R18-BUG-04/05 live writes");
    assert_eq!(read_file_fast(&vol_path, "main", "/small.bin").unwrap(), expect_small);
    assert_eq!(read_file_fast(&vol_path, "main", "/big.bin").unwrap(), expect_big);
    assert_eq!(read_file_fast(&vol_path, "main", "/big_hl.bin").unwrap(), expect_big);

    // Remount and verify persistence across mount sessions
    with_live_mount(&vol_path, &mp, MountMode::SingleBranch("main".into()), "big_hl.bin", |m| {
        assert_eq!(fs::read(m.join("small.bin")).unwrap(), expect_small);
        assert_eq!(fs::read(m.join("big.bin")).unwrap(), expect_big);
        assert_eq!(fs::read(m.join("big_hl.bin")).unwrap(), expect_big);
    });
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r18_3_multibranch_clone_merge_retention_diff_export_import_hybrid() {
    let td = tempdir().unwrap();
    let vol_src = td.path().join("src.rafs");
    let vol_dst = td.path().join("dst.rafs");
    let mp_src = td.path().join("mp_src");
    let mp_dst = td.path().join("mp_dst");

    create_volume_image(&vol_src, Some(32 * 1024 * 1024), true).unwrap();
    let orig = uniq_bytes(0x5B, 520);
    {
        let (vol, _) = open_volume_handle(&vol_src).unwrap();
        vol_write_file(&vol, "main", "/weights.bin", 0, &orig, true, None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_src).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    fs::copy(&vol_src, &vol_dst).unwrap();

    // 1. Live FUSE write to ag1/weights.bin
    let patch = vec![0x77u8; 4096];
    let mut expect_ag1 = orig.clone();
    expect_ag1[4096 * 5..4096 * 6].copy_from_slice(&patch);
    with_live_mount(&vol_src, &mp_src, MountMode::MultiBranch, "branches/ag1/weights.bin", |m| {
        let mut f = OpenOptions::new().read(true).write(true).open(m.join("branches/ag1/weights.bin")).unwrap();
        f.seek(SeekFrom::Start(4096 * 5)).unwrap();
        f.write_all(&patch).unwrap();
        f.sync_all().unwrap();
    });

    // 2. Fast clone -> fast diff -> compact Tag 2 export/import -> merge -> snap -> delete ag1 -> retention
    assert!(try_fast_clone_file(&vol_src, "ag1", "/weights.bin", "/w_clone.bin", None).unwrap().is_some());
    let d = diff_refs_fast(&vol_src, "s_base", "ag1").unwrap();
    assert_eq!(d.entries.len(), 2);

    let arc = td.path().join("r18_live.delta3");
    export_stream_fast(&vol_src, "ag1", Some("s_base"), &arc).unwrap();
    assert!(fs::metadata(&arc).unwrap().len() < 64 * 1024, "post-clone Tag 2 archive must be compact");
    import_stream_fast(&vol_dst, &arc, "b_imp", true).unwrap();

    let mm = try_fast_merge_branches(&vol_src, "ag1", "main", MergeStrategy::Theirs, None).unwrap().unwrap();
    let sm = mm.safety_snapshot.unwrap();
    assert!(try_fast_create_snapshot(&vol_src, "main", "s_m2", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(try_fast_delete_branch(&vol_src, "ag1", false).unwrap().is_some());
    assert!(try_fast_set_snapshot_pin(&vol_src, &sm, false).unwrap().is_some());
    let ret_keep = try_fast_apply_retention_v2(
        &vol_src,
        &RetentionPolicy { keep_last_n: Some(10), max_age_secs: None },
        None,
    )
    .unwrap()
    .unwrap();
    assert!(ret_keep.deleted_snapshots.is_empty());
    let pol_del = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let ret = match try_fast_apply_retention_v2(&vol_src, &pol_del, None).unwrap() {
        Some(r) => r,
        None => {
            let (mut st, mut vs, _) = open_volume_image(&vol_src).unwrap();
            let r = apply_retention(&mut st, &mut vs, &pol_del, None).unwrap();
            persist_full_checkpoint(&mut st, &mut vs).unwrap();
            r
        }
    };
    assert!(ret.deleted_snapshots.contains(&sm));
    assert!(ret.deleted_snapshots.contains(&"s_m2".to_string()));

    // Parity against slow path before remounting
    {
        let (st, vs, _) = open_volume_image_readonly(&vol_src).unwrap();
        assert_eq!(inspect_branch_fast(&vol_src, "main").unwrap().exclusive_cow_bytes, inspect_branch(&st, &vs, "main").unwrap().exclusive_cow_bytes);
        assert_eq!(inspect_snapshot_fast(&vol_src, "s_base").unwrap().exclusive_bytes, inspect_snapshot(&st, &vs, "s_base").unwrap().exclusive_bytes);
    }

    // 3. Live FUSE verification on both src (MultiBranch) and dst (imported b_imp)
    with_live_mount(&vol_src, &mp_src, MountMode::MultiBranch, "branches/main/w_clone.bin", |m| {
        assert_eq!(fs::read(m.join("branches/main/weights.bin")).unwrap(), expect_ag1);
        assert_eq!(fs::read(m.join("branches/main/w_clone.bin")).unwrap(), expect_ag1);
        assert_eq!(fs::read(m.join("branches/ag2/weights.bin")).unwrap(), orig);
        assert_eq!(fs::read(m.join("snapshots/s_base/weights.bin")).unwrap(), orig);
        assert!(!m.join("branches/ag1").exists());
        assert!(!m.join("snapshots/s_m2").exists());
    });
    with_live_mount(&vol_dst, &mp_dst, MountMode::SingleBranch("b_imp".into()), "w_clone.bin", |m| {
        assert_eq!(fs::read(m.join("weights.bin")).unwrap(), expect_ag1);
        assert_eq!(fs::read(m.join("w_clone.bin")).unwrap(), expect_ag1);
    });

    assert!(run_fsck_image(&vol_src).unwrap().ok);
    assert!(run_fsck_image(&vol_dst).unwrap().ok);
}
