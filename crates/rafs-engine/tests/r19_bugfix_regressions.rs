use rafs_core::{MergeStrategy, QuotaPolicy, RafsError};
use rafs_engine::{
    create_snapshot, create_volume_image, diff_refs_fast, fork_branch, merge_branches,
    open_volume_handle, open_volume_image, persist_full_checkpoint, read_file_fast, run_fsck_image,
    set_branch_quota, try_fast_set_tag, vol_hardlink, vol_import_host_dir, vol_mkdir, vol_set_tag,
    vol_stat, vol_unlink, vol_write_file, BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use std::os::unix::fs::symlink as unix_symlink;
use tempfile::tempdir;

fn unique_blocks(seed: u8, n: usize) -> Vec<u8> {
    let mut out = vec![seed; n * 4096];
    for b in 0..n {
        out[b * 4096] = seed;
        out[b * 4096 + 1] = b as u8;
        out[b * 4096 + 2] = (b >> 8) as u8;
    }
    out
}

#[test]
fn r19_bug04_hardlink_unlink_preserves_lazy_slice_on_surviving_sibling() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("r19_bug04.rafs");
    create_volume_image(&vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let big = unique_blocks(0x55, 520);
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_write_file(&vol, "main", "/big.bin", 0, &big, true, None).unwrap();
        vol_hardlink(&vol, "main", "/big.bin", "/big_hl.bin", None).unwrap();
    }
    {
        // Checkpoint with NO snapshots so Arc::strong_count(&old_arc) == 2 on unlink!
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        persist_full_checkpoint(&mut st, &mut vs).unwrap();
    }
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_unlink(&vol, "main", "/big.bin", None).unwrap();
    }

    // Before R19-BUG-04 fix, slices.remove ran before old_hl_slice lookup -> read_file_fast returned all zeros!
    let got = read_file_fast(&vol_path, "main", "/big_hl.bin").unwrap();
    assert_eq!(got, big, "surviving hardlink sibling must retain full data after unlink");
    assert!(run_fsck_image(&vol_path).unwrap().ok);

    // Also verify diff_refs_fast sees surviving sibling non-empty after a snapshot comparison
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        create_snapshot(&mut st, &mut vs, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    }
    let d = diff_refs_fast(&vol_path, "s1", "main").unwrap();
    assert!(d.entries.is_empty());
}

#[test]
fn r19_bug05_merge_dir_replaced_or_deleted_recalibrates_external_hardlink_nlink() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("r19_bug05.rafs");
    create_volume_image(&vol_path, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_mkdir(&vol, "main", "/sub", 0o755, true, None).unwrap();
        vol_write_file(&vol, "main", "/sub/hl_in.txt", 0, b"shared-hl-body", true, None).unwrap();
        vol_hardlink(&vol, "main", "/sub/hl_in.txt", "/hl_out.txt", None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    }
    // On ag1, delete /sub/hl_in.txt and replace /sub directory with a regular file /sub (DiffKind::TypeChanged!)
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_unlink(&vol, "ag1", "/sub/hl_in.txt", None).unwrap();
        rafs_engine::vol_rmdir(&vol, "ag1", "/sub", None).unwrap();
        vol_write_file(&vol, "ag1", "/sub", 0, b"now-a-regular-file", true, None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&vol_path).unwrap();
        let rep = merge_branches(&mut st, &mut vs, "ag1", "main", MergeStrategy::Theirs, None).unwrap();
        assert!(rep.committed);
    }
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        let st_out = vol_stat(&vol, "main", "/hl_out.txt").unwrap();
        assert_eq!(st_out.nlink, 1, "external hardlink sibling must be recalibrated to nlink=1 after dir TypeChanged");
    }
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn r19_bug06_vol_import_host_dir_validates_dir_and_credits_symlink_overwrite_quota() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("r19_bug06.rafs");
    create_volume_image(&vol_path, Some(16 * 1024 * 1024), true).unwrap();
    let (vol, _) = open_volume_handle(&vol_path).unwrap();

    // Missing host dir -> NotFound (not Io)
    let missing = td.path().join("does_not_exist");
    assert!(matches!(vol_import_host_dir(&vol, "main", &missing, "/"), Err(RafsError::NotFound(_))));

    // Regular file passed as host_dir -> NotADirectory (not silent Ok(0))
    let reg = td.path().join("not_a_dir.txt");
    std::fs::write(&reg, b"plain").unwrap();
    assert!(matches!(vol_import_host_dir(&vol, "main", &reg, "/"), Err(RafsError::NotADirectory(_))));

    // Quota credit when a symlink overwrites an existing solo 8 KiB file + imports a new 4 KiB file
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        set_branch_quota(
            store, state, "main",
            QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: None },
        ).unwrap();
    }
    vol_write_file(&vol, "main", "/big_solo.bin", 0, &unique_blocks(0x71, 2), true, None).unwrap();
    let imp_dir = td.path().join("imp_sym");
    std::fs::create_dir_all(&imp_dir).unwrap();
    unix_symlink("/new_4k.bin", imp_dir.join("big_solo.bin")).unwrap();
    std::fs::write(imp_dir.join("new_4k.bin"), unique_blocks(0x82, 1)).unwrap();

    // Overwriting 8 KiB solo file with symlink frees 8 KiB, so importing 4 KiB new_4k.bin fits 8192 limit!
    let stats = vol_import_host_dir(&vol, "main", &imp_dir, "/").unwrap();
    assert_eq!(stats.files_imported, 1);
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn r19_bug07_empty_or_nul_tag_key_rejected_in_both_fast_and_slow_paths() {
    let td = tempdir().unwrap();
    let vol_path = td.path().join("r19_bug07.rafs");
    create_volume_image(&vol_path, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&vol_path).unwrap();
        vol_write_file(&vol, "main", "/a.txt", 0, b"abc", true, None).unwrap();
        assert!(matches!(vol_set_tag(&vol, "main", "/a.txt", "", "v", None), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_set_tag(&vol, "main", "/a.txt", "a\0b", "v", None), Err(RafsError::InvalidArgument(_))));
        vol_set_tag(&vol, "main", "/a.txt", "ok_key", "ok_val", None).unwrap();
    }
    assert!(matches!(try_fast_set_tag(&vol_path, "main", "/a.txt", "", "v", None), Err(RafsError::InvalidArgument(_))));
    assert!(matches!(try_fast_set_tag(&vol_path, "main", "/a.txt", "x\0y", "v", None), Err(RafsError::InvalidArgument(_))));
    assert!(run_fsck_image(&vol_path).unwrap().ok);
}

