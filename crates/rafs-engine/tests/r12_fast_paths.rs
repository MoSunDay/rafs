use rafs_core::RafsError;
use rafs_engine::{
    create_snapshot, create_volume_handle, create_volume_image, diff_refs_fast, export_stream,
    export_stream_fast, fork_branch, import_stream, import_stream_fast, open_volume_image,
    persist_full_checkpoint, read_file_all, read_file_fast, run_fsck_image,
    try_fast_import_stream_v3, try_fast_write_file_v2, vol_set_xattr, vol_symlink,
    vol_sync_checkpoint, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r12_02_1_fast_delta3_import_parity_snapshot_branch_tamper_and_fsck() {
    let dir = tempdir().unwrap();
    let src_img = dir.path().join("src.rafs");
    let dst_fast = dir.path().join("dst_fast.rafs");
    let dst_slow = dir.path().join("dst_slow.rafs");
    let base_arc = dir.path().join("base.delta");
    let inc_arc = dir.path().join("inc.delta");

    let big_seed = vec![0x42u8; 32 * 1024];
    {
        let vol = create_volume_handle(&src_img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &big_seed, true, None).unwrap();
        vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"v\":1}", true, None).unwrap();
        vol_symlink(&vol, "main", "/link_cfg", "/cfg.json", None).unwrap();
        vol_set_xattr(&vol, "main", "/cfg.json", "user.env", b"prod".to_vec(), None).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
            fork_branch(store, state, "base", "ag1", BranchForkOpts::default()).unwrap();
            persist_full_checkpoint(store, state).unwrap();
            export_stream(store, state, "base", None, &base_arc).unwrap();
        }
    }
    try_fast_write_file_v2(&src_img, "ag1", "/cfg.json", 0, b"{\"v\":2,\"ok\":true}", true, None).unwrap();
    try_fast_write_file_v2(&src_img, "ag1", "/new_note.txt", 0, b"hello-delta3-fast-import", true, None).unwrap();
    try_fast_write_file_v2(&src_img, "ag1", "/dup_blk.bin", 0, &big_seed[..4096], true, None).unwrap();
    let exp = export_stream_fast(&src_img, "ag1", Some("base"), &inc_arc).unwrap();
    assert!(exp.is_incremental);

    // Prepare identical base on dst_fast and dst_slow
    for img in [&dst_fast, &dst_slow] {
        let (mut st, mut vs) = create_volume_image(img, Some(8 * 1024 * 1024), true).unwrap();
        import_stream(&mut st, &mut vs, &base_arc, "base", false).unwrap();
        drop((st, vs));
    }

    // Slow reference import (snapshot + branch)
    let (slow_snap_rep, slow_br_rep) = {
        let (mut st, mut vs, _) = open_volume_image(&dst_slow).unwrap();
        let r1 = import_stream(&mut st, &mut vs, &inc_arc, "inc_snap", false).unwrap();
        let r2 = import_stream(&mut st, &mut vs, &inc_arc, "inc_br", true).unwrap();
        (r1, r2)
    };

    // Fast zero-decode import (snapshot + branch back-to-back in active WAL!)
    let fast_snap_rep = try_fast_import_stream_v3(&dst_fast, &inc_arc, "inc_snap", false)
        .unwrap()
        .expect("fast import snapshot must fire");
    let fast_br_rep = try_fast_import_stream_v3(&dst_fast, &inc_arc, "inc_br", true)
        .unwrap()
        .expect("fast import branch must fire");

    assert_eq!(fast_snap_rep.root_hash, slow_snap_rep.root_hash);
    assert_eq!(fast_br_rep.root_hash, slow_br_rep.root_hash);
    assert!(fast_snap_rep.is_incremental && fast_br_rep.is_incremental);

    // Immediate fast read & diff BEFORE any checkpoint
    assert_eq!(read_file_fast(&dst_fast, "inc_snap", "/big.bin").unwrap(), big_seed);
    assert_eq!(read_file_fast(&dst_fast, "inc_snap", "/cfg.json").unwrap(), b"{\"v\":2,\"ok\":true}");
    assert_eq!(read_file_fast(&dst_fast, "inc_br", "/new_note.txt").unwrap(), b"hello-delta3-fast-import");
    assert_eq!(read_file_fast(&dst_fast, "inc_br", "/dup_blk.bin").unwrap(), &big_seed[..4096]);
    let d = diff_refs_fast(&dst_fast, "base", "inc_br").unwrap();
    assert_eq!(d.added + d.modified, 3);

    // Negative security checks: duplicate name, tampered manifest, tampered payload, trailing bytes, broken chain
    assert!(matches!(
        try_fast_import_stream_v3(&dst_fast, &inc_arc, "inc_snap", false),
        Err(RafsError::AlreadyExists(_))
    ));
    let raw = std::fs::read(&inc_arc).unwrap();
    let mut tam_m = raw.clone();
    tam_m[20] ^= 0xFF;
    let tam_m_p = dir.path().join("tam_m.delta");
    std::fs::write(&tam_m_p, &tam_m).unwrap();
    assert!(matches!(
        try_fast_import_stream_v3(&dst_fast, &tam_m_p, "bad_m", false),
        Err(RafsError::Corruption(_))
    ));
    let mut tam_p = raw.clone();
    *tam_p.last_mut().unwrap() ^= 0xFF;
    let tam_p_p = dir.path().join("tam_p.delta");
    std::fs::write(&tam_p_p, &tam_p).unwrap();
    assert!(matches!(
        try_fast_import_stream_v3(&dst_fast, &tam_p_p, "bad_p", false),
        Err(RafsError::Corruption(_))
    ));
    let mut trail = raw.clone();
    trail.push(0x00);
    let trail_p = dir.path().join("trail.delta");
    std::fs::write(&trail_p, &trail).unwrap();
    assert!(matches!(
        try_fast_import_stream_v3(&dst_fast, &trail_p, "bad_t", false),
        Err(RafsError::Corruption(_))
    ));
    let empty_img = dir.path().join("empty.rafs");
    let (es, evs) = create_volume_image(&empty_img, Some(8 * 1024 * 1024), true).unwrap();
    drop((es, evs));
    assert!(matches!(
        import_stream_fast(&empty_img, &inc_arc, "broken", false),
        Err(RafsError::Conflict(_))
    ));

    // Crash-reopen WAL replay -> write onto imported branch -> checkpoint -> force-delete base -> fsck ok=true!
    {
        let (st, vs, rep) = open_volume_image(&dst_fast).unwrap();
        assert_eq!(rep.replayed_wal_frames, 2);
        assert_eq!(read_file_all(&vs.snapshots["inc_snap"].tree, &st, "/new_note.txt").unwrap(), b"hello-delta3-fast-import");
        assert_eq!(read_file_all(&vs.branches["inc_br"].tree, &st, "/big.bin").unwrap(), big_seed);
    }
    assert!(run_fsck_image(&dst_fast).unwrap().ok);
    {
        let vol = rafs_engine::open_volume_handle(&dst_fast).unwrap().0;
        vol_write_file(&vol, "inc_br", "/extra.txt", 0, b"on-imported-branch", true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }
    assert!(run_fsck_image(&dst_fast).unwrap().ok);
}

