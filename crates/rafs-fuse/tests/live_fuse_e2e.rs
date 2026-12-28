use serde_json::Value;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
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

fn rafs_ok(args: &[&str]) -> String {
    let out = Command::new(rafs_bin()).args(args).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "rafs {args:?} failed: {stderr}\n{stdout}");
    stdout
}

fn rafs_json(args: &[&str]) -> Value {
    let out = rafs_ok(args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json: {e}\n{out}"))
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn unmount_mp(mp: &Path) {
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
    let _ = Command::new("umount").args(["-l", mp.to_str().unwrap()]).status();
}

fn wait_mount_ready(probe: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if probe.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("rafs mount probe not ready: {}", probe.display());
}

/// Pure higher-order mount lifecycle wrapper (always unmounts + reaps child even on panic).
fn with_rafs_mount<F>(vol: &Path, mp: &Path, extra_args: &[&str], probe_rel: &str, body: F)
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
        wait_mount_ready(&mp.join(probe_rel));
        body(mp);
    }));
    unmount_mp(mp);
    let wait_start = Instant::now();
    let mut exit_ok = false;
    while wait_start.elapsed() < Duration::from_secs(8) {
        if let Some(st) = child.try_wait().unwrap() {
            exit_ok = st.success();
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if !exit_ok {
        let _ = child.kill();
        let _ = child.wait();
    }
    match res {
        Ok(()) => assert!(exit_ok, "rafs mount child did not exit cleanly (0)"),
        Err(e) => std::panic::resume_unwind(e),
    }
}

fn run_agent_posix_mix(br_dir: &Path, snap_seed: &Path, tid: usize) {
    let tag = format!("ag{tid:02}");
    // 1. O_CREAT|O_RDWR|O_TRUNC, pwrite, pread, O_APPEND, O_EXCL collision
    let f1 = br_dir.join(format!("{tag}_work.bin"));
    let mut file = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&f1).unwrap();
    file.write_all(&vec![b'A' + (tid as u8); 8192]).unwrap();
    let mut app = OpenOptions::new().append(true).open(&f1).unwrap();
    app.write_all(b"-TAIL").unwrap();
    drop(app);
    assert_eq!(
        OpenOptions::new().create_new(true).write(true).open(&f1).unwrap_err().raw_os_error(),
        Some(libc::EEXIST)
    );

    // 2. fallocate PUNCH_HOLE + ZERO_RANGE + ftruncate
    unsafe {
        assert_eq!(libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, 1024, 2048), 0);
        assert_eq!(libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_ZERO_RANGE, 4096, 1024), 0);
    }
    let mut check = vec![0u8; 8197];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut check).unwrap();
    assert!(check[1024..3072].iter().all(|&b| b == 0), "punch hole not zero");
    assert!(check[4096..5120].iter().all(|&b| b == 0), "zero range not zero");
    assert_eq!(&check[8192..], b"-TAIL");
    file.set_len(6000).unwrap();
    assert_eq!(fs::metadata(&f1).unwrap().len(), 6000);
    drop(file);

    // 3. copy_file_range: cross-ref snapshot -> branch AND same-branch
    let dst_cfr = br_dir.join(format!("{tag}_from_snap.bin"));
    let src_f = File::open(snap_seed).unwrap();
    let dst_f = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&dst_cfr).unwrap();
    let mut off_in: libc::loff_t = 0;
    let mut off_out: libc::loff_t = 0;
    let copied = unsafe {
        libc::syscall(libc::SYS_copy_file_range, src_f.as_raw_fd(), &mut off_in, dst_f.as_raw_fd(), &mut off_out, 8192usize, 0u32)
    };
    assert_eq!(copied, 8192, "cross-ref copy_file_range failed");
    assert_eq!(fs::read(&dst_cfr).unwrap(), &fs::read(snap_seed).unwrap()[..8192]);

    // 4. Hardlink + unlink + symlink + readlink
    let hl = br_dir.join(format!("{tag}_hl.bin"));
    fs::hard_link(&f1, &hl).unwrap();
    assert_eq!(fs::metadata(&f1).unwrap().nlink(), 2);
    fs::remove_file(&hl).unwrap();
    assert_eq!(fs::metadata(&f1).unwrap().nlink(), 1);
    let sl = br_dir.join(format!("{tag}_sym"));
    symlink(format!("{tag}_work.bin"), &sl).unwrap();
    assert_eq!(fs::read_link(&sl).unwrap().to_str().unwrap(), format!("{tag}_work.bin"));

    // 5. xattr set/get/list/remove
    let cp = cstr(&f1);
    let xk = CString::new("user.agent_role").unwrap();
    let xv = format!("worker-{tid}");
    unsafe {
        assert_eq!(libc::setxattr(cp.as_ptr(), xk.as_ptr(), xv.as_ptr() as *const libc::c_void, xv.len(), 0), 0);
        let mut xbuf = [0u8; 64];
        let n = libc::getxattr(cp.as_ptr(), xk.as_ptr(), xbuf.as_mut_ptr() as *mut libc::c_void, xbuf.len());
        assert_eq!(n as usize, xv.len());
        assert_eq!(&xbuf[..xv.len()], xv.as_bytes());
        let mut lbuf = [0u8; 128];
        assert!(libc::listxattr(cp.as_ptr(), lbuf.as_mut_ptr() as *mut libc::c_char, lbuf.len()) > 0);
        assert_eq!(libc::removexattr(cp.as_ptr(), xk.as_ptr()), 0);
    }

    // 6. renameat2(RENAME_NOREPLACE) & renameat2(RENAME_EXCHANGE)
    let ra = br_dir.join(format!("{tag}_ra.txt"));
    let rb = br_dir.join(format!("{tag}_rb.txt"));
    fs::write(&ra, format!("A-{tid}")).unwrap();
    fs::write(&rb, format!("B-{tid}")).unwrap();
    let cra = cstr(&ra);
    let crb = cstr(&rb);
    unsafe {
        let rc = libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, cra.as_ptr(), libc::AT_FDCWD, crb.as_ptr(), libc::RENAME_NOREPLACE);
        assert_eq!(rc, -1);
        assert_eq!(*libc::__errno_location(), libc::EEXIST);
        assert_eq!(libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, cra.as_ptr(), libc::AT_FDCWD, crb.as_ptr(), libc::RENAME_EXCHANGE), 0);
    }
    assert_eq!(fs::read_to_string(&ra).unwrap(), format!("B-{tid}"));
    assert_eq!(fs::read_to_string(&rb).unwrap(), format!("A-{tid}"));

    // 7. chmod + utimensat + access + statfs
    fs::set_permissions(&ra, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fs::metadata(&ra).unwrap().permissions().mode() & 0o777, 0o755);
    unsafe {
        let ts = [libc::timespec { tv_sec: 1_700_000_000, tv_nsec: 0 }; 2];
        assert_eq!(libc::utimensat(libc::AT_FDCWD, cra.as_ptr(), ts.as_ptr(), 0), 0);
        assert_eq!(libc::access(cra.as_ptr(), libc::R_OK | libc::W_OK | libc::X_OK), 0);
        let mut sfs: libc::statfs = std::mem::zeroed();
        assert_eq!(libc::statfs(cstr(br_dir).as_ptr(), &mut sfs), 0);
        assert!(sfs.f_bsize > 0);
    }

    // 8. R12-BUG-02 detached unlinked /proc/self/fd/N reopen + R12-BUG-01 O_CREAT|O_TRUNC
    let det = br_dir.join(format!("{tag}_det.txt"));
    let df = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&det).unwrap();
    let dfd = df.as_raw_fd();
    (&df).write_all(b"detached-data").unwrap();
    fs::remove_file(&det).unwrap();
    let reopened = fs::read_to_string(format!("/proc/self/fd/{dfd}")).unwrap();
    assert_eq!(reopened, "detached-data");
    drop(df);

    fs::write(&rb, "short-new").unwrap();
    assert_eq!(fs::read_to_string(&rb).unwrap(), "short-new");
}

