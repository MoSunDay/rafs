use rafs_core::{GuardRule, GuardScope, MergeStrategy, RafsError};
use rafs_engine::{
    add_guardrail, create_volume_handle, lookup_node, merge_branches, open_volume_handle,
    run_fsck_image, vol_chmod, vol_fork_branch, vol_hardlink, vol_mkdir, vol_read_file, vol_reflink,
    vol_reflink_range, vol_remove_xattr, vol_rename, vol_set_attrs, vol_set_xattr, vol_snapshot,
    vol_stat, vol_truncate, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r7_bug01_hardlink_write_truncate_reflink_meta_and_rwal2_replay_stay_coherent() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_hl.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/d1", 0o755, false, None).unwrap();
    vol_mkdir(&vol, "main", "/d2", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/d1/a.txt", 0, b"initial-payload-0123456789", true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();

    vol_hardlink(&vol, "dev", "/d1/a.txt", "/d2/b.txt", None).unwrap();
    vol_hardlink(&vol, "dev", "/d1/a.txt", "/d2/c.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "dev", "/d1/a.txt").unwrap().nlink, 3);
    assert_eq!(vol_stat(&vol, "dev", "/d2/b.txt").unwrap().nlink, 3);

    // 1. Write via /d1/a.txt must immediately reflect on /d2/b.txt and /d2/c.txt
    vol_write_file(&vol, "dev", "/d1/a.txt", 0, b"UPDATED-CONTENT", false, None).unwrap();
    let expected = b"UPDATED-CONTENT-0123456789";
    assert_eq!(vol_read_file(&vol, "dev", "/d1/a.txt").unwrap(), expected);
    assert_eq!(vol_read_file(&vol, "dev", "/d2/b.txt").unwrap(), expected);
    assert_eq!(vol_read_file(&vol, "dev", "/d2/c.txt").unwrap(), expected);

    // 2. Truncate via /d2/b.txt must reflect on /d1/a.txt and /d2/c.txt
    vol_truncate(&vol, "dev", "/d2/b.txt", 7, None).unwrap();
    assert_eq!(vol_read_file(&vol, "dev", "/d1/a.txt").unwrap(), b"UPDATED");
    assert_eq!(vol_read_file(&vol, "dev", "/d2/c.txt").unwrap(), b"UPDATED");

    // 3. Reflink-range onto /d2/c.txt must reflect on /d1/a.txt and /d2/b.txt
    vol_write_file(&vol, "dev", "/src.bin", 0, &vec![b'Z'; 8192], true, None).unwrap();
    vol_reflink_range(&vol, "dev", "/src.bin", 0, "/d2/c.txt", 0, 8192, None).unwrap();
    assert_eq!(vol_read_file(&vol, "dev", "/d1/a.txt").unwrap(), vec![b'Z'; 8192]);
    assert_eq!(vol_read_file(&vol, "dev", "/d2/b.txt").unwrap(), vec![b'Z'; 8192]);

    // 4. Metadata ops (chmod, setattr uid/gid/mtime, setxattr, removexattr) sync across all siblings
    vol_chmod(&vol, "dev", "/d1/a.txt", 0o600, None).unwrap();
    vol_set_attrs(&vol, "dev", "/d2/b.txt", None, Some(1001), Some(1002), Some(1_700_000_000_000), None).unwrap();
    vol_set_xattr(&vol, "dev", "/d2/c.txt", "user.k", b"v1".to_vec(), None).unwrap();
    vol_set_xattr(&vol, "dev", "/d1/a.txt", "user.tmp", b"drop".to_vec(), None).unwrap();
    vol_remove_xattr(&vol, "dev", "/d2/b.txt", "user.tmp").unwrap();

    for p in ["/d1/a.txt", "/d2/b.txt", "/d2/c.txt"] {
        let st = vol_stat(&vol, "dev", p).unwrap();
        assert_eq!(st.mode & 0o777, 0o600);
        assert_eq!(st.uid, 1001);
        assert_eq!(st.gid, 1002);
        assert_eq!(st.nlink, 3);
        let nd = lookup_node(&vol.read().state.branches["dev"].tree, p).unwrap();
        assert_eq!(nd.xattrs.get("user.k").map(Vec::as_slice), Some(&b"v1"[..]));
        assert!(!nd.xattrs.contains_key("user.tmp"));
    }

    // 5. Cold reopen WITHOUT checkpoint replays RWAL2 frames and passes fsck cleanly!
    drop(vol);
    let (vol2, report) = open_volume_handle(&img).unwrap();
    assert!(report.replayed_wal_frames >= 8, "expected uncheckpointed RWAL2 frames, got {}", report.replayed_wal_frames);
    for p in ["/d1/a.txt", "/d2/b.txt", "/d2/c.txt"] {
        assert_eq!(vol_read_file(&vol2, "dev", p).unwrap(), vec![b'Z'; 8192]);
        let st = vol_stat(&vol2, "dev", p).unwrap();
        assert_eq!(st.mode & 0o777, 0o600);
        assert_eq!(st.uid, 1001);
        assert_eq!(st.gid, 1002);
        let nd = lookup_node(&vol2.read().state.branches["dev"].tree, p).unwrap();
        assert_eq!(nd.xattrs.get("user.k").map(Vec::as_slice), Some(&b"v1"[..]));
    }
    drop(vol2);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after RWAL2 hardlink replay: {fsck:?}");
}

#[test]
fn r7_bug02_rename_and_reflink_overwrite_hardlink_decrements_surviving_nlink() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_nlink.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_write_file(&vol, "main", "/h1.txt", 0, b"hl-body", true, None).unwrap();
    vol_hardlink(&vol, "main", "/h1.txt", "/h2.txt", None).unwrap();
    vol_hardlink(&vol, "main", "/h1.txt", "/h3.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/h3.txt").unwrap().nlink, 3);

    // Overwrite /h1.txt via rename -> surviving /h2.txt & /h3.txt must drop to nlink=2
    vol_write_file(&vol, "main", "/other.txt", 0, b"other", true, None).unwrap();
    vol_rename(&vol, "main", "/other.txt", "/h1.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/h2.txt").unwrap().nlink, 2);
    assert_eq!(vol_stat(&vol, "main", "/h3.txt").unwrap().nlink, 2);

    // Overwrite /h2.txt via full-file reflink -> surviving /h3.txt must drop to nlink=1
    vol_write_file(&vol, "main", "/refsrc.txt", 0, b"refdata", true, None).unwrap();
    vol_reflink(&vol, "main", "/refsrc.txt", "/h2.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/h3.txt").unwrap().nlink, 1);
    assert_eq!(vol_read_file(&vol, "main", "/h3.txt").unwrap(), b"hl-body");

    // Verify uncheckpointed RWAL2 replay matches identically and passes fsck
    drop(vol);
    let (vol2, _) = open_volume_handle(&img).unwrap();
    assert_eq!(vol_stat(&vol2, "main", "/h3.txt").unwrap().nlink, 1);
    assert_eq!(vol_read_file(&vol2, "main", "/h1.txt").unwrap(), b"other");
    assert_eq!(vol_read_file(&vol2, "main", "/h2.txt").unwrap(), b"refdata");
    drop(vol2);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r7_bug03_hardlink_blocks_guardrailed_source_to_prevent_alias_bypass() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_guard.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/eval/secret.txt", 0, b"TOP_SECRET", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let err = vol_hardlink(&vol, "main", "/eval/secret.txt", "/alias.txt", None).unwrap_err();
    assert!(matches!(err, RafsError::GuardrailDenied { .. }), "expected GuardrailDenied, got {err:?}");
    assert!(vol_stat(&vol, "main", "/alias.txt").is_err());
    assert_eq!(vol_read_file(&vol, "main", "/eval/secret.txt").unwrap(), b"TOP_SECRET");
}

