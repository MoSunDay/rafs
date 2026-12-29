use rafs_core::QuotaPolicy;
use rafs_engine::{
    compute_branch_usage, compute_branch_usage_fast, create_snapshot, create_volume_image,
    delete_snapshot, fork_branch, fork_branch_batch, inspect_branch, inspect_branch_fast,
    inspect_snapshot, inspect_snapshot_fast, open_volume_handle, open_volume_image,
    open_volume_summary_readonly, persist_full_checkpoint, promote_branch, reset_branch,
    run_fsck_image, set_branch_quota, try_fast_clone_file, try_fast_delete_branch,
    try_fast_promote_branch, try_fast_reset_branch,
    try_fast_write_file_v2, vol_unlink, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
};
use rafs_storage::free_index_len;
use std::path::{Path, PathBuf};

fn tmp_path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r16_b_{name}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn uniq_bytes(seed: u8, blocks: usize) -> Vec<u8> {
    let mut out = vec![0u8; blocks * 4096];
    for b in 0..blocks {
        let base = b * 4096;
        out[base] = seed;
        out[base + 1] = (b & 0xff) as u8;
        out[base + 2] = ((b >> 8) & 0xff) as u8;
        out[base + 3] = seed.wrapping_mul(31).wrapping_add(b as u8);
    }
    out
}

fn write_and_flush(img: &Path, branch: &str, path: &str, data: &[u8]) {
    let (vol, _) = open_volume_handle(img).unwrap();
    vol_write_file(&vol, branch, path, 0, data, true, None).unwrap();
}

fn assert_summary_and_inspect_parity(img: &Path, branches: &[&str], snaps: &[&str]) {
    let fast_sum = open_volume_summary_readonly(img).unwrap();
    let (store, state, _) = open_volume_image(img).unwrap();
    assert_eq!(fast_sum.live_extents, store.extents.len(), "live_extents mismatch");
    let slow_bytes: u64 = store.extents.values().map(|e| e.payload_len as u64).sum();
    assert_eq!(fast_sum.live_extent_bytes, slow_bytes, "live_extent_bytes mismatch");
    assert_eq!(fast_sum.free_slots_count, free_index_len(&store.free_index), "free_slots_count mismatch");
    assert_eq!(fast_sum.dedup_hits, store.dedup_hits, "dedup_hits mismatch");
    assert_eq!(fast_sum.dedup_saved_bytes, store.dedup_saved_bytes, "dedup_saved_bytes mismatch");

    for &b in branches {
        let fb = inspect_branch_fast(img, b).unwrap();
        let sb = inspect_branch(&store, &state, b).unwrap();
        assert_eq!(fb.inode_count, sb.inode_count, "branch {b} inode_count");
        assert_eq!(fb.logical_bytes, sb.logical_bytes, "branch {b} logical_bytes");
        assert_eq!(fb.shared_bytes, sb.shared_bytes, "branch {b} shared_bytes");
        assert_eq!(fb.exclusive_cow_bytes, sb.exclusive_cow_bytes, "branch {b} exclusive_cow_bytes");

        let fu = compute_branch_usage_fast(img, b).unwrap();
        let su = compute_branch_usage(&store, &state, b).unwrap();
        assert_eq!(fu.inode_count, su.inode_count, "quota {b} inode_count");
        assert_eq!(fu.exclusive_cow_bytes, su.exclusive_cow_bytes, "quota {b} exclusive_cow_bytes");
    }
    for &s in snaps {
        let fs = inspect_snapshot_fast(img, s).unwrap();
        let ss = inspect_snapshot(&store, &state, s).unwrap();
        assert_eq!(fs.file_blocks, ss.file_blocks, "snap {s} file_blocks");
        assert_eq!(fs.unique_extents, ss.unique_extents, "snap {s} unique_extents");
        assert_eq!(fs.logical_bytes, ss.logical_bytes, "snap {s} logical_bytes");
        assert_eq!(fs.exclusive_bytes, ss.exclusive_bytes, "snap {s} exclusive_bytes");
    }
    assert!(run_fsck_image(img).unwrap().ok);
}

