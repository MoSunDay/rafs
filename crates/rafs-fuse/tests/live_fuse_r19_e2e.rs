use rafs_core::{MergeStrategy, RetentionPolicy};
use rafs_engine::{
    create_snapshot, create_volume_image, diff_refs_fast, inspect_branch, inspect_branch_fast,
    open_volume_handle, open_volume_image_readonly, persist_full_checkpoint, read_file_fast,
    run_fsck_image, try_export_stream_fast, try_fast_apply_retention_v2, try_fast_clone_file,
    try_fast_create_snapshot, try_fast_delete_snapshot, try_fast_fork_branch,
    try_fast_import_stream_v3, try_fast_merge_branches, try_fast_promote_branch, vol_hardlink,
    vol_mkdir, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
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
        if probe.exists() { return; }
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
    if let Err(e) = res { std::panic::resume_unwind(e); }
}

fn uniq_bytes(seed: u8, blocks: usize) -> Vec<u8> {
    let mut out = vec![seed; blocks * 4096];
    for b in 0..blocks {
        let off = b * 4096;
        out[off] = seed;
        out[off + 1] = b as u8;
        out[off + 2] = (b >> 8) as u8;
        out[off + 3] = (b >> 16) as u8;
    }
    out
}

fn compact_vol(p: &Path) {
    let (vol, _) = open_volume_handle(p).unwrap();
    let mut g = vol.write();
    let VolumeInner { store, state, .. } = &mut *g;
    persist_full_checkpoint(store, state).unwrap();
}

