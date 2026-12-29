use rafs_core::{MergeStrategy, RetentionPolicy};
use rafs_engine::{
    changed_since_checkpoint, changed_since_checkpoint_fast, compute_branch_usage,
    compute_branch_usage_fast, create_snapshot, create_volume_image, diff_refs, diff_refs_fast,
    inspect_branch, inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast,
    open_volume_handle, open_volume_image_readonly, persist_full_checkpoint, read_file_fast,
    run_fsck_image, try_export_stream_fast, try_fast_apply_retention_v2, try_fast_clone_file,
    try_fast_create_checkpoint, try_fast_create_snapshot, try_fast_delete_branch,
    try_fast_delete_snapshot, try_fast_fork_branch, try_fast_import_stream_v3,
    try_fast_merge_branches, try_fast_promote_branch, try_fast_set_snapshot_pin,
    try_fast_write_file_v2, vol_mkdir, vol_write_file, BranchForkOpts, CheckpointRequest,
    SnapshotCreateOpts, VolumeInner,
};
use std::path::{Path, PathBuf};

fn tmp_path(tag: &str, ext: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r19_fp_{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn make_large_seed(blocks: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; blocks * 4096];
    for i in 0..blocks {
        let off = i * 4096;
        let v = (i as u64).wrapping_add(seed);
        out[off..off + 8].copy_from_slice(&v.to_le_bytes());
        out[off + 4088..off + 4096].copy_from_slice(&(v ^ 0xA5A5_5A5A_1234_5678).to_le_bytes());
    }
    out
}

fn seed_vol(p: &Path, dedup: bool, blocks: usize, seed: u64) -> Vec<u8> {
    create_volume_image(p, Some(32 * 1024 * 1024), dedup).unwrap();
    let big = make_large_seed(blocks, seed);
    let (vol, _) = open_volume_handle(p).unwrap();
    vol_write_file(&vol, "main", "/weights.bin", 0, &big, true, None).unwrap();
    vol_mkdir(&vol, "main", "/meta", 0o755, false, None).unwrap();
    for i in 0..4 {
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

fn compact_vol(p: &Path) {
    let (vol, _) = open_volume_handle(p).unwrap();
    let mut g = vol.write();
    let VolumeInner { store, state, .. } = &mut *g;
    persist_full_checkpoint(store, state).unwrap();
}

fn assert_inspect_quota_parity(p: &Path, branches: &[&str], snaps: &[&str]) {
    let (store, state, _) = open_volume_image_readonly(p).unwrap();
    for &b in branches {
        let fast_b = inspect_branch_fast(p, b).unwrap();
        let slow_b = inspect_branch(&store, &state, b).unwrap();
        assert_eq!(fast_b, slow_b, "branch inspect parity mismatch for {b}");
        let fast_q = compute_branch_usage_fast(p, b).unwrap();
        let slow_q = compute_branch_usage(&store, &state, b).unwrap();
        assert_eq!(fast_q, slow_q, "branch quota parity mismatch for {b}");
    }
    for &s in snaps {
        let fast_s = inspect_snapshot_fast(p, s).unwrap();
        let slow_s = inspect_snapshot(&store, &state, s).unwrap();
        assert_eq!(fast_s, slow_s, "snapshot inspect parity mismatch for {s}");
    }
    assert!(run_fsck_image(p).unwrap().ok, "fsck failed");
}

#[test]
fn r19_32_1_ov2ov_tag2_import_2hop_delete_intermediate_and_nodedup_parity() {
    for (tag, dedup) in [("dedup", true), ("nodedup", false)] {
        let p = tmp_path(&format!("32_1_{tag}"), "img");
        let a1 = tmp_path(&format!("32_1_{tag}_1"), "delta3");
        let a2 = tmp_path(&format!("32_1_{tag}_2"), "delta3");
        let a3 = tmp_path(&format!("32_1_{tag}_3"), "delta3");
        let mut big = seed_vol(&p, dedup, 1024, 100);

        try_fast_fork_branch(&p, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
        let blk0 = vec![0x11u8; 4096];
        let blk1 = vec![0x22u8; 4096];
        let blk0_v2 = vec![0x33u8; 4096];
        try_fast_write_file_v2(&p, "ag1", "/weights.bin", 0, &blk0, false, None).unwrap().unwrap();
        try_fast_clone_file(&p, "ag1", "/weights.bin", "/wc.bin", None).unwrap().unwrap();

        let r1 = try_export_stream_fast(&p, "ag1", Some("s_base"), &a1).unwrap().unwrap();
        assert!(r1.archive_bytes < 32 * 1024);
        assert!(try_fast_import_stream_v3(&p, &a1, "s_c", false).unwrap().is_some());
        assert!(try_fast_import_stream_v3(&p, &a1, "b_c", true).unwrap().is_some());

        try_fast_write_file_v2(&p, "b_c", "/weights.bin", 4096, &blk1, false, None).unwrap().unwrap();
        let r2 = try_export_stream_fast(&p, "b_c", Some("s_c"), &a2).unwrap().unwrap();
        assert!(r2.archive_bytes < 32 * 1024);
        assert!(try_fast_import_stream_v3(&p, &a2, "s_ov", false).unwrap().is_some());
        assert!(try_fast_import_stream_v3(&p, &a2, "b_ov", true).unwrap().is_some());

        // 2nd hop Ov->Ov + overwrite blk 0 + delete intermediate snapshots s_c & s_ov
        try_fast_write_file_v2(&p, "b_ov", "/weights.bin", 0, &blk0_v2, false, None).unwrap().unwrap();
        let r3 = try_export_stream_fast(&p, "b_ov", Some("s_ov"), &a3).unwrap().unwrap();
        assert!(r3.archive_bytes < 32 * 1024);
        assert!(try_fast_import_stream_v3(&p, &a3, "b_ov2", true).unwrap().is_some());
        assert!(try_fast_import_stream_v3(&p, &a3, "s_ov2", false).unwrap().is_some());

        try_fast_delete_snapshot(&p, "s_c", true).unwrap().unwrap();
        try_fast_delete_snapshot(&p, "s_ov", true).unwrap().unwrap();

        big[0..4096].copy_from_slice(&blk0_v2);
        big[4096..8192].copy_from_slice(&blk1);
        assert_eq!(read_file_fast(&p, "b_ov2", "/weights.bin").unwrap(), big);
        assert_eq!(read_file_fast(&p, "s_ov2", "/weights.bin").unwrap(), big);
        assert_inspect_quota_parity(&p, &["main", "ag1", "b_c", "b_ov", "b_ov2"], &["s_base", "s_ov2"]);

        for f in [&p, &a1, &a2, &a3] { let _ = std::fs::remove_file(f); }
    }
}

#[test]
fn r19_32_2_post_clone_full_retention_and_promote_merge_safety_delete_inspect_quota_parity() {
    // 1. B7: post-main-clone retention delete WAL FULL snap s_mc
    let p1 = tmp_path("32_2_b7", "img");
    seed_vol(&p1, true, 1024, 200);
    try_fast_clone_file(&p1, "main", "/weights.bin", "/mc.bin", None).unwrap().unwrap();
    try_fast_create_snapshot(&p1, "main", "s_mc", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_create_snapshot(&p1, "main", "s_keep", SnapshotCreateOpts::default()).unwrap().unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(1), max_age_secs: None };
    let rep = try_fast_apply_retention_v2(&p1, &pol, None).unwrap().expect("B7 fast retention");
    assert!(rep.deleted_snapshots.contains(&"s_mc".to_string()));
    assert_inspect_quota_parity(&p1, &["main"], &["s_base", "s_keep"]);
    let _ = std::fs::remove_file(&p1);

    // 2. P2a/P2b: post-clone + merge -> retention delete safety / s_m2
    let p2 = tmp_path("32_2_p2", "img");
    seed_vol(&p2, true, 1024, 201);
    try_fast_fork_branch(&p2, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
    try_fast_clone_file(&p2, "ag1", "/weights.bin", "/wc.bin", None).unwrap().unwrap();
    try_fast_write_file_v2(&p2, "ag1", "/weights.bin", 0, &[0x44u8; 4096], false, None).unwrap().unwrap();
    let mrep = try_fast_merge_branches(&p2, "ag1", "main", MergeStrategy::Abort, None).unwrap().unwrap();
    let safety = mrep.safety_snapshot.unwrap();
    try_fast_create_snapshot(&p2, "main", "s_m2", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_delete_branch(&p2, "ag1", false).unwrap().unwrap();
    try_fast_set_snapshot_pin(&p2, &safety, false).unwrap().unwrap();
    let rep2 = try_fast_apply_retention_v2(&p2, &pol, None).unwrap().expect("P2a fast retention");
    assert!(rep2.deleted_snapshots.contains(&safety));
    assert_inspect_quota_parity(&p2, &["main"], &["s_base", "s_m2"]);
    let _ = std::fs::remove_file(&p2);

    // 3. P3b: post-promote delete safety snap -> inspect/quota main + inspect s_base
    let p3 = tmp_path("32_2_p3b", "img");
    seed_vol(&p3, true, 1024, 202);
    try_fast_fork_branch(&p3, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
    try_fast_write_file_v2(&p3, "ag1", "/weights.bin", 0, &[0x55u8; 4096], false, None).unwrap().unwrap();
    let s3 = try_fast_promote_branch(&p3, "ag1", "main", None).unwrap().unwrap();
    try_fast_delete_snapshot(&p3, &s3, true).unwrap().unwrap();
    assert_inspect_quota_parity(&p3, &["main", "ag1"], &["s_base"]);
    let _ = std::fs::remove_file(&p3);

    // 4. P4b: 2nd merge + delete BOTH safety snapshots -> inspect/quota parity
    let p4 = tmp_path("32_2_p4b", "img");
    seed_vol(&p4, true, 1024, 203);
    try_fast_fork_branch(&p4, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
    try_fast_fork_branch(&p4, "s_base", "ag2", BranchForkOpts::default()).unwrap().unwrap();
    try_fast_write_file_v2(&p4, "ag1", "/weights.bin", 0, &[0x66u8; 4096], false, None).unwrap().unwrap();
    let s4_1 = try_fast_merge_branches(&p4, "ag1", "main", MergeStrategy::Abort, None).unwrap().unwrap().safety_snapshot.unwrap();
    try_fast_write_file_v2(&p4, "ag2", "/meta/c0.json", 0, b"{\"m\":2}", true, None).unwrap().unwrap();
    let s4_2 = try_fast_merge_branches(&p4, "ag2", "main", MergeStrategy::Abort, None).unwrap().unwrap().safety_snapshot.unwrap();
    try_fast_delete_snapshot(&p4, &s4_1, true).unwrap().unwrap();
    try_fast_delete_snapshot(&p4, &s4_2, true).unwrap().unwrap();
    assert_inspect_quota_parity(&p4, &["main", "ag1", "ag2"], &["s_base"]);
    let _ = std::fs::remove_file(&p4);
}

#[test]
fn r19_33_1_compacted_cross_slice_clone_pw_and_nodedup_tag2_export_roundtrip() {
    for (tag, dedup) in [("dedup", true), ("nodedup", false)] {
        let src = tmp_path(&format!("33_1_{tag}_src"), "img");
        let dst = tmp_path(&format!("33_1_{tag}_dst"), "img");
        let arc_clone = tmp_path(&format!("33_1_{tag}_clone"), "delta3");
        let arc_pw = tmp_path(&format!("33_1_{tag}_pw"), "delta3");
        let big = seed_vol(&src, dedup, 1024, 300);
        std::fs::copy(&src, &dst).unwrap();

        // Compacted clone (P8b) + compacted pwrite + append
        try_fast_clone_file(&src, "main", "/weights.bin", "/w_clone.bin", None).unwrap().unwrap();
        try_fast_fork_branch(&src, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
        let blk0 = vec![0x77u8; 4096];
        let blk_app = vec![0x88u8; 4096];
        try_fast_write_file_v2(&src, "ag1", "/weights.bin", 0, &blk0, false, None).unwrap().unwrap();
        try_fast_write_file_v2(&src, "ag1", "/weights.bin", 1024 * 4096, &blk_app, false, None).unwrap().unwrap();
        compact_vol(&src);

        let rc = try_export_stream_fast(&src, "main", Some("s_base"), &arc_clone).unwrap().unwrap();
        assert_eq!(rc.exported_extents, 0);
        assert!(rc.archive_bytes < 8192, "compacted clone archive should use Tag 2: {}", rc.archive_bytes);

        let rpw = try_export_stream_fast(&src, "ag1", Some("s_base"), &arc_pw).unwrap().unwrap();
        assert_eq!(rpw.exported_extents, 2);
        assert!(rpw.archive_bytes < 24 * 1024, "compacted pw archive should use Tag 2: {}", rpw.archive_bytes);

        try_fast_import_stream_v3(&dst, &arc_clone, "b_clone", true).unwrap().unwrap();
        try_fast_import_stream_v3(&dst, &arc_pw, "b_pw", true).unwrap().unwrap();
        assert_eq!(read_file_fast(&dst, "b_clone", "/w_clone.bin").unwrap(), big);
        let mut expected_pw = big.clone();
        expected_pw[0..4096].copy_from_slice(&blk0);
        expected_pw.extend_from_slice(&blk_app);
        assert_eq!(read_file_fast(&dst, "b_pw", "/weights.bin").unwrap(), expected_pw);
        assert!(run_fsck_image(&dst).unwrap().ok);

        for f in [&src, &dst, &arc_clone, &arc_pw] { let _ = std::fs::remove_file(f); }
    }
}

#[test]
fn r19_33_2_nodedup_and_compacted_zero_hydration_diff_and_changed_since_parity() {
    for (tag, dedup) in [("dedup", true), ("nodedup", false)] {
        let p = tmp_path(&format!("33_2_{tag}"), "img");
        let big = seed_vol(&p, dedup, 1024, 400);
        try_fast_fork_branch(&p, "s_base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
        let ck = try_fast_create_checkpoint(&p, &CheckpointRequest {
            branch: "ag1".into(),
            agent_id: "r19".into(),
            task_id: "t1".into(),
            step: 1,
            tool_name: "test".into(),
            reason: "pre".into(),
            pinned: false,
        }).unwrap().unwrap();

        // Overwrite blk 0 with identical bytes (tests R18-BUG-06 on --no-dedup!) and blk 3 with new bytes
        let same_blk0 = big[0..4096].to_vec();
        let new_blk3 = vec![0x99u8; 4096];
        try_fast_write_file_v2(&p, "ag1", "/weights.bin", 0, &same_blk0, false, None).unwrap().unwrap();
        try_fast_write_file_v2(&p, "ag1", "/weights.bin", 3 * 4096, &new_blk3, false, None).unwrap().unwrap();

        // 1. WAL overlay diff + checkpoint changed-since parity
        let (_, slow_state, _) = open_volume_image_readonly(&p).unwrap();
        let fast_d = diff_refs_fast(&p, "s_base", "ag1").unwrap();
        let slow_d = diff_refs(&slow_state, "s_base", "ag1").unwrap();
        assert_eq!(fast_d, slow_d, "{tag} WAL diff parity");
        let w_ent = fast_d.entries.iter().find(|e| e.path == "/weights.bin").unwrap();
        assert_eq!(w_ent.changed_blocks, vec![3], "{tag} identical-content blk 0 must not be reported changed");

        let fast_ck = changed_since_checkpoint_fast(&p, "ag1", &ck.id).unwrap();
        let slow_ck = changed_since_checkpoint(&slow_state, "ag1", &ck.id).unwrap();
        assert_eq!(fast_ck, slow_ck, "{tag} WAL changed-since parity");

        // 2. Compacted cross-slice diff + changed-since parity (bo != to)
        compact_vol(&p);
        let (_, slow_state2, _) = open_volume_image_readonly(&p).unwrap();
        let fast_d2 = diff_refs_fast(&p, "s_base", "ag1").unwrap();
        let slow_d2 = diff_refs(&slow_state2, "s_base", "ag1").unwrap();
        assert_eq!(fast_d2, slow_d2, "{tag} compacted cross-slice diff parity");
        let fast_ck2 = changed_since_checkpoint_fast(&p, "ag1", &ck.id).unwrap();
        let slow_ck2 = changed_since_checkpoint(&slow_state2, "ag1", &ck.id).unwrap();
        assert_eq!(fast_ck2, slow_ck2, "{tag} compacted cross-slice changed-since parity");

        let _ = std::fs::remove_file(&p);
    }
}
