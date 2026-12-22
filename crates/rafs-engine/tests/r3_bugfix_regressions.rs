use rafs_engine::{
    create_snapshot, create_step_checkpoint, create_volume_handle, delete_snapshot, fork_branch,
    list_checkpoints, open_volume_handle, rollback_branch_to_snapshot, run_fsck_image,
    vol_read_file, vol_write_file, BranchForkOpts, CheckpointRequest, SnapshotCreateOpts,
    VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r3_bug01_force_delete_base_snap_materializes_overlays_and_multi_level_fork_stays_fsck_clean() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_bug01.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Seed baseline data on main -> base-v1
    vol_write_file(&vol, "main", "/shared.txt", 0, b"baseline-shared-payload", true, None).unwrap();
    vol_write_file(&vol, "main", "/keep.txt", 0, b"baseline-keep-payload", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base-v1", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base-v1", "agent-a", BranchForkOpts::default()).unwrap();
    }
    // agent-a mutates /shared.txt (overlay delta) and creates an overlay snapshot snap-a1
    vol_write_file(&vol, "agent-a", "/shared.txt", 0, b"agent-a-v1-full-payload", false, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "agent-a", "snap-a1", SnapshotCreateOpts::default()).unwrap();
        // Fork agent-b from overlay snapshot snap-a1 (must flatten to 1-level overlay!)
        fork_branch(store, state, "snap-a1", "agent-b", BranchForkOpts::default()).unwrap();
        assert_eq!(state.branches["agent-b"].overlay_base_snap.as_deref(), Some("base-v1"));
    }
    // Mutate main so main no longer holds /shared.txt or /keep.txt original extents
    vol_write_file(&vol, "main", "/shared.txt", 0, b"main-new-1", false, None).unwrap();
    vol_write_file(&vol, "main", "/keep.txt", 0, b"main-new-2", false, None).unwrap();

    // Force-delete base-v1 while agent-a, agent-b, and snap-a1 still depend on it!
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        delete_snapshot(store, state, "base-v1", true).unwrap();
        assert!(state.branches["agent-a"].overlay_base_snap.is_none());
        assert!(state.branches["agent-b"].overlay_base_snap.is_none());
        assert!(state.snapshots["snap-a1"].overlay_base_snap.is_none());
    }

    // All dependents remain 100% readable after base-v1 force deletion!
    assert_eq!(vol_read_file(&vol, "agent-a", "/keep.txt").unwrap(), b"baseline-keep-payload");
    assert_eq!(vol_read_file(&vol, "agent-a", "/shared.txt").unwrap(), b"agent-a-v1-full-payload");
    assert_eq!(vol_read_file(&vol, "agent-b", "/keep.txt").unwrap(), b"baseline-keep-payload");
    assert_eq!(vol_read_file(&vol, "agent-b", "/shared.txt").unwrap(), b"agent-a-v1-full-payload");
    assert_eq!(vol_read_file(&vol, "snap-a1", "/keep.txt").unwrap(), b"baseline-keep-payload");

    // Reopen + fsck MUST pass 100% with exact refcounts!
    drop(vol);
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed after force-delete base-v1: {:?}", rep);
}

#[test]
fn r3_bug01_and_bug06_rollback_updates_ancestors_and_snapshot_delete_cleans_checkpoints() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_bug06.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_write_file(&vol, "main", "/code.rs", 0, b"v0", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base-v0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base-v0", "agent-x", BranchForkOpts::default()).unwrap();
    }
    vol_write_file(&vol, "agent-x", "/code.rs", 0, b"v1", false, None).unwrap();
    let ck1 = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_step_checkpoint(
            store,
            state,
            CheckpointRequest {
                branch: "agent-x".into(),
                agent_id: "agent-x".into(),
                task_id: "t1".into(),
                step: 1,
                tool_name: "edit".into(),
                reason: "step1".into(),
                pinned: false,
            },
        )
        .unwrap()
    };
    vol_write_file(&vol, "agent-x", "/code.rs", 0, b"v2-bad", false, None).unwrap();

    // Rollback agent-x to ck1's overlay snapshot -> must flatten to base-v0 AND record ck1 seq in ancestors!
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rollback_branch_to_snapshot(store, state, "agent-x", &ck1.snapshot_name, None).unwrap();
        let ck_seq = state.snapshots[&ck1.snapshot_name].meta.snapshot_seq;
        let br = &state.branches["agent-x"];
        assert_eq!(br.overlay_base_snap.as_deref(), Some("base-v0"));
        assert_eq!(br.meta.base_snapshot_seq, ck_seq);
        assert!(br.ancestor_snapshots.contains(&ck_seq));
    }
    assert_eq!(vol_read_file(&vol, "agent-x", "/code.rs").unwrap(), b"v1");

    // Force-deleting ck1's snapshot MUST also remove ck1 from state.checkpoints (R3-BUG-06)
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        delete_snapshot(store, state, &ck1.snapshot_name, true).unwrap();
        assert!(list_checkpoints(state, Some("agent-x"), None, None).is_empty());
    }
    assert_eq!(vol_read_file(&vol, "agent-x", "/code.rs").unwrap(), b"v1");
    drop(vol);
    let (_v2, _) = open_volume_handle(&img).unwrap();
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed after rollback+ckpt delete: {:?}", rep);
}

