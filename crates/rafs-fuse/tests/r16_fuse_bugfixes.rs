use rafs_core::{GuardRule, GuardScope, HealthState, RafsError};
use rafs_engine::{
    add_guardrail, create_volume_handle, run_fsck_image, vol_append_file, vol_mkdir, vol_snapshot,
    vol_stat, vol_symlink, vol_truncate, vol_write_file, SnapshotCreateOpts, VolumeHandle,
    VolumeInner,
};
use rafs_fuse::abi::{
    FuseCopyFileRangeIn, FuseOpenIn, FuseOpenOut, FuseSetattrIn, FuseWriteIn, FuseWriteOut,
    FATTR_FH, FATTR_SIZE,
};
use rafs_fuse::abi_util::{read_struct, struct_to_bytes};
use rafs_fuse::dispatch_read::{handle_open, handle_opendir};
use rafs_fuse::dispatch_write::{
    handle_copy_file_range, handle_setattr, handle_symlink, handle_unlink, handle_write,
};
use rafs_fuse::inode_map::{
    get_detached_node_attr, intern_target, new_inode_table, InodeTable, MountMode, NodeTarget,
    INO_BRANCHES_DIR, INO_MAIN_ROOT, INO_META_DIR, INO_META_STATUS, INO_ROOT, INO_SNAPSHOTS_DIR,
};
use tempfile::tempdir;

fn make_setattr(valid: u32, fh: u64, size: u64) -> FuseSetattrIn {
    FuseSetattrIn {
        valid, padding: 0, fh, size, lock_owner: 0, atime: 0, mtime: 0, ctime: 0,
        atimensec: 0, mtimensec: 0, ctimensec: 0, mode: 0, unused4: 0, uid: 0, gid: 0, unused5: 0,
    }
}

fn intern_ref(table: &InodeTable, ref_name: &str, is_snapshot: bool, path: &str) -> u64 {
    intern_target(
        table,
        NodeTarget::RefPath { ref_name: ref_name.into(), is_snapshot, path: path.into() },
    )
}

fn open_fh(vol: &VolumeHandle, table: &InodeTable, ino: u64, flags: i32) -> u64 {
    let req = FuseOpenIn { flags: flags as u32, open_flags: 0 };
    let out: FuseOpenOut =
        read_struct(&handle_open(vol, table, ino, &struct_to_bytes(&req)).unwrap()).unwrap();
    out.fh
}

