use rafs_core::{MergeStrategy, RetentionPolicy};
use rafs_engine::{
    changed_since_checkpoint, changed_since_checkpoint_fast, compute_branch_usage,
    compute_branch_usage_fast, create_snapshot, create_volume_image, diff_refs, diff_refs_fast,
    export_stream, export_stream_fast, import_stream_fast, inspect_branch,
    inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast, open_volume_handle,
    open_volume_image_readonly, open_volume_summary_readonly, persist_full_checkpoint,
    read_file_fast, run_fsck_image, try_fast_apply_retention_v2, try_fast_clone_file,
    try_fast_create_checkpoint, try_fast_create_snapshot, try_fast_delete_branch,
    try_fast_fork_branch, try_fast_merge_branches, try_fast_reset_branch, try_fast_set_snapshot_pin,
    try_fast_write_file_v2, vol_mkdir, vol_write_file, BranchForkOpts, CheckpointRequest,
    SnapshotCreateOpts, VolumeInner,
};
use std::path::PathBuf;

fn tmp_path(tag: &str, ext: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r18_fp_{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn make_large_seed(blocks: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; blocks * 4096];
    for i in 0..blocks {
        let off = i * 4096;
        let v = (i as u64).wrapping_add(seed);
        out[off..off + 8].copy_from_slice(&v.to_le_bytes());
        out[off + 4088..off + 4096].copy_from_slice(&(v ^ 0x5A5A_A5A5_1234_5678).to_le_bytes());
    }
    out
}

fn seed_5120_vol(p: &PathBuf, dedup: bool, seed: u64) -> Vec<u8> {
    create_volume_image(p, Some(32 * 1024 * 1024), dedup).unwrap();
    let big = make_large_seed(5120, seed);
    let (vol, _) = open_volume_handle(p).unwrap();
    vol_write_file(&vol, "main", "/weights.bin", 0, &big, true, None).unwrap();
    vol_mkdir(&vol, "main", "/meta", 0o755, false, None).unwrap();
    for i in 0..6 {
        vol_write_file(&vol, "main", &format!("/meta/c{i}.json"), 0, format!("{{\"i\":{i}}}").as_bytes(), true, None).unwrap();
    }
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        create_snapshot(store, state, "main", "s_base", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    big
}

#[test]
fn r18_27_1_large_clone_inspect_quota_stats_retention_reset_merge_write_parity() {
    let p = tmp_path("27_1", "img");
    let _big = seed_5120_vol(&p, true, 100);
    let patch1 = vec![0x11u8; 4096];
    let patch2 = vec![0x22u8; 4096];

    assert!(try_fast_fork_branch(&p, "s_base", "ag1", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/weights.bin", 4096, &patch1, false, None).unwrap().is_some());
    assert!(try_fast_clone_file(&p, "ag1", "/weights.bin", "/w_clone.bin", None).unwrap().is_some());

    // Parity against slow open_volume_image_readonly for inspect, quota, stats, retention
    let fast_ins = inspect_branch_fast(&p, "ag1").unwrap();
    let fast_q = compute_branch_usage_fast(&p, "ag1").unwrap();
    let fast_sum = open_volume_summary_readonly(&p).unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(10), max_age_secs: None };
    let fast_ret = try_fast_apply_retention_v2(&p, &pol, None).unwrap().expect("tree-dirty retention fast path");
    let (slow_st, slow_vs, _) = open_volume_image_readonly(&p).unwrap();
    let slow_ins = inspect_branch(&slow_st, &slow_vs, "ag1").unwrap();
    let slow_q = compute_branch_usage(&slow_st, &slow_vs, "ag1").unwrap();
    assert_eq!(fast_ins, slow_ins);
    assert_eq!(fast_q, slow_q);
    assert_eq!(fast_sum.live_extents, slow_st.extents.len());
    assert_eq!(fast_sum.live_extent_bytes, slow_st.live_extent_bytes);
    assert_eq!(fast_ret.gc.live_extents, slow_st.extents.len() as u64);
    assert_eq!(fast_ret.gc.live_bytes, slow_st.live_extent_bytes);

    // Double-overwrite same pre-ckpt block on /w_clone.bin then /weights.bin -> exact virtual own_extents + fsck ok
    assert!(try_fast_write_file_v2(&p, "ag1", "/w_clone.bin", 8192, &patch2, false, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/weights.bin", 8192, &patch2, false, None).unwrap().is_some());
    assert!(run_fsck_image(&p).unwrap().ok);

    // Merge ag1 -> main -> inspect main + stats + retention parity
    assert!(try_fast_merge_branches(&p, "ag1", "main", MergeStrategy::Abort, None).unwrap().is_some());
    let fast_main = inspect_branch_fast(&p, "main").unwrap();
    let (slow_st2, slow_vs2, _) = open_volume_image_readonly(&p).unwrap();
    assert_eq!(fast_main, inspect_branch(&slow_st2, &slow_vs2, "main").unwrap());
    assert_eq!(open_volume_summary_readonly(&p).unwrap().live_extents, slow_st2.extents.len());
    assert!(try_fast_apply_retention_v2(&p, &pol, None).unwrap().is_some());

    // Reset ag1 -> stats + retention parity + fsck ok
    assert!(try_fast_reset_branch(&p, "ag1").unwrap().is_some());
    let (slow_st3, _, _) = open_volume_image_readonly(&p).unwrap();
    assert_eq!(open_volume_summary_readonly(&p).unwrap().live_extents, slow_st3.extents.len());
    assert!(try_fast_apply_retention_v2(&p, &pol, None).unwrap().is_some());
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_27_2_merge_del_branch_retention_and_covering_snap_inspect_parity() {
    let p = tmp_path("27_2a", "img");
    let _big = seed_5120_vol(&p, true, 200);
    let patch1 = vec![0x33u8; 4096];

    assert!(try_fast_fork_branch(&p, "s_base", "ag1", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/weights.bin", 4096, &patch1, false, None).unwrap().is_some());
    let mrep = try_fast_merge_branches(&p, "ag1", "main", MergeStrategy::Abort, None).unwrap().unwrap();
    let safety = mrep.safety_snapshot.unwrap();
    assert!(try_fast_create_snapshot(&p, "main", "s_m2", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(try_fast_delete_branch(&p, "ag1", false).unwrap().is_some());
    assert!(try_fast_set_snapshot_pin(&p, &safety, false).unwrap().is_some());

    // Retention dry-run AND real deletion of BOTH safety-merge & s_m2 must hit fast path + pass fsck!
    let pol_keep = RetentionPolicy { keep_last_n: Some(10), max_age_secs: None };
    let r_keep = try_fast_apply_retention_v2(&p, &pol_keep, None).unwrap().expect("C13 fast retention");
    assert_eq!(r_keep.gc.live_extents, 5127);

    let pol_del = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let r_del = try_fast_apply_retention_v2(&p, &pol_del, None).unwrap().expect("T3f fast retention real delete");
    assert_eq!(r_del.deleted_snapshots.len(), 2);
    assert_eq!(r_del.gc.live_extents, 5127);
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);

    // G05a (uncovered excl=4096) & G05b (covered excl=0) snapshot inspect parity
    let p2 = tmp_path("27_2b", "img");
    let _ = seed_5120_vol(&p2, true, 300);
    assert!(try_fast_write_file_v2(&p2, "main", "/weights.bin", 4096, &patch1, false, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&p2, "main", "s_m1", SnapshotCreateOpts::default()).unwrap().is_some());
    let fast_sn = inspect_snapshot_fast(&p2, "s_base").unwrap();
    let (slow_st, slow_vs, _) = open_volume_image_readonly(&p2).unwrap();
    let slow_sn = inspect_snapshot(&slow_st, &slow_vs, "s_base").unwrap();
    assert_eq!(fast_sn, slow_sn);
    assert_eq!(fast_sn.exclusive_bytes, 4096);
    let _ = std::fs::remove_file(&p2);

    let p3 = tmp_path("27_2c", "img");
    let _ = seed_5120_vol(&p3, true, 400);
    assert!(try_fast_create_snapshot(&p3, "main", "s_m0", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p3, "main", "/weights.bin", 4096, &patch1, false, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&p3, "main", "s_m1", SnapshotCreateOpts::default()).unwrap().is_some());
    let fast_sn3 = inspect_snapshot_fast(&p3, "s_base").unwrap();
    let (slow_st3, slow_vs3, _) = open_volume_image_readonly(&p3).unwrap();
    assert_eq!(fast_sn3, inspect_snapshot(&slow_st3, &slow_vs3, "s_base").unwrap());
    assert_eq!(fast_sn3.exclusive_bytes, 0);
    let _ = std::fs::remove_file(&p3);
}

#[test]
fn r18_28_1_delta3_tag2_clone_overlay_to_overlay_and_nodedup_roundtrip() {
    let p_src = tmp_path("28_1_src", "img");
    let p_dst = tmp_path("28_1_dst", "img");
    let d_clone = tmp_path("28_1_cl", "delta");
    let d_ov = tmp_path("28_1_ov", "delta");
    let d_nd = tmp_path("28_1_nd", "delta");
    let p_nd = tmp_path("28_1_nd_src", "img");
    let p_nd_dst = tmp_path("28_1_nd_dst", "img");

    let _ = seed_5120_vol(&p_src, true, 500);
    std::fs::copy(&p_src, &p_dst).unwrap();
    let p1 = vec![0x44u8; 4096];
    let p2 = vec![0x55u8; 4096];

    // 1. Post-clone export/import (ag1 writes blk 1 + clones /w_clone.bin + writes blk 2)
    assert!(try_fast_fork_branch(&p_src, "s_base", "ag1", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p_src, "ag1", "/weights.bin", 4096, &p1, false, None).unwrap().is_some());
    assert!(try_fast_clone_file(&p_src, "ag1", "/weights.bin", "/w_clone.bin", None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p_src, "ag1", "/w_clone.bin", 8192, &p2, false, None).unwrap().is_some());
    let rep_cl = export_stream_fast(&p_src, "ag1", Some("s_base"), &d_clone).unwrap();
    assert!(rep_cl.archive_bytes < 16384, "clone delta3 should be tiny Tag 2, got {}", rep_cl.archive_bytes);
    assert_eq!(rep_cl.exported_extents, 2);
    import_stream_fast(&p_dst, &d_clone, "b_cl", true).unwrap();
    assert_eq!(read_file_fast(&p_src, "ag1", "/weights.bin").unwrap(), read_file_fast(&p_dst, "b_cl", "/weights.bin").unwrap());
    assert_eq!(read_file_fast(&p_src, "ag1", "/w_clone.bin").unwrap(), read_file_fast(&p_dst, "b_cl", "/w_clone.bin").unwrap());
    assert!(run_fsck_image(&p_dst).unwrap().ok);

    // 2. Diverged Overlay-to-Overlay export/import (ag2 from ag1)
    assert!(try_fast_fork_branch(&p_src, "s_base", "ag2", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p_src, "ag2", "/weights.bin", 12288, &p2, false, None).unwrap().is_some());
    let rep_ov = export_stream_fast(&p_src, "ag2", Some("ag1"), &d_ov).unwrap();
    assert!(rep_ov.archive_bytes < 16384, "ov->ov delta3 should be tiny Tag 2, got {}", rep_ov.archive_bytes);
    import_stream_fast(&p_src, &d_ov, "b_ov", true).unwrap();
    assert_eq!(read_file_fast(&p_src, "ag2", "/weights.bin").unwrap(), read_file_fast(&p_src, "b_ov", "/weights.bin").unwrap());
    assert!(run_fsck_image(&p_src).unwrap().ok);

    // 3. No-dedup export/import + parity vs slow export_stream
    let _ = seed_5120_vol(&p_nd, false, 600);
    std::fs::copy(&p_nd, &p_nd_dst).unwrap();
    assert!(try_fast_fork_branch(&p_nd, "s_base", "ag1", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p_nd, "ag1", "/weights.bin", 4096, &p1, false, None).unwrap().is_some());
    let rep_nd = export_stream_fast(&p_nd, "ag1", Some("s_base"), &d_nd).unwrap();
    let d_nd_slow = tmp_path("28_1_nd_slow", "delta");
    let (slow_st, mut slow_vs, _) = open_volume_image_readonly(&p_nd).unwrap();
    let rep_nd_slow = export_stream(&slow_st, &mut slow_vs, "ag1", Some("s_base"), &d_nd_slow).unwrap();
    assert_eq!(rep_nd.exported_extents, rep_nd_slow.exported_extents);
    assert_eq!(rep_nd.skipped_base_extents, rep_nd_slow.skipped_base_extents);
    assert!(rep_nd.archive_bytes < 16384);
    import_stream_fast(&p_nd_dst, &d_nd, "b_nd", true).unwrap();
    let mut exp = make_large_seed(5120, 600);
    exp[4096..8192].copy_from_slice(&p1);
    assert_eq!(read_file_fast(&p_nd_dst, "b_nd", "/weights.bin").unwrap(), exp);
    assert!(run_fsck_image(&p_nd_dst).unwrap().ok);

    for f in [p_src, p_dst, d_clone, d_ov, d_nd, d_nd_slow, p_nd, p_nd_dst] { let _ = std::fs::remove_file(&f); }
}

#[test]
fn r18_28_2_zero_hydration_diff_and_checkpoint_changed_since_parity() {
    let p = tmp_path("28_2", "img");
    let _ = seed_5120_vol(&p, true, 700);
    let p1 = vec![0x77u8; 4096];
    let p2 = vec![0x88u8; 4096];

    assert!(try_fast_fork_branch(&p, "s_base", "ag1", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_fork_branch(&p, "s_base", "ag2", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/weights.bin", 4096, &p1, false, None).unwrap().is_some());
    let ck = try_fast_create_checkpoint(&p, &CheckpointRequest {
        branch: "ag1".into(), agent_id: "a1".into(), task_id: "t1".into(),
        step: 1, tool_name: "edit".into(), reason: "step1".into(), pinned: false,
    }).unwrap().unwrap();
    assert!(try_fast_clone_file(&p, "ag1", "/weights.bin", "/w_clone.bin", None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/weights.bin", 12288, &p2, false, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag2", "/weights.bin", 8192, &p2, false, None).unwrap().is_some());

    let (_, slow_st, _) = open_volume_image_readonly(&p).unwrap();
    // 1. Slice -> Overlay + Added large clone
    assert_eq!(diff_refs_fast(&p, "s_base", "ag1").unwrap(), diff_refs(&slow_st, "s_base", "ag1").unwrap());
    // 2. Overlay -> Overlay (ag1 vs ag2)
    assert_eq!(diff_refs_fast(&p, "ag1", "ag2").unwrap(), diff_refs(&slow_st, "ag1", "ag2").unwrap());
    // 3. checkpoint changed-since (Overlay -> Overlay + Added clone)
    assert_eq!(
        changed_since_checkpoint_fast(&p, "ag1", &ck.id).unwrap(),
        changed_since_checkpoint(&slow_st, "ag1", &ck.id).unwrap(),
    );
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);
}
