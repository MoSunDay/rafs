use rafs_core::{GuardRule, GuardScope, MergeStrategy, QuotaPolicy, RafsError, RetentionPolicy};
use rafs_engine::{
    add_guardrail, apply_retention, create_volume_handle, open_volume_image,
    open_volume_image_readonly, open_volume_summary_readonly, open_volume_trees_readonly,
    read_file_fast, run_fsck_image, try_fast_apply_retention, try_fast_clone_file,
    try_fast_delete_snapshot, try_fast_fork_branch, try_fast_fork_branch_batch,
    try_fast_import_host_dir, try_fast_merge_branches, try_fast_promote_branch,
    rollback_branch_to_snapshot, set_branch_quota, try_fast_create_snapshot, try_fast_reset_branch,
    try_fast_set_tag, try_fast_write_file_v2, vol_fork_branch, vol_hardlink, vol_rename,
    vol_mkdir, vol_snapshot, vol_stat, vol_sync_checkpoint, vol_truncate, vol_unlink, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts, VolumeInner,
};
use std::fs;
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
fn r13_bug04_fast_import_dir_guardrail_ancestors_symlink_quota_and_inode_reuse() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug04.rafs");
    let host_a = dir.path().join("host_a");
    fs::create_dir_all(&host_a).unwrap();
    fs::write(host_a.join("f.txt"), b"hello").unwrap();

    // (A) Exact guardrail on /eval MUST block --prefix /eval/sub
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            add_guardrail(
                store,
                state,
                GuardRule {
                    id: "exact-eval".into(),
                    pattern: "/eval".into(),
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
    let err = try_fast_import_host_dir(&img, "main", &host_a, "/eval/sub").unwrap_err();
    assert!(
        matches!(err, RafsError::GuardrailDenied { .. }),
        "expected GuardrailViolation on ancestor /eval, got {err:?}"
    );

    // (B) Symlink parent dirs MUST be created and counted toward max_inodes
    let img2 = dir.path().join("bug04_sym.rafs");
    let host_sym = dir.path().join("host_sym");
    fs::create_dir_all(host_sym.join("nested")).unwrap();
    symlink("/target/path", host_sym.join("nested/link1")).unwrap();
    {
        let vol = create_volume_handle(&img2, Some(8 * 1024 * 1024), true).unwrap();
        // Root '/' is 1 inode; importing /p/nested/link1 adds 3 inodes (p, nested, link1) -> total 4
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            set_branch_quota(store, state, "main", QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(3) }).unwrap();
        }
        vol_sync_checkpoint(&vol).unwrap();
    }
    let err_q = try_fast_import_host_dir(&img2, "main", &host_sym, "/p").unwrap_err();
    assert!(
        matches!(err_q, RafsError::QuotaExceeded { .. }),
        "expected QuotaExceeded counting symlink + missing parent dirs, got {err_q:?}"
    );
    {
        let (vol, _) = rafs_engine::open_volume_handle(&img2).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            set_branch_quota(store, state, "main", QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(4) }).unwrap();
        }
        vol_sync_checkpoint(&vol).unwrap();
    }
    let stats = try_fast_import_host_dir(&img2, "main", &host_sym, "/p")
        .unwrap()
        .expect("fast import symlink dir within exact quota");
    assert_eq!(stats.dirs_created, 2);

    // (C) Overwriting existing 0-byte file MUST reuse its original inode_id
    let img3 = dir.path().join("bug04_ino.rafs");
    let orig_ino = {
        let vol = create_volume_handle(&img3, Some(8 * 1024 * 1024), true).unwrap();
        vol_mkdir(&vol, "main", "/zero", 0o755, false, None).unwrap();
        vol_write_file(&vol, "main", "/zero/f.txt", 0, b"", true, None).unwrap();
        let ino = vol_stat(&vol, "main", "/zero/f.txt").unwrap().inode_id;
        vol_sync_checkpoint(&vol).unwrap();
        ino
    };
    let stats3 = try_fast_import_host_dir(&img3, "main", &host_a, "/zero")
        .unwrap()
        .expect("fast overwrite 0-byte file");
    assert_eq!(stats3.files_imported, 1);
    let (vol3, _) = rafs_engine::open_volume_handle(&img3).unwrap();
    let new_ino = vol_stat(&vol3, "main", "/zero/f.txt").unwrap().inode_id;
    assert_eq!(new_ino, orig_ino, "overwriting 0-byte file must reuse inode_id");
    assert_eq!(read_file_fast(&img3, "main", "/zero/f.txt").unwrap(), b"hello");
    assert!(run_fsck_image(&img).unwrap().ok);
    assert!(run_fsck_image(&img2).unwrap().ok);
    assert!(run_fsck_image(&img3).unwrap().ok);
}

