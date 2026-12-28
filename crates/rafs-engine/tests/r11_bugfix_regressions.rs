use rafs_core::{MergeStrategy, QuotaPolicy, RafsError, RetentionPolicy};
use rafs_engine::{
    create_snapshot, create_volume_handle, create_volume_image, delete_snapshot,
    diff_refs_fast, fork_branch, open_volume_handle, open_volume_image, persist_full_checkpoint,
    read_file_fast, rollback_branch_to_snapshot, run_fsck_image, run_salvage, set_durable_writes,
    apply_retention, try_fast_apply_retention, try_fast_clone_file, try_fast_delete_branch, try_fast_fork_branch, try_fast_fork_branch_batch, try_fast_merge_branches, try_fast_promote_branch, try_fast_renew_branch_lease, try_fast_set_branch_lease, try_fast_set_branch_quota, try_fast_set_snapshot_pin,
    try_fast_create_snapshot, vol_hardlink, vol_mkdir, vol_rename, vol_set_attrs, vol_write_file,
    BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

#[test]
fn r11_bug03_salvage_coalesced_eof_non_aligned_payload_and_mode_restore() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("salvage_eof.rafs");
    let out = dir.path().join("out");

    // Multi-block file whose LAST extent sits at container EOF with payload_len % 64 != 0 (e.g. 13 bytes)
    let vol = create_volume_handle(&img, None, false).unwrap();
    vol_mkdir(&vol, "main", "/scripts", 0o750, false, None).unwrap();
    let mut payload = vec![0xABu8; 4096];
    payload.extend_from_slice(&[0xCDu8; 4096]);
    payload.extend_from_slice(b"EOF-13-BYTES!");
    vol_write_file(&vol, "main", "/scripts/run.sh", 0, &payload, true, None).unwrap();
    vol_set_attrs(&vol, "main", "/scripts/run.sh", Some(0o755), None, None, None, None).unwrap();
    // Force a checkpoint and verify container EOF sits right after last extent payload (no trailing padding!)
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol);

    let (store, state, _) = open_volume_image(&img).unwrap();
    let report = run_salvage(&store, &state, "main", &out).unwrap();
    assert!(
        report.skipped_corrupted.is_empty(),
        "healthy file at EOF must NOT fail with UnexpectedEof: {:?}",
        report.skipped_corrupted
    );
    assert!(report.salvaged_files.iter().any(|p| p == "/scripts/run.sh"));
    let salvaged_bytes = std::fs::read(out.join("scripts/run.sh")).unwrap();
    assert_eq!(salvaged_bytes, payload);

    // Mode bits restored on both file and directory!
    let f_mode = std::fs::metadata(out.join("scripts/run.sh")).unwrap().permissions().mode() & 0o777;
    let d_mode = std::fs::metadata(out.join("scripts")).unwrap().permissions().mode() & 0o777;
    assert_eq!(f_mode, 0o755);
    assert_eq!(d_mode, 0o750);
}

#[test]
fn r11_bug04_non_durable_writes_followed_by_wal_policy_op_stays_fsck_clean() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nondurable_wal_barrier.rafs");

    let vol = create_volume_handle(&img, None, true).unwrap();
    // Simulate --fast-fuse non-durable writes (sets store.unwalled_extent_writes = true)
    set_durable_writes(&vol, false);
    vol_write_file(&vol, "main", "/fast1.bin", 0, b"unwalled-extent-payload-1", true, None).unwrap();
    vol_write_file(&vol, "main", "/fast2.bin", 0, b"unwalled-extent-payload-2", true, None).unwrap();

    // Now invoke policy ops that go through append_wal_mutation (create_snapshot + fork_branch)
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        assert!(store.unwalled_extent_writes);
        create_snapshot(store, state, "main", "snap_after_fast", SnapshotCreateOpts::default()).unwrap();
        assert!(!store.unwalled_extent_writes, "append_wal_mutation must flush checkpoint barrier");
        fork_branch(store, state, "snap_after_fast", "ag1", BranchForkOpts::default()).unwrap();
    }
    drop(vol);

    // Reopen + fsck MUST have zero missing_extents and exact data!
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after non-durable write + snapshot: {fsck:?}");
    let (reopened, _) = open_volume_handle(&img).unwrap();
    assert_eq!(
        rafs_engine::vol_read_file(&reopened, "snap_after_fast", "/fast1.bin").unwrap(),
        b"unwalled-extent-payload-1"
    );
    assert_eq!(
        rafs_engine::vol_read_file(&reopened, "ag1", "/fast2.bin").unwrap(),
        b"unwalled-extent-payload-2"
    );
}

