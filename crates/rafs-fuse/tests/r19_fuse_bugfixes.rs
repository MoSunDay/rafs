use rafs_engine::{
    create_snapshot, create_volume_image, fork_branch, open_volume_handle, open_volume_image,
    vol_mkdir, vol_symlink, vol_write_file, BranchForkOpts, SnapshotCreateOpts,
};
use rafs_fuse::abi::{FuseCreateIn, FuseLinkIn, FuseOpenIn, FuseReadIn};
use rafs_fuse::abi_util::struct_to_bytes;
use rafs_fuse::dispatch_read::{handle_open, handle_readdir, handle_readdirplus};
use rafs_fuse::dispatch_write::{handle_create, handle_link, handle_unlink};
use rafs_fuse::inode_map::{
    intern_target, new_inode_table, MountMode, NodeTarget, INO_META_STATUS,
};

fn setup_vol(tag: &str) -> (std::path::PathBuf, rafs_engine::VolumeHandle, rafs_fuse::inode_map::InodeTable) {
    let p = std::env::temp_dir().join(format!(
        "rafs_r19_fuse_{tag}_{}_{}.img",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&p);
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_mkdir(&vol, "main", "/dir", 0o755, true, None).unwrap();
        vol_write_file(&vol, "main", "/file.txt", 0, b"hello-r19", true, None).unwrap();
        vol_symlink(&vol, "main", "/sym", "/file.txt", None).unwrap();
    }
    {
        let (mut st, mut vs, _) = open_volume_image(&p).unwrap();
        create_snapshot(
            &mut st, &mut vs, "main", "s_base",
            SnapshotCreateOpts { pinned: true, ..Default::default() },
        ).unwrap();
        fork_branch(&mut st, &mut vs, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    }
    let (vol, _) = open_volume_handle(&p).unwrap();
    let table = new_inode_table(MountMode::MultiBranch);
    (p, vol, table)
}

fn rd_req(fh: u64, offset: u64, size: u32) -> Vec<u8> {
    struct_to_bytes(&FuseReadIn {
        fh, offset, size, read_flags: 0, lock_owner: 0, flags: 0, padding: 0,
    })
}

fn open_req(flags: i32) -> Vec<u8> {
    struct_to_bytes(&FuseOpenIn { flags: flags as u32, open_flags: 0 })
}

#[test]
fn r19_bug01_readdir_and_readdirplus_reject_non_dir_small_buf_and_detached() {
    let (p, vol, table) = setup_vol("bug01");
    let root_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    let file_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/file.txt".into() },
    );
    let sym_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/sym".into() },
    );
    let dir_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/dir".into() },
    );

    // Non-directory RefPath with tiny buffer (e.g. 48 B) must return ENOTDIR, NOT fake "."/".."
    for ino in [file_ino, sym_ino, INO_META_STATUS] {
        assert_eq!(handle_readdir(&vol, &table, ino, &rd_req(0, 0, 48)), Err(libc::ENOTDIR));
        assert_eq!(handle_readdirplus(&vol, &table, ino, &rd_req(0, 0, 160)), Err(libc::ENOTDIR));
    }
    // Non-existent nodeid still returns ENOENT
    assert_eq!(handle_readdir(&vol, &table, 999_999, &rd_req(0, 0, 4096)), Err(libc::ENOENT));
    assert_eq!(handle_readdirplus(&vol, &table, 999_999, &rd_req(0, 0, 4096)), Err(libc::ENOENT));

    // Detached open file must return ENOTDIR (not ENOENT)
    assert!(handle_open(&vol, &table, file_ino, &open_req(libc::O_RDONLY)).is_ok());
    assert!(handle_unlink(&vol, &table, root_ino, b"file.txt\x00").is_ok());
    assert_eq!(handle_readdir(&vol, &table, file_ino, &rd_req(0, 0, 4096)), Err(libc::ENOTDIR));
    assert_eq!(handle_readdirplus(&vol, &table, file_ino, &rd_req(0, 0, 4096)), Err(libc::ENOTDIR));

    // Real directory still succeeds
    assert!(handle_readdir(&vol, &table, dir_ino, &rd_req(0, 0, 4096)).is_ok());
    assert!(handle_readdirplus(&vol, &table, dir_ino, &rd_req(0, 0, 4096)).is_ok());
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r19_bug02_open_unknown_o_directory_snapshot_dir_write_and_create_o_directory() {
    let (p, vol, table) = setup_vol("bug02");
    let root_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    let snap_dir_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s_base".into(), is_snapshot: true, path: "/dir".into() },
    );
    let snap_file_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s_base".into(), is_snapshot: true, path: "/file.txt".into() },
    );

    // Non-existent nodeid with O_DIRECTORY must return ENOENT (not ENOTDIR)
    assert_eq!(
        handle_open(&vol, &table, 888_888, &open_req(libc::O_RDONLY | libc::O_DIRECTORY)),
        Err(libc::ENOENT)
    );
    // Snapshot directory opened for write must return EISDIR (consistent with writable branch dir)
    assert_eq!(handle_open(&vol, &table, snap_dir_ino, &open_req(libc::O_WRONLY)), Err(libc::EISDIR));
    assert_eq!(handle_open(&vol, &table, snap_dir_ino, &open_req(libc::O_RDWR)), Err(libc::EISDIR));
    // Snapshot regular file opened for write still returns EROFS
    assert_eq!(handle_open(&vol, &table, snap_file_ino, &open_req(libc::O_WRONLY)), Err(libc::EROFS));

    // handle_create on existing regular file with O_DIRECTORY must return ENOTDIR
    let mut cbody = struct_to_bytes(&FuseCreateIn {
        flags: (libc::O_CREAT | libc::O_RDONLY | libc::O_DIRECTORY) as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    });
    cbody.extend_from_slice(b"file.txt\x00");
    assert_eq!(handle_create(&vol, &table, root_ino, 0, 0, &cbody), Err(libc::ENOTDIR));
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r19_bug03_link_snapshot_to_branch_returns_exdev_and_to_snapshot_returns_erofs() {
    let (p, vol, table) = setup_vol("bug03");
    let main_root = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    let ag1_root = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "ag1".into(), is_snapshot: false, path: "/".into() },
    );
    let snap_root = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s_base".into(), is_snapshot: true, path: "/".into() },
    );
    let snap_file = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s_base".into(), is_snapshot: true, path: "/file.txt".into() },
    );
    let main_file = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/file.txt".into() },
    );

    let mk_link = |oldnodeid: u64, name: &[u8]| {
        let mut b = struct_to_bytes(&FuseLinkIn { oldnodeid });
        b.extend_from_slice(name);
        b
    };
    // Cross-ref link snapshot -> writable branch must return EXDEV (same as branch -> other branch)
    assert_eq!(handle_link(&vol, &table, main_root, &mk_link(snap_file, b"hl_snap\x00")), Err(libc::EXDEV));
    assert_eq!(handle_link(&vol, &table, ag1_root, &mk_link(main_file, b"hl_br\x00")), Err(libc::EXDEV));
    // Target parent is immutable snapshot -> EROFS
    assert_eq!(handle_link(&vol, &table, snap_root, &mk_link(main_file, b"hl_ro\x00")), Err(libc::EROFS));
    // Same-branch link still works
    assert!(handle_link(&vol, &table, main_root, &mk_link(main_file, b"hl_ok\x00")).is_ok());
    let _ = std::fs::remove_file(&p);
}
