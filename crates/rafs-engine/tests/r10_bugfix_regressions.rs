use rafs_core::{MergeStrategy, QuotaPolicy, RafsError};
use rafs_engine::{
    create_volume_handle, fork_branch, get_tags_fast, merge_branches, open_volume_handle,
    open_volume_image, open_volume_summary_readonly, run_fsck_image, set_durable_writes,
    try_fast_create_snapshot, try_fast_fork_branch, try_fast_set_tag,
    vol_fork_branch, vol_hardlink, vol_reflink, vol_rename_with_flags, vol_snapshot,
    vol_sync_checkpoint, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r10_bug03_try_fast_set_tag_returns_none_when_wal_record_does_not_fit() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_bug03.rafs");
    let vol = create_volume_handle(&img, Some(64 * 1024), true).unwrap();
    vol_write_file(&vol, "main", "/doc.txt", 0, b"hello", true, None).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    let huge_val = "v".repeat(70 * 1024);
    let fast_res = try_fast_set_tag(&img, "main", "/doc.txt", "big", &huge_val, None).unwrap();
    assert!(
        fast_res.is_none(),
        "try_fast_set_tag MUST return Ok(None) when WAL frame exceeds remaining WAL space"
    );
    assert!(get_tags_fast(&img, "main", "/doc.txt").unwrap().is_empty());
    let (h, _) = open_volume_handle(&img).unwrap();
    rafs_engine::vol_set_tag(&h, "main", "/doc.txt", "big", &huge_val, None).unwrap();
    drop(h);
    let got = get_tags_fast(&img, "main", "/doc.txt").unwrap();
    assert_eq!(got.get("big").map(|s| s.len()), Some(70 * 1024));
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_bug04_merge_enforces_target_max_exclusive_bytes_quota() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_bug04.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/shared.bin", 0, &vec![b'S'; 32768], true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();

    vol_fork_branch(
        &vol,
        "base",
        "target_capped",
        BranchForkOpts {
            quota: QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None },
            ..Default::default()
        },
    )
    .unwrap();
    vol_fork_branch(&vol, "base", "src_big", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "src_small", BranchForkOpts::default()).unwrap();

    let mut big = vec![0u8; 12288];
    for (i, b) in big.iter_mut().enumerate() {
        *b = (((i * 31) ^ (i / 4096) * 97) & 0xFF) as u8;
    }
    vol_write_file(&vol, "src_big", "/oversize.bin", 0, &big, true, None).unwrap();
    vol_write_file(&vol, "src_small", "/ok.bin", 0, &vec![b'K'; 4096], true, None).unwrap();

    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let err = merge_branches(store, state, "src_big", "target_capped", MergeStrategy::Abort, None)
            .unwrap_err();
        assert!(matches!(err, RafsError::QuotaExceeded { limit: 8192, .. }));
    }
    assert!(rafs_engine::vol_read_file(&vol, "target_capped", "/oversize.bin").is_err());

    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let rep = merge_branches(store, state, "src_small", "target_capped", MergeStrategy::Abort, None)
            .unwrap();
        assert!(rep.committed);
    }
    assert_eq!(rafs_engine::vol_read_file(&vol, "target_capped", "/ok.bin").unwrap().len(), 4096);
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_bug05_failed_vol_ops_reset_tracking_delta_preventing_leak() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_bug05.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/a.txt", 0, b"alpha", true, None).unwrap();
    vol_write_file(&vol, "main", "/b.txt", 0, b"beta", true, None).unwrap();

    assert!(vol_rename_with_flags(&vol, "main", "/a.txt", "/b.txt", true, false, None).is_err());
    assert!(!vol.read().store.tracking_delta);

    assert!(vol_reflink(&vol, "main", "/a.txt", "/no_dir/c.txt", None).is_err());
    assert!(!vol.read().store.tracking_delta);

    set_durable_writes(&vol, false);
    vol_write_file(&vol, "main", "/fast.txt", 0, &vec![b'F'; 8192], true, None).unwrap();
    assert!(vol.read().store.dirty_extents.is_empty());
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_bug06_and_bug07_fast_wal_cli_overlay_inheritance_and_75pct_threshold() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_bug06_07.rafs");
    let vol = create_volume_handle(&img, Some(64 * 1024), true).unwrap();
    vol_write_file(&vol, "main", "/base.bin", 0, &vec![b'B'; 8192], true, None).unwrap();
    vol_snapshot(&vol, "main", "root_base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "root_base", "ov_b1", BranchForkOpts::default()).unwrap();
    vol_write_file(&vol, "ov_b1", "/extra.bin", 0, &vec![b'E'; 4096], true, None).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    let s1 = try_fast_create_snapshot(&img, "ov_b1", "ov_s1", SnapshotCreateOpts::default())
        .unwrap()
        .expect("fast create snapshot from overlay branch");
    assert_eq!(s1.name, "ov_s1");
    let b2 = try_fast_fork_branch(&img, "ov_s1", "ov_b2", BranchForkOpts::default())
        .unwrap()
        .expect("fast fork from overlay snapshot");
    assert_eq!(b2.name, "ov_b2");
    let s2 = try_fast_create_snapshot(&img, "ov_b2", "ov_s2", SnapshotCreateOpts::default())
        .unwrap()
        .expect("fast snapshot from chained overlay branch");
    assert_eq!(s2.name, "ov_s2");

    let (_, state, _) = open_volume_image(&img).unwrap();
    assert_eq!(state.branches["ov_b2"].overlay_base_snap.as_deref(), Some("root_base"));
    assert_eq!(state.snapshots["ov_s2"].overlay_base_snap.as_deref(), Some("root_base"));

    let mut hit_threshold = false;
    for i in 0..200 {
        let name = format!("snap_fill_{i:03}");
        let res = try_fast_create_snapshot(&img, "main", &name, SnapshotCreateOpts::default()).unwrap();
        if res.is_none() {
            hit_threshold = true;
            break;
        }
    }
    assert!(hit_threshold, "commit_fast_wal must return Ok(false) once WAL reaches 75% threshold");
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_bug08_summary_wal_hardlink_invalidates_empty_overlay_branch() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_bug08.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/seed.bin", 0, &vec![b'H'; 8192], true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        fork_branch(store, state, "base", "ag_hl", BranchForkOpts::default()).unwrap();
    }
    vol_sync_checkpoint(&vol).unwrap();

    vol_hardlink(&vol, "ag_hl", "/seed.bin", "/seed_hl.bin", None).unwrap();
    drop(vol);

    let sum = open_volume_summary_readonly(&img).unwrap();
    let (store, _, _) = open_volume_image(&img).unwrap();
    assert_eq!(sum.live_extents, store.extents.len());
    assert_eq!(sum.live_extent_bytes, store.live_extent_bytes);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_36_1_clone_file_rwal2_fast_path_read_parity_overwrite_and_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_36_1.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 17 + i / 4096) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/weights.bin", 0, &payload, true, None).unwrap();
    vol_write_file(&vol, "main", "/old_dst.bin", 0, b"old-target", true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag1", BranchForkOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    let st1 = rafs_engine::try_fast_clone_file(&img, "ag1", "/weights.bin", "/w_copy.bin", Some("ag1".into()))
        .unwrap()
        .expect("fast clone new dst");
    assert_eq!(st1.shared_blocks, 32);
    assert_eq!(st1.cloned_bytes, payload.len() as u64);

    let st2 = rafs_engine::try_fast_clone_file(&img, "ag1", "/weights.bin", "/old_dst.bin", None)
        .unwrap()
        .expect("fast clone overwrite dst");
    assert_eq!(st2.shared_blocks, 32);

    assert_eq!(rafs_engine::read_file_fast(&img, "ag1", "/w_copy.bin").unwrap(), payload);
    assert_eq!(rafs_engine::read_file_fast(&img, "ag1", "/old_dst.bin").unwrap(), payload);

    let (h, rep) = open_volume_handle(&img).unwrap();
    assert!(rep.replayed_wal_frames >= 2);
    assert_eq!(rafs_engine::vol_read_file(&h, "ag1", "/w_copy.bin").unwrap(), payload);
    assert_eq!(rafs_engine::vol_read_file(&h, "ag1", "/old_dst.bin").unwrap(), payload);
    drop(h);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_36_2_promote_and_merge_rwal2_fast_path_conflicts_replay_and_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_36_2.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/base.txt", 0, b"v0", true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag_m", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag_p", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag_c", BranchForkOpts::default()).unwrap();
    vol_write_file(&vol, "ag_m", "/merged.txt", 0, b"from-ag-m", true, None).unwrap();
    vol_write_file(&vol, "ag_p", "/promoted.txt", 0, b"from-ag-p", true, None).unwrap();
    vol_write_file(&vol, "ag_c", "/base.txt", 0, b"conflict-src", true, None).unwrap();
    vol_write_file(&vol, "main", "/base.txt", 0, b"conflict-main", true, None).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    let abort_rep = rafs_engine::try_fast_merge_branches(&img, "ag_c", "main", MergeStrategy::Abort, None)
        .unwrap()
        .expect("fast merge abort");
    assert!(!abort_rep.committed);
    assert_eq!(abort_rep.conflicts.len(), 1);

    let m_rep = rafs_engine::try_fast_merge_branches(&img, "ag_m", "main", MergeStrategy::Abort, Some("ag_m".into()))
        .unwrap()
        .expect("fast clean merge");
    assert!(m_rep.committed);
    assert_eq!(m_rep.applied_paths, vec!["/merged.txt".to_string()]);
    assert!(m_rep.safety_snapshot.is_some());

    let p_safety = rafs_engine::try_fast_promote_branch(&img, "ag_p", "main", Some("ag_p".into()))
        .unwrap()
        .expect("fast promote");
    assert!(p_safety.starts_with("safety-promote-main-"));

    let (h, rep) = open_volume_handle(&img).unwrap();
    assert!(rep.replayed_wal_frames >= 2);
    assert_eq!(rafs_engine::vol_read_file(&h, "main", "/promoted.txt").unwrap(), b"from-ag-p");
    let m_safety = m_rep.safety_snapshot.unwrap();
    assert_eq!(rafs_engine::vol_read_file(&h, &p_safety, "/merged.txt").unwrap(), b"from-ag-m");
    assert!(rafs_engine::vol_read_file(&h, &m_safety, "/merged.txt").is_err());
    drop(h);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_37_1_fast_quota_inspect_and_lease_reap_exact_parity_and_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r10_37_1.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let data: Vec<u8> = (0..32768).map(|i| ((i * 13 + i / 4096) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/weights.bin", 0, &data, true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "ag1", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "exp_empty", BranchForkOpts { ttl_secs: Some(1), ..Default::default() }).unwrap();
    vol_fork_branch(&vol, "base", "exp_dirty", BranchForkOpts { ttl_secs: Some(1), ..Default::default() }).unwrap();
    vol_write_file(&vol, "exp_dirty", "/dirty.bin", 0, b"dirty", true, None).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    // Exact field-for-field parity against full open
    let (store, state, _) = open_volume_image(&img).unwrap();
    assert_eq!(rafs_engine::compute_branch_usage_fast(&img, "main").unwrap(), rafs_engine::compute_branch_usage(&store, &state, "main").unwrap());
    assert_eq!(rafs_engine::compute_branch_usage_fast(&img, "ag1").unwrap(), rafs_engine::compute_branch_usage(&store, &state, "ag1").unwrap());
    assert_eq!(rafs_engine::inspect_branch_fast(&img, "ag1").unwrap(), rafs_engine::inspect_branch(&store, &state, "ag1").unwrap());
    assert_eq!(rafs_engine::inspect_snapshot_fast(&img, "base").unwrap(), rafs_engine::inspect_snapshot(&store, &state, "base").unwrap());
    drop(store);

    // Idle reap returns empty via zero-decode fast path
    let idle = rafs_engine::try_fast_reap_expired_branches(&img, Some(1)).unwrap().expect("idle reap");
    assert!(idle.reaped_branches.is_empty());

    // When exp_dirty (non-empty overlay) is expired, fast reap safely returns None so full reap+GC runs
    let future = rafs_core::now_ms() + 60_000;
    assert!(rafs_engine::try_fast_reap_expired_branches(&img, Some(future)).unwrap().is_none());

    // Renew exp_dirty so only exp_empty is expired -> fast reap deletes exp_empty via WAL
    rafs_engine::try_fast_renew_branch_lease(&img, "exp_dirty", Some(3600)).unwrap().unwrap();
    let reaped = rafs_engine::try_fast_reap_expired_branches(&img, Some(future)).unwrap().expect("fast reap empty overlay");
    assert_eq!(reaped.reaped_branches, vec!["exp_empty".to_string()]);
    let (_, st2, _) = open_volume_image(&img).unwrap();
    assert!(!st2.branches.contains_key("exp_empty"));
    assert!(st2.branches.contains_key("exp_dirty"));
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r10_37_2_fast_nodedup_write_overlay_parity_dedup_fallback_and_fsck() {
    let dir = tempdir().unwrap();
    let img_nd = dir.path().join("r10_37_2_nd.rafs");
    let vol = create_volume_handle(&img_nd, None, false).unwrap();
    vol_write_file(&vol, "main", "/seed.bin", 0, &vec![b'S'; 8192], true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    // Fork ag1 via fast WAL, then write 3 new files + sparse-offset file via try_fast_write_file
    try_fast_fork_branch(&img_nd, "base", "ag1", BranchForkOpts::default()).unwrap().unwrap();
    let p1 = vec![0xABu8; 6000];
    let s1 = rafs_engine::try_fast_write_file(&img_nd, "ag1", "/f1.bin", 0, &p1, true, Some("ag1".into()))
        .unwrap()
        .expect("fast write on --no-dedup overlay");
    assert_eq!(s1.bytes_written, 6000);
    assert_eq!(s1.cow_blocks_written, 2);

    let s2 = rafs_engine::try_fast_write_file(&img_nd, "ag1", "/sparse.bin", 4096 + 100, b"tail", true, None)
        .unwrap()
        .expect("fast sparse offset write");
    assert_eq!(s2.new_size, 4200);

    // Overwriting existing non-empty file returns Ok(None) fallback
    assert!(rafs_engine::try_fast_write_file(&img_nd, "ag1", "/f1.bin", 0, b"ov", true, None).unwrap().is_none());

    // Immediate zero-decode read_file_fast matches byte-for-byte
    assert_eq!(rafs_engine::read_file_fast(&img_nd, "ag1", "/f1.bin").unwrap(), p1);
    let mut expect_sp = vec![0u8; 4196];
    expect_sp.extend_from_slice(b"tail");
    assert_eq!(rafs_engine::read_file_fast(&img_nd, "ag1", "/sparse.bin").unwrap(), expect_sp);

    // Full open + overlay own_extents accounting + delete_branch + fsck
    let (h, _) = open_volume_handle(&img_nd).unwrap();
    assert_eq!(h.read().state.branches["ag1"].overlay_base_snap.as_deref(), Some("base"));
    assert_eq!(h.read().state.branches["ag1"].own_extents.len(), 3);
    assert_eq!(rafs_engine::vol_read_file(&h, "ag1", "/f1.bin").unwrap(), p1);
    drop(h);
    assert!(run_fsck_image(&img_nd).unwrap().ok);

    // Dedup volume MUST skip fast write (returns Ok(None))
    let img_d = dir.path().join("r10_37_2_dedup.rafs");
    let vd = create_volume_handle(&img_d, None, true).unwrap();
    vol_sync_checkpoint(&vd).unwrap();
    drop(vd);
    assert!(rafs_engine::try_fast_write_file(&img_d, "main", "/x.txt", 0, b"hi", true, None).unwrap().is_none());
}
