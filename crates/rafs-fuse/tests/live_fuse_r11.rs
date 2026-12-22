use rafs_core::{GuardRule, GuardScope};
use rafs_engine::{
    create_snapshot, create_volume_handle, open_volume_handle, run_fsck_image, set_durable_writes,
    add_guardrail, vol_mkdir, vol_read_file, vol_readlink, vol_set_attrs, vol_stat, SnapshotCreateOpts, VolumeInner,
    vol_write_file,
};
use rafs_fuse::abi::{FuseAccessIn, FuseCreateIn, FuseEntryOut, FuseMkdirIn, FuseMknodIn};
use rafs_fuse::abi_util::{read_struct, struct_to_bytes};
use rafs_fuse::dispatch_read::handle_access;
use rafs_fuse::dispatch_write::{
    handle_create, handle_mkdir, handle_mknod, handle_symlink, handle_unlink,
};
use rafs_fuse::inode_map::{
    alloc_fh, intern_target, new_inode_table, MountMode, NodeTarget,
};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn wait_ready(path: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount not ready at {}", path.display());
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn access_res(p: &Path, mode: libc::c_int) -> Result<(), i32> {
    let c = cpath(p);
    let rc = unsafe { libc::access(c.as_ptr(), mode) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1))
    }
}

fn mk_acc(mask: u32) -> Vec<u8> {
    struct_to_bytes(&FuseAccessIn { mask, padding: 0 })
}

#[test]
fn live_linux_fuse_r11_dir_write_access_and_fast_fuse_unmount_durability() {
    if !Path::new("/dev/fuse").exists() {
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_r11.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/work", 0o755, false, None).unwrap();
    vol_mkdir(&vol, "main", "/protected", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/work/seed.txt", 0, b"seed", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "s1", SnapshotCreateOpts::default()).unwrap();
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "prot".to_string(),
                scope: GuardScope::Volume,
                pattern: "/protected".to_string(),
                deny_write: true,
                deny_delete: false,
                deny_rename: false,
            },
        )
        .unwrap();
    }

    // Enable --fast-fuse (non-durable) mode to prove stop_fuse_mount / FUSE_DESTROY flushes cleanly!
    set_durable_writes(&vol, false);

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    let main_dir = mnt.join("main");
    wait_ready(&main_dir.join("work/seed.txt"));

    // 1) R11-BUG-01: access(W_OK) on writable branch root & subdir MUST succeed (NOT EISDIR!)
    assert_eq!(access_res(&main_dir, libc::W_OK), Ok(()));
    assert_eq!(access_res(&main_dir.join("work"), libc::R_OK | libc::W_OK | libc::X_OK), Ok(()));

    // Guardrail-protected dir denies W_OK with EACCES, allows R_OK | X_OK
    assert_eq!(access_res(&main_dir.join("protected"), libc::W_OK), Err(libc::EROFS));
    assert_eq!(access_res(&main_dir.join("protected"), libc::R_OK | libc::X_OK), Ok(()));

    // Snapshot dir & virtual dirs deny W_OK with EROFS, allow R_OK | X_OK
    let snap_work = mnt.join("snapshots/s1/work");
    assert_eq!(access_res(&snap_work, libc::W_OK), Err(libc::EROFS));
    assert_eq!(access_res(&snap_work, libc::R_OK | libc::X_OK), Ok(()));
    assert_eq!(access_res(&mnt, libc::W_OK), Err(libc::EROFS));
    assert_eq!(access_res(&mnt.join("branches"), libc::W_OK), Err(libc::EROFS));
    assert_eq!(access_res(&mnt.join("snapshots"), libc::W_OK), Err(libc::EROFS));

    // 2) R11-BUG-02 (fast-fuse durability on unmount): write files/dirs/symlinks without fsync,
    //    then unmount via stop_fuse_mount and reopen from disk!
    fs::create_dir(main_dir.join("work/fast_sub")).unwrap();
    fs::write(main_dir.join("work/fast_sub/payload.bin"), b"fast-fuse-durable-on-unmount!").unwrap();
    std::os::unix::fs::symlink("/work/seed.txt", main_dir.join("work/fast_link")).unwrap();

    stop_fuse_mount(running).unwrap();
    drop(vol);

    let (reopened, _rec) = open_volume_handle(&img).unwrap();
    assert_eq!(
        vol_read_file(&reopened, "main", "/work/fast_sub/payload.bin").unwrap(),
        b"fast-fuse-durable-on-unmount!"
    );
    assert_eq!(
        vol_readlink(&reopened, "main", "/work/fast_link").unwrap(),
        "/work/seed.txt"
    );
    drop(reopened);

    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck after fast-fuse unmount failed: {fsck:?}");
}

