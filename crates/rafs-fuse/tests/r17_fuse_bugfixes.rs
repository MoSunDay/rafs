use rafs_engine::{
    create_volume_handle, vol_mkdir, vol_snapshot, vol_symlink, vol_write_file,
    SnapshotCreateOpts, VolumeHandle,
};
use rafs_fuse::abi::{
    FuseCreateIn, FuseFallocateIn, FuseLinkIn, FuseMkdirIn, FuseMknodIn, FuseOpenIn,
    FuseRenameIn,
};
use rafs_fuse::dispatch_read::{handle_lookup, handle_open, handle_readlink};
use rafs_fuse::dispatch_write::{
    handle_create, handle_fallocate, handle_link, handle_mkdir, handle_mknod, handle_rename,
    handle_rmdir, handle_symlink, handle_unlink,
};
use rafs_fuse::inode_map::{
    alloc_fh, intern_target, new_inode_table, InodeTable, MountMode, NodeTarget,
};
use std::path::PathBuf;

fn to_bytes<T>(v: &T) -> Vec<u8> {
    let ptr = (v as *const T) as *const u8;
    unsafe { std::slice::from_raw_parts(ptr, std::mem::size_of::<T>()).to_vec() }
}

fn setup(tag: &str) -> (PathBuf, VolumeHandle, InodeTable) {
    let img = std::env::temp_dir().join(format!(
        "rafs_r17_fuse_{tag}_{}_{}.img",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&img);
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/f.txt", 0, b"hello-r17", true, None).unwrap();
    vol_mkdir(&vol, "main", "/d", 0o755, false, None).unwrap();
    vol_symlink(&vol, "main", "/sym", "f.txt", None).unwrap();
    vol_snapshot(&vol, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    let table = new_inode_table(MountMode::MultiBranch);
    (img, vol, table)
}

#[test]
fn r17_bug01_open_o_directory_and_detached_readlink() {
    let (img, vol, table) = setup("bug01");
    let f_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/f.txt".into() },
    );
    let d_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/d".into() },
    );
    let sym_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/sym".into() },
    );
    let snap_f_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "s1".into(), is_snapshot: true, path: "/f.txt".into() },
    );
    let status_ino = intern_target(&table, NodeTarget::MetaStatus);

    let o_dir = to_bytes(&FuseOpenIn {
        flags: (libc::O_RDONLY | libc::O_DIRECTORY) as u32,
        open_flags: 0,
    });
    assert_eq!(handle_open(&vol, &table, f_ino, &o_dir), Err(libc::ENOTDIR));
    assert_eq!(handle_open(&vol, &table, sym_ino, &o_dir), Err(libc::ENOTDIR));
    assert_eq!(handle_open(&vol, &table, snap_f_ino, &o_dir), Err(libc::ENOTDIR));
    assert_eq!(handle_open(&vol, &table, status_ino, &o_dir), Err(libc::ENOTDIR));
    assert!(handle_open(&vol, &table, d_ino, &o_dir).is_ok());

    // Open f.txt then unlink -> detached file; O_DIRECTORY must return ENOTDIR, readlink must return EINVAL
    let o_ro = to_bytes(&FuseOpenIn { flags: libc::O_RDONLY as u32, open_flags: 0 });
    assert!(handle_open(&vol, &table, f_ino, &o_ro).is_ok());
    let main_root = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    assert!(handle_unlink(&vol, &table, main_root, b"f.txt\0").is_ok());
    assert_eq!(handle_open(&vol, &table, f_ino, &o_dir), Err(libc::ENOTDIR));
    assert_eq!(handle_readlink(&vol, &table, f_ino), Err(libc::EINVAL));
    assert_eq!(handle_readlink(&vol, &table, 999_999), Err(libc::ENOENT));
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r17_bug02_entry_name_traversal_rejected_across_all_handlers() {
    let (img, vol, table) = setup("bug02");
    let d_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/d".into() },
    );
    let f_ino = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/f.txt".into() },
    );

    for bad in [b"\0".as_slice(), b".\0", b"..\0", b"a/b\0", b"../f.txt\0"] {
        assert_eq!(handle_lookup(&vol, &table, d_ino, bad), Err(libc::EINVAL));
        assert_eq!(handle_unlink(&vol, &table, d_ino, bad), Err(libc::EINVAL));
        assert_eq!(handle_rmdir(&vol, &table, d_ino, bad), Err(libc::EINVAL));

        let mut c_body = to_bytes(&FuseCreateIn { flags: (libc::O_CREAT | libc::O_RDWR) as u32, mode: 0o644, umask: 0, open_flags: 0 });
        c_body.extend_from_slice(bad);
        assert_eq!(handle_create(&vol, &table, d_ino, 0, 0, &c_body), Err(libc::EINVAL));

        let mut mk_body = to_bytes(&FuseMknodIn { mode: libc::S_IFREG | 0o644, rdev: 0, umask: 0, padding: 0 });
        mk_body.extend_from_slice(bad);
        assert_eq!(handle_mknod(&vol, &table, d_ino, 0, 0, &mk_body), Err(libc::EINVAL));

        let mut md_body = to_bytes(&FuseMkdirIn { mode: 0o755, umask: 0 });
        md_body.extend_from_slice(bad);
        assert_eq!(handle_mkdir(&vol, &table, d_ino, 0, 0, &md_body), Err(libc::EINVAL));

        let mut sym_body = bad.to_vec();
        sym_body.extend_from_slice(b"f.txt\0");
        assert_eq!(handle_symlink(&vol, &table, d_ino, 0, 0, &sym_body), Err(libc::EINVAL));

        let mut ln_body = to_bytes(&FuseLinkIn { oldnodeid: f_ino });
        ln_body.extend_from_slice(bad);
        assert_eq!(handle_link(&vol, &table, d_ino, &ln_body), Err(libc::EINVAL));

        let mut rn_body = to_bytes(&FuseRenameIn { newdir: d_ino });
        rn_body.extend_from_slice(bad);
        rn_body.extend_from_slice(b"ok\0");
        assert_eq!(handle_rename(&vol, &table, d_ino, &rn_body, false), Err(libc::EINVAL));

        let mut rn_body2 = to_bytes(&FuseRenameIn { newdir: d_ino });
        rn_body2.extend_from_slice(b"ok\0");
        rn_body2.extend_from_slice(bad);
        assert_eq!(handle_rename(&vol, &table, d_ino, &rn_body2, false), Err(libc::EINVAL));
    }
    let _ = std::fs::remove_file(&img);
}

