use rafs_core::{MergeStrategy, QuotaPolicy, RafsError, RetentionPolicy};
use rafs_engine::{
    apply_retention, compute_branch_usage, compute_branch_usage_fast, create_snapshot,
    create_volume_image, fork_branch, inspect_branch, inspect_branch_fast, inspect_snapshot,
    inspect_snapshot_fast, open_volume_image, open_volume_image_readonly,
    open_volume_summary_readonly, persist_full_checkpoint, reap_expired_branches,
    rollback_branch_to_snapshot, run_fsck_image, set_branch_quota, try_export_stream_fast,
    try_fast_apply_retention_v2, try_fast_import_host_dir, try_fast_import_stream_v3,
    try_fast_merge_branches, try_fast_promote_branch, try_fast_reap_expired_branches_v2,
    try_fast_write_file_v2, write_file_cow, BranchForkOpts, SnapshotCreateOpts,
};
use std::path::PathBuf;

fn unique_blocks(seed: u8, n: usize) -> Vec<u8> {
    let mut out = vec![seed; n * 4096];
    for b in 0..n {
        out[b * 4096] = seed;
        out[b * 4096 + 1] = b as u8;
        out[b * 4096 + 2] = (b >> 8) as u8;
    }
    out
}

fn tmp_path(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r15_fp_{tag}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn seed_base_volume(img: &std::path::Path) {
    create_volume_image(img, Some(32 * 1024 * 1024), true).unwrap();
    let (mut store, mut state, _) = open_volume_image(img).unwrap();
    let mut tree = state.branches["main"].tree.clone();
    for i in 0..8u8 {
        let data = vec![i.wrapping_add(11); 4096];
        let (t2, _) = write_file_cow(&tree, &mut store, &format!("/f{i}.bin"), 0, &data, true, true, 1).unwrap();
        tree = t2;
    }
    state.branches.get_mut("main").unwrap().tree = tree;
    create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag3", BranchForkOpts::default()).unwrap();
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
fn r15_12_1_post_rollback_chain_dirty_retention_reap_inspect_write_parity() {
    let img = tmp_path("12_1_base");
    seed_base_volume(&img);
    assert!(try_fast_write_file_v2(&img, "ag1", "/a1.bin", 0, &[0xB1u8; 8192], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag2", "/a2.bin", 0, &[0xB2u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag_q", "/aq.bin", 0, &[0xB3u8; 4096], true, None).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_ag1", SnapshotCreateOpts::default()).unwrap();
        create_snapshot(&mut store, &mut state, "ag2", "s_tmp", SnapshotCreateOpts::default()).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "ag1", "/a1_after.bin", 0, &[0xB4u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "main", "/m_after.bin", 0, &[0xB5u8; 4096], true, None).unwrap().is_some());

    // 1. Rollback overlay ag1 -> s_ag1, verify stats/inspect/quota/write/dirty-retention parity
    let img_rb1 = tmp_path("12_1_rb_ag1");
    std::fs::copy(&img, &img_rb1).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img_rb1).unwrap();
        rollback_branch_to_snapshot(&mut store, &mut state, "ag1", "s_ag1", None).unwrap();
    }
    assert_branch_and_quota_parity(&img_rb1, "ag1");
    assert_snap_and_summary_parity(&img_rb1, "s_base");
    assert!(try_fast_write_file_v2(&img_rb1, "ag1", "/a1_post_rb.bin", 0, &[0xB6u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_rb1, "ag1");

    let img_rb1_slow = tmp_path("12_1_rb_ag1_slow");
    std::fs::copy(&img_rb1, &img_rb1_slow).unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let r_fast = try_fast_apply_retention_v2(&img_rb1, &pol, None).unwrap().expect("post-rollback retention fast path");
    let (mut s2, mut st2, _) = open_volume_image(&img_rb1_slow).unwrap();
    let r_slow = apply_retention(&mut s2, &mut st2, &pol, None).unwrap();
    assert_eq!(r_fast.deleted_snapshots, r_slow.deleted_snapshots);
    assert!(run_fsck_image(&img_rb1).unwrap().ok);

    // 2. Rollback full main -> s_base, verify main inspect/quota/stats + dirty lease reap parity
    let img_rbm = tmp_path("12_1_rb_main");
    std::fs::copy(&img, &img_rbm).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img_rbm).unwrap();
        rollback_branch_to_snapshot(&mut store, &mut state, "main", "s_base", None).unwrap();
    }
    assert_branch_and_quota_parity(&img_rbm, "main");
    assert_snap_and_summary_parity(&img_rbm, "s_base");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let img_rbm_slow = tmp_path("12_1_rb_main_slow");
    std::fs::copy(&img_rbm, &img_rbm_slow).unwrap();
    let reap_fast = try_fast_reap_expired_branches_v2(&img_rbm, None).unwrap().expect("post-main-rollback reap fast path");
    let (mut s3, mut st3, _) = open_volume_image(&img_rbm_slow).unwrap();
    let reap_slow = reap_expired_branches(&mut s3, &mut st3, None).unwrap();
    assert_eq!(reap_fast.reaped_branches, reap_slow.reaped_branches);
    assert!(run_fsck_image(&img_rbm).unwrap().ok);

    for p in [&img, &img_rb1, &img_rb1_slow, &img_rbm, &img_rbm_slow] {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn r15_12_2_multimerge_writemerge_mergeag2_and_import_delta3_branch_parity() {
    let img = tmp_path("12_2_base");
    seed_base_volume(&img);
    assert!(try_fast_write_file_v2(&img, "ag1", "/g1.bin", 0, &[0xC1u8; 8192], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag2", "/g2.bin", 0, &[0xC2u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag3", "/g3.bin", 0, &[0xC3u8; 4096], true, None).unwrap().is_some());

    // 1. 2nd merge on main
    let img_2m = tmp_path("12_2_2merge");
    std::fs::copy(&img, &img_2m).unwrap();
    assert!(try_fast_merge_branches(&img_2m, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());
    assert!(try_fast_merge_branches(&img_2m, "ag2", "main", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_2m, "main");
    assert_snap_and_summary_parity(&img_2m, "s_base");
    assert!(run_fsck_image(&img_2m).unwrap().ok);

    // 2. write-main + merge + write-main
    let img_wm = tmp_path("12_2_wmerge");
    std::fs::copy(&img, &img_wm).unwrap();
    assert!(try_fast_write_file_v2(&img_wm, "main", "/mw1.bin", 0, &[0xC4u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_merge_branches(&img_wm, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_wm, "main");
    assert!(try_fast_write_file_v2(&img_wm, "main", "/mw2.bin", 0, &[0xC5u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_wm, "main");
    assert!(run_fsck_image(&img_wm).unwrap().ok);

    // 3. merge ag1 -> overlay ag2 (converted to full)
    let img_ag2 = tmp_path("12_2_merge_ag2");
    std::fs::copy(&img, &img_ag2).unwrap();
    assert!(try_fast_merge_branches(&img_ag2, "ag1", "ag2", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_ag2, "ag2");
    assert!(run_fsck_image(&img_ag2).unwrap().ok);

    // 4. export RAFSDELTA3 -> import --as-branch -> inspect/quota/quota-write parity
    let d3_file = tmp_path("12_2_delta3");
    assert!(try_export_stream_fast(&img, "ag3", Some("s_base"), &d3_file).unwrap().is_some());
    let img_imp = tmp_path("12_2_impd3");
    seed_base_volume(&img_imp);
    assert!(try_fast_import_stream_v3(&img_imp, &d3_file, "br_d3", true).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&img_imp).unwrap();
        set_branch_quota(&mut store, &mut state, "br_d3", QuotaPolicy { max_exclusive_bytes: Some(16384), max_inodes: None }).unwrap();
    }
    assert_branch_and_quota_parity(&img_imp, "br_d3");
    assert!(try_fast_write_file_v2(&img_imp, "br_d3", "/more.bin", 0, &[0xC6u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_imp, "br_d3");
    assert!(run_fsck_image(&img_imp).unwrap().ok);

    for p in [&img, &img_2m, &img_wm, &img_ag2, &d3_file, &img_imp] {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn r15_13_1_and_13_2_full_and_overlay_quota_write_impdir_merge_promote_parity() {
    let img = tmp_path("13_base");
    seed_base_volume(&img);
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        set_branch_quota(&mut store, &mut state, "main", QuotaPolicy { max_exclusive_bytes: Some(12288), max_inodes: None }).unwrap();
        set_branch_quota(&mut store, &mut state, "ag2", QuotaPolicy { max_exclusive_bytes: Some(12288), max_inodes: None }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }

    // 1. 13-1: main write + overwrite + QuotaExceeded + import-dir pass & QuotaExceeded
    let img_w = tmp_path("13_1_write");
    std::fs::copy(&img, &img_w).unwrap();
    assert!(try_fast_write_file_v2(&img_w, "main", "/w1.bin", 0, &[0xD1u8; 4096], true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img_w, "main", "/f0.bin", 0, &[0xD2u8; 4096], true, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_w, "main");
    let err = try_fast_write_file_v2(&img_w, "main", "/over.bin", 0, &unique_blocks(0xD3, 2), true, None).unwrap_err();
    assert!(matches!(err, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }), "unexpected err: {err:?}");
    assert_branch_and_quota_parity(&img_w, "main");

    let host_ok = std::env::temp_dir().join(format!("rafs_r15_imp_ok_{}", std::process::id()));
    let host_over = std::env::temp_dir().join(format!("rafs_r15_imp_over_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&host_ok);
    let _ = std::fs::remove_dir_all(&host_over);
    std::fs::create_dir_all(&host_ok).unwrap();
    std::fs::create_dir_all(&host_over).unwrap();
    std::fs::write(host_ok.join("k.bin"), vec![0xD4u8; 4096]).unwrap();
    std::fs::write(host_over.join("big.bin"), unique_blocks(0xD5, 2)).unwrap();
    let rep = try_fast_import_host_dir(&img_w, "main", &host_ok, "/imp").unwrap().expect("fast import-dir on main quota");
    assert_eq!(rep.files_imported, 1);
    let err2 = try_fast_import_host_dir(&img_w, "main", &host_over, "/imp2").unwrap_err();
    assert!(matches!(err2, RafsError::QuotaExceeded { limit: 12288, .. }), "unexpected err2: {err2:?}");
    assert_branch_and_quota_parity(&img_w, "main");
    assert!(run_fsck_image(&img_w).unwrap().ok);

    // 2. 13-2: quota merge & promote onto main and overlay ag2 (pass + QuotaExceeded atomic reject)
    let img_q = tmp_path("13_2_quota_mp");
    std::fs::copy(&img, &img_q).unwrap();
    assert!(try_fast_write_file_v2(&img_q, "ag1", "/s1.bin", 0, &unique_blocks(0xE1, 2), true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img_q, "ag3", "/big3.bin", 0, &unique_blocks(0xE2, 4), true, None).unwrap().is_some());

    // Reject merge ag3 -> main (16384 > 12288) & promote ag3 -> main (16384 > 12288)
    let em = try_fast_merge_branches(&img_q, "ag3", "main", MergeStrategy::Abort, None).unwrap_err();
    assert!(matches!(em, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }), "em={em:?}");
    let ep = try_fast_promote_branch(&img_q, "ag3", "main", None).unwrap_err();
    assert!(matches!(ep, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }), "ep={ep:?}");
    // Reject merge ag3 -> overlay ag2 & promote ag3 -> overlay ag2
    let em2 = try_fast_merge_branches(&img_q, "ag3", "ag2", MergeStrategy::Abort, None).unwrap_err();
    assert!(matches!(em2, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }), "em2={em2:?}");
    let ep2 = try_fast_promote_branch(&img_q, "ag3", "ag2", None).unwrap_err();
    assert!(matches!(ep2, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }), "ep2={ep2:?}");

    // Pass merge ag1 -> main, promote ag1 -> main, merge ag1 -> ag2, promote ag1 -> ag2
    let img_m1 = tmp_path("13_2_m_main");
    let img_p1 = tmp_path("13_2_p_main");
    let img_m2 = tmp_path("13_2_m_ag2");
    let img_p2 = tmp_path("13_2_p_ag2");
    for dst in [&img_m1, &img_p1, &img_m2, &img_p2] {
        std::fs::copy(&img_q, dst).unwrap();
    }
    assert!(try_fast_merge_branches(&img_m1, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_m1, "main");
    assert!(run_fsck_image(&img_m1).unwrap().ok);

    assert!(try_fast_promote_branch(&img_p1, "ag1", "main", None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_p1, "main");
    assert!(run_fsck_image(&img_p1).unwrap().ok);

    assert!(try_fast_merge_branches(&img_m2, "ag1", "ag2", MergeStrategy::Abort, None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_m2, "ag2");
    assert!(run_fsck_image(&img_m2).unwrap().ok);

    assert!(try_fast_promote_branch(&img_p2, "ag1", "ag2", None).unwrap().is_some());
    assert_branch_and_quota_parity(&img_p2, "ag2");
    assert!(run_fsck_image(&img_p2).unwrap().ok);

    let _ = std::fs::remove_dir_all(&host_ok);
    let _ = std::fs::remove_dir_all(&host_over);
    for p in [&img, &img_w, &img_q, &img_m1, &img_p1, &img_m2, &img_p2] {
        let _ = std::fs::remove_file(p);
    }
}