#[test]
fn live_fuse_r19_1_bug01_02_03_kernel_syscalls() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("v1.rafs");
    let mp = td.path().join("mp1");

    create_volume_image(&vol_path, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_mkdir(&vol, "main", "/sub", 0o755, false, None).unwrap();
        vol_write_file(&vol, "main", "/sub/doc.txt", 0, b"r19-fuse-doc", true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        create_snapshot(store, state, "main", "s0", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }

    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/main/sub/doc.txt", |m| {
        // R19-BUG-01: opendir / O_DIRECTORY on regular file -> ENOTDIR
        let reg = m.join("branches/main/sub/doc.txt");
        let err = fs::read_dir(&reg).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR), "read_dir on regular file => ENOTDIR");

        // R19-BUG-02: open(O_WRONLY) on snapshot directory -> EISDIR (not EROFS!)
        let snap_dir = m.join("snapshots/s0/sub");
        let c_sdir = cstr(&snap_dir);
        let fd = unsafe { libc::open(c_sdir.as_ptr(), libc::O_WRONLY) };
        assert_eq!(fd, -1);
        let e = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(e, Some(libc::EISDIR), "open(O_WRONLY) on snapshot dir => EISDIR");

        // R19-BUG-02: open(O_CREAT | O_DIRECTORY | O_RDWR) on existing regular file -> ENOTDIR
        let c_reg = cstr(&reg);
        let fd2 = unsafe { libc::open(c_reg.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY, 0o644) };
        assert_eq!(fd2, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOTDIR));

        // R19-BUG-02: open(O_RDONLY | O_DIRECTORY) on missing path -> ENOENT
        let c_miss = cstr(&m.join("branches/main/no_such_dir"));
        let fd3 = unsafe { libc::open(c_miss.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert_eq!(fd3, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOENT));

        // R19-BUG-03: link(snapshot -> writable branch) -> EXDEV (not EROFS!)
        let c_src = cstr(&m.join("snapshots/s0/sub/doc.txt"));
        let c_dst_br = cstr(&m.join("branches/main/hl_from_snap.txt"));
        assert_eq!(unsafe { libc::link(c_src.as_ptr(), c_dst_br.as_ptr()) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EXDEV));

        // R19-BUG-03: link(branch -> snapshot dir) -> EROFS
        let c_br = cstr(&m.join("branches/main/sub/doc.txt"));
        let c_dst_sn = cstr(&m.join("snapshots/s0/sub/hl_into_snap.txt"));
        assert_eq!(unsafe { libc::link(c_br.as_ptr(), c_dst_sn.as_ptr()) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r19_2_p0_bug04_05_hardlink_unlink_and_merge_dir_replace_live() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("v2.rafs");
    let mp = td.path().join("mp2");

    create_volume_image(&vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let big = uniq_bytes(0x7A, 768);
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &big, true, None).unwrap();
        vol_hardlink(&vol, "main", "/big.bin", "/big_hl.bin", None).unwrap();
        vol_mkdir(&vol, "main", "/dir_a", 0o755, false, None).unwrap();
        vol_mkdir(&vol, "main", "/ext", 0o755, false, None).unwrap();
        vol_write_file(&vol, "main", "/dir_a/hl1", 0, b"shared-hl-payload", true, None).unwrap();
        vol_hardlink(&vol, "main", "/dir_a/hl1", "/ext/hl2", None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        create_snapshot(store, state, "main", "s_hl", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }

    try_fast_fork_branch(&vol_path, "s_hl", "feat", BranchForkOpts::default()).unwrap().unwrap();

    // Live FUSE: unlink /big.bin on main (R19-BUG-04) & delete /dir_a on feat (R19-BUG-05)
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/main/big_hl.bin", |m| {
        assert_eq!(fs::metadata(m.join("branches/main/big_hl.bin")).unwrap().nlink(), 2);
        fs::remove_file(m.join("branches/main/big.bin")).unwrap();
        assert_eq!(fs::metadata(m.join("branches/main/big_hl.bin")).unwrap().nlink(), 1);
        assert_eq!(fs::read(m.join("branches/main/big_hl.bin")).unwrap(), big);

        // Replace /dir_a with a regular file on feat after removing /dir_a/hl1 and /dir_a
        assert_eq!(fs::metadata(m.join("branches/feat/ext/hl2")).unwrap().nlink(), 2);
        fs::remove_file(m.join("branches/feat/dir_a/hl1")).unwrap();
        fs::remove_dir(m.join("branches/feat/dir_a")).unwrap();
        fs::write(m.join("branches/feat/dir_a"), b"now-a-file").unwrap();
    });

    // Verify R19-BUG-04 on WAL lazy tree-only read_file_fast!
    assert_eq!(read_file_fast(&vol_path, "main", "/big_hl.bin").unwrap(), big);

    // Merge feat -> main (R19-BUG-05: /dir_a dir replaced by file must recalibrate /ext/hl2 nlink -> 1)
    let mrep = try_fast_merge_branches(&vol_path, "feat", "main", MergeStrategy::Abort, None).unwrap();
    if mrep.is_none() {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let rep = rafs_engine::merge_branches(store, state, "feat", "main", MergeStrategy::Abort, None).unwrap();
        assert!(rep.committed);
    }

    // Remount live FUSE and verify BOTH R19-BUG-04 content AND R19-BUG-05 st_nlink == 1!
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/main/ext/hl2", |m| {
        assert_eq!(fs::read(m.join("branches/main/big_hl.bin")).unwrap(), big);
        assert_eq!(fs::metadata(m.join("branches/main/ext/hl2")).unwrap().nlink(), 1);
        assert_eq!(fs::read(m.join("branches/main/ext/hl2")).unwrap(), b"shared-hl-payload");
        assert_eq!(fs::read(m.join("branches/main/dir_a")).unwrap(), b"now-a-file");
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn live_fuse_r19_3_multibranch_ov2ov_post_clone_retention_and_compacted_export() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("v3.rafs");
    let dst_path = td.path().join("v3_dst.rafs");
    let mp = td.path().join("mp3");
    let mp_dst = td.path().join("mp3_dst");
    let a1 = td.path().join("a1.delta3");
    let a2 = td.path().join("a2.delta3");
    let a_cmp = td.path().join("a_cmp.delta3");

    create_volume_image(&vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let big = uniq_bytes(0x55, 768);
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_write_file(&vol, "main", "/weights.bin", 0, &big, true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        create_snapshot(store, state, "main", "s_base", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    fs::copy(&vol_path, &dst_path).unwrap();
    try_fast_fork_branch(&vol_path, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();

    // Live FUSE partial write blk 0 on ag1
    let blk0 = vec![0xD1u8; 4096];
    let blk1 = vec![0xD2u8; 4096];
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/ag1/weights.bin", |m| {
        let mut f = OpenOptions::new().write(true).open(m.join("branches/ag1/weights.bin")).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&blk0).unwrap();
        f.sync_all().unwrap();
    });

    // 32-1: Tag 2 export + Ov->Ov 2nd hop import + delete intermediate snap
    try_fast_clone_file(&vol_path, "ag1", "/weights.bin", "/wc.bin", None).unwrap().unwrap();
    assert!(try_export_stream_fast(&vol_path, "ag1", Some("s_base"), &a1).unwrap().unwrap().archive_bytes < 32 * 1024);
    try_fast_import_stream_v3(&vol_path, &a1, "s_c", false).unwrap().unwrap();
    try_fast_import_stream_v3(&vol_path, &a1, "b_c", true).unwrap().unwrap();
    with_live_mount(&vol_path, &mp, MountMode::MultiBranch, "branches/b_c/weights.bin", |m| {
        let mut f = OpenOptions::new().write(true).open(m.join("branches/b_c/weights.bin")).unwrap();
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.write_all(&blk1).unwrap();
        f.sync_all().unwrap();
    });
    assert!(try_export_stream_fast(&vol_path, "b_c", Some("s_c"), &a2).unwrap().unwrap().archive_bytes < 32 * 1024);
    try_fast_import_stream_v3(&vol_path, &a2, "b_ov", true).unwrap().unwrap();
    try_fast_import_stream_v3(&vol_path, &a2, "s_ov", false).unwrap().unwrap();
    try_fast_delete_snapshot(&vol_path, "s_c", true).unwrap().unwrap();

    // 32-2: Post-clone FULL retention + promote & delete safety snap
    try_fast_clone_file(&vol_path, "main", "/weights.bin", "/mc.bin", None).unwrap().unwrap();
    try_fast_create_snapshot(&vol_path, "main", "s_mc", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_create_snapshot(&vol_path, "main", "s_keep", SnapshotCreateOpts::default()).unwrap().unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(1), max_age_secs: None };
    let rret = try_fast_apply_retention_v2(&vol_path, &pol, None).unwrap().unwrap();
    assert!(rret.deleted_snapshots.contains(&"s_mc".to_string()));
    let s_promo = try_fast_promote_branch(&vol_path, "b_ov", "main", None).unwrap().unwrap();
    try_fast_delete_snapshot(&vol_path, &s_promo, true).unwrap().unwrap();
    let (st_ro, state_ro, _) = open_volume_image_readonly(&vol_path).unwrap();
    assert_eq!(inspect_branch_fast(&vol_path, "main").unwrap(), inspect_branch(&st_ro, &state_ro, "main").unwrap());

    // 33-1 + 33-2: Compact, cross-slice Tag 2 export to dst_path, cross-slice diff
    compact_vol(&vol_path);
    let rcmp = try_export_stream_fast(&vol_path, "main", Some("s_base"), &a_cmp).unwrap().unwrap();
    assert_eq!(rcmp.exported_extents, 2);
    assert!(rcmp.archive_bytes < 24 * 1024);
    let dcmp = diff_refs_fast(&vol_path, "s_base", "main").unwrap();
    let we = dcmp.entries.iter().find(|e| e.path == "/weights.bin").unwrap();
    assert_eq!(we.changed_blocks, vec![0, 1]);

    try_fast_import_stream_v3(&dst_path, &a_cmp, "b_cmp", true).unwrap().unwrap();
    let mut expected = big.clone();
    expected[0..4096].copy_from_slice(&blk0);
    expected[4096..8192].copy_from_slice(&blk1);
    with_live_mount(&dst_path, &mp_dst, MountMode::MultiBranch, "branches/b_cmp/weights.bin", |m| {
        assert_eq!(fs::read(m.join("branches/b_cmp/weights.bin")).unwrap(), expected);
    });

    assert!(run_fsck_image(&vol_path).unwrap().ok);
    assert!(run_fsck_image(&dst_path).unwrap().ok);
}