#[test]
fn live_fuse_e2e_multibranch_cli_mount_8agent_posix_and_sync() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("multi_e2e.rafs");
    let v = vol.to_str().unwrap();
    let seed = dir.path().join("seed");
    fs::create_dir_all(seed.join("eval")).unwrap();
    let seed_bytes: Vec<u8> = (0..16384).map(|i| ((i * 31 + i / 64) & 0xFF) as u8).collect();
    fs::write(seed.join("seed.bin"), &seed_bytes).unwrap();
    fs::write(seed.join("eval/secret.txt"), "do-not-modify").unwrap();

    rafs_ok(&["--volume", v, "mkfs", "--wal-mb", "16"]);
    rafs_ok(&["--volume", v, "import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    rafs_ok(&["--volume", v, "snapshot", "create", "base", "--branch", "main"]);
    rafs_ok(&["--volume", v, "guard", "add", "--id", "g_eval", "--pattern", "/eval/**"]);
    rafs_ok(&["--volume", v, "branch", "fork-batch", "base", "--prefix", "ag", "--count", "8"]);
    rafs_ok(&["--volume", v, "branch", "fork", "base", "ag_q", "--max-bytes", "8192"]);

    let mp = dir.path().join("mnt_multi");
    with_rafs_mount(&vol, &mp, &[], ".rafs/status.json", |mp| {
        // Verify /.rafs/status.json, /main, /snapshots/base (EROFS), guardrail (EROFS), quota (EDQUOT)
        let st: Value = serde_json::from_str(&fs::read_to_string(mp.join(".rafs/status.json")).unwrap()).unwrap();
        assert_eq!(st["health"], "Healthy");
        assert_eq!(fs::read(mp.join("main/seed.bin")).unwrap(), seed_bytes);
        assert_eq!(fs::read(mp.join("snapshots/base/seed.bin")).unwrap(), seed_bytes);

        let snap_err = fs::write(mp.join("snapshots/base/ro.txt"), b"no").unwrap_err();
        assert_eq!(snap_err.raw_os_error(), Some(libc::EROFS));
        let guard_err = fs::write(mp.join("branches/ag00/eval/secret.txt"), b"tamper").unwrap_err();
        assert_eq!(guard_err.raw_os_error(), Some(libc::EROFS));
        let quota_err = fs::write(mp.join("branches/ag_q/boom.bin"), vec![0x99u8; 16384]).unwrap_err();
        assert_eq!(quota_err.raw_os_error(), Some(libc::EDQUOT));

        // 8-thread concurrent multi-agent POSIX mix
        let snap_seed = mp.join("snapshots/base/seed.bin");
        let handles: Vec<_> = (0..8)
            .map(|tid| {
                let br_dir = mp.join(format!("branches/ag{tid:02}"));
                let sseed = snap_seed.clone();
                thread::spawn(move || run_agent_posix_mix(&br_dir, &sseed, tid))
            })
            .collect();
        for h in handles {
            h.join().expect("agent POSIX worker panicked");
        }
    });

    // Post-unmount CLI cross-stack: diff -> merge ag00 & ag01 into main -> export/import -> export-dir -> fsck both
    let diff0 = rafs_json(&["--volume", v, "--json", "diff", "base", "ag00"]);
    assert!(diff0.to_string().contains("ag00_ra.txt"));
    rafs_ok(&["--volume", v, "merge", "ag00", "--into", "main"]);
    rafs_ok(&["--volume", v, "merge", "ag01", "--into", "main"]);

    let a_base = dir.path().join("base.rfsdelta");
    let a_inc = dir.path().join("inc.rfsdelta");
    rafs_ok(&["--volume", v, "export", "--ref", "base", "--out", a_base.to_str().unwrap()]);
    rafs_ok(&["--volume", v, "export", "--ref", "main", "--from", "base", "--out", a_inc.to_str().unwrap()]);

    let replica = dir.path().join("replica.rafs");
    let rv = replica.to_str().unwrap();
    rafs_ok(&["--volume", rv, "mkfs"]);
    rafs_ok(&["--volume", rv, "import", "--file", a_base.to_str().unwrap(), "--name", "base"]);
    rafs_ok(&["--volume", rv, "import", "--file", a_inc.to_str().unwrap(), "--name", "rep_main", "--as-branch"]);

    let exp_dir = dir.path().join("exported");
    rafs_ok(&["--volume", rv, "export-dir", "--ref", "rep_main", "--dst", exp_dir.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(exp_dir.join("ag00_ra.txt")).unwrap(), "B-0");
    assert_eq!(fs::read_to_string(exp_dir.join("ag01_ra.txt")).unwrap(), "B-1");
    assert_eq!(fs::read_link(exp_dir.join("ag00_sym")).unwrap().to_str().unwrap(), "ag00_work.bin");
    assert_eq!(fs::read(exp_dir.join("ag00_from_snap.bin")).unwrap(), &seed_bytes[..8192]);

    assert_eq!(rafs_json(&["--volume", v, "--json", "fsck"])["ok"], true);
    assert_eq!(rafs_json(&["--volume", rv, "--json", "fsck"])["ok"], true);
}

#[test]
fn live_fuse_e2e_singlebranch_fast_fuse_durability_and_remount() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("single_fast.rafs");
    let v = vol.to_str().unwrap();
    rafs_ok(&["--volume", v, "mkfs", "--wal-mb", "8"]);
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/seed.txt", "--text", "single-seed"]);
    rafs_ok(&["--volume", v, "snapshot", "create", "s0", "--branch", "main"]);
    rafs_ok(&["--volume", v, "branch", "fork", "s0", "sb_dev"]);

    let mp = dir.path().join("mnt_single");
    with_rafs_mount(&vol, &mp, &["--branch", "sb_dev", "--fast-fuse"], "seed.txt", |mp| {
        assert_eq!(fs::read_to_string(mp.join("seed.txt")).unwrap(), "single-seed");
        let f = mp.join("fast_file.sh");
        fs::write(&f, "#!/bin/sh\necho fast\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("fast_file.sh", mp.join("fast_link")).unwrap();
        let cp = cstr(&f);
        let xk = CString::new("user.rafs.tag.env").unwrap();
        let xv = b"prod";
        unsafe {
            assert_eq!(libc::setxattr(cp.as_ptr(), xk.as_ptr(), xv.as_ptr() as *const libc::c_void, xv.len(), 0), 0);
        }
    });

    // Cold remount of sb_dev verifies --fast-fuse unmount durability!
    with_rafs_mount(&vol, &mp, &["--branch", "sb_dev"], "fast_file.sh", |mp| {
        assert_eq!(fs::read_to_string(mp.join("fast_file.sh")).unwrap(), "#!/bin/sh\necho fast\n");
        assert_eq!(fs::metadata(mp.join("fast_file.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(mp.join("fast_link")).unwrap().to_str().unwrap(), "fast_file.sh");
    });

    // Cold CLI read, tag get, and fsck
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "sb_dev", "--path", "/fast_file.sh"]), "#!/bin/sh\necho fast\n");
    let tg = rafs_json(&["--volume", v, "--json", "tag", "get", "--ref", "sb_dev", "--path", "/fast_file.sh"]);
    assert_eq!(tg["env"], "prod");
    assert_eq!(rafs_json(&["--volume", v, "--json", "fsck"])["ok"], true);
}
