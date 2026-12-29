use rafs_core::{MergeStrategy, QuotaPolicy, RetentionPolicy};
use rafs_engine::{
    apply_retention, compute_branch_usage, compute_branch_usage_fast, create_step_checkpoint,
    create_snapshot, create_volume_image, fork_branch, inspect_branch, inspect_branch_fast,
    inspect_snapshot, inspect_snapshot_fast, open_volume_handle, open_volume_image,
    open_volume_summary_readonly, persist_full_checkpoint, read_file_fast, reap_expired_branches,
    run_fsck_image, set_branch_quota, try_fast_apply_retention_v2, try_fast_set_branch_quota, try_fast_create_checkpoint,
    try_fast_create_snapshot, try_fast_delete_snapshot, try_fast_fork_branch,
    try_fast_import_host_dir, try_fast_merge_branches, try_fast_promote_branch,
    rollback_branch_to_snapshot, try_fast_reap_expired_branches_v2, try_fast_write_file_v2,
    vol_read_file, vol_unlink, vol_write_file, BranchForkOpts, CheckpointRequest,
    SnapshotCreateOpts,
};
use std::path::{Path, PathBuf};

fn tmp_path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r16_fp_{name}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn uniq_bytes(seed: u64, blocks: usize) -> Vec<u8> {
    let mut out = vec![0u8; blocks * 4096];
    for b in 0..blocks {
        let base = b * 4096;
        let v = seed.wrapping_mul(1_000_003).wrapping_add(b as u64);
        out[base..base + 8].copy_from_slice(&v.to_le_bytes());
        out[base + 8..base + 16].copy_from_slice(&(v ^ 0x5A5A_A5A5_1234_5678).to_le_bytes());
    }
    out
}

fn assert_all_parity(img: &Path, branches: &[&str], snaps: &[&str]) {
    let fsum = open_volume_summary_readonly(img).unwrap();
    let (store, state, _) = open_volume_image(img).unwrap();
    let slow_bytes: u64 = store.extents.values().map(|e| e.payload_len as u64).sum();
    assert_eq!(fsum.live_extents, store.extents.len());
    assert_eq!(fsum.live_extent_bytes, slow_bytes);
    for &b in branches {
        let fb = inspect_branch_fast(img, b).unwrap();
        let sb = inspect_branch(&store, &state, b).unwrap();
        assert_eq!(fb.inode_count, sb.inode_count, "br {b} inodes");
        assert_eq!(fb.logical_bytes, sb.logical_bytes, "br {b} logical");
        assert_eq!(fb.shared_bytes, sb.shared_bytes, "br {b} shared");
        assert_eq!(fb.exclusive_cow_bytes, sb.exclusive_cow_bytes, "br {b} excl");
        let fu = compute_branch_usage_fast(img, b).unwrap();
        let su = compute_branch_usage(&store, &state, b).unwrap();
        assert_eq!(fu.exclusive_cow_bytes, su.exclusive_cow_bytes, "quota {b}");
        assert_eq!(fu.inode_count, su.inode_count, "quota {b} inodes");
    }
    for &s in snaps {
        let fs = inspect_snapshot_fast(img, s).unwrap();
        let ss = inspect_snapshot(&store, &state, s).unwrap();
        assert_eq!(fs.file_blocks, ss.file_blocks, "snap {s} blocks");
        assert_eq!(fs.unique_extents, ss.unique_extents, "snap {s} uniq");
        assert_eq!(fs.logical_bytes, ss.logical_bytes, "snap {s} logical");
        assert_eq!(fs.exclusive_bytes, ss.exclusive_bytes, "snap {s} excl");
    }
    assert!(run_fsck_image(img).unwrap().ok);
}

