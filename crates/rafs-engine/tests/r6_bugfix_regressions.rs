use rafs_core::{GuardRule, GuardScope, MergeStrategy, QuotaPolicy, RafsError};
use rafs_engine::{
    add_guardrail, create_volume_handle, merge_branches, run_fsck_image, set_branch_quota,
    vol_create_file, vol_export_to_host_dir, vol_fork_branch, vol_hardlink, vol_import_host_dir,
    open_volume_handle, vol_chmod, vol_mkdir, vol_read_file, vol_remove_xattr, vol_rename,
    vol_rename_with_flags, vol_set_attrs, vol_set_xattr, vol_snapshot, vol_stat, vol_symlink,
    vol_readlink, vol_rmdir, vol_sync_checkpoint, vol_unlink, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
    VolumeInner,
};
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

#[test]
fn r6_bug01_rename_between_same_inode_hardlinks_is_posix_noop() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_b01.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_write_file(&vol, "main", "/a.txt", 0, b"shared-hardlink-data", true, None).unwrap();
    vol_hardlink(&vol, "main", "/a.txt", "/b.txt", None).unwrap();
    let st_a0 = vol_stat(&vol, "main", "/a.txt").unwrap();
    let st_b0 = vol_stat(&vol, "main", "/b.txt").unwrap();
    assert_eq!(st_a0.inode_id, st_b0.inode_id);
    assert_eq!(st_a0.nlink, 2);

    // POSIX rename(2): renaming hardlink1 onto hardlink2 of same inode MUST be a no-op!
    vol_rename(&vol, "main", "/a.txt", "/b.txt", None).unwrap();
    assert_eq!(vol_read_file(&vol, "main", "/a.txt").unwrap(), b"shared-hardlink-data");
    assert_eq!(vol_read_file(&vol, "main", "/b.txt").unwrap(), b"shared-hardlink-data");
    assert_eq!(vol_stat(&vol, "main", "/a.txt").unwrap().nlink, 2);
    assert_eq!(vol_stat(&vol, "main", "/b.txt").unwrap().nlink, 2);

    // RENAME_NOREPLACE still MUST return AlreadyExists!
    let nr = vol_rename_with_flags(&vol, "main", "/a.txt", "/b.txt", true, false, None).unwrap_err();
    assert!(matches!(nr, RafsError::AlreadyExists(_)));

    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r6_bug02_mkdir_symlink_hardlink_validate_preconditions_before_quota_and_guardrails() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_b02.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/protected", 0o755, false, None).unwrap();
    vol_create_file(&vol, "main", "/protected/exist.txt", 0o644, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "lock-prot".into(),
                pattern: "/protected/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
        // Tighten inode cap to current exact count (3: /, /protected, /protected/exist.txt)
        set_branch_quota(
            store,
            state,
            "main",
            QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(3) },
        )
        .unwrap();
    }

    // 1. Recursive mkdir on already-existing protected dir is idempotent Ok(())!
    vol_mkdir(&vol, "main", "/protected", 0o755, true, None).unwrap();
    // 2. Recursive mkdir under an existing regular file MUST return NotADirectory (not Quota/Guardrail)!
    let e_nd = vol_mkdir(&vol, "main", "/protected/exist.txt/sub", 0o755, true, None).unwrap_err();
    assert!(matches!(e_nd, RafsError::NotADirectory(_)), "got {e_nd:?}");
    // 3. Symlink onto existing protected file at inode cap MUST return AlreadyExists!
    let e_sym = vol_symlink(&vol, "main", "/protected/exist.txt", "/target", None).unwrap_err();
    assert!(matches!(e_sym, RafsError::AlreadyExists(_)), "got {e_sym:?}");
    // 4. Hardlink onto existing protected file at inode cap MUST return AlreadyExists!
    let e_hl = vol_hardlink(&vol, "main", "/protected/exist.txt", "/protected/exist.txt", None).unwrap_err();
    assert!(matches!(e_hl, RafsError::AlreadyExists(_)), "got {e_hl:?}");
    // 5. Hardlink of a directory MUST return PermissionDenied (not Quota/Guardrail)!
    let e_hld = vol_hardlink(&vol, "main", "/protected", "/protected/dlink", None).unwrap_err();
    assert!(matches!(e_hld, RafsError::PermissionDenied(_)), "got {e_hld:?}");
}