#[test]
fn r17_bug03_symlink_rejected_for_fallocate_and_write_open() {
    let (img, vol, table) = setup("bug03");
    let main_root = intern_target(
        &table,
        NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() },
    );
    let sym_t = NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/sym".into() };
    let sym_ino = intern_target(&table, sym_t.clone());
    let sym_fh = alloc_fh(&table, sym_ino, sym_t, libc::O_RDWR as u32);

    // fallocate KEEP_SIZE on symlink must fail with ENODEV (not Ok!)
    let fal = to_bytes(&FuseFallocateIn {
        fh: sym_fh,
        offset: 0,
        length: 16,
        mode: libc::FALLOC_FL_KEEP_SIZE as u32,
        padding: 0,
    });
    assert_eq!(handle_fallocate(&vol, &table, sym_ino, &fal), Err(libc::ENODEV));

    // open(symlink, O_WRONLY) and create(existing symlink, O_WRONLY) must fail with ELOOP
    let o_wo = to_bytes(&FuseOpenIn { flags: libc::O_WRONLY as u32, open_flags: 0 });
    assert_eq!(handle_open(&vol, &table, sym_ino, &o_wo), Err(libc::ELOOP));

    let mut c_wo = to_bytes(&FuseCreateIn { flags: (libc::O_CREAT | libc::O_WRONLY) as u32, mode: 0o644, umask: 0, open_flags: 0 });
    c_wo.extend_from_slice(b"sym\0");
    assert_eq!(handle_create(&vol, &table, main_root, 0, 0, &c_wo), Err(libc::ELOOP));

    let _ = std::fs::remove_file(&img);
}