#[test]
fn r16_17_1_post_ckpt_full_snaps_safety_snaps_and_forked_branch_parity() {
    let img = tmp_path("17_1");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &uniq_bytes(1, 3), true, None).unwrap();
    }
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "main", "/pm.bin", 0, &uniq_bytes(2, 2), true, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&img, "main", "s_main_new", SnapshotCreateOpts::default()).unwrap().is_some());
    let ckpt = try_fast_create_checkpoint(&img, &CheckpointRequest {
        branch: "main".into(), agent_id: "a1".into(), task_id: "t1".into(), step: 1, tool_name: "sh".into(), reason: String::new(), pinned: false,
    }).unwrap().unwrap();
    assert!(try_fast_fork_branch(&img, "s_main_new", "br_from_m", BranchForkOpts::default()).unwrap().is_some());
    assert_all_parity(&img, &["main", "ag1", "br_from_m"], &["s_base", "s_main_new", &ckpt.snapshot_name]);

    // Dirty write on br_from_m + safety snaps from rollback, merge, promote
    assert!(try_fast_write_file_v2(&img, "br_from_m", "/bm.bin", 0, &uniq_bytes(3, 1), true, None).unwrap().is_some());
    assert_all_parity(&img, &["main", "ag1", "br_from_m"], &["s_base", "s_main_new", &ckpt.snapshot_name]);

    let img_rb = tmp_path("17_1_rb");
    std::fs::copy(&img, &img_rb).unwrap();
    let rb = { let (mut st, mut vs, _) = open_volume_image(&img_rb).unwrap(); rollback_branch_to_snapshot(&mut st, &mut vs, "main", "s_base", None).unwrap() };
    assert_all_parity(&img_rb, &["main", "ag1", "br_from_m"], &["s_base", "s_main_new", &rb.safety_snapshot]);

    let img_mg = tmp_path("17_1_mg");
    std::fs::copy(&img, &img_mg).unwrap();
    assert!(try_fast_write_file_v2(&img_mg, "ag1", "/ag1_m.bin", 0, &uniq_bytes(4, 1), true, None).unwrap().is_some());
    let mg = try_fast_merge_branches(&img_mg, "ag1", "main", MergeStrategy::Theirs, None).unwrap().unwrap();
    assert_all_parity(&img_mg, &["main", "ag1"], &["s_base", "s_main_new", mg.safety_snapshot.as_deref().unwrap()]);

    let img_pr = tmp_path("17_1_pr");
    std::fs::copy(&img, &img_pr).unwrap();
    assert!(try_fast_write_file_v2(&img_pr, "ag1", "/ag1_p.bin", 0, &uniq_bytes(5, 1), true, None).unwrap().is_some());
    let pr = try_fast_promote_branch(&img_pr, "ag1", "main", None).unwrap().unwrap();
    assert_all_parity(&img_pr, &["main", "ag1"], &["s_base", "s_main_new", &pr]);

    for p in [&img, &img_rb, &img_mg, &img_pr] { let _ = std::fs::remove_file(p); }
}