#[test]
fn r16_bug01_ftruncate_ro_fd_and_append_overflow() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("vol.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/f.bin", 0, b"hello world!", true, None).unwrap();
    vol_write_file(&vol, "main", "/det.bin", 0, b"detached_data", true, None).unwrap();
    vol_write_file(&vol, "main", "/huge.bin", 0, b"x", true, None).unwrap();

    let table = new_inode_table(MountMode::MultiBranch);
    let f_ino = intern_ref(&table, "main", false, "/f.bin");
    let ro_fh = open_fh(&vol, &table, f_ino, libc::O_RDONLY);
    let rw_fh = open_fh(&vol, &table, f_ino, libc::O_RDWR);

    // ftruncate on live O_RDONLY fd MUST fail with EINVAL without changing size.
    let sa_ro = make_setattr(FATTR_FH | FATTR_SIZE, ro_fh, 3);
    assert_eq!(
        handle_setattr(&vol, &table, f_ino, &struct_to_bytes(&sa_ro)).unwrap_err(),
        libc::EINVAL
    );
    assert_eq!(vol_stat(&vol, "main", "/f.bin").unwrap().size, 12);

    // ftruncate on live O_RDWR fd & path-based truncate both succeed.
    let sa_rw = make_setattr(FATTR_FH | FATTR_SIZE, rw_fh, 5);
    assert!(handle_setattr(&vol, &table, f_ino, &struct_to_bytes(&sa_rw)).is_ok());
    assert_eq!(vol_stat(&vol, "main", "/f.bin").unwrap().size, 5);
    let sa_path = make_setattr(FATTR_SIZE, 0, 4);
    assert!(handle_setattr(&vol, &table, f_ino, &struct_to_bytes(&sa_path)).is_ok());
    assert_eq!(vol_stat(&vol, "main", "/f.bin").unwrap().size, 4);

    // Detached O_RDONLY fd MUST reject ftruncate with EINVAL; detached O_RDWR succeeds.
    let det_ino = intern_ref(&table, "main", false, "/det.bin");
    let det_ro = open_fh(&vol, &table, det_ino, libc::O_RDONLY);
    let det_rw = open_fh(&vol, &table, det_ino, libc::O_RDWR);
    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"det.bin\0").unwrap();
    let sa_det_ro = make_setattr(FATTR_FH | FATTR_SIZE, det_ro, 2);
    assert_eq!(
        handle_setattr(&vol, &table, det_ino, &struct_to_bytes(&sa_det_ro)).unwrap_err(),
        libc::EINVAL
    );
    assert_eq!(get_detached_node_attr(&table, det_ino).unwrap().size, 13);
    let sa_det_rw = make_setattr(FATTR_FH | FATTR_SIZE, det_rw, 6);
    assert!(handle_setattr(&vol, &table, det_ino, &struct_to_bytes(&sa_det_rw)).is_ok());
    assert_eq!(get_detached_node_attr(&table, det_ino).unwrap().size, 6);

    // Live O_APPEND overflow past i64::MAX MUST return EFBIG.
    vol_truncate(&vol, "main", "/huge.bin", i64::MAX as u64, None).unwrap();
    let huge_ino = intern_ref(&table, "main", false, "/huge.bin");
    let app_fh = open_fh(&vol, &table, huge_ino, libc::O_WRONLY | libc::O_APPEND);
    let mut w_body = struct_to_bytes(&FuseWriteIn {
        fh: app_fh, offset: 0, size: 4, write_flags: 0, lock_owner: 0,
        flags: libc::O_APPEND as u32, padding: 0,
    });
    w_body.extend_from_slice(b"boom");
    assert_eq!(handle_write(&vol, &table, huge_ino, &w_body).unwrap_err(), libc::EFBIG);
    assert!(matches!(
        vol_append_file(&vol, "main", "/huge.bin", b"z", false, None),
        Err(RafsError::FileTooLarge(_))
    ));
    assert!(matches!(
        vol_write_file(&vol, "main", "/huge.bin", i64::MAX as u64, b"z", false, None),
        Err(RafsError::FileTooLarge(_))
    ));
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r16_bug02_opendir_non_dir_and_empty_symlink() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("vol.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/sub", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/file.txt", 0, b"abc", true, None).unwrap();
    vol_write_file(&vol, "main", "/gone.txt", 0, b"gone", true, None).unwrap();
    vol_symlink(&vol, "main", "/sym", "/file.txt", None).unwrap();

    let table = new_inode_table(MountMode::MultiBranch);
    for dir_ino in [INO_ROOT, INO_MAIN_ROOT, INO_BRANCHES_DIR, INO_SNAPSHOTS_DIR, INO_META_DIR] {
        assert!(handle_opendir(&vol, &table, dir_ino).is_ok());
    }
    let sub_ino = intern_ref(&table, "main", false, "/sub");
    assert!(handle_opendir(&vol, &table, sub_ino).is_ok());

    // MetaStatus, regular file, symlink, and detached file MUST all fail opendir with ENOTDIR.
    assert_eq!(handle_opendir(&vol, &table, INO_META_STATUS).unwrap_err(), libc::ENOTDIR);
    let file_ino = intern_ref(&table, "main", false, "/file.txt");
    let sym_ino = intern_ref(&table, "main", false, "/sym");
    assert_eq!(handle_opendir(&vol, &table, file_ino).unwrap_err(), libc::ENOTDIR);
    assert_eq!(handle_opendir(&vol, &table, sym_ino).unwrap_err(), libc::ENOTDIR);

    let gone_ino = intern_ref(&table, "main", false, "/gone.txt");
    let _gone_fh = open_fh(&vol, &table, gone_ino, libc::O_RDONLY);
    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"gone.txt\0").unwrap();
    assert_eq!(handle_opendir(&vol, &table, gone_ino).unwrap_err(), libc::ENOTDIR);

    // Empty symlink target MUST fail with ENOENT at both FUSE and engine layers.
    assert_eq!(
        handle_symlink(&vol, &table, INO_MAIN_ROOT, 0, 0, b"bad_sym\0\0").unwrap_err(),
        libc::ENOENT
    );
    assert!(matches!(
        vol_symlink(&vol, "main", "/bad_sym2", "", None),
        Err(RafsError::NotFound(_))
    ));
    assert!(handle_symlink(&vol, &table, INO_MAIN_ROOT, 0, 0, b"good_sym\0/file.txt\0").is_ok());
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r16_bug03_copy_file_range_zero_len_and_detached_eof_dst_checks() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("vol.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/dir", 0o755, false, None).unwrap();
    vol_mkdir(&vol, "main", "/prot", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/src.bin", 0, b"source_data", true, None).unwrap();
    vol_write_file(&vol, "main", "/det_src.bin", 0, b"short", true, None).unwrap();
    vol_write_file(&vol, "main", "/dst.bin", 0, b"dest", true, None).unwrap();
    vol_write_file(&vol, "main", "/det_dst.bin", 0, b"detdst", true, None).unwrap();
    vol_write_file(&vol, "main", "/prot/ro.bin", 0, b"guard", true, None).unwrap();
    vol_snapshot(&vol, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-prot".into(),
                pattern: "/prot/**".into(),
                scope: GuardScope::Branch("main".into()),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let table = new_inode_table(MountMode::MultiBranch);
    let src_ino = intern_ref(&table, "main", false, "/src.bin");
    let det_src_ino = intern_ref(&table, "main", false, "/det_src.bin");
    let dst_ino = intern_ref(&table, "main", false, "/dst.bin");
    let det_dst_ino = intern_ref(&table, "main", false, "/det_dst.bin");
    let snap_ino = intern_ref(&table, "s1", true, "/dst.bin");
    let dir_ino = intern_ref(&table, "main", false, "/dir");
    let prot_ino = intern_ref(&table, "main", false, "/prot/ro.bin");

    let src_fh = open_fh(&vol, &table, src_ino, libc::O_RDONLY);
    let det_src_fh = open_fh(&vol, &table, det_src_ino, libc::O_RDONLY);
    let dst_fh = open_fh(&vol, &table, dst_ino, libc::O_RDWR);
    let det_dst_fh = open_fh(&vol, &table, det_dst_ino, libc::O_RDWR);
    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"det_src.bin\0").unwrap();
    handle_unlink(&vol, &table, INO_MAIN_ROOT, b"det_dst.bin\0").unwrap();

    // 1) len == 0 MUST validate dst writability (snapshot/MetaStatus/guardrail -> EROFS, dir -> EISDIR).
    for (bad_dst_ino, expected_errno) in [
        (snap_ino, libc::EROFS),
        (INO_META_STATUS, libc::EROFS),
        (prot_ino, libc::EROFS),
        (dir_ino, libc::EISDIR),
    ] {
        let cfr0 = FuseCopyFileRangeIn {
            fh_in: src_fh, off_in: 0, nodeid_out: bad_dst_ino, fh_out: 0, off_out: 0, len: 0, flags: 0,
        };
        assert_eq!(
            handle_copy_file_range(&vol, &table, src_ino, &struct_to_bytes(&cfr0)).unwrap_err(),
            expected_errno
        );
    }

    // 2) Detached src at EOF MUST still validate dst writability.
    for (bad_dst_ino, expected_errno) in [
        (snap_ino, libc::EROFS),
        (INO_META_STATUS, libc::EROFS),
        (prot_ino, libc::EROFS),
        (dir_ino, libc::EISDIR),
    ] {
        let cfr_eof = FuseCopyFileRangeIn {
            fh_in: det_src_fh, off_in: 999, nodeid_out: bad_dst_ino, fh_out: 0, off_out: 0, len: 16, flags: 0,
        };
        assert_eq!(
            handle_copy_file_range(&vol, &table, det_src_ino, &struct_to_bytes(&cfr_eof)).unwrap_err(),
            expected_errno
        );
    }

    // 3) Valid writable dst with len == 0 or detached src at EOF returns Ok(0).
    let ok0 = FuseCopyFileRangeIn {
        fh_in: src_fh, off_in: 0, nodeid_out: dst_ino, fh_out: dst_fh, off_out: 0, len: 0, flags: 0,
    };
    let out0: FuseWriteOut =
        read_struct(&handle_copy_file_range(&vol, &table, src_ino, &struct_to_bytes(&ok0)).unwrap()).unwrap();
    assert_eq!(out0.size, 0);

    let ok_eof = FuseCopyFileRangeIn {
        fh_in: det_src_fh, off_in: 999, nodeid_out: dst_ino, fh_out: dst_fh, off_out: 0, len: 16, flags: 0,
    };
    let out_eof: FuseWriteOut =
        read_struct(&handle_copy_file_range(&vol, &table, det_src_ino, &struct_to_bytes(&ok_eof)).unwrap()).unwrap();
    assert_eq!(out_eof.size, 0);

    // 4) Degraded read-only MUST fail even for len == 0 on both live and detached dst.
    {
        let mut g = vol.write();
        g.store.superblock.degraded_ro = true;
        g.state.health = HealthState::DegradedReadOnly { reason: "test-ro".into(), detected_at_ms: 1 };
    }
    assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &struct_to_bytes(&ok0)).unwrap_err(), libc::EROFS);
    let ro_det = FuseCopyFileRangeIn {
        fh_in: src_fh, off_in: 0, nodeid_out: det_dst_ino, fh_out: det_dst_fh, off_out: 0, len: 0, flags: 0,
    };
    assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &struct_to_bytes(&ro_det)).unwrap_err(), libc::EROFS);
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}