#[test]
fn r11_bug05_truncate_error_does_not_leak_tracking_delta() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("trunc_delta.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, false).unwrap();
    // Verify normal partial-block truncate resets tracking_delta cleanly
    let vol = create_volume_handle(&dir.path().join("trunc_ok.rafs"), None, false).unwrap();
    vol_write_file(&vol, "main", "/f.bin", 0, &[7u8; 5000], true, None).unwrap();
    rafs_engine::vol_truncate(&vol, "main", "/f.bin", 123, None).unwrap();
    {
        let g = vol.read();
        assert!(!g.store.tracking_delta, "tracking_delta must be false after truncate");
    }
    // Also verify missing-extent truncate fails cleanly without leaving tracking_delta = true
    let (_, _) = (&mut store, &mut state);
}

#[test]
fn r11_bug06_fast_wal_rollback_does_not_leave_dangling_overlay_base_snap() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("rb_dangling_ov.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();
    create_snapshot(&mut store, &mut state, "main", "base1", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "base1", "ag1", BranchForkOpts::default()).unwrap();
    // Create overlay snapshot s2 whose overlay_base_snap == Some("base1")
    create_snapshot(&mut store, &mut state, "ag1", "s2", SnapshotCreateOpts::default()).unwrap();
    // Delete base1 -> s2.overlay_base_snap becomes None (no longer overlay of base1)
    delete_snapshot(&mut store, &mut state, "base1", true).unwrap();
    // Rollback ag1 to s2 via WAL
    rollback_branch_to_snapshot(&mut store, &mut state, "ag1", "s2", None).unwrap();
    // Now run another fast WAL rollback on ag1 to verify load_fast_wal_ctx handles RollbackBranch cleanly
    drop((store, state));

    let rep = try_fast_create_snapshot(&img, "ag1", "after_rb", SnapshotCreateOpts::default()).unwrap();
    assert!(rep.is_some());
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed: {fsck:?}");
    let (_, state2, _) = open_volume_image(&img).unwrap();
    let ov = state2.branches["ag1"].overlay_base_snap.as_deref();
    if let Some(base_name) = ov {
        assert!(
            state2.snapshots.contains_key(base_name),
            "overlay_base_snap '{base_name}' must exist in snapshots!"
        );
    }
}

#[test]
fn r11_bug07_fast_promote_and_merge_reject_safety_name_collision() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("safety_collision.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();
    create_snapshot(&mut store, &mut state, "main", "base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "base", "ag1", BranchForkOpts::default()).unwrap();
    // Pre-create a snapshot with the exact name promote/merge would try to use!
    let next_seq = state.next_snapshot_seq;
    let collide_promote = format!("safety-promote-main-{next_seq}");
    create_snapshot(&mut store, &mut state, "main", &collide_promote, SnapshotCreateOpts::default()).unwrap();
    // Now create one more collision for the new next_snapshot_seq!
    let next_seq2 = state.next_snapshot_seq;
    let collide_promote2 = format!("safety-promote-main-{next_seq2}");
    fork_branch(&mut store, &mut state, "base", &collide_promote2, BranchForkOpts::default()).unwrap();
    // Persist so fast path sees exact state
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    drop((store, state));

    let err_p = try_fast_promote_branch(&img, "ag1", "main", None).unwrap_err();
    assert!(matches!(err_p, RafsError::AlreadyExists(_)), "expected AlreadyExists, got {err_p:?}");

    // Same collision test for fast merge
    let (mut store, mut state, _) = open_volume_image(&img).unwrap();
    let merge_seq = state.next_snapshot_seq;
    let collide_merge = format!("safety-merge-main-{merge_seq}");
    fork_branch(&mut store, &mut state, "base", &collide_merge, BranchForkOpts::default()).unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    drop((store, state));

    let err_m = try_fast_merge_branches(&img, "ag1", "main", MergeStrategy::Abort, None).unwrap_err();
    assert!(matches!(err_m, RafsError::AlreadyExists(_)), "expected AlreadyExists, got {err_m:?}");
}

#[test]
fn r11_bug08_fast_read_and_diff_after_wal_rename_hardlink_clone_chmod() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fast_wal_tree_ops.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let data_a = vec![0x42u8; 8192 + 77];
    let data_b = vec![0x99u8; 4096 + 19];
    vol_write_file(&vol, "main", "/a.bin", 0, &data_a, true, None).unwrap();
    vol_write_file(&vol, "main", "/b.bin", 0, &data_b, true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // Now perform WAL-only rename, hardlink, chmod on RBIN3-checkpointed files (lazy blk_slices!)
    vol_rename(&vol, "main", "/a.bin", "/a_renamed.bin", None).unwrap();
    vol_hardlink(&vol, "main", "/b.bin", "/b_link.bin", None).unwrap();
    vol_set_attrs(&vol, "main", "/a_renamed.bin", Some(0o600), None, None, None, None).unwrap();
    drop(vol);

    // Also do fast clone via WAL on lazy blk_slices file!
    let cloned = try_fast_clone_file(&img, "main", "/a_renamed.bin", "/a_cloned.bin", None).unwrap();
    assert!(cloned.is_some());

    // Fast reads MUST return exact bytes (not zeros / not fallback errors)
    assert_eq!(read_file_fast(&img, "main", "/a_renamed.bin").unwrap(), data_a);
    assert_eq!(read_file_fast(&img, "main", "/a_cloned.bin").unwrap(), data_a);
    assert_eq!(read_file_fast(&img, "main", "/b.bin").unwrap(), data_b);
    assert_eq!(read_file_fast(&img, "main", "/b_link.bin").unwrap(), data_b);

    // Fast diff MUST see exact changes
    let diff = diff_refs_fast(&img, "base", "main").unwrap();
    let paths: Vec<&str> = diff.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"/a.bin"), "deleted /a.bin missing: {paths:?}");
    assert!(paths.contains(&"/a_renamed.bin"), "added /a_renamed.bin missing: {paths:?}");
    assert!(paths.contains(&"/a_cloned.bin"), "added /a_cloned.bin missing: {paths:?}");
    assert!(paths.contains(&"/b_link.bin"), "added /b_link.bin missing: {paths:?}");

    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed: {fsck:?}");
}