#[test]
fn r12_02_2_fast_import_dir_parity_mode_symlink_dedup_guardrail_quota_and_fsck() {
    use rafs_core::{GuardRule, GuardScope, QuotaPolicy};
    use rafs_engine::{
        add_guardrail, lookup_node, set_branch_quota, try_fast_import_host_dir, vol_readlink,
        vol_stat,
    };
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let img = dir.path().join("impdir.rafs");
    let seed_data = vec![0x7Au8; 8192];
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/seed.bin", 0, &seed_data, true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag_ov", BranchForkOpts::default()).unwrap();
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "lock-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }

    let host = dir.path().join("host_small");
    std::fs::create_dir_all(host.join("sub")).unwrap();
    std::fs::set_permissions(host.join("sub"), std::fs::Permissions::from_mode(0o750)).unwrap();
    std::fs::write(host.join("sub/run.sh"), b"#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(host.join("sub/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(host.join("dup.bin"), &seed_data[..4096]).unwrap();
    std::os::unix::fs::symlink("sub/run.sh", host.join("latest.sh")).unwrap();

    // Guardrail enforcement on fast path
    let err_g = try_fast_import_host_dir(&img, "ag_ov", &host, "/eval").unwrap_err();
    assert!(matches!(err_g, RafsError::GuardrailDenied { .. }));

    // Fast import into overlay branch with prefix /pkg
    let stats = try_fast_import_host_dir(&img, "ag_ov", &host, "/pkg")
        .unwrap()
        .expect("small import-dir must hit zero-decode fast path");
    assert_eq!(stats.files_imported, 2);
    assert_eq!(stats.dedup_hits, 1);
    assert_eq!(stats.bytes_imported, 4096 + 18);

    // Immediate fast read & diff before checkpoint
    assert_eq!(read_file_fast(&img, "ag_ov", "/pkg/sub/run.sh").unwrap(), b"#!/bin/sh\necho ok\n");
    assert_eq!(read_file_fast(&img, "ag_ov", "/pkg/dup.bin").unwrap(), &seed_data[..4096]);
    let d = diff_refs_fast(&img, "base", "ag_ov").unwrap();
    assert!(d.added >= 4);

    // Reopen replays WAL -> verify permissions, symlink, inode quota rejection, and fsck ok=true
    {
        let (vol, rep) = rafs_engine::open_volume_handle(&img).unwrap();
        assert_eq!(rep.replayed_wal_frames, 1);
        assert_eq!(vol_stat(&vol, "ag_ov", "/pkg/sub").unwrap().mode & 0o777, 0o750);
        assert_eq!(vol_stat(&vol, "ag_ov", "/pkg/sub/run.sh").unwrap().mode & 0o777, 0o755);
        assert_eq!(vol_readlink(&vol, "ag_ov", "/pkg/latest.sh").unwrap(), "sub/run.sh");
        assert!(lookup_node(&vol.read().state.branches["ag_ov"].tree, "/pkg/dup.bin").is_ok());
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            set_branch_quota(
                store,
                state,
                "ag_ov",
                QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(8) },
            )
            .unwrap();
        }
        vol_sync_checkpoint(&vol).unwrap();
    }
    let err_q = try_fast_import_host_dir(&img, "ag_ov", &host, "/pkg2").unwrap_err();
    assert!(matches!(err_q, RafsError::QuotaExceeded { .. }));
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r12_03_1_dirty_wal_control_plane_all_six_ops_and_post_merge_clone_parity() {
    use rafs_core::MergeStrategy;
    use rafs_engine::{
        try_fast_clone_file, try_fast_create_checkpoint, try_fast_create_snapshot,
        try_fast_delete_branch, try_fast_fork_branch, try_fast_fork_branch_batch,
        try_fast_merge_branches, try_fast_reset_branch, CheckpointRequest,
    };

    let dir = tempdir().unwrap();
    let img = dir.path().join("dirty_cp.rafs");
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/seed.txt", 0, b"seed-v0", true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag_del", BranchForkOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag_rst", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // Mutate ag1, ag_del, ag_rst in active WAL (invalidates cached root_hash in FastWalTail!)
    try_fast_write_file_v2(&img, "ag1", "/work.txt", 0, b"dirty-work-v1", true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag_del", "/tmp.txt", 0, b"temp-del", true, None).unwrap().unwrap();
    try_fast_write_file_v2(&img, "ag_rst", "/tmp.txt", 0, b"temp-rst", true, None).unwrap().unwrap();

    // 1. snapshot create on dirty WAL branch
    let sn = try_fast_create_snapshot(&img, "ag1", "snap_dirty", SnapshotCreateOpts::default())
        .unwrap()
        .expect("snapshot create on dirty WAL branch must hit fast path");
    assert_eq!(read_file_fast(&img, "snap_dirty", "/work.txt").unwrap(), b"dirty-work-v1");

    // 2. checkpoint create on dirty WAL branch
    let ck = try_fast_create_checkpoint(
        &img,
        &CheckpointRequest {
            branch: "ag1".into(), agent_id: "a1".into(), task_id: "t1".into(),
            step: 1, tool_name: "edit".into(), reason: "dirty".into(), pinned: false,
        },
    )
    .unwrap()
    .expect("checkpoint create on dirty WAL branch must hit fast path");
    assert_eq!(ck.tree_hash, sn.root_hash);

    // 3. branch fork from dirty WAL branch (write again so no snapshot matches!)
    try_fast_write_file_v2(&img, "ag1", "/work2.txt", 0, b"dirty-work-v2", true, None).unwrap().unwrap();
    let child = try_fast_fork_branch(&img, "ag1", "ag1_child", BranchForkOpts::default())
        .unwrap()
        .expect("branch fork from dirty WAL branch must hit fast path");
    assert_eq!(read_file_fast(&img, "ag1_child", "/work2.txt").unwrap(), b"dirty-work-v2");

    // 4. branch fork-batch from dirty WAL branch
    try_fast_write_file_v2(&img, "ag1", "/work3.txt", 0, b"dirty-work-v3", true, None).unwrap().unwrap();
    let batch = try_fast_fork_branch_batch(
        &img, "ag1", &["fb-0".into(), "fb-1".into(), "fb-2".into()], BranchForkOpts::default(),
    )
    .unwrap()
    .expect("branch fork-batch from dirty WAL branch must hit fast path");
    assert_eq!(batch.len(), 3);
    assert_eq!(read_file_fast(&img, "fb-2", "/work3.txt").unwrap(), b"dirty-work-v3");

    // 5. branch reset on dirty WAL branch
    let _ = try_fast_reset_branch(&img, "ag_rst")
        .unwrap()
        .expect("branch reset on dirty WAL branch must hit fast path");
    assert!(read_file_fast(&img, "ag_rst", "/tmp.txt").is_err());

    // 6. branch delete on dirty WAL branch
    let _ = try_fast_delete_branch(&img, "ag_del", false)
        .unwrap()
        .expect("branch delete on dirty WAL branch must hit fast path");

    // 7. merge dirty branch into main -> post-merge fast clone on main MUST hit fast path!
    let mrep = try_fast_merge_branches(&img, "ag1", "main", MergeStrategy::Abort, None)
        .unwrap()
        .expect("fast merge must succeed");
    assert!(mrep.committed);
    let cl = try_fast_clone_file(&img, "main", "/seed.txt", "/seed_cloned.txt", None)
        .unwrap()
        .expect("post-merge fast clone must NOT fall back!");
    assert_eq!(cl.cloned_bytes, 7);
    assert_eq!(read_file_fast(&img, "main", "/seed_cloned.txt").unwrap(), b"seed-v0");

    // Reopen full WAL replay + fsck!
    let (st, vs, _) = open_volume_image(&img).unwrap();
    assert!(!vs.branches.contains_key("ag_del"));
    assert_eq!(read_file_all(&vs.branches["main"].tree, &st, "/seed_cloned.txt").unwrap(), b"seed-v0");
    assert_eq!(read_file_all(&vs.branches["fb-2"].tree, &st, "/work3.txt").unwrap(), b"dirty-work-v3");
    assert_eq!(vs.branches["ag1_child"].meta.base_tree_hash, child.base_tree_hash);
    drop(st);
    assert!(run_fsck_image(&img).unwrap().ok);
}
