use rafs_core::{now_ms, QuotaPolicy, RafsError};
use rafs_engine::{
    compute_branch_usage, compute_branch_usage_fast, create_volume_handle, inspect_branch,
    inspect_branch_fast, inspect_snapshot, inspect_snapshot_fast, open_volume_image,
    open_volume_image_readonly, read_file_fast, reap_expired_branches, run_fsck_image,
    try_fast_fork_branch, try_fast_reap_expired_branches_v2, try_fast_set_branch_lease,
    try_fast_write_file_v2, vol_fork_branch, vol_snapshot, vol_sync_checkpoint, vol_write_file,
    BranchForkOpts, SnapshotCreateOpts,
};
use tempfile::tempdir;

#[test]
fn test_r12_quota_fast_write_parity() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r12_quota.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let seed: Vec<u8> = (0..16384).map(|i| ((i * 29 + i / 257) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/seed.bin", 0, &seed, true, None).unwrap();
    vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    try_fast_fork_branch(
        &img,
        "s_base",
        "ag_q",
        BranchForkOpts {
            quota: QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None },
            ..Default::default()
        },
    )
    .unwrap()
    .expect("fast fork ag_q");

    // 1) 4 KiB unique -> fits under 8 KiB
    let u1 = vec![0xA1u8; 4096];
    let s1 = try_fast_write_file_v2(&img, "ag_q", "/u1.bin", 0, &u1, true, Some("ag".into()))
        .unwrap()
        .expect("fast quota write u1");
    assert_eq!(s1.bytes_written, 4096);
    assert_eq!(s1.dedup_hits, 0);

    // 2) 4 KiB dedup hit matching /seed.bin[0..4096] -> 0 exclusive bytes charged!
    let s_dup = try_fast_write_file_v2(&img, "ag_q", "/dup.bin", 0, &seed[..4096], true, None)
        .unwrap()
        .expect("fast quota write dedup hit");
    assert_eq!(s_dup.dedup_hits, 1);

    // 3) Another 4 KiB unique -> total exclusive = 8192 == limit -> succeeds!
    let u2 = vec![0xB2u8; 4096];
    let s2 = try_fast_write_file_v2(&img, "ag_q", "/u2.bin", 0, &u2, true, None)
        .unwrap()
        .expect("fast quota write u2");
    assert_eq!(s2.bytes_written, 4096);

    // 4) 1 extra unique byte -> EDQUOT (limit=8192, requested=8193)
    let err = try_fast_write_file_v2(&img, "ag_q", "/over.bin", 0, b"X", true, None).unwrap_err();
    match err {
        RafsError::QuotaExceeded { branch, limit, requested } => {
            assert_eq!(branch, "ag_q");
            assert_eq!(limit, 8192);
            assert_eq!(requested, 8193);
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
    assert!(read_file_fast(&img, "ag_q", "/over.bin").is_err());

    // 5) Overwrite owned solo extent /u1.bin (global_cnt == 1 -> delta 0) -> succeeds!
    let u1_new = vec![0xC3u8; 4096];
    let s_ov = try_fast_write_file_v2(&img, "ag_q", "/u1.bin", 0, &u1_new, true, None)
        .unwrap()
        .expect("fast quota overwrite solo owned");
    assert_eq!(s_ov.bytes_written, 4096);
    assert_eq!(read_file_fast(&img, "ag_q", "/u1.bin").unwrap(), u1_new);

    // 6) Also test branch forked directly from main via WAL (auto internal snapshot)
    try_fast_fork_branch(
        &img,
        "main",
        "ag_from_main",
        BranchForkOpts {
            quota: QuotaPolicy { max_exclusive_bytes: Some(4096), max_inodes: None },
            ..Default::default()
        },
    )
    .unwrap()
    .expect("fast fork from main");
    try_fast_write_file_v2(&img, "ag_from_main", "/m1.bin", 0, &vec![0xD4u8; 4096], true, None)
        .unwrap()
        .expect("fast quota write on main-forked branch");
    assert!(matches!(
        try_fast_write_file_v2(&img, "ag_from_main", "/m2.bin", 0, b"!", true, None),
        Err(RafsError::QuotaExceeded { limit: 4096, requested: 4097, .. })
    ));

    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn test_r12_dirty_overlay_inspect_usage_and_snapshot_post_wal() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r12_inspect.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let seed: Vec<u8> = (0..16384).map(|i| ((i * 37 + i / 128) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/weights.bin", 0, &seed, true, None).unwrap();
    vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"v\":1}", true, None).unwrap();
    vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    // Dirty WAL writes on ag1: 2 new files + overwrite existing /cfg.json from s_base
    try_fast_write_file_v2(&img, "ag1", "/new1.txt", 0, b"hello-dirty-overlay", true, None)
        .unwrap()
        .expect("fast write new1");
    try_fast_write_file_v2(&img, "ag1", "/new2.bin", 0, &vec![0xE5u8; 6000], true, None)
        .unwrap()
        .expect("fast write new2");
    try_fast_write_file_v2(&img, "ag1", "/cfg.json", 0, b"{\"v\":2,\"ok\":true}", true, None)
        .unwrap()
        .expect("fast overwrite cfg");

    // Also fork ag_main from main in WAL and write a new file
    try_fast_fork_branch(&img, "main", "ag_main", BranchForkOpts::default())
        .unwrap()
        .expect("fast fork ag_main");
    try_fast_write_file_v2(&img, "ag_main", "/out.bin", 0, &vec![0xF6u8; 5000], true, None)
        .unwrap()
        .expect("fast write ag_main");

    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    for br in ["main", "ag1", "ag_main"] {
        assert_eq!(
            compute_branch_usage_fast(&img, br).unwrap(),
            compute_branch_usage(&store, &state, br).unwrap(),
            "usage mismatch on {br}"
        );
        assert_eq!(
            inspect_branch_fast(&img, br).unwrap(),
            inspect_branch(&store, &state, br).unwrap(),
            "inspect mismatch on {br}"
        );
    }
    assert_eq!(
        inspect_snapshot_fast(&img, "s_base").unwrap(),
        inspect_snapshot(&store, &state, "s_base").unwrap(),
        "s_base post-WAL inspect mismatch"
    );
    drop(store);

    // Overwrite /cfg.json on main (decrements pre-ckpt extent!) -> s_base gains exclusive bytes!
    try_fast_write_file_v2(&img, "main", "/cfg.json", 0, b"{\"v\":999}", true, None)
        .unwrap()
        .expect("fast overwrite main cfg");
    let (store2, state2, _) = open_volume_image_readonly(&img).unwrap();
    let fast_sn = inspect_snapshot_fast(&img, "s_base").unwrap();
    let slow_sn = inspect_snapshot(&store2, &state2, "s_base").unwrap();
    assert_eq!(fast_sn, slow_sn);
    assert!(fast_sn.exclusive_bytes > 0);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn test_r12_dirty_overlay_fast_reap_exact_parity_and_sequential() {
    let dir = tempdir().unwrap();
    let img_fast = dir.path().join("r12_reap_fast.rafs");
    let img_slow = dir.path().join("r12_reap_slow.rafs");
    let vol = create_volume_handle(&img_fast, None, true).unwrap();
    let seed: Vec<u8> = (0..16384).map(|i| ((i * 19 + i / 97) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/seed.bin", 0, &seed, true, None).unwrap();
    vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    // Fork 4 overlay branches in WAL: 2 dirty expired, 1 pinned expired, 1 live dirty
    try_fast_fork_branch(
        &img_fast, "s_base", "exp_dirty_1",
        BranchForkOpts { ttl_secs: Some(1), ..Default::default() },
    ).unwrap().unwrap();
    try_fast_fork_branch(
        &img_fast, "s_base", "exp_dirty_2",
        BranchForkOpts { ttl_secs: Some(1), ..Default::default() },
    ).unwrap().unwrap();
    try_fast_fork_branch(
        &img_fast, "s_base", "exp_pinned",
        BranchForkOpts { ttl_secs: Some(1), pinned: true, ..Default::default() },
    ).unwrap().unwrap();
    try_fast_fork_branch(
        &img_fast, "s_base", "live_br",
        BranchForkOpts { ttl_secs: Some(3600), ..Default::default() },
    ).unwrap().unwrap();

    // Write unique + shared extents into dirty branches
    let shared_new = vec![0x77u8; 4096];
    try_fast_write_file_v2(&img_fast, "exp_dirty_1", "/a.bin", 0, &vec![0x11u8; 5000], true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "exp_dirty_1", "/shared_new.bin", 0, &shared_new, true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "exp_dirty_1", "/dup_seed.bin", 0, &seed[..4096], true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "exp_dirty_2", "/b.bin", 0, &vec![0x22u8; 3000], true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "exp_dirty_2", "/shared_new.bin", 0, &shared_new, true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "exp_pinned", "/p.bin", 0, &vec![0x33u8; 2000], true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img_fast, "live_br", "/l.bin", 0, &vec![0x44u8; 1500], true, None).unwrap().unwrap();

    // Clone volume before reap so we can compare fast vs slow field-for-field!
    std::fs::copy(&img_fast, &img_slow).unwrap();

    let future = now_ms() + 60_000;
    let fast_rep = try_fast_reap_expired_branches_v2(&img_fast, Some(future))
        .unwrap()
        .expect("fast dirty overlay reap");
    let (mut store_s, mut state_s, _) = open_volume_image(&img_slow).unwrap();
    let slow_rep = reap_expired_branches(&mut store_s, &mut state_s, Some(future)).unwrap();

    assert_eq!(fast_rep, slow_rep, "fast vs slow LeaseReapReport mismatch");
    assert_eq!(fast_rep.reaped_branches, vec!["exp_dirty_1", "exp_dirty_2"]);
    assert_eq!(fast_rep.skipped_pinned, vec!["exp_pinned"]);

    let (store_f, state_f, _) = open_volume_image(&img_fast).unwrap();
    assert!(!state_f.branches.contains_key("exp_dirty_1"));
    assert!(!state_f.branches.contains_key("exp_dirty_2"));
    assert!(state_f.branches.contains_key("exp_pinned"));
    assert!(state_f.branches.contains_key("live_br"));
    assert_eq!(store_f.extents.len() as u64, fast_rep.gc.live_extents);
    assert_eq!(store_f.live_extent_bytes, fast_rep.gc.live_bytes);
    drop(store_f);
    assert!(run_fsck_image(&img_fast).unwrap().ok);

    // Second sequential dirty reap in the same WAL!
    try_fast_set_branch_lease(&img_fast, "live_br", 1, "agent".into()).unwrap().unwrap();
    let rep2 = try_fast_reap_expired_branches_v2(&img_fast, Some(now_ms() + 120_000))
        .unwrap()
        .expect("second sequential fast dirty reap");
    assert_eq!(rep2.reaped_branches, vec!["live_br"]);
    let (store_f2, state_f2, _) = open_volume_image(&img_fast).unwrap();
    assert!(!state_f2.branches.contains_key("live_br"));
    assert_eq!(store_f2.extents.len() as u64, rep2.gc.live_extents);
    assert_eq!(store_f2.live_extent_bytes, rep2.gc.live_bytes);
    drop(store_f2);
    assert!(run_fsck_image(&img_fast).unwrap().ok);
}