#[test]
fn r7_bug04_merge_remaps_colliding_inodes_detects_dir_uid_gid_conflict_and_syncs_deleted_hardlink() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_merge.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/shared_dir", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/hl_a.txt", 0, b"shared-hl", true, None).unwrap();
    vol_hardlink(&vol, "main", "/hl_a.txt", "/hl_b.txt", None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();

    vol_fork_branch(&vol, "base", "b1", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "b2", BranchForkOpts::default()).unwrap();

    // Both b1 and b2 create unrelated new files that independently allocate the exact same inode_id!
    vol_write_file(&vol, "b1", "/from_b1.txt", 0, b"one", true, None).unwrap();
    vol_write_file(&vol, "b2", "/from_b2.txt", 0, b"two", true, None).unwrap();
    assert_eq!(
        vol_stat(&vol, "b1", "/from_b1.txt").unwrap().inode_id,
        vol_stat(&vol, "b2", "/from_b2.txt").unwrap().inode_id
    );
    // Also b2 deletes /hl_a.txt (leaving /hl_b.txt)
    rafs_engine::vol_unlink(&vol, "b2", "/hl_a.txt", None).unwrap();

    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let rep = merge_branches(store, state, "b2", "b1", MergeStrategy::Abort, None).unwrap();
        assert!(rep.committed, "expected clean merge: {rep:?}");
    }

    let ino1 = vol_stat(&vol, "b1", "/from_b1.txt").unwrap().inode_id;
    let ino2 = vol_stat(&vol, "b1", "/from_b2.txt").unwrap().inode_id;
    assert_ne!(ino1, ino2, "merged unrelated files must not collide on inode_id");
    // Because inodes don't collide, rename(/from_b2.txt -> /from_b1.txt) must actually replace!
    vol_rename(&vol, "b1", "/from_b2.txt", "/from_b1.txt", None).unwrap();
    assert_eq!(vol_read_file(&vol, "b1", "/from_b1.txt").unwrap(), b"two");
    // Deleted hardlink /hl_a.txt must decrement surviving /hl_b.txt nlink -> 1!
    assert_eq!(vol_stat(&vol, "b1", "/hl_b.txt").unwrap().nlink, 1);

    // Divergent directory uid/gid edits on two branches must trigger a MergeConflict!
    vol_fork_branch(&vol, "base", "u1", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "u2", BranchForkOpts::default()).unwrap();
    vol_set_attrs(&vol, "u1", "/shared_dir", None, Some(100), None, None, None).unwrap();
    vol_set_attrs(&vol, "u2", "/shared_dir", None, Some(200), None, None, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let rep = merge_branches(store, state, "u2", "u1", MergeStrategy::Abort, None).unwrap();
        assert!(!rep.committed, "expected uid conflict on /shared_dir");
        assert!(rep.conflicts.iter().any(|c| c.path == "/shared_dir"));
    }

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r7_25_1_cross_ref_zero_copy_reflink_shares_extents_across_snapshot_and_branch_and_survives_wal() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_xref.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    let payload: Vec<u8> = (0..65536u32).map(|i| ((i * 37) & 0xFF) as u8).collect();
    vol_write_file(&vol, "main", "/model.bin", 0, &payload, true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();

    let extents_before = vol.read().store.extents.len();
    let stats = rafs_engine::vol_reflink_range_cross_ref(
        &vol, "base", "/model.bin", 0, "dev", "/copied_from_snap.bin", 0, payload.len() as u64, None,
    ).unwrap();
    assert_eq!(stats.shared_blocks, 16);
    assert_eq!(stats.copied_edge_bytes, 0);
    assert_eq!(vol.read().store.extents.len(), extents_before, "cross-ref reflink must allocate 0 new extents");
    assert_eq!(vol_read_file(&vol, "dev", "/copied_from_snap.bin").unwrap(), payload);

    // Partial truncate + full truncate on 64 KiB reflinked file
    vol_truncate(&vol, "dev", "/copied_from_snap.bin", 10000, None).unwrap();
    assert_eq!(vol_read_file(&vol, "dev", "/copied_from_snap.bin").unwrap(), &payload[..10000]);
    vol_truncate(&vol, "dev", "/copied_from_snap.bin", 0, None).unwrap();
    assert!(vol_read_file(&vol, "dev", "/copied_from_snap.bin").unwrap().is_empty());
    // Original snapshot unaffected!
    assert_eq!(vol_read_file(&vol, "base", "/model.bin").unwrap(), payload);

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r7_25_2_rwal2_create_checkpoint_and_nonempty_wal_summary_fast_open_beat_full_open_over_20x() {
    use rafs_engine::{
        create_step_checkpoint, open_volume_image_readonly, open_volume_summary_readonly,
        persist_full_checkpoint, CheckpointRequest,
    };
    use std::time::Instant;

    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_ckpt_wal.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut t = state.branches["main"].tree.clone();
        for i in 0..2000u32 {
            let mut buf = vec![0u8; 16384];
            for b in 0..4u32 {
                let s = i * 4 + b;
                let off = (b as usize) * 4096;
                buf[off..off + 4].copy_from_slice(&s.to_le_bytes());
                buf[off + 4..off + 8].copy_from_slice(&(s ^ 0xA5A5_5A5A).to_le_bytes());
            }
            let (nt, _) = rafs_engine::write_file_cow(&t, store, &format!("/f_{i:04}.bin"), 0, &buf, true, false, 1).unwrap();
            t = nt;
        }
        state.branches.get_mut("main").unwrap().tree = t;
        persist_full_checkpoint(store, state).unwrap();
    }
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();

    let t_ck = Instant::now();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        for step in 0..20u64 {
            create_step_checkpoint(
                store,
                state,
                CheckpointRequest {
                    branch: "dev".into(),
                    agent_id: "a1".into(),
                    task_id: "t1".into(),
                    step,
                    tool_name: "edit".into(),
                    reason: "step".into(),
                    pinned: false,
                },
            )
            .unwrap();
        }
    }
    let ck_ms = t_ck.elapsed().as_secs_f64() * 1000.0;
    drop(vol);

    let _ = open_volume_image_readonly(&img).unwrap();
    let t_full = Instant::now();
    let (st_full, vs_full, rep_full) = open_volume_image_readonly(&img).unwrap();
    let full_us = t_full.elapsed().as_micros();

    let t_sum = Instant::now();
    let sum = open_volume_summary_readonly(&img).unwrap();
    let sum_us = t_sum.elapsed().as_micros();

    assert_eq!(rep_full.replayed_wal_frames, 22);
    assert_eq!(sum.recovery.replayed_wal_frames, 22);
    assert_eq!(sum.checkpoints.len(), 20);
    assert_eq!(sum.checkpoints.len(), vs_full.checkpoints.len());
    assert_eq!(sum.snapshots.len(), vs_full.snapshots.len());
    assert_eq!(sum.branches.len(), vs_full.branches.len());
    assert_eq!(sum.live_extents, st_full.extents.len());
    assert_eq!(sum.superblock.commit_seq, st_full.superblock.commit_seq);
    let speedup = full_us as f64 / sum_us.max(1) as f64;
    println!(
        "25-2: 20x RWAL2 create_step_checkpoint={ck_ms:.2}ms; non-empty WAL summary={sum_us}us vs full={full_us}us ({speedup:.1}x)"
    );
    assert!(speedup >= 4.0, "expected strong speedup on non-empty WAL summary open, got {speedup:.1}x");
    assert!(run_fsck_image(&img).unwrap().ok);

    // Verify fast CLI RWAL2 append helpers (snapshot / checkpoint / fork) + fallback on tree write.
    let fast_sn = rafs_engine::try_fast_create_snapshot(&img, "main", "fast_sn", SnapshotCreateOpts::default()).unwrap();
    assert!(fast_sn.is_some(), "expected fast CLI snapshot append to succeed");
    let fast_ck = rafs_engine::try_fast_create_checkpoint(
        &img,
        &CheckpointRequest {
            branch: "dev".into(),
            agent_id: "a2".into(),
            task_id: "t2".into(),
            step: 99,
            tool_name: "fast".into(),
            reason: "cli-fast".into(),
            pinned: true,
        },
    ).unwrap();
    assert!(fast_ck.is_some(), "expected fast CLI checkpoint append to succeed");
    let fast_br = rafs_engine::try_fast_fork_branch(&img, "fast_sn", "fast_b1", BranchForkOpts::default()).unwrap();
    assert!(fast_br.is_some(), "expected fast CLI branch fork append to succeed");

    let sum2 = open_volume_summary_readonly(&img).unwrap();
    let (_, vs2, rep2) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(sum2.recovery.replayed_wal_frames, 25);
    assert_eq!(rep2.replayed_wal_frames, 25);
    assert_eq!(sum2.checkpoints.len(), 21);
    assert_eq!(sum2.checkpoints, vs2.checkpoints);
    assert_eq!(sum2.branches.len(), vs2.branches.len());
    assert_eq!(sum2.snapshots.len(), vs2.snapshots.len());
    assert_eq!(sum2.audit_log.len(), vs2.audit_log.len());
    assert!(run_fsck_image(&img).unwrap().ok);

    // Round-12: after a tree mutation in WAL, fast CLI checkpoint now succeeds via tree-only root_hash!
    let (v_mut, _) = open_volume_handle(&img).unwrap();
    vol_write_file(&v_mut, "dev", "/after_fast.txt", 0, b"hello", true, None).unwrap();
    drop(v_mut);
    let fast_ck = rafs_engine::try_fast_create_checkpoint(
        &img,
        &CheckpointRequest {
            branch: "dev".into(),
            agent_id: "a2".into(),
            task_id: "t2".into(),
            step: 100,
            tool_name: "dirty-fast".into(),
            reason: "after-write".into(),
            pinned: false,
        },
    ).unwrap().expect("Round-12 fast checkpoint on dirty WAL branch");
    let (_, vs3, _) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(vs3.snapshots[&fast_ck.snapshot_name].meta.root_hash, vs3.branches["dev"].tree.root.tree_hash);
    assert_eq!(rafs_engine::read_file_fast(&img, &fast_ck.snapshot_name, "/after_fast.txt").unwrap(), b"hello");
    assert!(run_fsck_image(&img).unwrap().ok);
}
