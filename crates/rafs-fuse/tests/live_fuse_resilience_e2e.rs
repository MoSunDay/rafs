use rafs_core::EXTENT_HEADER_SIZE;
use rafs_engine::{
    create_volume_handle, open_volume_handle, open_volume_image_readonly, run_scrub,
    vol_mkdir, vol_sync_checkpoint, vol_write_file, VolumeInner,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use serde_json::Value;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn rafs_bin() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in ["../../target/debug/rafs", "../../target/release/rafs"] {
        let p = manifest.join(rel);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("/usr/local/bin/rafs")
}

fn rafs_ok(args: &[&str]) -> Vec<u8> {
    let out = Command::new(rafs_bin()).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "rafs {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    out.stdout
}

fn rafs_json(args: &[&str]) -> Value {
    let out = rafs_ok(args);
    let s = String::from_utf8_lossy(&out);
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("bad json: {e}\n{s}"))
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn force_unmount(mp: &Path) {
    for _ in 0..10 {
        let ok = Command::new("fusermount3")
            .args(["-u", mp.to_str().unwrap()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = Command::new("fusermount3").args(["-uz", mp.to_str().unwrap()]).status();
    let _ = Command::new("umount").args(["-l", mp.to_str().unwrap()]).status();
}

fn wait_ready(probe: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if probe.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("mount probe not ready: {}", probe.display());
}

fn with_mount<F>(vol: &Path, mp: &Path, extra_args: &[&str], probe_rel: &str, body: F)
where
    F: FnOnce(&Path) + std::panic::UnwindSafe,
{
    fs::create_dir_all(mp).unwrap();
    let mut cmd = Command::new(rafs_bin());
    cmd.args(["--volume", vol.to_str().unwrap(), "mount", "--mountpoint", mp.to_str().unwrap()])
        .args(extra_args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn rafs mount");
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_ready(&mp.join(probe_rel));
        body(mp);
    }));
    force_unmount(mp);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    let _ = child.wait();
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn live_fuse_e2e_sigkill_crash_durability_and_wal_recovery() {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping live FUSE resilience E2E: /dev/fuse unavailable");
        return;
    }
    let dir = tempdir().unwrap();
    let vol = dir.path().join("sigkill_crash.rafs");
    let mp1 = dir.path().join("mnt_crash");
    let mp2 = dir.path().join("mnt_recover");
    let v = vol.to_str().unwrap();

    rafs_json(&["--volume", v, "--json", "mkfs", "--wal-mb", "8"]);
    fs::create_dir_all(&mp1).unwrap();

    // Launch real rafs mount in default durable WAL mode
    let mut child = Command::new(rafs_bin())
        .args(["--volume", v, "mount", "--mountpoint", mp1.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rafs mount");
    let main1 = mp1.join("main");
    wait_ready(&main1);

    let data_a: Vec<u8> = (0..16384u32).map(|i| ((i * 13 + 7) & 0xFF) as u8).collect();
    fs::write(main1.join("a.bin"), &data_a).unwrap();
    fs::create_dir_all(main1.join("sub")).unwrap();
    fs::write(main1.join("sub/b.txt"), b"survived-sigkill-wal").unwrap();
    fs::write(main1.join("trunc.bin"), &vec![0x5Au8; 12288]).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(main1.join("trunc.bin"))
        .unwrap()
        .set_len(3000)
        .unwrap();
    fs::write(main1.join("old.txt"), b"renamed-payload").unwrap();
    fs::rename(main1.join("old.txt"), main1.join("moved.txt")).unwrap();
    let xk = CString::new("user.crash_tag").unwrap();
    let b_c = cstr(&main1.join("sub/b.txt"));
    assert_eq!(
        unsafe { libc::setxattr(b_c.as_ptr(), xk.as_ptr(), b"durable".as_ptr() as *const _, 7, 0) },
        0
    );

    // Sudden SIGKILL (power-loss / OOM simulation — zero graceful unmount!)
    let pid = child.id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let _ = child.wait();
    force_unmount(&mp1);

    // Cold fsck + cold CLI reads MUST see 100% intact WAL data!
    let fsck = rafs_json(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fsck["ok"], true, "fsck after SIGKILL failed: {fsck}");
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/a.bin"]), data_a);
    assert_eq!(
        rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/sub/b.txt"]),
        b"survived-sigkill-wal"
    );
    assert_eq!(
        rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/trunc.bin"]),
        vec![0x5Au8; 3000]
    );
    assert_eq!(
        rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/moved.txt"]),
        b"renamed-payload"
    );

    // Remount and verify xattr + POSIX reads also survived SIGKILL
    with_mount(&vol, &mp2, &[], "main", |mp| {
        let mut xbuf = [0u8; 32];
        let p2 = cstr(&mp.join("main/sub/b.txt"));
        let n = unsafe { libc::getxattr(p2.as_ptr(), xk.as_ptr(), xbuf.as_mut_ptr() as *mut _, xbuf.len()) };
        assert_eq!(n, 7);
        assert_eq!(&xbuf[..7], b"durable");
        assert!(!mp.join("main/old.txt").exists());
    });
}

#[test]
fn live_fuse_e2e_runtime_bitrot_degraded_ro_and_detached_erofs() {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping live FUSE degraded-RO E2E: /dev/fuse unavailable");
        return;
    }
    let dir = tempdir().unwrap();
    let img = dir.path().join("bitrot_live.rafs");
    let mp = dir.path().join("mnt_bitrot");
    fs::create_dir_all(&mp).unwrap();

    let healthy_bytes = vec![0x42u8; 8192];
    let corrupt_bytes = vec![0x99u8; 8192];
    {
        let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();
        vol_write_file(&vol, "main", "/healthy.bin", 0, &healthy_bytes, true, None).unwrap();
        vol_write_file(&vol, "main", "/corrupt.bin", 0, &corrupt_bytes, true, None).unwrap();
        vol_write_file(&vol, "main", "/detached.bin", 0, &[0x11u8; 8192], true, None).unwrap();
        vol_sync_checkpoint(&vol).unwrap();
    }

    // Locate /corrupt.bin's extent offset and inject 1-byte bitrot on disk
    let corrupt_off = {
        let (store, state, _) = open_volume_image_readonly(&img).unwrap();
        let node = rafs_engine::lookup_node(&state.branches["main"].tree, "/corrupt.bin").unwrap();
        let eid = match &node.kind {
            rafs_engine::NodeKind::File { blocks, .. } => blocks.values().next().unwrap().extent_id,
            _ => panic!("expected regular file"),
        };
        store.extents[&eid].offset + EXTENT_HEADER_SIZE as u64 + 16
    };
    {
        let mut f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        f.seek(SeekFrom::Start(corrupt_off)).unwrap();
        f.write_all(&[0x00]).unwrap();
        f.sync_all().unwrap();
    }

    let (vol, _) = open_volume_handle(&img).unwrap();
    let handle = start_fuse_mount_background(vol.clone(), &mp, MountMode::MultiBranch)
        .expect("mount bitrot volume");
    let test_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let main_dir = mp.join("main");
        wait_ready(&main_dir);

        // Open & unlink /detached.bin BEFORE scrub latches DegradedReadOnly so fd is detached
        let det_p = main_dir.join("detached.bin");
        let det_c = cstr(&det_p);
        let fd = unsafe { libc::open(det_c.as_ptr(), libc::O_RDWR) };
        assert!(fd >= 0);
        fs::remove_file(&det_p).unwrap();

        // Reading bit-rotted /corrupt.bin via FUSE MUST fail with EIO!
        let err = fs::read(main_dir.join("corrupt.bin")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        // Live scrub detects bitrot on the mounted volume and latches DegradedReadOnly!
        let scrub = {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            run_scrub(store, state).unwrap()
        };
        assert!(scrub.latched_degraded_ro);

        // Healthy file read STILL succeeds in DegradedReadOnly, status.json reflects DegradedReadOnly
        assert_eq!(fs::read(main_dir.join("healthy.bin")).unwrap(), healthy_bytes);
        let status_txt = fs::read_to_string(mp.join(".rafs/status.json")).unwrap();
        assert!(status_txt.contains("DegradedReadOnly"), "expected DegradedReadOnly in {status_txt}");

        // New write AND pre-opened detached fd mutations MUST ALL fail with EROFS (R13-BUG-01)!
        let wr_err = fs::write(main_dir.join("blocked.txt"), b"no").unwrap_err();
        assert_eq!(wr_err.raw_os_error(), Some(libc::EROFS));
        assert_eq!(unsafe { libc::ftruncate(fd, 16) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
        assert_eq!(unsafe { libc::fallocate(fd, 0, 0, 16384) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
        let xk = CString::new("user.blocked").unwrap();
        assert_eq!(
            unsafe { libc::fsetxattr(fd, xk.as_ptr(), b"1".as_ptr() as *const _, 1, 0) },
            -1
        );
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
        unsafe { libc::close(fd) };
    }));
    if stop_fuse_mount(handle).is_err() {
        force_unmount(&mp);
    }
    if let Err(e) = test_res {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn live_fuse_e2e_cross_branch_exdev_dcache_and_sparse_roundtrip() {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping live FUSE EXDEV/sparse E2E: /dev/fuse unavailable");
        return;
    }
    let dir = tempdir().unwrap();
    let vol1 = dir.path().join("exdev_sparse.rafs");
    let vol2 = dir.path().join("reimported.rafs");
    let mp = dir.path().join("mnt_exdev");
    let exp_dir = dir.path().join("exported");
    let v1 = vol1.to_str().unwrap();
    let v2 = vol2.to_str().unwrap();

    rafs_json(&["--volume", v1, "--json", "mkfs", "--wal-mb", "8"]);
    rafs_ok(&["--volume", v1, "write", "--branch", "main", "--path", "/seed.txt", "--text", "seed"]);
    rafs_json(&["--volume", v1, "--json", "snapshot", "create", "--branch", "main", "s0"]);
    rafs_json(&["--volume", v1, "--json", "branch", "fork", "s0", "ag1"]);
    {
        let (h, _) = open_volume_handle(&vol1).unwrap();
        vol_mkdir(&h, "main", "/eval", 0o755, false, None).unwrap();
    }
    rafs_json(&["--volume", v1, "--json", "guard", "add", "--id", "ro-eval", "--pattern", "/eval/**"]);

    let mut expected_sparse: Vec<u8> = (0..32768u32).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    for b in &mut expected_sparse[8192..16384] {
        *b = 0;
    }
    let orig_full: Vec<u8> = (0..32768u32).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();

    with_mount(&vol1, &mp, &[], "main", |mp| {
        let main_d = mp.join("main");
        let ag1_d = mp.join("branches/ag1");

        // 1. Cross-branch rename & hardlink MUST return EXDEV
        fs::write(main_d.join("x.txt"), b"cross").unwrap();
        let ren_err = fs::rename(main_d.join("x.txt"), ag1_d.join("x.txt")).unwrap_err();
        assert_eq!(ren_err.raw_os_error(), Some(libc::EXDEV));
        let lnk_err = fs::hard_link(main_d.join("x.txt"), ag1_d.join("hl.txt")).unwrap_err();
        assert_eq!(lnk_err.raw_os_error(), Some(libc::EXDEV));

        // 2. Writable-branch readdir dcache coherence (R13-BUG-02A) + guardrailed dir EISDIR (R13-BUG-02B)
        let names1: Vec<String> = fs::read_dir(&main_d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names1.contains(&"x.txt".to_string()));
        fs::remove_file(main_d.join("x.txt")).unwrap();
        let names2: Vec<String> = fs::read_dir(&main_d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names2.contains(&"x.txt".to_string()));

        let eval_c = cstr(&main_d.join("eval"));
        assert_eq!(unsafe { libc::open(eval_c.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o644) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EISDIR));

        // 3. Sparse hole via FUSE fallocate(PUNCH_HOLE) + negative fallocate EINVAL (R13-BUG-03B)
        let sp = main_d.join("sparse.bin");
        fs::write(&sp, &orig_full).unwrap();
        let sp_c = cstr(&sp);
        let fd = unsafe { libc::open(sp_c.as_ptr(), libc::O_RDWR) };
        assert!(fd >= 0);
        assert_eq!(unsafe { libc::fallocate(fd, 0, -4096, 4096) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));
        assert_eq!(
            unsafe {
                libc::fallocate(
                    fd,
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    8192,
                    8192,
                )
            },
            0
        );
        unsafe { libc::close(fd) };
        assert_eq!(fs::read(&sp).unwrap(), expected_sparse);
    });

    // Export sparse file from vol1 -> import into fresh vol2 -> verify bit-exact roundtrip + fsck!
    rafs_json(&[
        "--volume", v1, "--json", "export-dir", "--ref", "main",
        "--dst", exp_dir.to_str().unwrap(),
    ]);
    assert_eq!(fs::read(exp_dir.join("sparse.bin")).unwrap(), expected_sparse);
    rafs_json(&["--volume", v2, "--json", "mkfs", "--wal-mb", "8"]);
    rafs_json(&[
        "--volume", v2, "--json", "import-dir", "--branch", "main",
        "--src", exp_dir.to_str().unwrap(), "--prefix", "/",
    ]);
    assert_eq!(
        rafs_ok(&["--volume", v2, "read", "--ref", "main", "--path", "/sparse.bin"]),
        expected_sparse
    );
    assert_eq!(rafs_json(&["--volume", v1, "--json", "fsck"])["ok"], true);
    assert_eq!(rafs_json(&["--volume", v2, "--json", "fsck"])["ok"], true);
}
