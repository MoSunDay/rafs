use rafs_engine::{
    create_volume_image, run_fsck_image, import_host_dir_fast, open_volume_handle, open_volume_image,
    open_volume_image_readonly, persist_full_checkpoint, read_file_all, try_fast_write_file,
    try_fast_write_file_v2, vol_truncate, vol_write_file, write_file_cow,
    apply_retention, create_snapshot, export_stream, fork_branch,
    set_branch_quota, try_export_stream_fast, try_fast_apply_retention_v2, try_fast_clone_file,
    try_fast_promote_branch, try_fast_delete_branch, rollback_branch_to_snapshot, BranchForkOpts, SnapshotCreateOpts,
};
use rafs_core::{QuotaPolicy, RetentionPolicy};
use std::path::PathBuf;

fn tmp_img(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r14_{tag}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn r14_bug03_no_stale_dedup_reuse_after_wal_truncate() {
    let img = tmp_img("bug03_trunc");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    let payload = vec![0xA5u8; 4096];

    // 1. Write /a.bin and checkpoint so its extent is in the RBIN3 dedup index with rc=1.
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/a.bin", 0, &payload, true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }

    // 2. Truncate /a.bin to 0 in WAL ONLY (without checkpointing), freeing its checkpoint extent.
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_truncate(&vol, "main", "/a.bin", 0, None).unwrap();
    }

    // 3. Fast-write /b.bin with IDENTICAL payload! Must NOT emit a dangling dedup hit to the freed extent!
    let fast_res = try_fast_write_file_v2(&img, "main", "/b.bin", 0, &payload, true, None).unwrap();
    assert!(fast_res.is_none(), "expected safe fallback on uncertain dedup candidate after WAL truncate");

    // 4. Write via slow path (as CLI does on None), reopen & verify content + fsck ok=true.
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "main", "/b.bin", 0, &payload, true, None).unwrap();
    }
    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/b.bin").unwrap(), payload);
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed: {rep:?}");
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r14_bug03_no_stale_dedup_reuse_in_fast_import_dir_after_wal_truncate() {
    let img = tmp_img("bug03_impdir");
    let dir = std::env::temp_dir().join(format!("rafs_r14_bug03_dir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let payload = vec![0x5Au8; 4096];
    std::fs::write(dir.join("same.bin"), &payload).unwrap();

    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/orig.bin", 0, &payload, true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_truncate(&vol, "main", "/orig.bin", 0, None).unwrap();
    }

    let stats = import_host_dir_fast(&img, "main", &dir, "/imported").unwrap();
    assert_eq!(stats.files_imported, 1);
    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/imported/same.bin").unwrap(), payload);
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed: {rep:?}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r14_bug04_no_dedup_fast_write_after_import_dir_no_eid_or_offset_collision() {
    let img = tmp_img("bug04_nodedup");
    let dir = std::env::temp_dir().join(format!("rafs_r14_bug04_dir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let imported_bytes = vec![0x33u8; 4096];
    let fresh_bytes = vec![0x77u8; 4096];
    std::fs::write(dir.join("seed.bin"), &imported_bytes).unwrap();

    create_volume_image(&img, Some(32 * 1024 * 1024), false).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    let imp = import_host_dir_fast(&img, "main", &dir, "/imp").unwrap();
    assert_eq!(imp.files_imported, 1);

    let w = try_fast_write_file(&img, "main", "/fresh.bin", 0, &fresh_bytes, true, None).unwrap();
    assert!(w.is_some(), "expected --no-dedup fast write to succeed cleanly");

    let (store, state, _) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/imp/seed.bin").unwrap(), imported_bytes);
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/fresh.bin").unwrap(), fresh_bytes);
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed: {rep:?}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&img);
}


#[test]
fn r14_bug05_retention_tracks_promote_safety_snapshot_and_audit_seq() {
    let img = tmp_img("bug05_ret");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/base.txt", 0, b"v0", true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_drop", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "ag1", "/new.txt", 0, b"v1", true, None).unwrap().is_some());
    let safety = try_fast_promote_branch(&img, "ag1", "main", None).unwrap().unwrap();

    // Clone image to compare fast vs slow retention
    let img2 = tmp_img("bug05_ret_slow");
    std::fs::copy(&img, &img2).unwrap();
    let policy = RetentionPolicy { keep_last_n: Some(1), max_age_secs: None };
    let fast_opt = try_fast_apply_retention_v2(&img, &policy, None).unwrap();
    let (mut s2, mut st2, _) = open_volume_image(&img2).unwrap();
    let slow_rep = apply_retention(&mut s2, &mut st2, &policy, None).unwrap();
    if let Some(fast_rep) = fast_opt {
        assert_eq!(fast_rep.kept_snapshots, slow_rep.kept_snapshots);
        assert_eq!(fast_rep.deleted_snapshots, slow_rep.deleted_snapshots);
        assert_eq!(fast_rep.protected_pinned_or_ancestor, slow_rep.protected_pinned_or_ancestor);
        assert!(fast_rep.kept_snapshots.contains(&safety));
    }
    let (_, st1, _) = open_volume_image_readonly(&img).unwrap();
    // Verify zero duplicate audit.seq
    let seqs: std::collections::BTreeSet<u64> = st1.audit_log.iter().map(|e| e.seq).collect();
    assert_eq!(seqs.len(), st1.audit_log.len(), "duplicate audit seq detected!");
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
    let _ = std::fs::remove_file(&img2);
}

#[test]
fn r14_bug06_and_bug08_fast_export_parity_after_clone_promote_and_dup_blocks() {
    let img = tmp_img("bug06_exp");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    // Write a 3-block file with identical blocks (duplicate extents) before checkpoint (R14-BUG-08a).
    let dup_data = vec![0x42u8; 4096 * 3];
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/dup.bin", 0, &dup_data, true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    // Write /a.bin in WAL, clone /a.bin -> /b.bin, promote ag1 -> main (R14-BUG-06).
    let fresh = vec![0x99u8; 4096];
    assert!(try_fast_write_file_v2(&img, "ag1", "/a.bin", 0, &fresh, true, None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "ag1", "/a.bin", "/b.bin", None).unwrap().is_some());
    assert!(try_fast_promote_branch(&img, "ag1", "main", None).unwrap().is_some());
    // Now overwrite /b.bin on ag1 with something else so /b.bin differs between main (target) and ag1 (base),
    // while /a.bin in ag1 (base) ALREADY holds the same fresh extent!
    { let (vol, _) = open_volume_handle(&img).unwrap(); vol_write_file(&vol, "ag1", "/b.bin", 0, &[0x11u8; 4096], true, None).unwrap(); }

    let out_fast = std::env::temp_dir().join(format!("r14_exp_fast_{}.delta", std::process::id()));
    let out_slow = std::env::temp_dir().join(format!("r14_exp_slow_{}.delta", std::process::id()));
    let fast_rep = try_export_stream_fast(&img, "main", Some("ag1"), &out_fast).unwrap().unwrap();
    let (store, mut state, _) = open_volume_image_readonly(&img).unwrap();
    let slow_rep = export_stream(&store, &mut state, "main", Some("ag1"), &out_slow).unwrap();

    assert_eq!(fast_rep.exported_extents, slow_rep.exported_extents, "R14-BUG-06: must not re-export extent present in base");
    assert_eq!(fast_rep.skipped_base_extents, slow_rep.skipped_base_extents, "R14-BUG-08a: skipped_base_extents must count unique extents");
    let _ = std::fs::remove_file(&out_fast);
    let _ = std::fs::remove_file(&out_slow);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r14_bug08b_fast_and_slow_quota_dedup_parity() {
    let img_f = tmp_img("bug08b_fast");
    let img_s = tmp_img("bug08b_slow");
    create_volume_image(&img_f, Some(32 * 1024 * 1024), true).unwrap();
    let shared_blk = vec![0x5Au8; 4096];
    {
        let (mut store, mut state, _) = open_volume_image(&img_f).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/seed.bin", 0, &shared_blk, true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag_q", BranchForkOpts::default()).unwrap();
        set_branch_quota(&mut store, &mut state, "ag_q", QuotaPolicy {
            max_exclusive_bytes: Some(4096),
            max_inodes: None,
        }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    std::fs::copy(&img_f, &img_s).unwrap();
    // 1. Existing deduped block repeated 4x (16 KiB) charges 0 exclusive bytes on BOTH fast & slow paths
    let dedup_16k = vec![0x5Au8; 4096 * 4];
    assert!(try_fast_write_file_v2(&img_f, "ag_q", "/dedup16k.bin", 0, &dedup_16k, true, None).unwrap().is_some());
    { let (vol, _) = open_volume_handle(&img_s).unwrap(); vol_write_file(&vol, "ag_q", "/dedup16k.bin", 0, &dedup_16k, true, None).unwrap(); }
    // 2. Non-deduped 8 KiB write exceeds 4096B quota on BOTH fast & slow paths (zero parity drift)
    let over_8k = vec![0xCDu8; 8192];
    assert!(try_fast_write_file_v2(&img_f, "ag_q", "/over.bin", 0, &over_8k, true, None).is_err());
    { let (vol, _) = open_volume_handle(&img_s).unwrap(); assert!(vol_write_file(&vol, "ag_q", "/over.bin", 0, &over_8k, true, None).is_err()); }
    assert!(run_fsck_image(&img_f).unwrap().ok);
    assert!(run_fsck_image(&img_s).unwrap().ok);
    let _ = std::fs::remove_file(&img_f);
    let _ = std::fs::remove_file(&img_s);
}


#[test]
fn r14_bug07_rollback_to_empty_overlay_snap_preserves_empty_overlay_fast_path() {
    let img = tmp_img("bug07_rb");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let (tree, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/x.txt", 0, b"seed", true, true, 1).unwrap();
        state.branches.get_mut("main").unwrap().tree = tree;
        create_snapshot(&mut store, &mut state, "main", "s0", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s0", "ag1", BranchForkOpts::default()).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_empty_ov", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "ag1", "/dirty.txt", 0, b"d", true, None).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        rollback_branch_to_snapshot(&mut store, &mut state, "ag1", "s_empty_ov", None).unwrap();
    }
    assert!(try_fast_delete_branch(&img, "ag1", false).unwrap().is_some());
    assert!(run_fsck_image(&img).unwrap().ok);
    let _ = std::fs::remove_file(&img);
}