#[test]
fn r16_bug04_full_branch_clone_updates_full_branch_post() {
    let img = tmp_path("bug04");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    write_and_flush(&img, "main", "/base.bin", &uniq_bytes(1, 2));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        set_branch_quota(&mut store, &mut state, "ag2", QuotaPolicy {
            max_exclusive_bytes: Some(1024 * 1024),
            max_inodes: None,
        }).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "main", "/p1.bin", 0, &uniq_bytes(2, 2), true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "main", "/p_old.bin", 0, &uniq_bytes(3, 1), true, None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "main", "/p1.bin", "/p1_copy.bin", None).unwrap().is_some());
    assert!(try_fast_clone_file(&img, "main", "/p1.bin", "/p_old.bin", None).unwrap().is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1", "ag2"], &["s_base"]);

    let mrep = try_fast_promote_branch(&img, "main", "ag2", None).unwrap();
    assert!(mrep.is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1", "ag2"], &["s_base"]);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r16_bug05_reset_branch_onto_overlay_snapshot_metrics_parity() {
    let img = tmp_path("bug05");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    write_and_flush(&img, "main", "/base.bin", &uniq_bytes(10, 3));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_ov_empty", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    write_and_flush(&img, "ag1", "/ov.bin", &uniq_bytes(11, 2));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_ov_dirty", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_ov_empty", "ag3", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_ov_dirty", "ag4", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_write_file_v2(&img, "ag3", "/tmp3.bin", 0, &uniq_bytes(12, 1), true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag4", "/tmp4.bin", 0, &uniq_bytes(13, 1), true, None).unwrap().is_some());
    assert!(try_fast_reset_branch(&img, "ag3").unwrap().is_some());
    assert!(try_fast_reset_branch(&img, "ag4").unwrap().is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1", "ag2", "ag3", "ag4"], &["s_base", "s_ov_empty", "s_ov_dirty"]);

    assert!(try_fast_delete_branch(&img, "ag3", false).unwrap().is_some());
    assert!(try_fast_delete_branch(&img, "ag4", false).unwrap().is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1", "ag2"], &["s_base", "s_ov_empty", "s_ov_dirty"]);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r16_bug06_tree_dirty_summary_free_slots_parity_after_slot_reuse() {
    let img = tmp_path("bug06");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    write_and_flush(&img, "main", "/a.bin", &uniq_bytes(20, 2));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "ag1", "/ephem.bin", 0, &uniq_bytes(21, 1), true, None).unwrap();
        vol_unlink(&vol, "ag1", "/ephem.bin", None).unwrap();
    }
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        assert!(free_index_len(&store.free_index) >= 1, "expected checkpoint free slot");
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    write_and_flush(&img, "ag1", "/reuse1.bin", &uniq_bytes(22, 1));
    assert!(try_fast_clone_file(&img, "ag1", "/a.bin", "/a_clone.bin", None).unwrap().is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1"], &["s_base"]);

    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    {
        let (vol, _) = open_volume_handle(&img).unwrap();
        vol_write_file(&vol, "ag1", "/ephem2.bin", 0, &uniq_bytes(23, 1), true, None).unwrap();
        vol_unlink(&vol, "ag1", "/ephem2.bin", None).unwrap();
        vol_write_file(&vol, "ag1", "/reuse2.bin", 0, &uniq_bytes(24, 1), true, None).unwrap();
    }
    assert!(try_fast_clone_file(&img, "ag1", "/a.bin", "/a_clone2.bin", None).unwrap().is_some());
    assert_summary_and_inspect_parity(&img, &["main", "ag1"], &["s_base"]);
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r16_bug07_reset_full_branch_and_fork_batch_post_invalidation() {
    let img = tmp_path("bug07");
    create_volume_image(&img, Some(32 * 1024 * 1024), true).unwrap();
    write_and_flush(&img, "main", "/base.bin", &uniq_bytes(30, 2));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
        fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    write_and_flush(&img, "ag1", "/ov1.bin", &uniq_bytes(31, 1));
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        create_snapshot(&mut store, &mut state, "ag1", "s_ov1", SnapshotCreateOpts::default()).unwrap();
        persist_full_checkpoint(&mut store, &mut state).unwrap();
    }
    assert!(try_fast_promote_branch(&img, "ag1", "ag2", None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&img, "ag2", "/post_full.bin", 0, &uniq_bytes(32, 1), true, None).unwrap().is_some());
    {
        let (mut store, mut state, _) = open_volume_image(&img).unwrap();
        let _ = reset_branch(&mut store, &mut state, "ag2").unwrap();
        let _ = delete_snapshot(&mut store, &mut state, "s_base", true).unwrap();
        let names = vec!["fb-0".to_string(), "fb-1".to_string()];
        let _ = fork_branch_batch(&mut store, &mut state, "s_ov1", &names, BranchForkOpts::default()).unwrap();
        let _ = promote_branch(&mut store, &mut state, "fb-0", "ag2", None).unwrap();
    }
    assert_summary_and_inspect_parity(&img, &["main", "ag1", "ag2", "fb-0", "fb-1"], &["s_ov1"]);
    let _ = std::fs::remove_file(&img);
}