#[test]
fn r3_bug03_and_bug04_truncate_and_unaligned_reflink_range_enforce_quota_and_self_reflink_noop() {
    use rafs_core::{error_to_errno, QuotaPolicy, RafsError};
    use rafs_engine::{vol_reflink, vol_reflink_range, vol_truncate};

    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_quota.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Seed 16 KiB baseline file on main
    let data: Vec<u8> = (0..16384u32).map(|i| ((i * 37) & 0xff) as u8).collect();
    vol_write_file(&vol, "main", "/base.bin", 0, &data, true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(
            store,
            state,
            "s0",
            "tiny-agent",
            BranchForkOpts {
                quota: QuotaPolicy {
                    max_exclusive_bytes: Some(2048),
                    max_inodes: None,
                },
                ..Default::default()
            },
        )
        .unwrap();
    }

    // R3-BUG-03: Mid-block truncate of shared baseline file allocates 3000B exclusive COW > 2048B limit -> EDQUOT!
    let t_err = vol_truncate(&vol, "tiny-agent", "/base.bin", 3000, None).unwrap_err();
    assert!(matches!(t_err, RafsError::QuotaExceeded { .. }));
    assert_eq!(error_to_errno(&t_err), libc::EDQUOT);
    // Truncating to 1024B fits inside 2048B limit
    vol_truncate(&vol, "tiny-agent", "/base.bin", 1024, None).unwrap();

    // R3-BUG-04: Unaligned reflink_range allocates new COW bytes > 2048B -> EDQUOT!
    let r_err = vol_reflink_range(&vol, "tiny-agent", "/base.bin", 1, "/copy.bin", 0, 1000, None);
    assert!(r_err.is_ok()); // 1000B + 1024B = 2024B <= 2048B
    let r_err2 = vol_reflink_range(&vol, "tiny-agent", "/base.bin", 3, "/copy2.bin", 0, 500, None).unwrap_err();
    assert_eq!(error_to_errno(&r_err2), libc::EDQUOT);

    // Self-reflink is a clean no-op preserving next_inode_id
    let ino_before = vol.read().state.branches["main"].tree.next_inode_id;
    let stats = vol_reflink(&vol, "main", "/base.bin", "/base.bin", None).unwrap();
    assert_eq!(stats.cloned_bytes, 16384);
    assert_eq!(vol.read().state.branches["main"].tree.next_inode_id, ino_before);

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r3_bug07_import_stream_recomputes_next_inode_and_rejects_trailing_bytes() {
    use rafs_engine::{export_stream, import_stream};

    let dir = tempdir().unwrap();
    let img1 = dir.path().join("src.rafs");
    let img2 = dir.path().join("dst.rafs");
    let arc = dir.path().join("full.rfsdelta");

    let v1 = create_volume_handle(&img1, None, true).unwrap();
    vol_write_file(&v1, "main", "/x.txt", 0, b"hello-transfer", true, None).unwrap();
    {
        let mut g = v1.write();
        let VolumeInner { store, state, .. } = &mut *g;
        export_stream(store, state, "main", None, &arc).unwrap();
    }

    // Append 4 trailing garbage bytes after valid RAFSDELTA2 payload (manifest sig still valid!)
    let mut forged = std::fs::read(&arc).unwrap();
    forged.extend_from_slice(b"JUNK");
    let bad_arc = dir.path().join("trailing.rfsdelta");
    std::fs::write(&bad_arc, &forged).unwrap();

    let v2 = create_volume_handle(&img2, None, true).unwrap();
    {
        let mut g = v2.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let err = import_stream(store, state, &bad_arc, "bad-imp", true).unwrap_err();
        assert!(err.to_string().contains("trailing"), "got: {err}");
        // Clean import succeeds and next_inode_id > all existing nodes
        import_stream(store, state, &arc, "good-imp", true).unwrap();
        let br = &state.branches["good-imp"];
        let x_ino = rafs_engine::lookup_node(&br.tree, "/x.txt").unwrap().inode_id;
        assert!(br.tree.next_inode_id > x_ino);
    }
    // Writing a new file on imported branch allocates distinct non-colliding inode_id
    vol_write_file(&v2, "good-imp", "/y.txt", 0, b"second", true, None).unwrap();
    let g2 = v2.read();
    let ix = rafs_engine::lookup_node(&g2.state.branches["good-imp"].tree, "/x.txt").unwrap().inode_id;
    let iy = rafs_engine::lookup_node(&g2.state.branches["good-imp"].tree, "/y.txt").unwrap().inode_id;
    assert_ne!(ix, iy);
    drop(g2);
    drop(v2);
    assert!(run_fsck_image(&img2).unwrap().ok);
}

#[test]
fn r3_wal_group_commit_32_durable_writers_survive_uncheckpointed_reopen_and_pass_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_wal_gc.rafs");
    let vol = create_volume_handle(&img, Some(32 * 1024 * 1024), false).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        let names: Vec<String> = (0..32).map(|i| format!("w-{i:02}")).collect();
        rafs_engine::fork_branch_batch(store, state, "base", &names, BranchForkOpts::default()).unwrap();
    }

    let t0 = std::time::Instant::now();
    let mut handles = Vec::new();
    for i in 0..32u32 {
        let v = std::sync::Arc::clone(&vol);
        handles.push(std::thread::spawn(move || {
            let br = format!("w-{i:02}");
            for j in 0..10u32 {
                let mut payload = vec![((i * 13 + j * 7) % 251) as u8; 4096];
                payload[0..4].copy_from_slice(&i.to_le_bytes());
                payload[4..8].copy_from_slice(&j.to_le_bytes());
                vol_write_file(&v, &br, &format!("/f_{j:02}.bin"), 0, &payload, true, Some(br.clone())).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (waves, frames) = rafs_engine::wal_group::group_commit_stats(&vol.read().wal_group);
    println!(
        "R3 WAL group commit (32 durable threads x 10 x 4KiB = 320 writes): {:.2} ms ({:.1} ops/s, waves={}, frames={}, avg_batch={:.1})",
        elapsed_ms,
        320.0 / (elapsed_ms / 1000.0),
        waves,
        frames,
        frames as f64 / waves.max(1) as f64
    );

    // Drop WITHOUT calling vol_sync_checkpoint -> simulates sudden process exit after write() returned!
    drop(vol);

    // Reopen and verify ALL 320 writes survived via WAL replay + fsck clean
    let (vol2, rep) = open_volume_handle(&img).unwrap();
    assert!(rep.replayed_wal_frames >= 320, "expected >=320 replayed WAL frames, got {}", rep.replayed_wal_frames);
    assert!(!rep.bad_tail_detected);
    for i in 0..32u32 {
        let br = format!("w-{i:02}");
        for j in 0..10u32 {
            let got = vol_read_file(&vol2, &br, &format!("/f_{j:02}.bin")).unwrap();
            assert_eq!(got.len(), 4096);
            assert_eq!(&got[0..4], &i.to_le_bytes());
            assert_eq!(&got[4..8], &j.to_le_bytes());
        }
    }
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after WAL group commit reopen: {:?}", fsck);
}

#[test]
fn r3_wal_reordered_uncommitted_extent_rejected_as_torn_tail() {
    use std::os::unix::fs::FileExt;
    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_reordered.rafs");
    let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), false).unwrap();
    vol_write_file(&vol, "main", "/ok.bin", 0, &[0x11u8; 4096], true, None).unwrap();
    vol_write_file(&vol, "main", "/unflushed.bin", 0, &[0x22u8; 4096], true, None).unwrap();
    // Locate the extent offset of /unflushed.bin and zero it on disk to simulate power loss
    // where a WAL frame hit NAND before its extent payload did.
    let bad_off = {
        let g = vol.read();
        let node = rafs_engine::lookup_node(&g.state.branches["main"].tree, "/unflushed.bin").unwrap();
        let rafs_engine::NodeKind::File { blocks, .. } = &node.kind else { panic!() };
        let eid = blocks[&0].extent_id;
        g.store.extents[&eid].offset
    };
    drop(vol);
    let f = std::fs::OpenOptions::new().read(true).write(true).open(&img).unwrap();
    f.write_all_at(&[0u8; 4096], bad_off).unwrap();
    f.sync_all().unwrap();
    drop(f);

    // Reopening must detect the uncommitted reordered extent as a torn tail, keep /ok.bin,
    // reject /unflushed.bin, seal epoch cleanly, and pass fsck!
    let (vol2, rep) = open_volume_handle(&img).unwrap();
    assert!(rep.bad_tail_detected, "expected torn tail detection on reordered extent");
    assert_eq!(vol_read_file(&vol2, "main", "/ok.bin").unwrap(), vec![0x11u8; 4096]);
    assert!(vol_read_file(&vol2, "main", "/unflushed.bin").is_err());
    drop(vol2);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck must pass after sealing reordered tail: {:?}", fsck);
}