#[test]
fn r19_bug08_bug09_snap_cache_aba_and_tree_dirty_summary_wal_frames() {
    let td = tempfile::tempdir().unwrap(); let p = td.path().join("bug08_09.rafs");
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/a.txt", 0, b"v1-original-bytes", true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        rafs_engine::create_snapshot(store, state, "main", "s_base", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // R19-BUG-08 (P0): snap create -> snap delete (strong_count -> 1) -> in-place Arc::make_mut write -> snap create -> snap delete
    rafs_engine::try_fast_create_snapshot(&p, "main", "s1", SnapshotCreateOpts::default()).unwrap().unwrap();
    rafs_engine::try_fast_delete_snapshot(&p, "s1", true).unwrap().unwrap();
    rafs_engine::try_fast_write_file_v2(&p, "main", "/a.txt", 0, b"v2-updated-bytes!", true, None).unwrap().unwrap();
    rafs_engine::try_fast_create_snapshot(&p, "main", "s2", SnapshotCreateOpts::default()).unwrap().unwrap();
    assert!(run_fsck_image(&p).unwrap().ok, "R19-BUG-08 fsck after s2 create");
    rafs_engine::try_fast_delete_snapshot(&p, "s2", true).unwrap().unwrap();
    assert!(run_fsck_image(&p).unwrap().ok, "R19-BUG-08 fsck after s2 delete (no missing extent)");
    assert_eq!(read_file_fast(&p, "main", "/a.txt").unwrap(), b"v2-updated-bytes!");

    // R19-BUG-09: tree-dirty summary must report exact replayed_wal_frames (matching full open)
    rafs_engine::try_fast_clone_file(&p, "main", "/a.txt", "/a_clone.txt", None).unwrap().unwrap();
    let sum = rafs_engine::open_volume_summary_readonly(&p).unwrap();
    let (_, _, full_rep) = rafs_engine::open_volume_image_readonly(&p).unwrap();
    assert!(full_rep.replayed_wal_frames > 0);
    assert_eq!(sum.recovery.replayed_wal_frames, full_rep.replayed_wal_frames);
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r19_bug10_overlay_snapshot_with_cloned_base_file_exclusive_bytes_zero() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("bug10.rafs");
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    let data = unique_blocks(0x7B, 8);
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/base.bin", 0, &data, true, None).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let mut opts = SnapshotCreateOpts::default();
        opts.pinned = true;
        rafs_engine::create_snapshot(store, state, "main", "s_base", opts).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // Fork overlay branch ag1, clone /base.bin -> /base_clone.bin (so ag1 tree has count=2 while base rc=2)
    rafs_engine::try_fast_fork_branch(&p, "s_base", "ag1", rafs_engine::BranchForkOpts::default()).unwrap().unwrap();
    rafs_engine::try_fast_clone_file(&p, "ag1", "/base.bin", "/base_clone.bin", None).unwrap().unwrap();
    rafs_engine::try_fast_create_snapshot(&p, "ag1", "s_ov_clone", SnapshotCreateOpts::default()).unwrap().unwrap();
    // Must report 0 exclusive_bytes BOTH before and after full compaction!
    let fast_before = rafs_engine::inspect_snapshot_fast(&p, "s_ov_clone").unwrap();
    assert_eq!(fast_before.exclusive_bytes, 0);
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        assert_eq!(rafs_engine::inspect_snapshot(store, state, "s_ov_clone").unwrap().exclusive_bytes, 0);
        persist_full_checkpoint(store, state).unwrap();
    }
    let fast_after = rafs_engine::inspect_snapshot_fast(&p, "s_ov_clone").unwrap();
    assert_eq!(fast_after.exclusive_bytes, 0);
    assert!(run_fsck_image(&p).unwrap().ok);
}
