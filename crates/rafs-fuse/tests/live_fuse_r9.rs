use rafs_engine::{create_volume_handle, run_fsck_image, vol_mkdir, vol_write_file};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount, MountMode};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn wait_ready(path: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if path.exists() { return; }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount not ready at {}", path.display());
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

#[test]
fn live_linux_fuse_r9_hardlink_exchange_dir_eisdir_detached_xattr_sparse_and_zero_range() {
    if !Path::new("/dev/fuse").exists() {
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_r9.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/seed.txt", 0, b"seed", true, None).unwrap();
    vol_mkdir(&vol, "main", "/existing_dir", 0o755, false, None).unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    let main_dir = mnt.join("main");
    wait_ready(&main_dir.join("seed.txt"));

    // 1) R9-BUG-01: RENAME_EXCHANGE on two hardlinks of the same inode AND dirs with sibling hardlinks
    let h1 = main_dir.join("h1.txt");
    let h2 = main_dir.join("h2.txt");
    fs::write(&h1, b"hl-payload").unwrap();
    fs::hard_link(&h1, &h2).unwrap();
    let ino_before = fs::metadata(&h1).unwrap().ino();
    assert_eq!(ino_before, fs::metadata(&h2).unwrap().ino());
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD, cpath(&h1).as_ptr(),
            libc::AT_FDCWD, cpath(&h2).as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(rc, 0, "renameat2 RENAME_EXCHANGE hardlinks failed: {}", std::io::Error::last_os_error());
    assert_eq!(fs::metadata(&h1).unwrap().ino(), ino_before);
    assert_eq!(fs::metadata(&h2).unwrap().ino(), ino_before);
    fs::remove_file(&h1).unwrap();
    assert_eq!(fs::metadata(&h2).unwrap().ino(), ino_before);
    assert_eq!(fs::read(&h2).unwrap(), b"hl-payload");

    let da = main_dir.join("dir_a");
    let db = main_dir.join("dir_b");
    fs::create_dir(&da).unwrap();
    fs::create_dir(&db).unwrap();
    fs::write(da.join("same"), b"cross-dir-hl").unwrap();
    fs::hard_link(da.join("same"), db.join("same")).unwrap();
    let ino_cd = fs::metadata(da.join("same")).unwrap().ino();
    assert_eq!(ino_cd, fs::metadata(db.join("same")).unwrap().ino());
    let rc2 = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD, cpath(&da).as_ptr(),
            libc::AT_FDCWD, cpath(&db).as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(rc2, 0);
    assert_eq!(fs::metadata(da.join("same")).unwrap().ino(), ino_cd);
    assert_eq!(fs::metadata(db.join("same")).unwrap().ino(), ino_cd);
    fs::remove_file(da.join("same")).unwrap();
    assert_eq!(fs::read(db.join("same")).unwrap(), b"cross-dir-hl");

    // 2) R9-BUG-02: open(existing_dir, O_CREAT|O_RDONLY / O_WRONLY) must return EISDIR
    let ex_dir = main_dir.join("existing_dir");
    let fd_cr = unsafe { libc::open(cpath(&ex_dir).as_ptr(), libc::O_CREAT | libc::O_RDONLY, 0o644) };
    assert_eq!(fd_cr, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EISDIR));
    let fd_wr = unsafe { libc::open(cpath(&ex_dir).as_ptr(), libc::O_WRONLY) };
    assert_eq!(fd_wr, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EISDIR));

    // 3) R9-BUG-03: Detached open-then-unlinked file supports xattrs & multi-GiB sparse ftruncate without OOM
    let det_p = main_dir.join("det_xattr.bin");
    fs::write(&det_p, b"initial-data").unwrap();
    let key = CString::new("user.r9").unwrap();
    let val1 = b"v1";
    assert_eq!(unsafe { libc::setxattr(cpath(&det_p).as_ptr(), key.as_ptr(), val1.as_ptr() as *const _, val1.len(), 0) }, 0);
    let mut det_f = OpenOptions::new().read(true).write(true).open(&det_p).unwrap();
    let dfd = det_f.as_raw_fd();
    fs::remove_file(&det_p).unwrap();

    let mut xbuf = [0u8; 32];
    let n = unsafe { libc::fgetxattr(dfd, key.as_ptr(), xbuf.as_mut_ptr() as *mut _, xbuf.len()) };
    assert_eq!(n, 2);
    assert_eq!(&xbuf[..2], b"v1");
    let val2 = b"updated";
    assert_eq!(unsafe { libc::fsetxattr(dfd, key.as_ptr(), val2.as_ptr() as *const _, val2.len(), libc::XATTR_REPLACE) }, 0);
    let n2 = unsafe { libc::fgetxattr(dfd, key.as_ptr(), xbuf.as_mut_ptr() as *mut _, xbuf.len()) };
    assert_eq!(&xbuf[..n2 as usize], b"updated");
    let mut lbuf = [0u8; 64];
    let ln = unsafe { libc::flistxattr(dfd, lbuf.as_mut_ptr() as *mut _, lbuf.len()) };
    assert!(ln > 0 && std::str::from_utf8(&lbuf[..ln as usize]).unwrap().contains("user.r9"));
    assert_eq!(unsafe { libc::fremovexattr(dfd, key.as_ptr()) }, 0);
    assert_eq!(unsafe { libc::fgetxattr(dfd, key.as_ptr(), xbuf.as_mut_ptr() as *mut _, xbuf.len()) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

    let two_gib: u64 = 2 * 1024 * 1024 * 1024;
    det_f.set_len(two_gib).unwrap();
    assert_eq!(det_f.metadata().unwrap().len(), two_gib);
    det_f.seek(SeekFrom::Start(1024 * 1024 * 1024)).unwrap();
    let mut z = [1u8; 16];
    det_f.read_exact(&mut z).unwrap();
    assert_eq!(z, [0u8; 16]);
    drop(det_f);

    // 4) R9-BUG-03: FALLOC_FL_ZERO_RANGE (with and without KEEP_SIZE) & len==0 -> EINVAL
    let zr_p = main_dir.join("zero_range.bin");
    fs::write(&zr_p, vec![0xABu8; 16384]).unwrap();
    let zf = OpenOptions::new().read(true).write(true).open(&zr_p).unwrap();
    let zfd = zf.as_raw_fd();
    assert_eq!(unsafe { libc::fallocate(zfd, 0, 0, 0) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));
    assert_eq!(unsafe { libc::fallocate(zfd, libc::FALLOC_FL_ZERO_RANGE | libc::FALLOC_FL_KEEP_SIZE, 4096, 8192) }, 0);
    assert_eq!(fs::metadata(&zr_p).unwrap().len(), 16384);
    assert_eq!(unsafe { libc::fallocate(zfd, libc::FALLOC_FL_ZERO_RANGE, 12288, 12288) }, 0);
    drop(zf);
    let data = fs::read(&zr_p).unwrap();
    assert_eq!(data.len(), 24576);
    assert!(data[..4096].iter().all(|&b| b == 0xAB));
    assert!(data[4096..24576].iter().all(|&b| b == 0));

    stop_fuse_mount(running).unwrap();
    drop(vol);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after R9 FUSE tests: {fsck:?}");
}
