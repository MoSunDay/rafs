use rafs_core::{GuardRule, GuardScope, MergeStrategy, QuotaPolicy, RafsError, RetentionPolicy};
use rafs_engine::{
    add_guardrail, apply_retention, compute_branch_usage, compute_branch_usage_fast,
    create_volume_handle, inspect_branch, inspect_branch_fast, inspect_snapshot,
    inspect_snapshot_fast, open_volume_image, open_volume_image_readonly,
    open_volume_summary_meta_readonly, open_volume_summary_readonly, reap_expired_branches,
    run_fsck_image, try_fast_apply_retention_v2, try_fast_create_snapshot, try_fast_delete_branch,
    try_fast_delete_snapshot, try_fast_fork_branch, try_fast_import_host_dir,
    try_fast_merge_branches, try_fast_reap_expired_branches_v2, try_fast_set_branch_lease,
    try_fast_write_file_v2, vol_fork_branch, vol_snapshot, vol_sync_checkpoint, vol_truncate,
    vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use std::fs;
use tempfile::tempdir;

fn make_block(seed: u8) -> Vec<u8> {
    (0..4096usize).map(|i| seed.wrapping_add((i % 251) as u8)).collect()
}

#[test]
fn r13_02_1_dirty_wal_summary_and_meta_exact_parity() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("dirty_summary.rafs");
    let host_dir = dir.path().join("imp");
    fs::create_dir_all(&host_dir).unwrap();
    fs::write(host_dir.join("h1.bin"), make_block(91)).unwrap();

    {
        let vol = create_volume_handle(&img, Some(16 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/b0.bin", 0, &make_block(1), true, None).unwrap();
        vol_write_file(&vol, "main", "/b1.bin", 0, &make_block(2), true, None).unwrap();
        vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            add_guardrail(
                store,
                state,
                GuardRule {
                    id: "g1".into(),
                    pattern: "/protected/**".into(),
                    scope: GuardScope::Volume,
                    deny_write: true,
                    deny_delete: true,
                    deny_rename: true,
                },
            )
            .unwrap();
        }
        vol_sync_checkpoint(&vol).unwrap();
    }

    // Dirty WAL sequence: new write, overwrite, dedup hit, import-dir, dirty snap, dirty child fork, delete dirty branch & snap
    try_fast_write_file_v2(&img, "ag1", "/d1.bin", 0, &make_block(11), true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag1", "/d1.bin", 0, &make_block(12), true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag1", "/dedup.bin", 0, &make_block(1), true, None).unwrap().unwrap();
    try_fast_import_host_dir(&img, "ag1", &host_dir, "/imp").unwrap().unwrap();
    try_fast_create_snapshot(&img, "ag1", "s_ag1", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_fork_branch(&img, "s_ag1", "ag_child", BranchForkOpts::default()).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag2", "/tmp.bin", 0, &make_block(21), true, None).unwrap().unwrap();
    try_fast_create_snapshot(&img, "ag2", "s_ag2", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_delete_branch(&img, "ag2", false).unwrap().unwrap();
    try_fast_delete_snapshot(&img, "s_ag2", false).unwrap().unwrap();

    let fast_sum = open_volume_summary_readonly(&img).unwrap();
    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    let exp_bytes: u64 = store.extents.values().map(|e| e.payload_len as u64).sum();
    let exp_br: std::collections::BTreeMap<_, _> = state.branches.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect();
    let exp_sn: std::collections::BTreeMap<_, _> = state.snapshots.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect();
    assert_eq!(fast_sum.live_extents, store.extents.len());
    assert_eq!(fast_sum.live_extent_bytes, exp_bytes);
    assert_eq!(fast_sum.free_slots_count, store.free_slots.len());
    assert_eq!(fast_sum.dedup_hits, store.dedup_hits);
    assert_eq!(fast_sum.dedup_saved_bytes, store.dedup_saved_bytes);
    assert_eq!(fast_sum.branches, exp_br);
    assert_eq!(fast_sum.snapshots, exp_sn);
    assert_eq!(fast_sum.checkpoints, state.checkpoints);
    assert_eq!(fast_sum.guardrails, state.guardrails);
    assert_eq!(fast_sum.audit_log, state.audit_log);
    assert_eq!(fast_sum.superblock.commit_seq, store.superblock.commit_seq);

    // After MergeBranch + TruncateFile in WAL -> meta summary MUST still match 100%!
    try_fast_merge_branches(&img, "ag1", "main", MergeStrategy::Ours, None).unwrap().unwrap();
    {
        let (vol, _) = rafs_engine::open_volume_handle(&img).unwrap();
        vol_truncate(&vol, "main", "/d1.bin", 0, None).unwrap();
    }
    let meta_sum = open_volume_summary_meta_readonly(&img).unwrap();
    let (store2, state2, _) = open_volume_image_readonly(&img).unwrap();
    let exp_br2: std::collections::BTreeMap<_, _> = state2.branches.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect();
    let exp_sn2: std::collections::BTreeMap<_, _> = state2.snapshots.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect();
    assert_eq!(meta_sum.branches, exp_br2);
    assert_eq!(meta_sum.snapshots, exp_sn2);
    assert_eq!(meta_sum.checkpoints, state2.checkpoints);
    assert_eq!(meta_sum.guardrails, state2.guardrails);
    assert_eq!(meta_sum.audit_log, state2.audit_log);
    assert_eq!(meta_sum.superblock.commit_seq, store2.superblock.commit_seq);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r13_02_2_fast_retention_v2_dirty_overlay_exact_parity() {
    let dir = tempdir().unwrap();
    let img_fast = dir.path().join("ret_fast.rafs");
    let img_slow = dir.path().join("ret_slow.rafs");
    {
        let vol = create_volume_handle(&img_fast, Some(16 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &make_block(5), true, None).unwrap();
        vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    // ag1 writes 2 exclusive extents -> snapshots s_d1 and s_d2 (shared between s_d1 & s_d2), then ag1 deleted
    try_fast_write_file_v2(&img_fast, "ag1", "/e1.bin", 0, &make_block(31), true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "ag1", "/e2.bin", 0, &make_block(32), true, None).unwrap().unwrap();
    try_fast_create_snapshot(&img_fast, "ag1", "s_d1", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "ag1", "/e3.bin", 0, &make_block(33), true, None).unwrap().unwrap();
    try_fast_create_snapshot(&img_fast, "ag1", "s_d2", SnapshotCreateOpts::default()).unwrap().unwrap();
    try_fast_delete_branch(&img_fast, "ag1", false).unwrap().unwrap();
    // ag2 writes 1 exclusive extent + snapshot s_d3 (ag2 stays alive -> s_d3's extent is NOT reclaimed)
    try_fast_write_file_v2(&img_fast, "ag2", "/keep.bin", 0, &make_block(34), true, None).unwrap().unwrap();
    try_fast_create_snapshot(&img_fast, "ag2", "s_d3", SnapshotCreateOpts::default()).unwrap().unwrap();

    fs::copy(&img_fast, &img_slow).unwrap();

    let policy = RetentionPolicy { keep_last_n: Some(0), max_age_secs: None };
    let fixed_now = rafs_core::now_ms() + 10_000;
    let fast_rep = try_fast_apply_retention_v2(&img_fast, &policy, Some(fixed_now))
        .unwrap()
        .expect("try_fast_apply_retention_v2 MUST handle dirty overlay snapshots");
    let (mut store_s, mut state_s, _) = open_volume_image(&img_slow).unwrap();
    let slow_rep = apply_retention(&mut store_s, &mut state_s, &policy, Some(fixed_now)).unwrap();
    drop(store_s);

    assert_eq!(fast_rep, slow_rep);
    assert_eq!(fast_rep.deleted_snapshots, vec!["s_d1", "s_d2", "s_d3"]);
    assert_eq!(fast_rep.gc.reclaimed_extents, 3);
    assert_eq!(fast_rep.gc.reclaimed_bytes, 3 * 4096);

    let (store_f, state_f, _) = open_volume_image_readonly(&img_fast).unwrap();
    let (store_s2, state_s2, _) = open_volume_image_readonly(&img_slow).unwrap();
    assert_eq!(store_f.extents.len(), store_s2.extents.len());
    assert_eq!(state_f.snapshots.len(), state_s2.snapshots.len());
    assert!(run_fsck_image(&img_fast).unwrap().ok);
}

#[test]
fn r13_03_1_dirty_snap_inspect_pigeonhole_dedup_and_nested_child_parity() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r13_inspect_child.rafs");
    {
        let vol = create_volume_handle(&img, Some(16 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/w0.bin", 0, &make_block(1), true, None).unwrap();
        vol_write_file(&vol, "main", "/w1.bin", 0, &make_block(2), true, None).unwrap();
        vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag_a", BranchForkOpts::default()).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }

    // ag_a: 1 new exclusive write + 1 dedup-hit write matching /w0.bin (triggers Pigeonhole #2!)
    try_fast_write_file_v2(&img, "ag_a", "/uniq.bin", 0, &make_block(50), true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag_a", "/dup.bin", 0, &make_block(1), true, None).unwrap().unwrap();
    try_fast_create_snapshot(&img, "ag_a", "s_ag_a", SnapshotCreateOpts::default()).unwrap().unwrap();

    // Fork nested child ag_child from dirty s_ag_a with max_exclusive_bytes=8192 & lease
    let child_opts = BranchForkOpts {
        quota: QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None },
        ttl_secs: Some(1),
        owner: Some("agent-child".into()),
        ..BranchForkOpts::default()
    };
    try_fast_fork_branch(&img, "s_ag_a", "ag_child", child_opts).unwrap().unwrap();
    // Write 1 unique 4 KiB block on ag_child (exclusive=4096 <= 8192 -> MUST HIT fast path!)
    try_fast_write_file_v2(&img, "ag_child", "/c1.bin", 0, &make_block(60), true, None)
        .unwrap()
        .expect("fast quota write on nested dirty child");
    // Over-quota write (4096 + 8192 = 12288 > 8192) -> MUST fail with QuotaExceeded!
    let mut big = make_block(61);
    big.extend_from_slice(&make_block(62));
    let err = try_fast_write_file_v2(&img, "ag_child", "/too_big.bin", 0, &big, true, None).unwrap_err();
    assert!(matches!(err, RafsError::QuotaExceeded { .. }), "expected QuotaExceeded, got {err:?}");

    try_fast_create_snapshot(&img, "ag_child", "s_c", SnapshotCreateOpts::default()).unwrap().unwrap();

    // Compare fast vs slow for ALL 4 targets: ag_a, ag_child, s_ag_a, s_c
    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    for b in ["ag_a", "ag_child"] {
        assert_eq!(inspect_branch_fast(&img, b).unwrap(), inspect_branch(&store, &state, b).unwrap());
        assert_eq!(compute_branch_usage_fast(&img, b).unwrap(), compute_branch_usage(&store, &state, b).unwrap());
    }
    for s in ["s_ag_a", "s_c"] {
        assert_eq!(inspect_snapshot_fast(&img, s).unwrap(), inspect_snapshot(&store, &state, s).unwrap());
    }

    // Fast reap expired nested dirty ag_child MUST hit fast path and match slow path!
    try_fast_set_branch_lease(&img, "ag_child", 1, "agent-child".into()).unwrap().unwrap();
    let img_reap_slow = dir.path().join("r13_reap_slow.rafs");
    fs::copy(&img, &img_reap_slow).unwrap();
    let far_future = rafs_core::now_ms() + 60_000;
    let fast_reap = try_fast_reap_expired_branches_v2(&img, Some(far_future))
        .unwrap()
        .expect("fast reap MUST hit on nested dirty ag_child");
    let (mut st_s, mut vol_s, _) = open_volume_image(&img_reap_slow).unwrap();
    let slow_reap = reap_expired_branches(&mut st_s, &mut vol_s, Some(far_future)).unwrap();
    drop(st_s);
    assert_eq!(fast_reap, slow_reap);
    assert_eq!(fast_reap.reaped_branches, vec!["ag_child"]);
    assert!(run_fsck_image(&img).unwrap().ok);

    // Negative Pigeonhole #2 safety test: main has extra extent NOT in s_base -> dedup hit still exact!
    let img2 = dir.path().join("pigeon_neg.rafs");
    {
        let vol = create_volume_handle(&img2, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/a.bin", 0, &make_block(1), true, None).unwrap();
        vol_snapshot(&vol, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        vol_fork_branch(&vol, "s0", "ag", BranchForkOpts::default()).unwrap();
        vol_write_file(&vol, "main", "/only_main.bin", 0, &make_block(99), true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    try_fast_write_file_v2(&img2, "ag", "/hit_main.bin", 0, &make_block(99), true, None).unwrap().unwrap();
    let (st2, vs2, _) = open_volume_image_readonly(&img2).unwrap();
    assert_eq!(inspect_branch_fast(&img2, "ag").unwrap(), inspect_branch(&st2, &vs2, "ag").unwrap());
    assert_eq!(compute_branch_usage_fast(&img2, "ag").unwrap(), compute_branch_usage(&st2, &vs2, "ag").unwrap());
    assert_eq!(inspect_branch_fast(&img2, "ag").unwrap().unique_extents, 2);
}

#[test]
fn r13_03_2_fast_import_dir_with_max_exclusive_bytes_quota_parity() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("quota_impdir.rafs");
    let d_ok = dir.path().join("d_ok");
    let d_dedup = dir.path().join("d_dedup");
    let d_over = dir.path().join("d_over");
    fs::create_dir_all(&d_ok).unwrap();
    fs::create_dir_all(&d_dedup).unwrap();
    fs::create_dir_all(&d_over).unwrap();
    fs::write(d_ok.join("f1.bin"), make_block(71)).unwrap();
    fs::write(d_ok.join("f2.bin"), make_block(72)).unwrap();
    fs::write(d_dedup.join("dup_base.bin"), make_block(1)).unwrap();
    fs::write(d_dedup.join("dup_own.bin"), make_block(71)).unwrap();
    fs::write(d_over.join("o1.bin"), make_block(81)).unwrap();
    fs::write(d_over.join("o2.bin"), make_block(82)).unwrap();

    {
        let vol = create_volume_handle(&img, Some(16 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &make_block(1), true, None).unwrap();
        vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        let opts = BranchForkOpts {
            quota: QuotaPolicy { max_exclusive_bytes: Some(12288), max_inodes: None },
            ..BranchForkOpts::default()
        };
        vol_fork_branch(&vol, "s_base", "ag_q", opts).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }

    // 1) 8 KiB <= 12 KiB -> fast hit!
    let s1 = try_fast_import_host_dir(&img, "ag_q", &d_ok, "/p1")
        .unwrap()
        .expect("fast import-dir within max_exclusive_bytes");
    assert_eq!(s1.files_imported, 2);
    assert_eq!(s1.bytes_imported, 8192);
    assert_eq!(compute_branch_usage_fast(&img, "ag_q").unwrap().exclusive_cow_bytes, 8192);

    // 2) Dedup hits (base + own) add 0 exclusive bytes -> still 8 KiB <= 12 KiB -> fast hit!
    let s2 = try_fast_import_host_dir(&img, "ag_q", &d_dedup, "/p2")
        .unwrap()
        .expect("fast import-dir dedup hits add 0 exclusive bytes");
    assert_eq!(s2.dedup_hits, 2);
    assert_eq!(compute_branch_usage_fast(&img, "ag_q").unwrap().exclusive_cow_bytes, 8192);

    // 3) Adding 8 KiB -> 16 KiB > 12 KiB -> atomic QuotaExceeded without mutating volume!
    let err = try_fast_import_host_dir(&img, "ag_q", &d_over, "/p3").unwrap_err();
    assert!(
        matches!(err, RafsError::QuotaExceeded { limit: 12288, requested: 16384, .. }),
        "expected QuotaExceeded(12288, 16384), got {err:?}"
    );
    let (st, vs, _) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(compute_branch_usage(&st, &vs, "ag_q").unwrap().exclusive_cow_bytes, 8192);
    assert!(run_fsck_image(&img).unwrap().ok);
}
