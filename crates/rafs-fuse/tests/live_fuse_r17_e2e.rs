use rafs_core::{MergeStrategy, RetentionPolicy};
use rafs_engine::{
    create_snapshot, create_volume_image, export_stream_fast, fork_branch, import_stream_fast,
    inspect_branch, inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast,
    open_volume_handle, open_volume_image, open_volume_image_readonly, persist_full_checkpoint,
    read_file_fast, run_fsck_image, try_fast_apply_retention_v2, try_fast_create_snapshot,
    try_fast_delete_branch, try_fast_merge_branches, try_fast_set_snapshot_pin,
    try_fast_write_file_v2, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink as unix_symlink;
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

fn seed_vol(vol_path: &Path, big_blocks: usize) -> Vec<u8> {
    create_volume_image(vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let big = if big_blocks > 0 { uniq_bytes(0x5A, big_blocks) } else { Vec::new() };
    {
        let (vol, _) = open_volume_handle(vol_path).unwrap();
        vol_write_file(&vol, "main", "/seed.txt", 0, b"seed-r17-original-content", true, None).unwrap();
        if big_blocks > 0 {
            vol_write_file(&vol, "main", "/weights.bin", 0, &big, true, None).unwrap();
        }
    }
    {
        let (mut st, mut vs, _) = open_volume_image(vol_path).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    big
}

#[test]
fn live_fuse_r17_1_bug01_02_03_o_directory_readlink_and_symlink_guards() {
    let td = tempdir().unwrap();
    let vol = td.path().join("v1.rafs");
    let mp = td.path().join("mp1");
    seed_vol(&vol, 0);

    with_live_mount(&vol, &mp, MountMode::SingleBranch("ag1".into()), "seed.txt", |m| {
        // R17-BUG-01: O_DIRECTORY on regular file must return ENOTDIR
        let sp = cstr(&m.join("seed.txt"));
        let fd = unsafe { libc::open(sp.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert_eq!(fd, -1, "O_DIRECTORY on seed.txt must fail");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOTDIR));

        // Detached file stays readable while open, and readlink on regular file returns EINVAL
        let det_path = m.join("detached.txt");
        fs::write(&det_path, b"detached-r17").unwrap();
        let mut f = OpenOptions::new().read(true).write(true).open(&det_path).unwrap();
        fs::remove_file(&det_path).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"detached-r17");
        drop(f);

        let rl_err = fs::read_link(m.join("seed.txt")).unwrap_err();
        assert_eq!(rl_err.raw_os_error(), Some(libc::EINVAL));

        // R17-BUG-03: Symlink readlink works, O_DIRECTORY on symlink returns ENOTDIR, O_NOFOLLOW|O_WRONLY returns ELOOP
        let sym = m.join("sym_seed");
        unix_symlink("seed.txt", &sym).unwrap();
        assert_eq!(fs::read_link(&sym).unwrap(), Path::new("seed.txt"));
        assert_eq!(fs::read(&sym).unwrap(), b"seed-r17-original-content");

        let sym_c = cstr(&sym);
        let fd_dir = unsafe { libc::open(sym_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) };
        assert_eq!(fd_dir, -1);
        let err_dir = std::io::Error::last_os_error().raw_os_error();
        assert!(err_dir == Some(libc::ENOTDIR) || err_dir == Some(libc::ELOOP), "got {err_dir:?}");

        let fd_wr = unsafe { libc::open(sym_c.as_ptr(), libc::O_WRONLY | libc::O_NOFOLLOW) };
        assert_eq!(fd_wr, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ELOOP));
    });

    assert!(run_fsck_image(&vol).unwrap().ok);
}

#[test]
fn live_fuse_r17_2_wal_on_wal_large_writes_and_delta3_tag2_imported_branch_mount() {
    let td = tempdir().unwrap();
    let vol_src = td.path().join("src.rafs");
    let vol_dst = td.path().join("dst.rafs");
    let arc = td.path().join("patch.delta3");
    let mp = td.path().join("mp2");

    let mut expected = seed_vol(&vol_src, 520);
    fs::copy(&vol_src, &vol_dst).unwrap();

    // 2 consecutive WAL-on-WAL partial writes on 520-block /weights.bin
    let p1 = vec![0xE1u8; 4096];
    let p2 = vec![0xE2u8; 4096];
    assert!(try_fast_write_file_v2(&vol_src, "ag1", "/weights.bin", 4096 * 9, &p1, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&vol_src, "ag1", "/weights.bin", 4096 * 310, &p2, true, None).unwrap().is_some());
    expected[4096 * 9..4096 * 10].copy_from_slice(&p1);
    expected[4096 * 310..4096 * 311].copy_from_slice(&p2);

    // Export Tag 2 compact delta3 archive & fast-import onto vol_dst as imp_br
    let erep = export_stream_fast(&vol_src, "ag1", Some("s_base"), &arc).unwrap();
    assert_eq!(erep.exported_extents, 2);
    assert!(erep.archive_bytes < 12 * 1024);
    let irep = import_stream_fast(&vol_dst, &arc, "imp_br", true).unwrap();
    assert_eq!(irep.imported_extents, 2);

    // Mount imp_br live on /dev/fuse: verify full 520-block readback + live POSIX pwrite + fsync!
    let live_patch = vec![0x7Du8; 512];
    with_live_mount(&vol_dst, &mp, MountMode::SingleBranch("imp_br".into()), "weights.bin", |m| {
        let wp = m.join("weights.bin");
        let got = fs::read(&wp).unwrap();
        assert_eq!(got, expected, "live FUSE readback of Tag 2 imported 520-block file mismatch");

        let mut f = OpenOptions::new().read(true).write(true).open(&wp).unwrap();
        f.seek(SeekFrom::Start(4096 * 400 + 64)).unwrap();
        f.write_all(&live_patch).unwrap();
        f.sync_all().unwrap();
    });

    expected[4096 * 400 + 64..4096 * 400 + 576].copy_from_slice(&live_patch);
    assert_eq!(read_file_fast(&vol_dst, "imp_br", "/weights.bin").unwrap(), expected);
    let bi_fast = inspect_branch_fast(&vol_dst, "imp_br").unwrap();
    let (st, vs, _) = open_volume_image_readonly(&vol_dst).unwrap();
    let bi_slow = inspect_branch(&st, &vs, "imp_br").unwrap();
    assert_eq!(bi_fast.exclusive_cow_bytes, bi_slow.exclusive_cow_bytes);
    assert_eq!(bi_fast.unique_extents, bi_slow.unique_extents);
    assert!(run_fsck_image(&vol_dst).unwrap().ok);
}

#[test]
fn live_fuse_r17_3_post_safety_cancel_and_main_overwrite_multibranch_visibility() {
    let td = tempdir().unwrap();
    let vol = td.path().join("v3.rafs");
    let mp = td.path().join("mp3");
    seed_vol(&vol, 0);

    // 1. ag1 write -> merge ag1->ag2 -> delete FULL ag2 -> merge ag1->main -> unpin & retention-delete safety
    assert!(try_fast_write_file_v2(&vol, "ag1", "/a1.txt", 0, b"from-ag1-r17", true, None).unwrap().is_some());
    let m2 = try_fast_merge_branches(&vol, "ag1", "ag2", MergeStrategy::Theirs, None).unwrap().unwrap();
    assert!(m2.committed);
    assert!(try_fast_delete_branch(&vol, "ag2", false).unwrap().is_some());

    let mm = try_fast_merge_branches(&vol, "ag1", "main", MergeStrategy::Theirs, None).unwrap().unwrap();
    let sm = mm.safety_snapshot.unwrap();
    assert!(try_fast_set_snapshot_pin(&vol, &sm, false).unwrap().is_some());
    let ret1 = try_fast_apply_retention_v2(
        &vol,
        &RetentionPolicy { keep_last_n: Some(0), max_age_secs: None },
        None,
    )
    .unwrap()
    .unwrap();
    assert!(ret1.deleted_snapshots.contains(&sm));

    // 2. Checkpoint after safety cancel, then main overwrites pre-ckpt /seed.txt -> create snap s_ow -> fast retention deletes s_ow
    {
        let (mut st, mut vs, _) = open_volume_image(&vol).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_cov",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    assert!(try_fast_write_file_v2(&vol, "main", "/seed.txt", 0, b"main-overwritten-r17-content-extended", true, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&vol, "main", "s_ow", SnapshotCreateOpts::default()).unwrap().is_some());
    let ret2 = try_fast_apply_retention_v2(
        &vol,
        &RetentionPolicy { keep_last_n: Some(0), max_age_secs: None },
        None,
    )
    .unwrap()
    .unwrap();
    assert!(ret2.deleted_snapshots.contains(&"s_ow".to_string()));

    // Verify fast vs slow inspect parity before mount
    let (st, vs, _) = open_volume_image_readonly(&vol).unwrap();
    assert_eq!(inspect_snapshot_fast(&vol, "s_base").unwrap().exclusive_bytes, inspect_snapshot(&st, &vs, "s_base").unwrap().exclusive_bytes);
    assert_eq!(inspect_branch_fast(&vol, "main").unwrap().exclusive_cow_bytes, inspect_branch(&st, &vs, "main").unwrap().exclusive_cow_bytes);
    assert!(inspect_branch_fast(&vol, "main").unwrap().exclusive_cow_bytes > 0);

    // 3. Mount MultiBranch live on /dev/fuse and verify all branch/snapshot views
    with_live_mount(&vol, &mp, MountMode::MultiBranch, "branches/main/seed.txt", |m| {
        assert_eq!(fs::read(m.join("branches/main/seed.txt")).unwrap(), b"main-overwritten-r17-content-extended");
        assert_eq!(fs::read(m.join("branches/main/a1.txt")).unwrap(), b"from-ag1-r17");
        assert_eq!(fs::read(m.join("branches/ag1/seed.txt")).unwrap(), b"seed-r17-original-content");
        assert_eq!(fs::read(m.join("snapshots/s_base/seed.txt")).unwrap(), b"seed-r17-original-content");
        assert!(!m.join("branches/ag2").exists(), "deleted FULL ag2 must not appear");
        assert!(!m.join("snapshots/s_ow").exists(), "deleted s_ow must not appear");
        // R17-BUG-01 in MultiBranch: .rafs/status.json and snapshot file O_DIRECTORY -> ENOTDIR
        for rel in [".rafs/status.json", "snapshots/s_base/seed.txt"] {
            let cp = cstr(&m.join(rel));
            let fd = unsafe { libc::open(cp.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert_eq!(fd, -1, "O_DIRECTORY on {rel} must fail");
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOTDIR), "expected ENOTDIR for {rel}");
        }
    });

    assert!(run_fsck_image(&vol).unwrap().ok);
}