#[test]
fn r16_17_2_paired_full_snap_cancel_retention_reap_and_reclaim_parity() {
    let img = tmp_path("17_2");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &uniq_bytes(10, 2), true, None).unwrap();
    }
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag_exp", BranchForkOpts { ttl_secs: Some(1), ..Default::default() }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "main", "/pm.bin", 0, &uniq_bytes(11, 2), true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag1", "/a1.bin", 0, &uniq_bytes(12, 1), true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag_exp", "/ex.bin", 0, &uniq_bytes(13, 1), true, None).unwrap().is_some());
    assert!(try_fast_create_snapshot(&img, "main", "s_main_new", SnapshotCreateOpts::default()).unwrap().is_some());

    // Case A: Retention deletes s_main_new while main still holds /pm.bin (reclaimed == 0)
    let img_ret_fast = tmp_path("17_2_ret_f");
    let img_ret_slow = tmp_path("17_2_ret_s");
    std::fs::copy(&img, &img_ret_fast).unwrap();
    std::fs::copy(&img, &img_ret_slow).unwrap();
    let pol = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let r_fast = try_fast_apply_retention_v2(&img_ret_fast, &pol, None).unwrap().unwrap();
    let r_slow = {
        let (mut st, mut vs, _) = open_volume_image(&img_ret_slow).unwrap();
        apply_retention(&mut st, &mut vs, &pol, None).unwrap()
    };
    assert_eq!(r_fast.deleted_snapshots, r_slow.deleted_snapshots);
    assert_eq!(r_fast.gc.reclaimed_extents, r_slow.gc.reclaimed_extents);
    assert_eq!(r_fast.gc.live_extents, r_slow.gc.live_extents);
    assert_eq!(r_fast.gc.live_bytes, r_slow.gc.live_bytes);
    assert_all_parity(&img_ret_fast, &["main", "ag1", "ag_exp"], &["s_base"]);

    // Case B: main unlinks /pm.bin so s_main_new exclusively owns its 2 post-ckpt extents -> retention reclaims 2!
    let img_rec_f = tmp_path("17_2_rec_f");
    let img_rec_s = tmp_path("17_2_rec_s");
    std::fs::copy(&img, &img_rec_f).unwrap();
    {
        let (vol, _) = open_volume_handle(&img_rec_f).unwrap();
        vol_unlink(&vol, "main", "/pm.bin", None).unwrap();
    }
    std::fs::copy(&img_rec_f, &img_rec_s).unwrap();
    let rf2 = try_fast_apply_retention_v2(&img_rec_f, &pol, None).unwrap().unwrap();
    let rs2 = {
        let (mut st, mut vs, _) = open_volume_image(&img_rec_s).unwrap();
        apply_retention(&mut st, &mut vs, &pol, None).unwrap()
    };
    assert_eq!(rf2.gc.reclaimed_extents, 2);
    assert_eq!(rf2.gc.reclaimed_extents, rs2.gc.reclaimed_extents);
    assert_eq!(rf2.gc.reclaimed_bytes, rs2.gc.reclaimed_bytes);
    assert_eq!(rf2.gc.live_extents, rs2.gc.live_extents);
    assert_all_parity(&img_rec_f, &["main", "ag1", "ag_exp"], &["s_base"]);

    // Case C: Delete s_main_new, then dirty lease reap + stats + inspect parity
    let img_del_f = tmp_path("17_2_del_f");
    let img_del_s = tmp_path("17_2_del_s");
    std::fs::copy(&img, &img_del_f).unwrap();
    assert!(try_fast_delete_snapshot(&img_del_f, "s_main_new", false).unwrap().is_some());
    assert_all_parity(&img_del_f, &["main", "ag1", "ag_exp"], &["s_base"]);
    std::fs::copy(&img_del_f, &img_del_s).unwrap();
    let far_future = u64::MAX / 2;
    let rep_f = try_fast_reap_expired_branches_v2(&img_del_f, Some(far_future)).unwrap().unwrap();
    let rep_s = {
        let (mut st, mut vs, _) = open_volume_image(&img_del_s).unwrap();
        reap_expired_branches(&mut st, &mut vs, Some(far_future)).unwrap()
    };
    assert_eq!(rep_f.reaped_branches, rep_s.reaped_branches);
    assert_eq!(rep_f.gc.live_extents, rep_s.gc.live_extents);
    assert_eq!(rep_f.gc.live_bytes, rep_s.gc.live_bytes);
    assert_all_parity(&img_del_f, &["main", "ag1"], &["s_base"]);

    for p in [&img, &img_ret_fast, &img_ret_slow, &img_rec_f, &img_rec_s, &img_del_f, &img_del_s] {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn r16_18_1_import_dir_overwrite_and_full_source_quota_merge() {
    let img = tmp_path("18_1");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"v\":1}", true, None).unwrap();
    }
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        set_branch_quota(&mut store, &mut state, "ag2", QuotaPolicy { max_exclusive_bytes: Some(32768), max_inodes: None }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    let hdir = std::env::temp_dir().join(format!("rafs_r16_imp_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&hdir);
    std::fs::create_dir_all(&hdir).unwrap();
    std::fs::write(hdir.join("cfg.json"), b"{\"v\":2,\"ok\":true}").unwrap();

    assert!(try_fast_import_host_dir(&img, "ag1", &hdir, "/").unwrap().is_some());
    assert!(try_fast_import_host_dir(&img, "main", &hdir, "/").unwrap().is_some());
    assert_eq!(read_file_fast(&img, "ag1", "/cfg.json").unwrap(), b"{\"v\":2,\"ok\":true}");
    assert_eq!(read_file_fast(&img, "main", "/cfg.json").unwrap(), b"{\"v\":2,\"ok\":true}");
    assert_all_parity(&img, &["main", "ag1", "ag2"], &["s_base"]);

    // Full main -> overlay ag2 WITH quota (pass) and atomic QuotaExceeded
    assert!(try_fast_write_file_v2(&img, "main", "/m_new.bin", 0, &uniq_bytes(20, 4), true, None).unwrap().is_some());
    let img_fail = tmp_path("18_1_qfail");
    std::fs::copy(&img, &img_fail).unwrap();
    assert!(try_fast_set_branch_quota(&img_fail, "ag2", QuotaPolicy { max_exclusive_bytes: Some(4096), max_inodes: None }).unwrap().is_some());
    assert!(matches!(
        try_fast_merge_branches(&img_fail, "main", "ag2", MergeStrategy::Theirs, None),
        Err(rafs_core::RafsError::QuotaExceeded { .. })
    ));
    assert!(run_fsck_image(&img_fail).unwrap().ok);

    assert!(try_fast_merge_branches(&img, "main", "ag2", MergeStrategy::Theirs, None).unwrap().is_some());
    assert_all_parity(&img, &["main", "ag1", "ag2"], &["s_base"]);

    // Full main -> FULL ag2 WITH quota (ag2 is now FULL after merge!)
    assert!(try_fast_write_file_v2(&img, "main", "/m_new2.bin", 0, &uniq_bytes(21, 2), true, None).unwrap().is_some());
    assert!(try_fast_merge_branches(&img, "main", "ag2", MergeStrategy::Theirs, None).unwrap().is_some());
    assert_all_parity(&img, &["main", "ag1", "ag2"], &["s_base"]);

    let _ = std::fs::remove_dir_all(&hdir);
    for p in [&img, &img_fail] { let _ = std::fs::remove_file(p); }
}

#[test]
fn r16_18_2_large_file_rch1_partial_write_bit_for_bit_parity() {
    let img_fast = tmp_path("18_2_fast");
    let img_slow = tmp_path("18_2_slow");
    create_volume_image(&img_fast, Some(32 * 1024 * 1024), true).unwrap();
    // 768 unique 4 KiB blocks (3 MiB >= 512 blocks so RCH1 trailer is emitted!)
    let big_data = uniq_bytes(99, 768);
    {
        let (vol, _) = open_volume_handle(&img_fast).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &big_data, true, None).unwrap();
    }
    {
        let (mut store, mut state, _) = open_volume_image(&img_fast).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        let _ = create_step_checkpoint(&mut store, &mut state, CheckpointRequest {
            branch: "main".into(), agent_id: "a".into(), task_id: "t".into(), step: 0, tool_name: "init".into(), reason: String::new(), pinned: false,
        }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    std::fs::copy(&img_fast, &img_slow).unwrap();

    // Test 3 distinct partial-write patterns: aligned block 0, unaligned cross-chunk boundary, and extend past EOF!
    let p_aligned = uniq_bytes(501, 1);
    let p_unaligned = &uniq_bytes(502, 2)[..5000];
    let p_extend = b"extended-tail-creates-brand-new-chunk";

    for (br, off, payload) in [
        ("ag1", 0u64, p_aligned.as_slice()),
        ("main", 63 * 4096 + 1000, p_unaligned),
    ] {
        let sf = try_fast_write_file_v2(&img_fast, br, "/big.bin", off, payload, true, None).unwrap().unwrap();
        let ss = {
            let (vol, _) = open_volume_handle(&img_slow).unwrap();
            vol_write_file(&vol, br, "/big.bin", off, payload, true, None).unwrap()
        };
        assert_eq!(sf.content_hash, ss.content_hash, "content_hash mismatch on {br}@{off}");
        assert_eq!(sf.new_size, ss.new_size);
        assert_eq!(sf.cow_blocks_written, ss.cow_blocks_written);
    }
    // Also test extending write past EOF on a fresh fork ag2
    assert!(try_fast_fork_branch(&img_fast, "s_base", "ag2", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_fork_branch(&img_slow, "s_base", "ag2", BranchForkOpts::default()).unwrap().is_some());
    let ext_off = 768 * 4096 + 5000;
    let sf_ext = try_fast_write_file_v2(&img_fast, "ag2", "/big.bin", ext_off, p_extend, true, None).unwrap().unwrap();
    let ss_ext = {
        let (vol, _) = open_volume_handle(&img_slow).unwrap();
        vol_write_file(&vol, "ag2", "/big.bin", ext_off, p_extend, true, None).unwrap()
    };
    assert_eq!(sf_ext.content_hash, ss_ext.content_hash, "extend content_hash mismatch");
    assert_eq!(sf_ext.new_size, ss_ext.new_size);

    // Byte-for-byte readback parity on all 3 branches
    let (vf, _) = open_volume_handle(&img_fast).unwrap();
    let (vs, _) = open_volume_handle(&img_slow).unwrap();
    for br in ["main", "ag1", "ag2"] {
        assert_eq!(vol_read_file(&vf, br, "/big.bin").unwrap(), vol_read_file(&vs, br, "/big.bin").unwrap());
    }
    drop(vf);
    drop(vs);
    assert_all_parity(&img_fast, &["main", "ag1", "ag2"], &["s_base"]);
    for p in [&img_fast, &img_slow] { let _ = std::fs::remove_file(p); }
}
