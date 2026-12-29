use rafs_core::QuotaPolicy;
use rafs_engine::{
    create_snapshot, create_volume_image, fork_branch, open_volume_handle, open_volume_image,
    persist_full_checkpoint, run_fsck_image, set_branch_quota, write_file_cow, BranchForkOpts,
    SnapshotCreateOpts,
};
use rafs_fuse::inode_map::MountMode;
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn force_unmount(mp: &Path) {
    for _ in 0..8 {
        if Command::new("fusermount3")
            .args(["-u", mp.to_str().unwrap()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = Command::new("fusermount3").args(["-uz", mp.to_str().unwrap()]).status();
}

fn assert_not_mounted(mp: &Path) {
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let needle = mp.to_str().unwrap();
    assert!(!mounts.contains(needle), "lingering FUSE mount detected: {needle}");
}

fn wait_ready(probe: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if probe.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("FUSE mount not ready: {}", probe.display());
}

fn with_live_mount<F>(vol_path: &Path, mp: &Path, mode: MountMode, probe_rel: &str, body: F)
where
    F: FnOnce(&Path) + std::panic::UnwindSafe,
{
    fs::create_dir_all(mp).unwrap();
    let (vol, _) = open_volume_handle(vol_path).unwrap();
    let handle = start_fuse_mount_background(vol, mp, mode).unwrap();
    let probe = if probe_rel.is_empty() { mp.to_path_buf() } else { mp.join(probe_rel) };
    wait_ready(&probe);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(mp)));
    let _ = stop_fuse_mount(handle);
    if fs::read_to_string("/proc/mounts").unwrap_or_default().contains(mp.to_str().unwrap()) {
        force_unmount(mp);
    }
    thread::sleep(Duration::from_millis(50));
    assert_not_mounted(mp);
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

fn seed_multi_vol(vol_path: &Path) {
    create_volume_image(vol_path, Some(32 * 1024 * 1024), true).unwrap();
    let (mut store, mut state, _) = open_volume_image(vol_path).unwrap();
    let (t1, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/seed.txt", 0, b"seed-immutable-v0", true, true, 1).unwrap();
    state.branches.get_mut("main").unwrap().tree = t1;
    create_snapshot(&mut store, &mut state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag2", BranchForkOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s_base", "ag_q", BranchForkOpts::default()).unwrap();
    set_branch_quota(
        &mut store,
        &mut state,
        "ag_q",
        QuotaPolicy { max_exclusive_bytes: Some(8192), max_inodes: Some(10) },
    )
    .unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
}

#[test]
fn live_fuse_r14_multithread_cross_branch_concurrency_stress() {
    let td = tempdir().unwrap();
    let vol = td.path().join("r14_conc.rafs");
    let mp = td.path().join("mnt");
    seed_multi_vol(&vol);

    with_live_mount(&vol, &mp, MountMode::MultiBranch, "main/seed.txt", |root| {
        let roots: Vec<(usize, PathBuf)> = vec![
            (0, root.join("main")),
            (1, root.join("branches/ag1")),
            (2, root.join("branches/ag2")),
        ];
        let mut handles = Vec::new();
        for (tid, bdir) in roots {
            handles.push(thread::spawn(move || {
                let wdir = bdir.join(format!("w_{tid}"));
                fs::create_dir(&wdir).unwrap();
                for iter in 0..25usize {
                    let f1 = wdir.join(format!("f_{iter}.bin"));
                    let hl = wdir.join(format!("hl_{iter}.bin"));
                    let rn = wdir.join(format!("rn_{iter}.bin"));
                    let payload = vec![((tid * 31 + iter * 7 + 1) & 0xFF) as u8; 4096 + (iter * 13)];
                    fs::write(&f1, &payload).unwrap();
                    fs::hard_link(&f1, &hl).unwrap();
                    fs::rename(&hl, &rn).unwrap();
                    assert_eq!(fs::read(&rn).unwrap(), payload);
                    fs::remove_file(&f1).unwrap();
                    assert_eq!(fs::read(&rn).unwrap(), payload);
                    let sub = wdir.join(format!("sub_{iter}"));
                    fs::create_dir(&sub).unwrap();
                    fs::remove_dir(&sub).unwrap();
                }
            }));
        }
        // Thread 3: concurrent metadata / directory / snapshot reader + rmdir cycle on ag1
        let snap_seed = root.join("snapshots/s_base/seed.txt");
        let ag1_dir = root.join("branches/ag1");
        handles.push(thread::spawn(move || {
            for i in 0..30usize {
                assert_eq!(fs::read(&snap_seed).unwrap(), b"seed-immutable-v0");
                let tmpd = ag1_dir.join(format!("ephemeral_dir_{i}"));
                fs::create_dir(&tmpd).unwrap();
                let _ = fs::read_dir(&ag1_dir).unwrap().count();
                fs::remove_dir(&tmpd).unwrap();
            }
        }));
        for h in handles {
            h.join().expect("worker thread panicked");
        }
        // Snapshot remains strictly read-only (EROFS)
        let err = fs::write(root.join("snapshots/s_base/forbidden.txt"), b"x").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));
    });

    let rep = run_fsck_image(&vol).unwrap();
    assert!(rep.ok, "fsck failed after concurrent FUSE3 stress: {rep:?}");
}

#[test]
fn live_fuse_r14_copy_file_range_o_append_and_xattr_boundaries() {
    let td = tempdir().unwrap();
    let vol = td.path().join("r14_cfr.rafs");
    let mp = td.path().join("mnt");
    seed_multi_vol(&vol);

    with_live_mount(&vol, &mp, MountMode::SingleBranch("main".into()), "seed.txt", |root| {
        let src = root.join("cfr_src.bin");
        let dst = root.join("cfr_dst.bin");
        let data: Vec<u8> = (0..16384).map(|i| ((i * 19 + 5) & 0xFF) as u8).collect();
        fs::write(&src, &data).unwrap();
        fs::write(&dst, b"prefix").unwrap();

        // 1. Valid copy_file_range clones 16 KiB
        let fin = OpenOptions::new().read(true).open(&src).unwrap();
        let fout_rw = OpenOptions::new().read(true).write(true).open(&dst).unwrap();
        let mut off_in: libc::loff_t = 0;
        let mut off_out: libc::loff_t = 0;
        let n = unsafe {
            libc::copy_file_range(fin.as_raw_fd(), &mut off_in, fout_rw.as_raw_fd(), &mut off_out, 16384, 0)
        };
        assert_eq!(n, 16384, "copy_file_range valid failed: {:?}", std::io::Error::last_os_error());
        drop(fout_rw);
        assert_eq!(fs::read(&dst).unwrap(), data);

        // 2. R14-BUG-01: O_APPEND destination MUST return EBADF!
        let fout_app = OpenOptions::new().write(true).append(true).open(&dst).unwrap();
        let mut o1: libc::loff_t = 0;
        let mut o2: libc::loff_t = 0;
        let r_app = unsafe {
            libc::copy_file_range(fin.as_raw_fd(), &mut o1, fout_app.as_raw_fd(), &mut o2, 4096, 0)
        };
        assert_eq!(r_app, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        drop(fout_app);

        // 3. O_RDONLY destination MUST return EBADF!
        let fout_ro = OpenOptions::new().read(true).open(&dst).unwrap();
        let r_ro = unsafe {
            libc::copy_file_range(fin.as_raw_fd(), &mut o1, fout_ro.as_raw_fd(), &mut o2, 4096, 0)
        };
        assert_eq!(r_ro, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        drop(fout_ro);
        drop(fin);

        // 4. R14-BUG-02: xattr create/replace/remove + empty key rejection
        let cp = cstr(&dst);
        let k_ok = CString::new("user.r14_tag").unwrap();
        let v1 = b"alpha";
        let v2 = b"beta2";
        assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), k_ok.as_ptr(), v1.as_ptr().cast(), v1.len(), libc::XATTR_CREATE) }, 0);
        // Duplicate XATTR_CREATE -> EEXIST
        assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), k_ok.as_ptr(), v2.as_ptr().cast(), v2.len(), libc::XATTR_CREATE) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));
        // XATTR_REPLACE -> succeeds
        assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), k_ok.as_ptr(), v2.as_ptr().cast(), v2.len(), libc::XATTR_REPLACE) }, 0);
        let mut gbuf = [0u8; 32];
        let glen = unsafe { libc::getxattr(cp.as_ptr(), k_ok.as_ptr(), gbuf.as_mut_ptr().cast(), gbuf.len()) };
        assert_eq!(glen, v2.len() as isize);
        assert_eq!(&gbuf[..v2.len()], v2);
        // Empty xattr key -> rejected (ERANGE or EINVAL from kernel/FUSE)
        let k_empty = CString::new("").unwrap();
        assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), k_empty.as_ptr(), v1.as_ptr().cast(), v1.len(), 0) }, -1);
        let err_e = std::io::Error::last_os_error().raw_os_error().unwrap();
        assert!(err_e == libc::EINVAL || err_e == libc::ERANGE, "unexpected errno for empty xattr: {err_e}");
        // Remove existing -> 0, remove missing -> ENODATA
        assert_eq!(unsafe { libc::removexattr(cp.as_ptr(), k_ok.as_ptr()) }, 0);
        assert_eq!(unsafe { libc::removexattr(cp.as_ptr(), k_ok.as_ptr()) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));
    });

    let rep = run_fsck_image(&vol).unwrap();
    assert!(rep.ok, "fsck failed after copy_file_range/xattr test: {rep:?}");
}

