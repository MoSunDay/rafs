use rafs_core::{MergeStrategy, QuotaPolicy, RetentionPolicy};
use rafs_engine::{
    try_fast_apply_retention_v2, compute_branch_usage, compute_branch_usage_fast, create_snapshot,
    create_volume_image, export_stream_fast, fork_branch, import_stream_fast, inspect_branch,
    inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast, open_volume_handle,
    open_volume_image, open_volume_image_readonly, open_volume_summary_readonly,
    persist_full_checkpoint, read_file_fast, run_fsck_image, set_branch_quota,
    try_fast_create_snapshot, try_fast_delete_branch, try_fast_delete_snapshot,
    try_fast_merge_branches, try_fast_promote_branch, try_fast_set_snapshot_pin,
    try_fast_write_file_v2, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
};
use std::path::{Path, PathBuf};

fn tmp_path(tag: &str, ext: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "rafs_r17_fp_{tag}_{}_{}.{ext}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn assert_full_parity(img: &Path, branches: &[&str], snaps: &[&str]) {
    assert!(run_fsck_image(img).unwrap().ok, "fsck failed");
    let (st_gt, vs_gt, _) = open_volume_image_readonly(img).unwrap();
    let sum_f = open_volume_summary_readonly(img).unwrap();
    assert_eq!(sum_f.live_extents, st_gt.extents.len(), "live_extents mismatch");
    assert_eq!(sum_f.live_extent_bytes, st_gt.live_extent_bytes, "live_extent_bytes mismatch");
    for &b in branches {
        let bf = inspect_branch_fast(img, b).unwrap();
        let bs = inspect_branch(&st_gt, &vs_gt, b).unwrap();
        assert_eq!(bf.exclusive_cow_bytes, bs.exclusive_cow_bytes, "br({b}) excl");
        assert_eq!(bf.shared_bytes, bs.shared_bytes, "br({b}) shared");
        assert_eq!(bf.logical_bytes, bs.logical_bytes, "br({b}) logical");
        assert_eq!(bf.unique_extents, bs.unique_extents, "br({b}) uniq");
        assert_eq!(bf.inode_count, bs.inode_count, "br({b}) inodes");
        let qf = compute_branch_usage_fast(img, b).unwrap();
        let qs = compute_branch_usage(&st_gt, &vs_gt, b).unwrap();
        assert_eq!(qf, qs, "quota({b}) mismatch");
    }
    for &s in snaps {
        let sf = inspect_snapshot_fast(img, s).unwrap();
        let ss = inspect_snapshot(&st_gt, &vs_gt, s).unwrap();
        assert_eq!(sf.exclusive_bytes, ss.exclusive_bytes, "sn({s}) excl");
        assert_eq!(sf.unique_extents, ss.unique_extents, "sn({s}) uniq");
        assert_eq!(sf.file_blocks, ss.file_blocks, "sn({s}) blocks");
        assert_eq!(sf.logical_bytes, ss.logical_bytes, "sn({s}) logical");
    }
}

/// Seeds a checkpointed volume with a 520-block (> 512 RCH1 threshold) unique `/big.bin` + small files.
fn seed_large_volume(tag: &str) -> (PathBuf, Vec<u8>) {
    let img = tmp_path(tag, "img");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    let mut big = vec![0u8; 520 * 4096];
    for i in 0..520u64 {
        let off = (i as usize) * 4096;
        big[off..off + 8].copy_from_slice(&i.to_le_bytes());
        big[off + 8..off + 16].copy_from_slice(&(i ^ 0xA5A5_5A5A).to_le_bytes());
    }
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &big, true, None).unwrap();
        vol_write_file(&vol, "main", "/cfg1.json", 0, b"{\"k\":1}", true, None).unwrap();
        vol_write_file(&vol, "main", "/cfg2.json", 0, b"{\"k\":2}", true, None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&img).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    (img, big)
}