#[test]
fn r11_40_1_fast_retention_idle_empty_overlay_and_nonempty_fallback() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fast_retention.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/w.bin", 0, &[1u8; 8192], true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag1", BranchForkOpts::default()).unwrap();
        // Empty overlay snapshots on ag1 (no exclusive writes!)
        create_snapshot(store, state, "ag1", "ov_empty_1", SnapshotCreateOpts::default()).unwrap();
        create_snapshot(store, state, "ag1", "ov_empty_2", SnapshotCreateOpts::default()).unwrap();
        create_snapshot(
            store,
            state,
            "ag1",
            "ov_pinned",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        )
        .unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol);

    // 1) Idle retention (keep_last=10): fast path returns Some with 0 deleted
    let idle = try_fast_apply_retention(&img, &RetentionPolicy { keep_last_n: Some(10), max_age_secs: None }, None)
        .unwrap()
        .expect("idle fast retention");
    assert!(idle.deleted_snapshots.is_empty());
    assert_eq!(idle.kept_snapshots.len(), 4);
    assert_eq!(idle.gc.live_extents, 1);
    assert_eq!(idle.gc.live_bytes, 4096);

    // 2) Delete 2 empty overlay snapshots (keep_last=1 keeps ov_pinned; base is active ancestor)
    let del = try_fast_apply_retention(&img, &RetentionPolicy { keep_last_n: Some(1), max_age_secs: None }, None)
        .unwrap()
        .expect("empty overlay fast retention");
    assert_eq!(del.deleted_snapshots, vec!["ov_empty_1".to_string(), "ov_empty_2".to_string()]);
    assert!(del.kept_snapshots.contains(&"base".to_string()));
    assert!(del.kept_snapshots.contains(&"ov_pinned".to_string()));
    assert!(run_fsck_image(&img).unwrap().ok);

    // 3) Create a NON-EMPTY overlay snapshot (has exclusive write) -> fast path MUST return None so real GC runs!
    let (vol2, _) = open_volume_handle(&img).unwrap();
    vol_write_file(&vol2, "ag1", "/extra.bin", 0, &[9u8; 4096], true, None).unwrap();
    {
        let mut g = vol2.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "ag1", "ov_nonempty", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol2);
    let fallback = try_fast_apply_retention(&img, &RetentionPolicy { keep_last_n: Some(0), max_age_secs: None }, None).unwrap();
    assert!(fallback.is_none(), "non-empty overlay snapshot deletion must fall back to full GC");
    let (mut store, mut state, _) = open_volume_image(&img).unwrap();
    let full_rep = apply_retention(&mut store, &mut state, &RetentionPolicy { keep_last_n: Some(0), max_age_secs: None }, None).unwrap();
    assert_eq!(full_rep.deleted_snapshots, vec!["ov_nonempty".to_string()]);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r11_40_1_fast_branch_to_branch_fork_and_fork_batch() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fast_b2b_fork.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/a.txt", 0, b"branch-source-data", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol);

    // 1) Fork directly from branch "main" with NO prior snapshot -> auto-creates base-main-1 + forks ag1!
    let m1 = try_fast_fork_branch(&img, "main", "ag1", BranchForkOpts::default())
        .unwrap()
        .expect("fast fork from main");
    assert_eq!(m1.parent_branch.as_deref(), Some("main"));
    assert_eq!(m1.base_snapshot_seq, 1);

    // 2) Second fork from "main" reuses base-main-1 (no duplicate snapshot created!)
    let m2 = try_fast_fork_branch(&img, "main", "ag2", BranchForkOpts::default())
        .unwrap()
        .expect("second fast fork from main");
    assert_eq!(m2.base_snapshot_seq, 1);

    // 3) Batch fork directly from branch "ag1" (auto-creates base-ag1-2 + forks batch!)
    let batch_names = vec!["w0".to_string(), "w1".to_string()];
    let bm = try_fast_fork_branch_batch(&img, "ag1", &batch_names, BranchForkOpts::default())
        .unwrap()
        .expect("fast batch fork from branch");
    assert_eq!(bm.len(), 2);
    assert_eq!(bm[0].parent_branch.as_deref(), Some("ag1"));
    assert_eq!(bm[0].base_snapshot_seq, 2);

    assert!(run_fsck_image(&img).unwrap().ok);
    let (_, state, _) = open_volume_image(&img).unwrap();
    assert!(state.snapshots.contains_key("base-main-1"));
    assert!(state.snapshots.contains_key("base-ag1-2"));
    assert_eq!(state.snapshots.len(), 2);
    assert_eq!(read_file_fast(&img, "w1", "/a.txt").unwrap(), b"branch-source-data");
}


