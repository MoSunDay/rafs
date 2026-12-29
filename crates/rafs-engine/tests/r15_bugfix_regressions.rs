use rafs_core::{GuardRule, GuardScope, QuotaPolicy};
use rafs_engine::{
    add_guardrail, create_snapshot, create_volume_image, export_stream_fast, fork_branch,
    import_stream, open_volume_handle, open_volume_image, persist_full_checkpoint, run_fsck_image,
    set_branch_quota, try_fast_clone_file, try_fast_delete_branch, try_fast_import_stream_v3,
    try_fast_write_file_v2, vol_import_host_dir, vol_read_file, write_file_cow, BranchForkOpts,
    SnapshotCreateOpts,
};
use std::path::PathBuf;

fn tmp_path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r15_b_{name}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn r15_bug04_slow_import_dir_enforces_ancestor_guardrail_and_intermediate_dir_inodes() {
    let img = tmp_path("bug04");
    create_volume_image(&img, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        add_guardrail(&mut store, &mut state, GuardRule {
            id: "g_lock".into(),
            scope: GuardScope::Branch("ag1".into()),
            pattern: "/locked".into(),
            deny_write: true, deny_delete: true, deny_rename: true,
        }).unwrap();
        set_branch_quota(&mut store, &mut state, "ag1", QuotaPolicy {
            max_exclusive_bytes: None,
            max_inodes: Some(3),
        }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    let hdir = std::env::temp_dir().join(format!("rafs_r15_hdir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&hdir);
    std::fs::create_dir_all(&hdir).unwrap();
    std::fs::write(hdir.join("f.txt"), b"hello").unwrap();

    let (vol, _) = open_volume_handle(&img).unwrap();
    let err_g = vol_import_host_dir(&vol, "ag1", &hdir, "/locked/sub/deep").unwrap_err();
    assert!(err_g.to_string().to_lowercase().contains("guardrail"), "got: {err_g}");
    let err_q = vol_import_host_dir(&vol, "ag1", &hdir, "/a/b/c").unwrap_err();
    assert!(err_q.to_string().to_lowercase().contains("quota"), "got: {err_q}");

    let _ = std::fs::remove_dir_all(&hdir);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r15_bug05_fast_import_delta3_multiref_reused_count_matches_slow_path() {
    let src = tmp_path("bug05_src");
    let dst_fast = tmp_path("bug05_dst_f");
    let dst_slow = tmp_path("bug05_dst_s");
    let delta = std::env::temp_dir().join(format!("rafs_r15_b05_{}.delta", std::process::id()));
    create_volume_image(&src, Some(16 * 1024 * 1024), true).unwrap();
    let base_blk = vec![0x77u8; 4096];
    {
        let (mut store, mut state, _) = open_volume_image(&src).unwrap();
        let (t, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/base.bin", 0, &base_blk, true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = t;
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    std::fs::copy(&src, &dst_fast).unwrap();
    std::fs::copy(&src, &dst_slow).unwrap();

    let mut payload = vec![0x77u8; 4096 * 4];
    payload.extend_from_slice(&[0x99u8; 4096]);
    assert!(try_fast_write_file_v2(&src, "ag1", "/multi.bin", 0, &payload, true, None).unwrap().is_some());
    export_stream_fast(&src, "ag1", Some("s0"), &delta).unwrap();

    let rep_fast = try_fast_import_stream_v3(&dst_fast, &delta, "s_imp", false)
        .unwrap()
        .expect("fast import delta3 must hit");
    let rep_slow = {
        let (mut store, mut state, _) = open_volume_image(&dst_slow).unwrap();
        import_stream(&mut store, &mut state, &delta, "s_imp", false).unwrap()
    };
    assert_eq!(rep_fast.root_hash, rep_slow.root_hash);
    assert_eq!(rep_fast.imported_extents, rep_slow.imported_extents);
    // Fast delta3 counts all 4 reused block references in the inline delta (not undercounted as 1),
    // while slow rebind_with_map also traverses the 1 unchanged block in /base.bin (4 + 1 = 5).
    assert_eq!(rep_fast.reused_extents, 4);
    assert_eq!(rep_slow.reused_extents, rep_fast.reused_extents + 1);
    assert!(run_fsck_image(&dst_fast).unwrap().ok);

    for p in [&src, &dst_fast, &dst_slow, &delta] { let _ = std::fs::remove_file(p); }
}

#[test]
fn r15_bug06_07_live_wal_extent_survives_dec_for_dedup_and_partial_rmw() {
    let img = tmp_path("bug06_07");
    create_volume_image(&img, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    let blk = vec![0x5Eu8; 4096];
    let other = vec![0x11u8; 4096];
    assert!(try_fast_write_file_v2(&img, "ag1", "/live.bin", 0, &blk, true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag2", "/dup.bin", 0, &blk, true, None).unwrap().is_some());
    assert!(try_fast_delete_branch(&img, "ag2", false).unwrap().is_some());

    let ws = try_fast_write_file_v2(&img, "ag1", "/dedup_again.bin", 0, &blk, true, None)
        .unwrap()
        .expect("fast write must hit");
    assert_eq!(ws.dedup_hits, 1, "live post-ckpt extent must not be evicted from wal_dedup on 2->1 dec");

    assert!(try_fast_write_file_v2(&img, "ag1", "/other.bin", 0, &other, true, None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "ag1", "/other.bin", "/dedup_again.bin", None).unwrap().is_some());

    let rmw = try_fast_write_file_v2(&img, "ag1", "/live.bin", 16, b"PATCHED!", true, None)
        .unwrap()
        .expect("partial-block RMW on live WAL extent after 2->1 dec must hit fast path");
    assert_eq!(rmw.new_size, 4096);

    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        let data = vol_read_file(&vol, "ag1", "/live.bin").unwrap();
        assert_eq!(&data[0..16], &[0x5Eu8; 16]);
        assert_eq!(&data[16..24], b"PATCHED!");
        assert_eq!(&data[24..4096], &[0x5Eu8; 4072]);
    }
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}