#[test]
fn r17_22_1_large_file_wal_on_wal_writes_inspect_quota_and_merge_parity() {
    let (img, mut expected_ag1) = seed_large_volume("22_1");
    let mut expected_main = expected_ag1.clone();
    {
        let (mut st, mut vs, _) = open_volume_image(&img).unwrap();
        set_branch_quota(&mut st, &mut vs, "main", QuotaPolicy { max_exclusive_bytes: Some(65536), max_inodes: None }).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    // 3 consecutive WAL-on-WAL partial writes on ag1 (including overwriting same block twice + unaligned sub-block)
    let p1 = vec![0xB1u8; 4096];
    let p2 = vec![0xB2u8; 4096];
    let p3 = vec![0xB3u8; 512];
    assert!(try_fast_write_file_v2(&img, "ag1", "/big.bin", 4096 * 5, &p1, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag1", "/big.bin", 4096 * 300, &p2, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag1", "/big.bin", 4096 * 5 + 128, &p3, true, None).unwrap().is_some());
    expected_ag1[4096 * 5..4096 * 6].copy_from_slice(&p1);
    expected_ag1[4096 * 300..4096 * 301].copy_from_slice(&p2);
    expected_ag1[4096 * 5 + 128..4096 * 5 + 640].copy_from_slice(&p3);

    assert_eq!(read_file_fast(&img, "ag1", "/big.bin").unwrap(), expected_ag1);
    assert_full_parity(&img, &["ag1", "main"], &["s_base"]);

    // Consecutive WAL-on-WAL writes on main WITH --max-bytes quota
    let m1 = vec![0xC1u8; 4096];
    let m2 = vec![0xC2u8; 4096];
    assert!(try_fast_write_file_v2(&img, "main", "/big.bin", 4096 * 12, &m1, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "main", "/big.bin", 4096 * 400, &m2, true, None).unwrap().is_some());
    expected_main[4096 * 12..4096 * 13].copy_from_slice(&m1);
    expected_main[4096 * 400..4096 * 401].copy_from_slice(&m2);

    assert_eq!(read_file_fast(&img, "main", "/big.bin").unwrap(), expected_main);
    assert_full_parity(&img, &["ag1", "main"], &["s_base"]);

    // Merge ag1 into ag2 (preserving LazyBlockRef::Overlay) & verify inspect/quota parity
    let mrep = try_fast_merge_branches(&img, "ag1", "ag2", MergeStrategy::Theirs, None).unwrap().unwrap();
    assert!(mrep.committed);
    assert_eq!(read_file_fast(&img, "ag2", "/big.bin").unwrap(), expected_ag1);
    assert_full_parity(&img, &["ag1", "ag2", "main"], &["s_base"]);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r17_22_2_delta3_tag2_block_patch_export_import_and_tamper_rejection() {
    let (img_src, mut expected) = seed_large_volume("22_2_src");
    let img_dst = tmp_path("22_2_dst", "img");
    std::fs::copy(&img_src, &img_dst).unwrap();

    let p1 = vec![0xD1u8; 4096];
    let p2 = vec![0xD2u8; 4096];
    assert!(try_fast_write_file_v2(&img_src, "ag1", "/big.bin", 4096 * 7, &p1, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img_src, "ag1", "/big.bin", 4096 * 410, &p2, true, None).unwrap().is_some());
    expected[4096 * 7..4096 * 8].copy_from_slice(&p1);
    expected[4096 * 410..4096 * 411].copy_from_slice(&p2);

    let arc = tmp_path("22_2_arc", "delta3");
    let erep = export_stream_fast(&img_src, "ag1", Some("s_base"), &arc).unwrap();
    assert_eq!(erep.exported_extents, 2);
    assert!(erep.archive_bytes < 12 * 1024, "Tag 2 patch archive must be compact, got {}B", erep.archive_bytes);

    // Fast WAL import as branch AND as snapshot onto destination volume
    let irep_b = import_stream_fast(&img_dst, &arc, "imp_br", true).unwrap();
    assert!(irep_b.as_branch && irep_b.is_incremental && irep_b.imported_extents == 2);
    assert_eq!(read_file_fast(&img_dst, "imp_br", "/big.bin").unwrap(), expected);
    assert_full_parity(&img_dst, &["imp_br", "main"], &["s_base"]);

    let irep_s = import_stream_fast(&img_dst, &arc, "imp_sn", false).unwrap();
    assert!(!irep_s.as_branch && irep_s.is_incremental);
    assert_eq!(read_file_fast(&img_dst, "imp_sn", "/big.bin").unwrap(), expected);
    assert_full_parity(&img_dst, &["imp_br", "main"], &["s_base", "imp_sn"]);

    // Tamper 1 byte in archive -> must fail with Corruption
    let bad_arc = tmp_path("22_2_bad", "delta3");
    let mut raw = std::fs::read(&arc).unwrap();
    let last = raw.len() - 5;
    raw[last] ^= 0xAA;
    std::fs::write(&bad_arc, &raw).unwrap();
    assert!(import_stream_fast(&img_dst, &bad_arc, "bad_br", true).is_err());

    // Compact destination & re-verify full hydrated WAL replay of ImportDelta3 Tag 2
    {
        let (mut st, mut vs, _) = open_volume_image(&img_dst).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    assert_eq!(read_file_fast(&img_dst, "imp_br", "/big.bin").unwrap(), expected);
    assert!(run_fsck_image(&img_dst).unwrap().ok);

    let _ = std::fs::remove_file(&img_src);
    let _ = std::fs::remove_file(&img_dst);
    let _ = std::fs::remove_file(&arc);
    let _ = std::fs::remove_file(&bad_arc);
}

#[test]
fn r17_23_1_safety_snap_and_full_branch_paired_cancel_plus_case_b_guard() {
    let (img, _) = seed_large_volume("23_1");
    assert!(try_fast_write_file_v2(&img, "ag1", "/n1.bin", 0, &[0xE1u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&img, "ag1", "s_tmp", SnapshotCreateOpts::default()).unwrap().is_some());

    // Merge ag1 -> ag2 (makes ag2 FULL), then delete FULL ag2
    let m2 = try_fast_merge_branches(&img, "ag1", "ag2", MergeStrategy::Theirs, None).unwrap().unwrap();
    assert!(m2.committed);
    assert!(try_fast_delete_branch(&img, "ag2", false).unwrap().is_some());
    assert_full_parity(&img, &["main", "ag1"], &["s_base"]);

    // Merge ag1 -> main, unpin safety-merge, delete via retention
    let mm = try_fast_merge_branches(&img, "ag1", "main", MergeStrategy::Theirs, None).unwrap().unwrap();
    let sm_name = mm.safety_snapshot.unwrap();
    assert!(try_fast_set_snapshot_pin(&img, &sm_name, false).unwrap().is_some());
    let ret = try_fast_apply_retention_v2(&img, & RetentionPolicy { keep_last_n: Some(0), max_age_secs: None }, None).unwrap().unwrap();
    assert!(ret.deleted_snapshots.contains(&sm_name));
    assert!(ret.deleted_snapshots.contains(&"s_tmp".to_string()));
    assert_full_parity(&img, &["main", "ag1"], &["s_base"]);

    // Case B: ag1 overwrites pre-ckpt /cfg1.json -> promote ag1 -> unpin & delete safety -> s_base must own old /cfg1.json!
    let (img_b, _) = seed_large_volume("23_1_cb");
    assert!(try_fast_write_file_v2(&img_b, "ag1", "/cfg1.json", 0, b"{\"k\":999}", true, None).unwrap().is_some());
    let sp_name = try_fast_promote_branch(&img_b, "ag1", "main", None).unwrap().unwrap();
    assert!(try_fast_set_snapshot_pin(&img_b, &sp_name, false).unwrap().is_some());
    assert!(try_fast_delete_snapshot(&img_b, &sp_name, false).unwrap().is_some());
    assert!(inspect_snapshot_fast(&img_b, "s_base").unwrap().exclusive_bytes > 0);
    assert_full_parity(&img_b, &["main", "ag1"], &["s_base"]);

    let _ = std::fs::remove_file(&img);
    let _ = std::fs::remove_file(&img_b);
}

#[test]
fn r17_23_2_post_main_overwrite_snap_delete_both_orders_parity() {
    // Case 2A: main overwrites pre-ckpt /cfg1.json -> create snap s_ow -> retention deletes s_ow
    let (img_a, _) = seed_large_volume("23_2_a");
    assert!(try_fast_write_file_v2(&img_a, "main", "/cfg1.json", 0, b"{\"k\":100}", true, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&img_a, "main", "s_ow", SnapshotCreateOpts::default()).unwrap().is_some());
    let ret_a = try_fast_apply_retention_v2(&img_a, & RetentionPolicy { keep_last_n: Some(0), max_age_secs: None }, None).unwrap().unwrap();
    assert!(ret_a.deleted_snapshots.contains(&"s_ow".to_string()));
    assert_eq!(inspect_snapshot_fast(&img_a, "s_base").unwrap().exclusive_bytes, 7);
    assert_eq!(inspect_branch_fast(&img_a, "main").unwrap().exclusive_cow_bytes, 9);
    assert_full_parity(&img_a, &["main", "ag1"], &["s_base"]);

    // Case 2B: create snap s_pre BEFORE main overwrites /cfg1.json -> delete s_pre
    let (img_b, _) = seed_large_volume("23_2_b");
    assert!(try_fast_create_snapshot(&img_b, "main", "s_pre", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img_b, "main", "/cfg1.json", 0, b"{\"k\":200}", true, None).unwrap().is_some());
    let ret_b = try_fast_apply_retention_v2(&img_b, & RetentionPolicy { keep_last_n: Some(0), max_age_secs: None }, None).unwrap().unwrap();
    assert!(ret_b.deleted_snapshots.contains(&"s_pre".to_string()));
    assert_eq!(inspect_snapshot_fast(&img_b, "s_base").unwrap().exclusive_bytes, 7);
    assert_eq!(inspect_branch_fast(&img_b, "main").unwrap().exclusive_cow_bytes, 9);
    assert_full_parity(&img_b, &["main", "ag1"], &["s_base"]);

    let _ = std::fs::remove_file(&img_a);
    let _ = std::fs::remove_file(&img_b);
}