#[test]
fn r6_bug03_merge_preserves_dir_uid_gid_nlink_and_advances_next_inode_id() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_b03.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/pkg", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/pkg/base.txt", 0, b"base", true, None).unwrap();
    vol_snapshot(&vol, "main", "s0", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "s0", "agent", BranchForkOpts::default()).unwrap();

    // Mutate /pkg mode+uid+gid AND add a brand-new dir /extra with non-zero uid/gid on agent
    vol_set_attrs(&vol, "agent", "/pkg", Some(0o750), Some(1001), Some(2002), None, None).unwrap();
    vol_mkdir(&vol, "agent", "/extra", 0o700, false, None).unwrap();
    vol_set_attrs(&vol, "agent", "/extra", None, Some(1003), Some(2004), None, None).unwrap();
    vol_write_file(&vol, "agent", "/extra/new.txt", 0, b"hi", true, None).unwrap();

    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        merge_branches(store, state, "agent", "main", MergeStrategy::Abort, None).unwrap()
    };
    assert!(rep.committed);

    let st_pkg = vol_stat(&vol, "main", "/pkg").unwrap();
    assert_eq!(st_pkg.mode & 0o777, 0o750);
    assert_eq!(st_pkg.uid, 1001);
    assert_eq!(st_pkg.gid, 2002);
    let st_extra = vol_stat(&vol, "main", "/extra").unwrap();
    assert_eq!(st_extra.mode & 0o777, 0o700);
    assert_eq!(st_extra.uid, 1003);
    assert_eq!(st_extra.gid, 2004);

    // Creating a new file on main after merge must receive a strictly unique inode_id!
    vol_create_file(&vol, "main", "/after_merge.txt", 0o644, None).unwrap();
    let ino_new = vol_stat(&vol, "main", "/after_merge.txt").unwrap().inode_id;
    let ino_merged = vol_stat(&vol, "main", "/extra/new.txt").unwrap().inode_id;
    assert_ne!(ino_new, ino_merged);

    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r6_bug08_import_and_export_host_dir_preserve_unix_permissions() {
    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src_repo");
    let dst_dir = dir.path().join("dst_repo");
    let img = dir.path().join("r6_b08.rafs");

    std::fs::create_dir_all(src_dir.join("bin")).unwrap();
    std::fs::write(src_dir.join("bin/run.sh"), b"#!/bin/sh
echo ok
").unwrap();
    std::fs::set_permissions(src_dir.join("bin/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(src_dir.join("secret.cfg"), b"mode=600").unwrap();
    std::fs::set_permissions(src_dir.join("secret.cfg"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(src_dir.join("bin"), std::fs::Permissions::from_mode(0o750)).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_import_host_dir(&vol, "main", &src_dir, "/").unwrap();

    assert_eq!(vol_stat(&vol, "main", "/bin/run.sh").unwrap().mode & 0o777, 0o755);
    assert_eq!(vol_stat(&vol, "main", "/secret.cfg").unwrap().mode & 0o777, 0o600);
    assert_eq!(vol_stat(&vol, "main", "/bin").unwrap().mode & 0o777, 0o750);

    vol_export_to_host_dir(&vol, "main", &dst_dir).unwrap();
    assert_eq!(std::fs::metadata(dst_dir.join("bin/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::metadata(dst_dir.join("secret.cfg")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(dst_dir.join("bin")).unwrap().permissions().mode() & 0o777, 0o750);

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r6_bug04_set_node_meta_rwal2_replays_dir_and_file_meta_without_subtree_wal_bloat() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_b04_wal.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/big", 0o755, false, None).unwrap();
    for i in 0..64 {
        vol_write_file(&vol, "main", &format!("/big/f_{i:03}.txt"), 0, b"data", true, None).unwrap();
    }
    vol_sync_checkpoint(&vol).unwrap();
    let wal_head_before = vol.read().store.wal_cursor;

    // Durable chmod/setattr/setxattr/removexattr on the 64-file directory WITHOUT checkpoint!
    vol_chmod(&vol, "main", "/big", 0o750, None).unwrap();
    vol_set_attrs(&vol, "main", "/big", None, Some(1000), Some(2000), Some(1_700_000_555_000), None).unwrap();
    vol_set_xattr(&vol, "main", "/big", "user.role", b"workspace".to_vec(), None).unwrap();
    vol_set_xattr(&vol, "main", "/big", "user.tmp", b"drop".to_vec(), None).unwrap();
    vol_remove_xattr(&vol, "main", "/big", "user.tmp").unwrap();
    vol_chmod(&vol, "main", "/big/f_000.txt", 0o600, None).unwrap();

    let wal_bytes_used = vol.read().store.wal_cursor.saturating_sub(wal_head_before);
    // 6 metadata ops on a 64-file dir MUST take < 4 KiB total WAL (previously > 60 KiB!)
    assert!(wal_bytes_used < 4096, "WAL bloated to {wal_bytes_used} bytes for 6 SetNodeMeta ops!");
    drop(vol);

    // Reopen WITHOUT prior checkpoint -> replays RWAL2 Tag 3 frames cleanly!
    let (vol2, _) = open_volume_handle(&img).unwrap();
    let st_dir = vol_stat(&vol2, "main", "/big").unwrap();
    assert_eq!(st_dir.mode & 0o777, 0o750);
    assert_eq!(st_dir.uid, 1000);
    assert_eq!(st_dir.gid, 2000);
    assert_eq!(st_dir.mtime_ms, 1_700_000_555_000);
    assert_eq!(st_dir.size, 64);
    assert_eq!(vol_stat(&vol2, "main", "/big/f_000.txt").unwrap().mode & 0o777, 0o600);
    drop(vol2);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r6_20_2_uncheckpointed_rwal2_rename_hardlink_mkdir_rmdir_symlink_replay_passes_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_20_2_wal.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/d", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/d/a.txt", 0, b"alpha", true, None).unwrap();
    vol_write_file(&vol, "main", "/d/b.txt", 0, b"beta", true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();

    // Perform ALL durable operations WITHOUT checkpointing!
    vol_mkdir(&vol, "dev", "/d/sub/deep", 0o750, true, None).unwrap();
    vol_mkdir(&vol, "dev", "/d/tmp_dir", 0o755, false, None).unwrap();
    vol_rmdir(&vol, "dev", "/d/tmp_dir", None).unwrap();
    vol_symlink(&vol, "dev", "/d/link_a", "a.txt", None).unwrap();
    vol_hardlink(&vol, "dev", "/d/a.txt", "/d/a_hl.txt", None).unwrap();
    vol_hardlink(&vol, "dev", "/d/a.txt", "/d/a_hl2.txt", None).unwrap();
    vol_rename(&vol, "dev", "/d/b.txt", "/d/a_hl2.txt", None).unwrap(); // overwrite hardlink!
    vol_rename_with_flags(&vol, "dev", "/d/a.txt", "/d/a_hl2.txt", false, true, None).unwrap(); // exchange!
    vol_rename(&vol, "dev", "/d/a_hl.txt", "/d/sub/deep/moved.txt", None).unwrap(); // cross-dir move!
    vol_unlink(&vol, "dev", "/d/a_hl2.txt", None).unwrap(); // unlink hardlink!
    drop(vol);

    // Reopen WITHOUT checkpoint -> replays RWAL2 Tags 2, 4, 5!
    let (vol2, report) = open_volume_handle(&img).unwrap();
    assert!(report.replayed_wal_frames >= 9, "expected >=9 WAL frames, got {}", report.replayed_wal_frames);
    assert_eq!(vol_read_file(&vol2, "dev", "/d/a.txt").unwrap(), b"beta");
    assert_eq!(vol_read_file(&vol2, "dev", "/d/sub/deep/moved.txt").unwrap(), b"alpha");
    assert_eq!(vol_stat(&vol2, "dev", "/d/sub/deep/moved.txt").unwrap().nlink, 1);
    assert_eq!(vol_readlink(&vol2, "dev", "/d/link_a").unwrap(), "a.txt");
    assert!(vol_stat(&vol2, "dev", "/d/tmp_dir").is_err());
    drop(vol2);
    assert!(run_fsck_image(&img).unwrap().ok);
}
