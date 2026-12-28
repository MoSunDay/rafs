use rafs_core::{GuardRule, GuardScope, RafsError, RetentionPolicy};
use rafs_engine::{
    add_guardrail, apply_retention, create_snapshot, create_volume_handle, create_volume_image,
    export_stream_fast, fork_branch, import_stream, lookup_node, open_volume_image,
    open_volume_trees_readonly, persist_full_checkpoint, read_file_all, rollback_branch_to_snapshot,
    run_fsck_image, try_fast_apply_retention, try_fast_reap_expired_branches, try_fast_set_tag,
    try_fast_write_file, try_fast_write_file_v2, vol_punch_hole, vol_set_tag, vol_sync_checkpoint,
    vol_truncate, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use std::fs;
use tempfile::tempdir;

#[test]
fn r12_bug04_apply_refcount_deltas_reclaims_freed_slots_into_freelist() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug04.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1070 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/a.bin", 0, &vec![0x11u8; 4096], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    // Overwrite /a.bin via try_fast_write_file_v2 (emits refcount_deltas: [(old_eid, -1)])
    let sum = try_fast_write_file_v2(&img, "main", "/a.bin", 0, &vec![0x22u8; 4096], true, None)
        .unwrap()
        .expect("fast write v2 must succeed");
    assert_eq!(sum.bytes_written, 4096);

    // Reopen replays WAL -> old extent drops to refcount 0 and MUST be reclaimed into free_slots!
    let (store, state, _) = open_volume_image(&img).unwrap();
    assert!(
        !store.free_slots.is_empty(),
        "R12-BUG-04 regression: freed extent slot from refcount_deltas was permanently leaked!"
    );
    let total_free: u64 = store.free_slots.iter().map(|s| s.alloc_len).sum();
    assert!(total_free >= 4096, "expected >= 4096 free bytes, got {total_free}");
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/a.bin").unwrap(), vec![0x22u8; 4096]);
    drop(store);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r12_bug05_fast_write_checks_wal_fit_before_writing_extents_and_stays_consistent() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug05.rafs");
    let big_xattr = vec![b'X'; 70 * 1024];
    {
        let vol = create_volume_handle(&img, Some(64 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/target.bin", 0, b"", true, None).unwrap();
        rafs_engine::vol_set_xattr(&vol, "main", "/target.bin", "user.pad", big_xattr.clone(), None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    // Write unique 64 KiB files into WAL until remaining WAL is < 24 KiB (still < 75% = 48 KiB)
    for i in 0..10u8 {
        let mut uniq = vec![0u8; 64 * 1024];
        for b in 0..16usize {
            uniq[b * 4096] = i;
            uniq[b * 4096 + 1] = b as u8;
        }
        let _ = try_fast_write_file_v2(&img, "main", &format!("/f{i}.bin"), 0, &uniq, true, None).unwrap();
    }
    let len_before = fs::metadata(&img).unwrap().len();
    let mut big = vec![0u8; 64 * 1024];
    for b in 0..16usize {
        big[b * 4096] = 0xAA;
        big[b * 4096 + 1] = b as u8;
    }
    // Overwriting /target.bin carries 24 KiB xattr + 16 blocks -> WAL frame > remaining WAL!
    let res = try_fast_write_file_v2(&img, "main", "/target.bin", 0, &big, true, None).unwrap();
    assert!(res.is_none(), "must fall back cleanly when WAL record does not fit");
    let len_after = fs::metadata(&img).unwrap().len();
    assert_eq!(
        len_before, len_after,
        "R12-BUG-05 regression: container grew with orphan extent bytes even though WAL rejected record!"
    );

    // Same test for --no-dedup try_fast_write_file
    let img2 = dir.path().join("bug05_nd.rafs");
    {
        let vol = create_volume_handle(&img2, Some(64 * 1024), false).unwrap();
        vol_write_file(&vol, "main", "/target.bin", 0, b"", true, None).unwrap();
        rafs_engine::vol_set_xattr(&vol, "main", "/target.bin", "user.pad", vec![b'Y'; 70 * 1024], None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    let len2_before = fs::metadata(&img2).unwrap().len();
    let res2 = try_fast_write_file(&img2, "main", "/target.bin", 0, &big, true, None).unwrap();
    assert!(res2.is_none(), "no-dedup fast write must reject oversized WAL payload before writing extents");
    assert_eq!(len2_before, fs::metadata(&img2).unwrap().len());
    assert!(run_fsck_image(&img).unwrap().ok);
    assert!(run_fsck_image(&img2).unwrap().ok);
}

#[test]
fn r12_bug06_fast_reap_is_atomic_when_batch_exceeds_wal_capacity() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug06.rafs");
    {
        let (mut store, mut state) = create_volume_image(&img, Some(64 * 1024), true).unwrap();
        create_snapshot(&mut store, &mut state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        // Create 320 expired empty-overlay branches so 320 DeleteBranch WAL records (~80 KiB) exceed 64 KiB WAL
        let names: Vec<String> = (0..320).map(|i| format!("exp-branch-{i:03}")).collect();
        let mut opts = BranchForkOpts::default();
        opts.ttl_secs = Some(0);
        rafs_engine::fork_branch_batch(&mut store, &mut state, "base", &names, opts).unwrap();
        persist_full_checkpoint(&mut store, &state).unwrap();
    }
    let far_future = rafs_core::now_ms() + 60_000;
    let fast_res = try_fast_reap_expired_branches(&img, Some(far_future)).unwrap();
    assert!(fast_res.is_none(), "oversized reap batch must return None BEFORE writing any WAL frames");

    // Verify ZERO branches were silently deleted mid-batch before fallback!
    let (mut store, mut state, _) = open_volume_image(&img).unwrap();
    assert_eq!(state.branches.len(), 321, "R12-BUG-06 regression: partial WAL reap mutated branches before returning None!");
    let rep = rafs_engine::reap_expired_branches(&mut store, &mut state, Some(far_future)).unwrap();
    assert_eq!(rep.reaped_branches.len(), 320);
    drop(store);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r12_bug07_fast_retention_does_not_report_stale_live_extents_after_wal_shrink_ops() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug07.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1070 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &vec![0x77u8; 32 * 1024], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        // Truncate /big.bin -> 0 (tail_delta == None, frees 8 extents in WAL!)
        vol_truncate(&vol, "main", "/big.bin", 0, None).unwrap();
    }
    let pol = RetentionPolicy { keep_last_n: Some(10), max_age_secs: None };
    // Fast retention MUST see invalidated live_extents -> return None so slow path reports exact 0 live extents
    assert!(
        try_fast_apply_retention(&img, &pol, None).unwrap().is_none(),
        "R12-BUG-07 regression: fast_retention returned stale live_extents after WAL truncate->0!"
    );
    let (mut store, mut state, _) = open_volume_image(&img).unwrap();
    let rep = apply_retention(&mut store, &mut state, &pol, None).unwrap();
    assert_eq!(rep.gc.live_extents, 0);
    assert_eq!(rep.gc.live_bytes, 0);
    drop(store);

    // Also verify after aligned punch_hole in WAL
    let img2 = dir.path().join("bug07_ph.rafs");
    {
        let vol = create_volume_handle(&img2, Some(8 * 1070 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/ph.bin", 0, &vec![0x88u8; 16 * 1024], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        vol_punch_hole(&vol, "main", "/ph.bin", 0, 8192, None).unwrap();
    }
    assert!(
        try_fast_apply_retention(&img2, &pol, None).unwrap().is_none(),
        "R12-BUG-07 regression: fast_retention returned stale live_extents after aligned WAL punch_hole!"
    );
    assert!(run_fsck_image(&img).unwrap().ok);
    assert!(run_fsck_image(&img2).unwrap().ok);
}

#[test]
fn r12_bug08_nonexistent_branch_returns_not_found_even_under_volume_guardrail() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug08.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1070 * 1024), true).unwrap();
        rafs_engine::vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
        vol_write_file(&vol, "main", "/eval/test.py", 0, b"ok", true, None).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            add_guardrail(
                store,
                state,
                GuardRule {
                    id: "g-eval".into(),
                    pattern: "/eval/**".into(),
                    scope: GuardScope::Volume,
                    deny_write: true,
                    deny_delete: true,
                    deny_rename: true,
                },
            )
            .unwrap();
        }
        // Slow path vol_write_file and vol_set_tag on nonexistent branch MUST return NotFound, not GuardrailDenied!
        let e1 = vol_write_file(&vol, "no-such-br", "/eval/test.py", 0, b"x", true, None).unwrap_err();
        assert!(matches!(e1, RafsError::NotFound(_)), "expected NotFound, got {e1:?}");
        let e2 = vol_set_tag(&vol, "no-such-br", "/eval/test.py", "k", "v", None).unwrap_err();
        assert!(matches!(e2, RafsError::NotFound(_)), "expected NotFound, got {e2:?}");
        // Existing branch still hits GuardrailDenied
        let e3 = vol_write_file(&vol, "main", "/eval/test.py", 0, b"x", true, None).unwrap_err();
        assert!(matches!(e3, RafsError::GuardrailDenied { .. }), "expected GuardrailDenied, got {e3:?}");
        vol_sync_checkpoint(&vol).unwrap();
    }
    // Fast path try_fast_set_tag on nonexistent branch MUST also return NotFound!
    let e_fast = try_fast_set_tag(&img, "no-such-br", "/eval/test.py", "k", "v", None).unwrap_err();
    assert!(matches!(e_fast, RafsError::NotFound(_)), "expected NotFound from fast set_tag, got {e_fast:?}");
}

#[test]
fn r12_bug09_tree_reader_rollback_updates_overlay_base_snap() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug09.rafs");
    {
        let (mut store, mut state) = create_volume_image(&img, Some(8 * 1070 * 1024), true).unwrap();
        let (t1, _) = rafs_engine::write_file_cow(&state.branches["main"].tree, &mut store, "/v.txt", 0, b"v1", true, true, 10).unwrap();
        state.branches.get_mut("main").unwrap().tree = t1;
        create_snapshot(&mut store, &mut state, "main", "s1", SnapshotCreateOpts::default()).unwrap();
        let (t2, _) = rafs_engine::write_file_cow(&state.branches["main"].tree, &mut store, "/v.txt", 0, b"v2", true, true, 20).unwrap();
        state.branches.get_mut("main").unwrap().tree = t2;
        create_snapshot(&mut store, &mut state, "main", "s2", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s2", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &state).unwrap();

        // Rollback ag1 from s2 -> s1 (writes MetaPolicyOp::RollbackBranch into WAL without full checkpoint)
        rollback_branch_to_snapshot(&mut store, &mut state, "ag1", "s1", None).unwrap();
        assert_eq!(state.branches["ag1"].overlay_base_snap.as_deref(), Some("s1"));
    }
    let (tree_state, _) = open_volume_trees_readonly(&img, false).unwrap();
    assert_eq!(
        tree_state.branches["ag1"].overlay_base_snap.as_deref(),
        Some("s1"),
        "R12-BUG-09 regression: tree_reader left stale overlay_base_snap after WAL RollbackBranch!"
    );
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r12_bug10_delta3_duplicate_tree_hash_distinct_inodes_preserved_without_aliasing() {
    let dir = tempdir().unwrap();
    let img1 = dir.path().join("src.rafs");
    let img2 = dir.path().join("dst.rafs");
    let full_arc = dir.path().join("base.delta");
    let inc_arc = dir.path().join("inc.delta");

    {
        let vol = create_volume_handle(&img1, Some(8 * 1070 * 1024), true).unwrap();
        // Two DISTINCT files (different inode_id, nlink=1) with IDENTICAL content & mode -> IDENTICAL tree_hash!
        vol_write_file(&vol, "main", "/dup_a.txt", 0, b"identical-content-42", true, None).unwrap();
        vol_write_file(&vol, "main", "/dup_b.txt", 0, b"identical-content-42", true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
        rafs_engine::export_stream(store, state, "base", None, &full_arc).unwrap();
    }
    // Mutate only a third file on main so /dup_a.txt and /dup_b.txt stay unchanged in RAFSDELTA3
    try_fast_write_file_v2(&img1, "main", "/delta_only.txt", 0, b"changed", true, None).unwrap();
    let exp = export_stream_fast(&img1, "main", Some("base"), &inc_arc).unwrap();
    assert!(exp.is_incremental);

    // Import full + RAFSDELTA3 incremental into fresh volume and verify /dup_a and /dup_b keep DISTINCT inode_ids!
    let (mut store2, mut state2) = create_volume_image(&img2, Some(8 * 1070 * 1024), true).unwrap();
    import_stream(&mut store2, &mut state2, &full_arc, "base", false).unwrap();
    import_stream(&mut store2, &mut state2, &inc_arc, "replicated", true).unwrap();

    let n_a = lookup_node(&state2.branches["replicated"].tree, "/dup_a.txt").unwrap();
    let n_b = lookup_node(&state2.branches["replicated"].tree, "/dup_b.txt").unwrap();
    assert_ne!(
        n_a.inode_id, n_b.inode_id,
        "R12-BUG-10 regression: RAFSDELTA3 aliased two distinct files sharing the same tree_hash!"
    );
    assert_eq!(n_a.nlink, 1);
    assert_eq!(n_b.nlink, 1);
    drop(store2);
    assert!(run_fsck_image(&img1).unwrap().ok);
    assert!(run_fsck_image(&img2).unwrap().ok);
}
