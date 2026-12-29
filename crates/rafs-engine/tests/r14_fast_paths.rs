use rafs_core::{MergeStrategy, RetentionPolicy};
use rafs_engine::{
    apply_retention, compute_branch_usage, compute_branch_usage_fast, create_snapshot,
    create_volume_image, export_stream, fork_branch, import_stream, inspect_branch,
    inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast, open_volume_image,
    open_volume_image_readonly, open_volume_summary_readonly, persist_full_checkpoint,
    read_file_all, reap_expired_branches, run_fsck_image, try_export_stream_fast,
    try_fast_apply_retention_v2, try_fast_clone_file, try_fast_import_stream_v3,
    try_fast_merge_branches, try_fast_promote_branch, try_fast_reap_expired_branches_v2,
    try_fast_reset_branch, try_fast_write_file_v2, write_file_cow, BranchForkOpts,
    SnapshotCreateOpts,
};
use std::path::PathBuf;

fn tmp_img(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r14_fp_{tag}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn seed_base_volume(img: &std::path::Path, dedup: bool) {
    create_volume_image(img, Some(32 * 1024 * 1024), dedup).unwrap();
    let (mut store, mut state, _) = open_volume_image(img).unwrap();
    let mut tree = state.branches["main"].tree.clone();
    for i in 0..8u8 {
        let data = vec![i.wrapping_add(1); 4096];
        let (t2, _) = write_file_cow(&tree, &mut store, &format!("/f{i}.bin"), 0, &data, true, dedup, 1).unwrap();
        tree = t2;
    }
    state.branches.get_mut("main").unwrap().tree = tree;
    create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
    let mut qopts = BranchForkOpts::default();
    qopts.ttl_secs = Some(1);
    fork_branch(&mut store, &mut state, "s_base", "ag_q", qopts).unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
}

fn assert_branch_and_quota_parity(img: &std::path::Path, branch: &str) {
    let bi_fast = inspect_branch_fast(img, branch).unwrap();
    let qs_fast = compute_branch_usage_fast(img, branch).unwrap();
    let (store, state, _) = open_volume_image_readonly(img).unwrap();
    let bi_slow = inspect_branch(&store, &state, branch).unwrap();
    let qs_slow = compute_branch_usage(&store, &state, branch).unwrap();
    assert_eq!(bi_fast, bi_slow, "branch inspect parity failed for {branch}");
    assert_eq!(qs_fast, qs_slow, "quota usage parity failed for {branch}");
}

fn assert_snap_and_summary_parity(img: &std::path::Path, snap: &str) {
    let si_fast = inspect_snapshot_fast(img, snap).unwrap();
    let sum_fast = open_volume_summary_readonly(img).unwrap();
    let (store, state, _) = open_volume_image_readonly(img).unwrap();
    let si_slow = inspect_snapshot(&store, &state, snap).unwrap();
    assert_eq!(si_fast, si_slow, "snapshot inspect parity failed for {snap}");
    assert_eq!(sum_fast.live_extents, store.extents.len());
    assert_eq!(sum_fast.live_extent_bytes, store.live_extent_bytes);
    assert_eq!(sum_fast.free_slots_count, store.free_slots.len());
}

#[test]
fn r14_07_1_post_merge_and_post_promote_stats_retention_reap_inspect_parity() {
    let img = tmp_img("071_base");
    seed_base_volume(&img, true);
    assert!(try_fast_write_file_v2(&img, "ag1", "/ag1.bin", 0, &[0xA1u8; 8192], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag2", "/ag2.bin", 0, &[0xA2u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag_q", "/agq.bin", 0, &[0xA3u8; 4096], true, None).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "ag2", "s_tmp", SnapshotCreateOpts::default()).unwrap();
    }

    // 1. Merge ag1 -> main: check stats, s_base, ag1, main, AND dirty retention fast-vs-slow!
    let img_m = tmp_img("071_merge");
    std::fs::copy(&img, &img_m).unwrap();
    assert!(try_fast_merge_branches(&img_m, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_m, "ag1");
    assert_branch_and_quota_parity(&img_m, "main");
    assert_snap_and_summary_parity(&img_m, "s_base");

    let img_m_slow = tmp_img("071_merge_slow");
    std::fs::copy(&img_m, &img_m_slow).unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let ret_fast = try_fast_apply_retention_v2(&img_m, &pol, None).unwrap().expect("fast retention must hit post-merge");
    let (mut s2, mut st2, _) = open_volume_image(&img_m_slow).unwrap();
    let ret_slow = apply_retention(&mut s2, &mut st2, &pol, None).unwrap();
    assert_eq!(ret_fast.deleted_snapshots, ret_slow.deleted_snapshots);
    assert_eq!(ret_fast.kept_snapshots, ret_slow.kept_snapshots);
    assert_eq!(ret_fast.gc, ret_slow.gc);
    assert!(run_fsck_image(&img_m).unwrap().ok);

    // 2. Promote ag1 -> main: check stats, s_base, ag1, main, AND dirty lease reap fast-vs-slow!
    let img_p = tmp_img("071_prom");
    std::fs::copy(&img, &img_p).unwrap();
    assert!(try_fast_promote_branch(&img_p, "ag1", "main", None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_p, "ag1");
    assert_branch_and_quota_parity(&img_p, "main");
    assert_snap_and_summary_parity(&img_p, "s_base");

    let img_p_slow = tmp_img("071_prom_slow");
    std::fs::copy(&img_p, &img_p_slow).unwrap();
    let far_future = u64::MAX / 2;
    let reap_fast = try_fast_reap_expired_branches_v2(&img_p, Some(far_future)).unwrap().expect("fast reap must hit post-promote");
    let (mut s3, mut st3, _) = open_volume_image(&img_p_slow).unwrap();
    let reap_slow = reap_expired_branches(&mut s3, &mut st3, Some(far_future)).unwrap();
    assert_eq!(reap_fast.reaped_branches, reap_slow.reaped_branches);
    assert_eq!(reap_fast.gc, reap_slow.gc);
    assert!(run_fsck_image(&img_p).unwrap().ok);

    for p in [&img, &img_m, &img_m_slow, &img_p, &img_p_slow] { let _ = std::fs::remove_file(p); }
}

#[test]
fn r14_07_2_full_branch_main_write_overwrite_dedup_inspect_quota_parity() {
    let img = tmp_img("072_main");
    seed_base_volume(&img, true);
    // Write new file + overwrite existing pre-ckpt file + dedup-hit write on main!
    assert!(try_fast_write_file_v2(&img, "main", "/new_main.bin", 0, &[0xBBu8; 8192], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "main", "/f0.bin", 0, &[0xCCu8; 512], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "main", "/dup_main.bin", 0, &[2u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img, "main");
    assert_snap_and_summary_parity(&img, "s_base");
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r14_08_1_post_clone_and_post_dirty_reset_full_parity() {
    let img = tmp_img("081_cr");
    seed_base_volume(&img, true);
    assert!(try_fast_write_file_v2(&img, "ag1", "/u1.bin", 0, &[0xD1u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "ag1", "/f1.bin", "/f1_clone.bin", None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "ag1", "/u1.bin", "/u1_clone.bin", None).unwrap().is_some());
    // Overwrite pre-ckpt file post-clone MUST hit fast_write_dedup!
    assert!(try_fast_write_file_v2(&img, "ag1", "/f2.bin", 0, &[0xD2u8; 1024], true, None).unwrap().is_some());
    // Clone overwriting an existing file on ag1
    assert!(try_fast_clone_file(&img, "ag1", "/u1.bin", "/f3.bin", None).unwrap().is_some());

    assert_branch_and_quota_parity(&img, "ag1");
    assert_snap_and_summary_parity(&img, "s_base");
    assert!(run_fsck_image(&img).unwrap().ok);

    // Dirty reset ag1 -> inspect/quota/snap/stats parity + subsequent fast write!
    assert!(try_fast_reset_branch(&img, "ag1").unwrap().is_some());
    assert_branch_and_quota_parity(&img, "ag1");
    assert_snap_and_summary_parity(&img, "s_base");
    assert!(try_fast_write_file_v2(&img, "ag1", "/after_reset.bin", 0, &[0xD3u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img, "ag1");
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r14_08_2_no_dedup_delta3_fast_export_and_import_parity_including_base_sha_reuse() {
    let src_img = tmp_img("082_src");
    let dst_fast = tmp_img("082_dst_fast");
    let dst_slow = tmp_img("082_dst_slow");
    seed_base_volume(&src_img, false);
    std::fs::copy(&src_img, &dst_fast).unwrap();
    std::fs::copy(&src_img, &dst_slow).unwrap();

    // On --no-dedup src_img ag1: write 1 brand-new file + 1 file with IDENTICAL bytes as /f0.bin in s_base!
    let mut fresh_2blk = vec![0xE1u8; 4096]; fresh_2blk.extend_from_slice(&[0xE2u8; 4096]);
    assert!(try_fast_write_file_v2(&src_img, "ag1", "/fresh.bin", 0, &fresh_2blk, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&src_img, "ag1", "/same_as_f0.bin", 0, &[1u8; 4096], true, None).unwrap().is_some());

    let out_fast = std::env::temp_dir().join(format!("r14_082_fast_{}.delta", std::process::id()));
    let out_slow = std::env::temp_dir().join(format!("r14_082_slow_{}.delta", std::process::id()));
    let rep_fast = try_export_stream_fast(&src_img, "ag1", Some("s_base"), &out_fast)
        .unwrap()
        .expect("--no-dedup fast export MUST hit fast path");
    let (s_ro, mut st_ro, _) = open_volume_image_readonly(&src_img).unwrap();
    let rep_slow = export_stream(&s_ro, &mut st_ro, "ag1", Some("s_base"), &out_slow).unwrap();

    // Fast export must skip /same_as_f0.bin's SHA (found in s_base under a different ExtentId!) and export only /fresh.bin (2 extents).
    assert_eq!(rep_fast.exported_extents, rep_slow.exported_extents);
    assert_eq!(rep_fast.skipped_base_extents, rep_slow.skipped_base_extents);
    assert_eq!(rep_fast.exported_extents, 2);

    // Import delta3 into --no-dedup destination (both snapshot and branch) via fast path vs slow path!
    let imp_snap = try_fast_import_stream_v3(&dst_fast, &out_fast, "s_imp", false)
        .unwrap()
        .expect("--no-dedup fast import (snap) MUST hit fast path");
    let imp_br = try_fast_import_stream_v3(&dst_fast, &out_fast, "br_imp", true)
        .unwrap()
        .expect("--no-dedup fast import (branch) MUST hit fast path");
    let (mut ds, mut dst_st, _) = open_volume_image(&dst_slow).unwrap();
    let imp_slow = import_stream(&mut ds, &mut dst_st, &out_fast, "s_imp", false).unwrap();

    assert_eq!(imp_snap.root_hash, imp_slow.root_hash);
    assert_eq!(imp_br.root_hash, imp_slow.root_hash);
    assert_eq!(imp_snap.imported_extents, 2);
    assert_eq!(imp_snap.reused_extents, 1);

    let (df_store, df_state, _) = open_volume_image_readonly(&dst_fast).unwrap();
    assert_eq!(read_file_all(&df_state.branches["br_imp"].tree, &df_store, "/fresh.bin").unwrap(), fresh_2blk);
    assert_eq!(read_file_all(&df_state.branches["br_imp"].tree, &df_store, "/same_as_f0.bin").unwrap(), vec![1u8; 4096]);
    assert_eq!(read_file_all(&df_state.snapshots["s_imp"].tree, &df_store, "/f0.bin").unwrap(), vec![1u8; 4096]);
    assert!(run_fsck_image(&dst_fast).unwrap().ok);

    for p in [&src_img, &dst_fast, &dst_slow, &out_fast, &out_slow] { let _ = std::fs::remove_file(p); }
}