#[test]
fn live_fuse_r14_rename_exchange_noreplace_hardlink_detached_and_quota() {
    let td = tempdir().unwrap();
    let vol = td.path().join("r14_posix.rafs");
    let mp = td.path().join("mnt");
    seed_multi_vol(&vol);

    with_live_mount(&vol, &mp, MountMode::MultiBranch, "main/seed.txt", |root| {
        let mdir = root.join("main");
        let a = mdir.join("a.txt");
        let b = mdir.join("b.txt");
        fs::write(&a, b"AAA-111").unwrap();
        fs::write(&b, b"BBB-222").unwrap();

        let ca = cstr(&a);
        let cb = cstr(&b);
        // 1. RENAME_NOREPLACE onto existing file -> EEXIST
        let r_nr = unsafe { libc::renameat2(libc::AT_FDCWD, ca.as_ptr(), libc::AT_FDCWD, cb.as_ptr(), libc::RENAME_NOREPLACE) };
        assert_eq!(r_nr, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));

        // 2. RENAME_EXCHANGE with open FD on `a`
        let mut fa = OpenOptions::new().read(true).write(true).open(&a).unwrap();
        let r_ex = unsafe { libc::renameat2(libc::AT_FDCWD, ca.as_ptr(), libc::AT_FDCWD, cb.as_ptr(), libc::RENAME_EXCHANGE) };
        assert_eq!(r_ex, 0, "RENAME_EXCHANGE failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(fs::read(&a).unwrap(), b"BBB-222");
        assert_eq!(fs::read(&b).unwrap(), b"AAA-111");
        // Write through open FD originally opened on `a` (now at `b`)
        fa.seek(SeekFrom::Start(0)).unwrap();
        fa.write_all(b"AAA-999").unwrap();
        drop(fa);
        assert_eq!(fs::read(&b).unwrap(), b"AAA-999");

        // 3. Hardlink unlink rebind + detached open FD
        let h1 = mdir.join("h1.txt");
        let h2 = mdir.join("h2.txt");
        fs::write(&h1, b"hl-init").unwrap();
        fs::hard_link(&h1, &h2).unwrap();
        let mut fh = OpenOptions::new().read(true).write(true).open(&h1).unwrap();
        fs::remove_file(&h1).unwrap();
        fh.seek(SeekFrom::End(0)).unwrap();
        fh.write_all(b"-more").unwrap();
        drop(fh);
        assert_eq!(fs::read(&h2).unwrap(), b"hl-init-more");

        let det = mdir.join("det.txt");
        fs::write(&det, b"det-0").unwrap();
        let mut fdet = OpenOptions::new().read(true).write(true).open(&det).unwrap();
        fs::remove_file(&det).unwrap();
        fdet.seek(SeekFrom::End(0)).unwrap();
        fdet.write_all(b"-1").unwrap();
        fdet.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = String::new();
        fdet.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "det-0-1");
        drop(fdet);

        // 4. Quota enforcement on branches/ag_q (max_exclusive_bytes=8192, max_inodes=10)
        let qdir = root.join("branches/ag_q");
        let d_ok: Vec<u8> = (0..4096).map(|i| ((i * 3 + 7) & 0xFF) as u8).collect();
        fs::write(qdir.join("ok1.bin"), &d_ok).unwrap();
        let d_over: Vec<u8> = (0..12288).map(|i| ((i * 5 + (i / 4096) * 17 + 1) & 0xFF) as u8).collect();
        let q_err = fs::write(qdir.join("over.bin"), &d_over).unwrap_err();
        let errno = q_err.raw_os_error().unwrap();
        assert!(errno == libc::ENOSPC || errno == libc::EDQUOT, "expected ENOSPC/EDQUOT, got {errno}");
        assert_eq!(fs::read(qdir.join("ok1.bin")).unwrap(), d_ok);
    });

    let rep = run_fsck_image(&vol).unwrap();
    assert!(rep.ok, "fsck failed after POSIX/quota FUSE3 test: {rep:?}");
}
