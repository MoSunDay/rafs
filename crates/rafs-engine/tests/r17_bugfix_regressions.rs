use rafs_core::{QuotaPolicy, RafsError};
use rafs_engine::{
    create_snapshot, create_volume_image, fork_branch, inspect_branch, inspect_branch_fast,
    open_volume_handle, open_volume_image, open_volume_image_readonly, persist_full_checkpoint,
    read_file_fast, run_fsck_image, set_branch_quota, try_fast_import_host_dir,
    try_fast_write_file, try_fast_write_file_v2, vol_reflink_range, vol_import_host_dir,
    vol_truncate, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
};
use std::path::PathBuf;

fn tmp_img(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "rafs_r17_bug_{tag}_{}_{}.img",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn seed_base(tag: &str, dedup: bool) -> PathBuf {
    let img = tmp_img(tag);
    create_volume_image(&img, Some(16 * 1024 * 1024), dedup).unwrap();
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/seed.bin", 0, &[0x11u8; 4096], true, None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&img).unwrap();
        create_snapshot(
            &mut st,
            &mut vs,
            "main",
            "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        )
        .unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    img
}

#[test]
fn r17_bug04_fast_writes_dedup_and_nodedup_reject_i64_max_overflow() {
    let img_d = seed_base("bug04_d", true);
    for off in [i64::MAX as u64, u64::MAX - 1] {
        let e = try_fast_write_file_v2(&img_d, "ag1", "/ovf.bin", off, b"abcd", true, None).unwrap_err();
        assert!(matches!(e, RafsError::FileTooLarge(_)), "dedup off={off}: got {e:?}");
    }
    assert!(run_fsck_image(&img_d).unwrap().ok);
    let _ = std::fs::remove_file(&img_d);

    let img_nd = seed_base("bug04_nd", false);
    for off in [i64::MAX as u64, u64::MAX - 1] {
        let e = try_fast_write_file(&img_nd, "ag1", "/ovf.bin", off, b"abcd", true, None).unwrap_err();
        assert!(matches!(e, RafsError::FileTooLarge(_)), "nodedup off={off}: got {e:?}");
    }
    assert!(run_fsck_image(&img_nd).unwrap().ok);
    let _ = std::fs::remove_file(&img_nd);
}

#[test]
fn r17_bug05_import_dir_overwrite_credits_freed_solo_quota_fast_and_slow_parity() {
    let hdir = std::env::temp_dir().join(format!("rafs_r17_bug05_dir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&hdir);
    std::fs::create_dir_all(&hdir).unwrap();
    let new_4k = vec![0x33u8; 4096];
    std::fs::write(hdir.join("solo.bin"), &new_4k).unwrap();

    let mut init_8k = vec![0x22u8; 8192];
    init_8k[4096] = 0x23;

    // Fast path
    let img_f = seed_base("bug05_fast", true);
    {
        let (mut st, mut vs, _) = open_volume_image(&img_f).unwrap();
        set_branch_quota(&mut st, &mut vs, "ag1", QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None }).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    assert!(try_fast_write_file_v2(&img_f, "ag1", "/solo.bin", 0, &init_8k, true, None).unwrap().is_some());
    assert!(try_fast_import_host_dir(&img_f, "ag1", &hdir, "/").unwrap().is_some());
    assert_eq!(read_file_fast(&img_f, "ag1", "/solo.bin").unwrap(), new_4k);
    let bi_fast = inspect_branch_fast(&img_f, "ag1").unwrap();
    let (st_f, vs_f, _) = open_volume_image_readonly(&img_f).unwrap();
    let bi_fast_gt = inspect_branch(&st_f, &vs_f, "ag1").unwrap();
    assert_eq!(bi_fast.exclusive_cow_bytes, 4096);
    assert_eq!(bi_fast.exclusive_cow_bytes, bi_fast_gt.exclusive_cow_bytes);
    assert!(run_fsck_image(&img_f).unwrap().ok);

    // Slow path parity
    let img_s = seed_base("bug05_slow", true);
    {
        let (mut st, mut vs, _) = open_volume_image(&img_s).unwrap();
        set_branch_quota(&mut st, &mut vs, "ag1", QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None }).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    {
        let (vol, _) = open_volume_handle(&img_s).unwrap();
        vol_write_file(&vol, "ag1", "/solo.bin", 0, &init_8k, true, None).unwrap();
        vol_import_host_dir(&vol, "ag1", &hdir, "/").unwrap();
    }
    let (st_s, vs_s, _) = open_volume_image_readonly(&img_s).unwrap();
    let bi_slow = inspect_branch(&st_s, &vs_s, "ag1").unwrap();
    assert_eq!(bi_slow.exclusive_cow_bytes, 4096);
    assert_eq!(read_file_fast(&img_s, "ag1", "/solo.bin").unwrap(), new_4k);
    assert!(run_fsck_image(&img_s).unwrap().ok);

    let _ = std::fs::remove_dir_all(&hdir);
    let _ = std::fs::remove_file(&img_f);
    let _ = std::fs::remove_file(&img_s);
}

#[test]
fn r17_bug06_clone_range_rejects_dst_offset_i64_max_and_u64_overflow() {
    let img = seed_base("bug06", true);
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        for dst_off in [
            (i64::MAX as u64) & !4095, // aligned near i64::MAX -> +4096 > i64::MAX
            i64::MAX as u64,
            u64::MAX - 4095,           // 4 KiB aligned u64 wrap-around!
        ] {
            let err = vol_reflink_range(&vol, "ag1", "/seed.bin", 0, "/cl.bin", dst_off, 4096, None).unwrap_err();
            assert!(matches!(err, RafsError::FileTooLarge(_)), "dst_off={dst_off:#x}: expected FileTooLarge, got {err:?}");
        }
        // Valid aligned clone_range still succeeds
        let rep = vol_reflink_range(&vol, "ag1", "/seed.bin", 0, "/cl_ok.bin", 4096, 4096, None).unwrap();
        assert_eq!(rep.cloned_bytes, 4096);
    }
    assert_eq!(read_file_fast(&img, "ag1", "/cl_ok.bin").unwrap().len(), 8192);
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r17_bug07_truncate_rejects_size_above_i64_max_with_file_too_large() {
    let img = seed_base("bug07", true);
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        for bad_sz in [(i64::MAX as u64) + 1, u64::MAX] {
            let err = vol_truncate(&vol, "ag1", "/seed.bin", bad_sz, None).unwrap_err();
            assert!(matches!(err, RafsError::FileTooLarge(_)), "bad_sz={bad_sz:#x}: expected FileTooLarge, got {err:?}");
        }
        // Valid truncate still works identically
        vol_truncate(&vol, "ag1", "/seed.bin", 1024, None).unwrap();
    }
    assert_eq!(read_file_fast(&img, "ag1", "/seed.bin").unwrap(), vec![0x11u8; 1024]);
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}