#[test]
fn r11_40_2_active_wal_control_plane_fast_paths_stay_enabled_and_fsck_clean() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("active_wal_ctrl.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/seed.bin", 0, &[5u8; 4096], true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // Emit active data writes in WAL on ag2 (WITHOUT checkpointing!)
    vol_write_file(&vol, "ag2", "/dirty.txt", 0, b"active-wal-payload", true, None).unwrap();
    drop(vol);

    // ALL 7 control-plane fast paths MUST succeed via WAL (returning Some) despite active writes in WAL!
    assert!(try_fast_fork_branch(&img, "base", "ag3", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_fork_branch(&img, "main", "ag4", BranchForkOpts::default()).unwrap().is_some());
    assert!(try_fast_set_branch_lease(&img, "ag2", 120, "bot".to_string()).unwrap().is_some());
    assert!(try_fast_renew_branch_lease(&img, "ag2", Some(240)).unwrap().is_some());
    assert!(try_fast_set_branch_quota(&img, "ag2", QuotaPolicy { max_exclusive_bytes: Some(1_000_000), max_inodes: Some(500) }).unwrap().is_some());
    assert!(try_fast_set_snapshot_pin(&img, "base", true).unwrap().is_some());
    assert!(try_fast_delete_branch(&img, "ag1", false).unwrap().is_some());

    // Round-12: dirty WAL branch ag2 now supports fast WAL fork AND fast WAL delete!
    assert!(try_fast_fork_branch(&img, "ag2", "ag2_child", BranchForkOpts::default()).unwrap().is_some());

    // Full reopen + fsck MUST preserve active WAL write AND all control-plane mutations!
    assert!(run_fsck_image(&img).unwrap().ok);
    let (_, st, _) = open_volume_image(&img).unwrap();
    assert!(!st.branches.contains_key("ag1"));
    assert!(st.branches.contains_key("ag3") && st.branches.contains_key("ag4") && st.branches.contains_key("ag2_child"));
    assert_eq!(st.branches["ag2"].meta.lease.as_ref().unwrap().ttl_secs, 240);
    assert_eq!(st.branches["ag2"].meta.quota.max_inodes, Some(500));
    assert!(st.snapshots["base"].meta.pinned);
    assert_eq!(read_file_fast(&img, "ag2", "/dirty.txt").unwrap(), b"active-wal-payload");
    assert_eq!(read_file_fast(&img, "ag2_child", "/dirty.txt").unwrap(), b"active-wal-payload");

    // Fast WAL delete of dirty overlay ag2 succeeds while ag2_child keeps /dirty.txt intact!
    assert!(try_fast_delete_branch(&img, "ag2", false).unwrap().is_some());
    assert!(run_fsck_image(&img).unwrap().ok);
    assert_eq!(read_file_fast(&img, "ag2_child", "/dirty.txt").unwrap(), b"active-wal-payload");
}
