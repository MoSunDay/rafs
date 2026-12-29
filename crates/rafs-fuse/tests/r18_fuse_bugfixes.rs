use rafs_core::{GuardRule, GuardScope, HealthState};
use rafs_engine::{
    add_guardrail, create_snapshot, create_volume_image, open_volume_handle, vol_mkdir,
    vol_symlink, vol_write_file, SnapshotCreateOpts, VolumeHandle, VolumeInner,
};
use rafs_fuse::abi::{
    FuseCopyFileRangeIn, FuseCreateIn, FuseOpenIn, FuseSetattrIn, FATTR_ATIME, FATTR_MTIME,
    FATTR_SIZE,
};
use rafs_fuse::abi_util::struct_to_bytes;
use rafs_fuse::dispatch_read::handle_open;
use rafs_fuse::dispatch_write::{handle_copy_file_range, handle_create, handle_setattr};
use rafs_fuse::inode_map::{
    alloc_fh, intern_target, new_inode_table, InodeTable, MountMode, NodeTarget,
};
use std::path::PathBuf;

fn setup_vol(tag: &str) -> (PathBuf, VolumeHandle, InodeTable) {
    let p = std::env::temp_dir().join(format!("rafs_r18_fuse_{tag}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    let (vol, _) = open_volume_handle(&p).unwrap();
    let table = new_inode_table(MountMode::MultiBranch);
    (p, vol, table)
}

fn cstr_body<T: Copy>(hdr: &T, name: &str) -> Vec<u8> {
    let mut b = struct_to_bytes(hdr);
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    b
}

#[test]
fn r18_bug01_symlink_open_and_create_reject_with_eloop() {
    let (p, vol, table) = setup_vol("bug01");
    vol_write_file(&vol, "main", "/real.txt", 0, b"payload", true, None).unwrap();
    vol_symlink(&vol, "main", "/sym.txt", "/real.txt", None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    }

    let root_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    let sym_br_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/sym.txt".into() },
    );
    let sym_sn_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s1".into(), is_snapshot: true, path: "/sym.txt".into() },
    );

    // Branch symlink: O_RDONLY, O_WRONLY, O_WRONLY|O_TRUNC must all return ELOOP (never Ok or EISDIR)
    for flags in [
        libc::O_RDONLY as u32,
        libc::O_WRONLY as u32,
        (libc::O_WRONLY | libc::O_TRUNC) as u32,
        (libc::O_RDWR | libc::O_TRUNC) as u32,
    ] {
        let body = struct_to_bytes(&FuseOpenIn { flags, open_flags: 0 });
        assert_eq!(handle_open(&vol, &table, sym_br_ino, &body), Err(libc::ELOOP));
    }

    // Snapshot symlink: O_RDONLY must return ELOOP (never Ok(fh=0))
    let ro_body = struct_to_bytes(&FuseOpenIn { flags: libc::O_RDONLY as u32, open_flags: 0 });
    assert_eq!(handle_open(&vol, &table, sym_sn_ino, &ro_body), Err(libc::ELOOP));

    // handle_create on existing symlink: O_RDONLY and O_WRONLY|O_TRUNC both return ELOOP
    for flags in [
        libc::O_RDONLY as u32,
        libc::O_WRONLY as u32,
        (libc::O_WRONLY | libc::O_TRUNC) as u32,
    ] {
        let req = FuseCreateIn { flags, mode: 0o644, umask: 0, open_flags: 0 };
        let body = cstr_body(&req, "sym.txt");
        assert_eq!(handle_create(&vol, &table, root_ino, 0, 0, &body), Err(libc::ELOOP));
    }

    // Regular file open/create still works cleanly
    let reg_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/real.txt".into() },
    );
    assert!(handle_open(&vol, &table, reg_ino, &ro_body).is_ok());
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_bug02_copy_file_range_validates_src_and_dst_even_for_zero_len() {
    let (p, vol, table) = setup_vol("bug02");
    vol_write_file(&vol, "main", "/src.bin", 0, b"abcdef", true, None).unwrap();
    vol_write_file(&vol, "main", "/dst.bin", 0, b"123456", true, None).unwrap();
    vol_mkdir(&vol, "main", "/dir", 0o755, false, None).unwrap();
    vol_symlink(&vol, "main", "/sym", "/src.bin", None).unwrap();

    let mk_target = |path: &str| NodeTarget::RefPath {
        ref_name: "main".into(),
        is_snapshot: false,
        path: path.into(),
    };
    let src_t = mk_target("/src.bin");
    let dst_t = mk_target("/dst.bin");
    let dir_t = mk_target("/dir");
    let sym_t = mk_target("/sym");
    let src_ino = intern_target(&table, src_t.clone());
    let dst_ino = intern_target(&table, dst_t.clone());
    let dir_ino = intern_target(&table, dir_t.clone());
    let sym_ino = intern_target(&table, sym_t.clone());
    let meta_ino = intern_target(&table, NodeTarget::MetaStatus);

    let fh_src = alloc_fh(&table, src_ino, src_t, libc::O_RDONLY as u32);
    let fh_dst = alloc_fh(&table, dst_ino, dst_t, libc::O_RDWR as u32);
    let fh_dir = alloc_fh(&table, dir_ino, dir_t, libc::O_RDONLY as u32);
    let fh_sym = alloc_fh(&table, sym_ino, sym_t, libc::O_RDONLY as u32);
    let fh_sym_rw = alloc_fh(&table, sym_ino, mk_target("/sym"), libc::O_RDWR as u32);
    let fh_meta = alloc_fh(&table, meta_ino, NodeTarget::MetaStatus, libc::O_RDONLY as u32);

    let mk = |fh_in, fh_out, node_out, len| {
        struct_to_bytes(&FuseCopyFileRangeIn {
            fh_in,
            off_in: 0,
            nodeid_out: node_out,
            fh_out,
            off_out: 0,
            len,
            flags: 0,
        })
    };

    // len == 0 must STILL reject invalid src (dir -> EISDIR, symlink -> EINVAL, MetaStatus -> EINVAL, missing -> ENOENT)
    assert_eq!(handle_copy_file_range(&vol, &table, dir_ino, &mk(fh_dir, fh_dst, dst_ino, 0)), Err(libc::EISDIR));
    assert_eq!(handle_copy_file_range(&vol, &table, sym_ino, &mk(fh_sym, fh_dst, dst_ino, 0)), Err(libc::EINVAL));
    assert_eq!(handle_copy_file_range(&vol, &table, meta_ino, &mk(fh_meta, fh_dst, dst_ino, 0)), Err(libc::EINVAL));
    assert_eq!(handle_copy_file_range(&vol, &table, 999_999, &mk(999_999, fh_dst, dst_ino, 0)), Err(libc::ENOENT));

    // symlink dst must return EINVAL (not EISDIR or Ok) for both len==0 and len>0
    assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_src, fh_sym_rw, sym_ino, 0)), Err(libc::EINVAL));
    assert_eq!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_src, fh_sym_rw, sym_ino, 3)), Err(libc::EINVAL));

    // Valid file->file with len==0 and len==3 succeeds
    assert!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_src, fh_dst, dst_ino, 0)).is_ok());
    assert!(handle_copy_file_range(&vol, &table, src_ino, &mk(fh_src, fh_dst, dst_ino, 3)).is_ok());
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_bug03_setattr_rejects_bad_nsec_symlink_size_and_enforces_guardrail_and_degraded_ro() {
    let (p, vol, table) = setup_vol("bug03");
    vol_mkdir(&vol, "main", "/ro", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/ro/a.txt", 0, b"guard", true, None).unwrap();
    vol_write_file(&vol, "main", "/rw.txt", 0, b"open", true, None).unwrap();
    vol_symlink(&vol, "main", "/sym", "/rw.txt", None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "ro-rule".into(),
                scope: GuardScope::Volume,
                pattern: "/ro/**".into(),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let ro_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/ro/a.txt".into() },
    );
    let rw_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/rw.txt".into() },
    );
    let sym_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/sym".into() },
    );

    let zero_req = FuseSetattrIn {
        valid: 0, padding: 0, fh: 0, size: 0, lock_owner: 0, atime: 0, mtime: 0, ctime: 0,
        atimensec: 0, mtimensec: 0, ctimensec: 0, mode: 0, unused4: 0, uid: 0, gid: 0, unused5: 0,
    };

    // Invalid atimensec / mtimensec >= 1_000_000_000 -> EINVAL
    let mut bad_a = zero_req;
    bad_a.valid = FATTR_ATIME;
    bad_a.atimensec = 1_000_000_000;
    assert_eq!(handle_setattr(&vol, &table, rw_ino, &struct_to_bytes(&bad_a)), Err(libc::EINVAL));

    let mut bad_m = zero_req;
    bad_m.valid = FATTR_MTIME;
    bad_m.mtimensec = 1_000_000_001;
    assert_eq!(handle_setattr(&vol, &table, rw_ino, &struct_to_bytes(&bad_m)), Err(libc::EINVAL));

    // Truncate on symlink -> EINVAL (never EISDIR)
    let mut sym_sz = zero_req;
    sym_sz.valid = FATTR_SIZE;
    sym_sz.size = 0;
    assert_eq!(handle_setattr(&vol, &table, sym_ino, &struct_to_bytes(&sym_sz)), Err(libc::EINVAL));

    // atime-only setattr on guardrailed path must be rejected (EACCES), not silently succeed
    let mut atime_only = zero_req;
    atime_only.valid = FATTR_ATIME;
    atime_only.atime = 1_700_000_000;
    assert_eq!(handle_setattr(&vol, &table, ro_ino, &struct_to_bytes(&atime_only)), Err(libc::EROFS));
    assert!(handle_setattr(&vol, &table, rw_ino, &struct_to_bytes(&atime_only)).is_ok());

    // atime-only setattr on degraded_ro volume must return EROFS
    {
        let mut g = vol.write();
        g.store.superblock.degraded_ro = true;
        g.state.health = HealthState::DegradedReadOnly { reason: "test".into(), detected_at_ms: 1 };
    }
    assert_eq!(handle_setattr(&vol, &table, rw_ino, &struct_to_bytes(&atime_only)), Err(libc::EROFS));
    let _ = std::fs::remove_file(&p);
}