#[test]
fn r13_bug05_fast_wal_cli_rollback_and_clone_invalidate_live_extents() {
    let dir = tempdir().unwrap();
    let pol = RetentionPolicy {
        keep_last_n: Some(10),
        max_age_secs: None,
    };

    // Case 1: CloneFile overwriting a non-empty file in WAL frees old extents
    let img1 = dir.path().join("bug05_clone.rafs");
    {
        let vol = create_volume_handle(&img1, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/src.bin", 0, &[0x11u8; 8192], true, None).unwrap();
        vol_write_file(&vol, "main", "/dst.bin", 0, &[0x22u8; 8192], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    try_fast_clone_file(&img1, "main", "/src.bin", "/dst.bin", None)
        .unwrap()
        .expect("fast clone");
    assert!(
        try_fast_apply_retention(&img1, &pol, None).unwrap().is_none(),
        "R13-BUG-05: fast_retention must invalidate live_extents after WAL CloneFile"
    );
    let (mut store, mut state, _) = open_volume_image(&img1).unwrap();
    let rep = apply_retention(&mut store, &mut state, &pol, None).unwrap();
    assert_eq!(rep.gc.live_extents, 1);
    drop(store);
    assert!(run_fsck_image(&img1).unwrap().ok);

    // Case 2: RollbackBranch in WAL frees extents of the rolled-back branch
    let img2 = dir.path().join("bug05_rb.rafs");
    {
        let vol = create_volume_handle(&img2, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &[0x33u8; 4096], true, None).unwrap();
        vol_snapshot(&vol, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        vol_write_file(&vol, "main", "/extra.bin", 0, &[0x44u8; 8192], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            rollback_branch_to_snapshot(store, state, "main", "s0", None).unwrap();
        }
    }
    assert!(
        try_fast_apply_retention(&img2, &pol, None).unwrap().is_none(),
        "R13-BUG-05: fast_retention must invalidate live_extents after WAL RollbackBranch"
    );
    assert!(run_fsck_image(&img2).unwrap().ok);
}

#[test]
fn r13_bug06_summary_wal_handles_negative_refcount_deltas() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug06.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/a.bin", 0, &[0xAAu8; 8192], true, None).unwrap();
        vol_write_file(&vol, "main", "/b.bin", 0, &[0xBBu8; 8192], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        // Overwrite /b.bin by renaming /a.bin -> /b.bin (WAL RenamePath with negative refcount_deltas)
        vol_rename(&vol, "main", "/a.bin", "/b.bin", None).unwrap();
    }
    let sum = open_volume_summary_readonly(&img).unwrap();
    let (store, _, _) = open_volume_image_readonly(&img).unwrap();
    let expected_live = store.extents.values().filter(|e| e.refcount > 0).count();
    let expected_bytes: u64 = store
        .extents
        .values()
        .filter(|e| e.refcount > 0)
        .map(|e| e.payload_len as u64)
        .sum();
    assert_eq!(sum.live_extents, expected_live);
    assert_eq!(sum.live_extent_bytes, expected_bytes);
    assert_eq!(sum.live_extents, 1);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r13_bug07_hardlink_set_node_meta_unlink_and_link_read_file_fast_no_corruption() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug07.rafs");
    let data: Vec<u8> = (0..16384u32).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/hl_a.bin", 0, &data, true, None).unwrap();
        vol_hardlink(&vol, "main", "/hl_a.bin", "/hl_b.bin", None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }

    // 1) SetNodeMeta (tag set) on /hl_a.bin in WAL -> sibling /hl_b.bin MUST NOT silently read empty!
    try_fast_set_tag(&img, "main", "/hl_a.bin", "env", "prod", None)
        .unwrap()
        .expect("fast tag set");
    assert_eq!(read_file_fast(&img, "main", "/hl_a.bin").unwrap(), data);
    assert_eq!(
        read_file_fast(&img, "main", "/hl_b.bin").unwrap(),
        data,
        "R13-BUG-07: hardlink sibling read_file_fast returned corrupted/empty bytes after SetNodeMeta!"
    );

    // 2) Unlink /hl_a.bin (ApplyNode in WAL) -> surviving /hl_b.bin MUST still read full data!
    {
        let (vol, _) = rafs_engine::open_volume_handle(&img).unwrap();
        vol_unlink(&vol, "main", "/hl_a.bin", None).unwrap();
    }
    assert_eq!(
        read_file_fast(&img, "main", "/hl_b.bin").unwrap(),
        data,
        "R13-BUG-07: surviving hardlink sibling returned corrupted/empty bytes after ApplyNode unlink!"
    );

    // 3) Hardlink created in WAL on checkpointed file -> BOTH src AND dst read full data!
    let img2 = dir.path().join("bug07_hl.rafs");
    {
        let vol = create_volume_handle(&img2, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/single.bin", 0, &data, true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        vol_hardlink(&vol, "main", "/single.bin", "/single_link.bin", None).unwrap();
    }
    assert_eq!(
        read_file_fast(&img2, "main", "/single.bin").unwrap(),
        data,
        "R13-BUG-07: hardlink src returned corrupted/empty bytes after WAL Hardlink!"
    );
    assert_eq!(read_file_fast(&img2, "main", "/single_link.bin").unwrap(), data);
    assert!(run_fsck_image(&img).unwrap().ok);
    assert!(run_fsck_image(&img2).unwrap().ok);
}

#[test]
fn r13_bug08_tree_reader_preserves_own_extents_across_wal_ops() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug08.rafs");
    {
        let vol = create_volume_handle(&img, Some(16 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &[0x55u8; 8192], true, None).unwrap();
        vol_snapshot(&vol, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag_merge_t", BranchForkOpts::default()).unwrap();
        vol_fork_branch(&vol, "s_base", "ag_prom_t", BranchForkOpts::default()).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }

    // Dirty write on ag1 -> CreateSnapshot -> ForkBranch -> ForkBranchBatch -> ResetBranch -> Merge -> Promote -> DeleteSnapshot
    try_fast_write_file_v2(&img, "ag1", "/d1.bin", 0, &[0x66u8; 4096], true, None)
        .unwrap()
        .expect("fast write ag1");
    try_fast_create_snapshot(&img, "ag1", "s_ag1_dirty", SnapshotCreateOpts::default())
        .unwrap()
        .expect("fast snap dirty");
    try_fast_fork_branch(&img, "s_ag1_dirty", "ag_child", BranchForkOpts::default())
        .unwrap()
        .expect("fast fork child");
    try_fast_fork_branch_batch(
        &img,
        "s_ag1_dirty",
        &["ag_b1".to_string(), "ag_b2".to_string()],
        BranchForkOpts::default(),
    )
    .unwrap()
    .expect("fast fork batch");
    try_fast_reset_branch(&img, "ag_b1")
        .unwrap()
        .expect("fast reset");
    try_fast_merge_branches(&img, "ag1", "ag_merge_t", MergeStrategy::Ours, None)
        .unwrap()
        .expect("fast merge");
    try_fast_promote_branch(&img, "ag1", "ag_prom_t", None)
        .unwrap()
        .expect("fast promote");

    let (fast_state, _) = open_volume_trees_readonly(&img, false).unwrap();
    let (_, full_state, _) = open_volume_image_readonly(&img).unwrap();

    for (name, full_s) in &full_state.snapshots {
        let fast_s = &fast_state.snapshots[name];
        assert_eq!(fast_s.overlay_base_snap, full_s.overlay_base_snap, "snap {name} overlay_base_snap mismatch");
        assert_eq!(fast_s.own_extents, full_s.own_extents, "snap {name} own_extents mismatch");
    }
    for (name, full_b) in &full_state.branches {
        let fast_b = &fast_state.branches[name];
        assert_eq!(fast_b.overlay_base_snap, full_b.overlay_base_snap, "branch {name} overlay_base_snap mismatch");
        assert_eq!(fast_b.own_extents, full_b.own_extents, "branch {name} own_extents mismatch");
    }
    // Specifically verify dirty snapshot & child branch carry non-empty own_extents!
    assert!(!fast_state.snapshots["s_ag1_dirty"].own_extents.is_empty());
    assert_eq!(fast_state.branches["ag_child"].own_extents, fast_state.snapshots["s_ag1_dirty"].own_extents);
    assert_eq!(fast_state.branches["ag_b1"].own_extents, fast_state.snapshots["s_ag1_dirty"].own_extents);
    // Reset ag1 (whose base is s_base) -> own_extents MUST become empty and match full_state
    try_fast_reset_branch(&img, "ag1").unwrap().expect("fast reset ag1");
    let (fast_rst, _) = open_volume_trees_readonly(&img, false).unwrap();
    let (_, full_rst, _) = open_volume_image_readonly(&img).unwrap();
    assert!(fast_rst.branches["ag1"].own_extents.is_empty());
    assert_eq!(fast_rst.branches["ag1"].own_extents, full_rst.branches["ag1"].own_extents);
    assert!(fast_state.branches["ag_merge_t"].own_extents.is_empty());
    assert!(fast_state.branches["ag_prom_t"].own_extents.is_empty());

    // Delete s_base (force materializes dependents) -> own_extents MUST be cleared too
    try_fast_delete_snapshot(&img, "s_base", true).unwrap();
    let (fast_after, _) = open_volume_trees_readonly(&img, false).unwrap();
    let (_, full_after, _) = open_volume_image_readonly(&img).unwrap();
    for (name, full_b) in &full_after.branches {
        assert_eq!(fast_after.branches[name].overlay_base_snap, full_b.overlay_base_snap);
        assert_eq!(fast_after.branches[name].own_extents, full_b.own_extents);
    }
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r13_bug09_wal_slot_reuse_after_truncate_recovers_all_committed_frames() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug09_slot_reuse.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/trunc.bin", 0, &[0x5Au8; 12288], true, None).unwrap();
        // Truncate frees the 4096B extent slot into free_slots without putting it in tail_delta.removed_extents
        vol_truncate(&vol, "main", "/trunc.bin", 3000, None).unwrap();
        // Subsequent writes reuse the freed disk slot in the SAME WAL epoch
        vol_write_file(&vol, "main", "/reuse.bin", 0, &[0x7Bu8; 4096], true, None).unwrap();
        vol_write_file(&vol, "main", "/after.txt", 0, b"must-survive", true, None).unwrap();
    }
    let (_, _, report) = open_volume_image_readonly(&img).unwrap();
    assert!(!report.bad_tail_detected, "R13-BUG-09: lawful WAL slot reuse falsely triggered bad_tail_detected: {report:?}");
    assert_eq!(read_file_fast(&img, "main", "/trunc.bin").unwrap(), vec![0x5Au8; 3000]);
    assert_eq!(read_file_fast(&img, "main", "/reuse.bin").unwrap(), vec![0x7Bu8; 4096]);
    assert_eq!(read_file_fast(&img, "main", "/after.txt").unwrap(), b"must-survive");
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok && !fsck.bad_wal_tail_detected, "fsck failed: {fsck:?}");
}
