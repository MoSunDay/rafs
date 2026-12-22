use rafs_engine::{create_volume_handle, run_fsck_image, vol_write_file};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount, MountMode};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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

fn fstat_raw(fd: i32) -> libc::stat {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    assert_eq!(rc, 0, "fstat failed: {}", std::io::Error::last_os_error());
    st
}

#[test]
fn live_linux_fuse_r10_sparse_detached_nlink_zero_virtual_dir_eisdir_and_open_unlink_race() {
    if !Path::new("/dev/fuse").exists() {
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_r10.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/seed.txt", 0, b"seed", true, None).unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    let main_dir = mnt.join("main");
    wait_ready(&main_dir.join("seed.txt"));

    // 1) R10-BUG-01: Unlinking an open 2 GiB sparse file must NOT OOM, high-offset pwrite
    //    on detached fd must stay sparse, punch-hole & truncate must work, and fstat/fchmod
    //    must report st_nlink == 0 (POSIX semantics).
    let sparse_path = main_dir.join("huge_sparse.bin");
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&sparse_path)
        .unwrap();
    f.write_all(b"HEAD-R10").unwrap();
    let high_off: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
    f.seek(SeekFrom::Start(high_off)).unwrap();
    f.write_all(b"TAIL-2G").unwrap();
    f.flush().unwrap();
    assert_eq!(f.metadata().unwrap().nlink(), 1);
    assert_eq!(f.metadata().unwrap().len(), high_off + 7);

    // Unlink while still open -> sparse snapshot (only 2 blocks, NOT 2 GiB dense Vec!)
    fs::remove_file(&sparse_path).unwrap();
    assert!(!sparse_path.exists());

    // fstat on detached fd must report nlink == 0 and exact size
    let st_after_unlink = fstat_raw(f.as_raw_fd());
    assert_eq!(st_after_unlink.st_nlink, 0, "detached open file getattr must report nlink == 0");
    assert_eq!(st_after_unlink.st_size as u64, high_off + 7);

    // fchmod triggers FUSE_SETATTR on detached fd -> must still report nlink == 0
    assert_eq!(unsafe { libc::fchmod(f.as_raw_fd(), 0o600) }, 0);
    let st_after_setattr = fstat_raw(f.as_raw_fd());
    assert_eq!(st_after_setattr.st_nlink, 0, "detached open file setattr must report nlink == 0");
    assert_eq!(st_after_setattr.st_mode & 0o777, 0o600);

    // Verify head, sparse zero hole, and tail at 2 GiB
    let mut buf = [0u8; 8];
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"HEAD-R10");

    let mut hole_buf = [0xAAu8; 16];
    f.seek(SeekFrom::Start(1024 * 1024 * 1024)).unwrap();
    f.read_exact(&mut hole_buf).unwrap();
    assert_eq!(hole_buf, [0u8; 16]);

    let mut tail_buf = [0u8; 7];
    f.seek(SeekFrom::Start(high_off)).unwrap();
    f.read_exact(&mut tail_buf).unwrap();
    assert_eq!(&tail_buf, b"TAIL-2G");

    // High-offset write at 3 GiB on detached fd must NOT OOM
    let off_3g: u64 = 3 * 1024 * 1024 * 1024;
    f.seek(SeekFrom::Start(off_3g)).unwrap();
    f.write_all(b"THREE-G").unwrap();
    f.flush().unwrap();
    assert_eq!(fstat_raw(f.as_raw_fd()).st_size as u64, off_3g + 7);
    let mut three_buf = [0u8; 7];
    f.seek(SeekFrom::Start(off_3g)).unwrap();
    f.read_exact(&mut three_buf).unwrap();
    assert_eq!(&three_buf, b"THREE-G");

    // Punch hole over 2 GiB marker on detached fd -> reads back as zeroes
    let rc_punch = unsafe {
        libc::fallocate(
            f.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            high_off as libc::off_t,
            4096,
        )
    };
    assert_eq!(rc_punch, 0);
    f.seek(SeekFrom::Start(high_off)).unwrap();
    f.read_exact(&mut tail_buf).unwrap();
    assert_eq!(tail_buf, [0u8; 7]);

    // Truncate detached fd down to 4 bytes -> reads only "HEAD"
    assert_eq!(unsafe { libc::ftruncate(f.as_raw_fd(), 4) }, 0);
    assert_eq!(fstat_raw(f.as_raw_fd()).st_nlink, 0);
    assert_eq!(fstat_raw(f.as_raw_fd()).st_size, 4);
    let mut final_data = Vec::new();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_to_end(&mut final_data).unwrap();
    assert_eq!(final_data, b"HEAD");
    drop(f);

    // 2) R10-BUG-02: Opening virtual directories with O_WRONLY/O_RDWR must return EISDIR
    for vdir in [mnt.clone(), mnt.join("branches"), mnt.join("snapshots"), mnt.join(".rafs")] {
        let fd = unsafe { libc::open(cpath(&vdir).as_ptr(), libc::O_WRONLY) };
        assert_eq!(fd, -1, "open(O_WRONLY) on virtual dir {} should fail", vdir.display());
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap();
        assert_eq!(errno, libc::EISDIR, "expected EISDIR on {}, got {errno}", vdir.display());
    }

    // 3) R10-BUG-02: Concurrent open + unlink race stress (must never return ENOENT on already-opened fd!)
    for i in 0..24 {
        let p = main_dir.join(format!("race_{i}.txt"));
        fs::write(&p, format!("payload-{i}").as_bytes()).unwrap();
        let p_open = p.clone();
        let p_unlink = p.clone();
        let h_open = thread::spawn(move || OpenOptions::new().read(true).open(&p_open));
        let h_unlink = thread::spawn(move || fs::remove_file(&p_unlink));
        let open_res = h_open.join().unwrap();
        let unlink_res = h_unlink.join().unwrap();
        assert!(unlink_res.is_ok());
        if let Ok(mut fh) = open_res {
            let mut got = String::new();
            fh.read_to_string(&mut got)
                .expect("opened fd must remain readable even after concurrent unlink");
            assert_eq!(got, format!("payload-{i}"));
        }
    }

    stop_fuse_mount(running).unwrap();
    drop(vol);
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.ok, "fsck failed after live_fuse_r10: {rep:?}");
}