#[test]
fn r11_bug01_02_dir_and_detached_access_plus_non_root_uid_gid_preservation() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_r11_unit.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let table = new_inode_table(MountMode::SingleBranch("main".to_string()));
    let root_ino = intern_target(
        &table,
        NodeTarget::RefPath {
            ref_name: "main".to_string(),
            is_snapshot: false,
            path: "/".to_string(),
        },
    );

    // 1) R11-BUG-02: handle_mkdir / handle_create / handle_mknod / handle_symlink preserve caller uid/gid
    let mut mkdir_body = struct_to_bytes(&FuseMkdirIn { mode: 0o750, umask: 0 });
    mkdir_body.extend_from_slice(b"owned_dir\0");
    let mkdir_out = handle_mkdir(&vol, &table, root_ino, 1000, 2000, &mkdir_body).unwrap();
    let dir_entry: FuseEntryOut = read_struct(&mkdir_out).unwrap();
    assert_eq!((dir_entry.attr.uid, dir_entry.attr.gid), (1000, 2000));
    let dir_st = vol_stat(&vol, "main", "/owned_dir").unwrap();
    assert_eq!((dir_st.uid, dir_st.gid, dir_st.mode & 0o777), (1000, 2000, 0o750));

    // Verify handle_access on owned_dir for owner/group/other
    assert_eq!(handle_access(&vol, &table, dir_entry.nodeid, 1000, 9999, &mk_acc(libc::W_OK as u32)), Ok(vec![]));
    assert_eq!(handle_access(&vol, &table, dir_entry.nodeid, 1001, 2000, &mk_acc(libc::R_OK as u32)), Ok(vec![]));
    assert_eq!(handle_access(&vol, &table, dir_entry.nodeid, 1001, 2000, &mk_acc(libc::W_OK as u32)), Err(libc::EACCES));
    assert_eq!(handle_access(&vol, &table, dir_entry.nodeid, 1001, 2001, &mk_acc(libc::R_OK as u32)), Err(libc::EACCES));

    let mut create_body = struct_to_bytes(&FuseCreateIn {
        flags: (libc::O_CREAT | libc::O_RDWR) as u32,
        mode: 0o640,
        umask: 0,
        open_flags: 0,
    });
    create_body.extend_from_slice(b"f_create.txt\0");
    let create_out = handle_create(&vol, &table, dir_entry.nodeid, 1000, 2000, &create_body).unwrap();
    let f_entry: FuseEntryOut = read_struct(&create_out).unwrap();
    assert_eq!((f_entry.attr.uid, f_entry.attr.gid), (1000, 2000));
    let f_st = vol_stat(&vol, "main", "/owned_dir/f_create.txt").unwrap();
    assert_eq!((f_st.uid, f_st.gid), (1000, 2000));

    // Opening existing file via handle_create (!O_EXCL) by another uid MUST NOT overwrite original owner!
    let reopen_out = handle_create(&vol, &table, dir_entry.nodeid, 3000, 4000, &create_body).unwrap();
    let reopen_entry: FuseEntryOut = read_struct(&reopen_out).unwrap();
    assert_eq!((reopen_entry.attr.uid, reopen_entry.attr.gid), (1000, 2000));

    let mut mknod_body = struct_to_bytes(&FuseMknodIn {
        mode: libc::S_IFREG | 0o600,
        rdev: 0,
        umask: 0,
        padding: 0,
    });
    mknod_body.extend_from_slice(b"f_mknod.txt\0");
    let mknod_out = handle_mknod(&vol, &table, dir_entry.nodeid, 1005, 2005, &mknod_body).unwrap();
    let m_entry: FuseEntryOut = read_struct(&mknod_out).unwrap();
    assert_eq!((m_entry.attr.uid, m_entry.attr.gid), (1005, 2005));

    let mut sym_body = Vec::new();
    sym_body.extend_from_slice(b"f_sym\0");
    sym_body.extend_from_slice(b"/owned_dir/f_create.txt\0");
    let sym_out = handle_symlink(&vol, &table, dir_entry.nodeid, 1006, 2006, &sym_body).unwrap();
    let s_entry: FuseEntryOut = read_struct(&sym_out).unwrap();
    assert_eq!((s_entry.attr.uid, s_entry.attr.gid), (1006, 2006));
    let s_st = vol_stat(&vol, "main", "/owned_dir/f_sym").unwrap();
    assert_eq!((s_st.uid, s_st.gid), (1006, 2006));

    // 2) R11-BUG-01 (detached open inode): unlink while open, then handle_access checks detached mode bits
    vol_set_attrs(&vol, "main", "/owned_dir/f_mknod.txt", Some(0o640), Some(1005), Some(2005), None, None).unwrap();
    let m_target = NodeTarget::RefPath {
        ref_name: "main".to_string(),
        is_snapshot: false,
        path: "/owned_dir/f_mknod.txt".to_string(),
    };
    let _fh = alloc_fh(&table, m_entry.nodeid, m_target, libc::O_RDWR as u32);
    handle_unlink(&vol, &table, dir_entry.nodeid, b"f_mknod.txt\0").unwrap();

    // After unlink, nodeid is detached: handle_access must NOT return ENOENT, must enforce 0o640 for 1005:2005!
    assert_eq!(handle_access(&vol, &table, m_entry.nodeid, 1005, 9999, &mk_acc(libc::W_OK as u32)), Ok(vec![]));
    assert_eq!(handle_access(&vol, &table, m_entry.nodeid, 9999, 2005, &mk_acc(libc::R_OK as u32)), Ok(vec![]));
    assert_eq!(handle_access(&vol, &table, m_entry.nodeid, 9999, 2005, &mk_acc(libc::W_OK as u32)), Err(libc::EACCES));
    assert_eq!(handle_access(&vol, &table, m_entry.nodeid, 9999, 9999, &mk_acc(libc::R_OK as u32)), Err(libc::EACCES));
}
