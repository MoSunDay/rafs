use rafs_core::{GuardRule, GuardScope, QuotaPolicy};
use rafs_engine::{
    add_guardrail, create_volume_handle, open_volume_handle, vol_fork_branch, vol_mkdir,
    vol_read_file, vol_snapshot, vol_sync_checkpoint, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts, VolumeInner,
};
use rafs_fuse::{start_fuse_mount_background, stop_fuse_mount, MountMode};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn live_linux_fuse_multi_branch_cow_guardrail_quota_and_reflink() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("live_fuse.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/eval/bench.py", 0, b"SCORE=100\n", true, None).unwrap();
    vol_write_file(&vol, "main", "/shared.bin", 0, &vec![b'M'; 16384], true, None).unwrap();
    vol_snapshot(&vol, "main", "v1", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();

    // Protect /eval/** via volume guardrail
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    // Fork two agent branches: agent-a (normal), agent-b (8 KiB exclusive quota)
    vol_fork_branch(&vol, "v1", "agent-a", BranchForkOpts::default()).unwrap();
    vol_fork_branch(
        &vol,
        "v1",
        "agent-b",
        BranchForkOpts {
            quota: QuotaPolicy {
                max_exclusive_bytes: Some(8192),
                max_inodes: None,
            },
            ..Default::default()
        },
    )
    .unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    // Brief settle for FUSE_INIT handshake
    std::thread::sleep(Duration::from_millis(80));

    let test_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. Live unified layout visibility: /main, /branches/agent-a, /snapshots/v1, /.rafs/status.json
        let status_txt = fs::read_to_string(mnt.join(".rafs/status.json")).unwrap();
        assert!(status_txt.contains("agent-a"));
        assert!(status_txt.contains("\"v1\""));

        // 2. Concurrent POSIX writes via OS syscalls on agent-a do NOT affect agent-b, main, or snapshots/v1
        let a_dir = mnt.join("branches/agent-a");
        let b_dir = mnt.join("branches/agent-b");
        let snap_dir = mnt.join("snapshots/v1");
        let main_dir = mnt.join("main");

        fs::create_dir(a_dir.join("work")).unwrap();
        fs::write(a_dir.join("work/plan.txt"), b"agent-a-draft").unwrap();
        fs::rename(a_dir.join("work/plan.txt"), a_dir.join("work/final.txt")).unwrap();
        assert_eq!(fs::read(a_dir.join("work/final.txt")).unwrap(), b"agent-a-draft");
        assert!(!b_dir.join("work/final.txt").exists());
        assert!(!main_dir.join("work/final.txt").exists());

        // 3. Read-only snapshot refuses OS writes with EROFS
        let snap_err = fs::write(snap_dir.join("hack.txt"), b"no").unwrap_err();
        assert_eq!(snap_err.raw_os_error(), Some(libc::EROFS));

        // 4. Guardrail /eval/bench.py readable, write & unlink denied with EROFS via real OS syscalls
        assert_eq!(fs::read(a_dir.join("eval/bench.py")).unwrap(), b"SCORE=100\n");
        let g_err = fs::write(a_dir.join("eval/bench.py"), b"CHEAT").unwrap_err();
        assert_eq!(g_err.raw_os_error(), Some(libc::EROFS));
        let u_err = fs::remove_file(a_dir.join("eval/bench.py")).unwrap_err();
        assert_eq!(u_err.raw_os_error(), Some(libc::EROFS));

        // 5. Branch exclusive quota on agent-b blocks >8 KiB write with EDQUOT via real OS write(2)
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .open(b_dir.join("too_big.bin"))
            .unwrap();
        let q_err = f.write_all(&vec![b'X'; 12288]).unwrap_err();
        assert_eq!(q_err.raw_os_error(), Some(libc::EDQUOT));
        drop(f);

        // 6. Real Linux copy_file_range(2) syscall triggers O(1) COW reflink (0 new extents allocated!)
        let extents_before_cfr = vol.read().store.extents.len();
        let src_f = fs::File::open(a_dir.join("shared.bin")).unwrap();
        let dst_f = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(a_dir.join("shared_reflink.bin"))
            .unwrap();
        let mut off_in: libc::loff_t = 0;
        let mut off_out: libc::loff_t = 0;
        let copied = unsafe {
            libc::copy_file_range(
                src_f.as_raw_fd(),
                &mut off_in,
                dst_f.as_raw_fd(),
                &mut off_out,
                16384,
                0,
            )
        };
        assert_eq!(copied, 16384);
        assert_eq!(vol.read().store.extents.len(), extents_before_cfr);
        assert_eq!(fs::read(a_dir.join("shared_reflink.bin")).unwrap(), vec![b'M'; 16384]);

        // 7. Symlink & truncate via real OS syscalls
        std::os::unix::fs::symlink("/work/final.txt", a_dir.join("latest")).unwrap();
        assert_eq!(fs::read_link(a_dir.join("latest")).unwrap().to_str().unwrap(), "/work/final.txt");
        dst_f.set_len(4096).unwrap();
        assert_eq!(fs::metadata(a_dir.join("shared_reflink.bin")).unwrap().len(), 4096);
        dst_f.sync_all().unwrap();
    }));

    stop_fuse_mount(running).unwrap();
    test_result.unwrap();

    // 8. Reopen persisted image and confirm FUSE mutations survived unmount cleanly!
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);
    let (vol2, _) = open_volume_handle(&img).unwrap();
    assert_eq!(vol_read_file(&vol2, "agent-a", "/work/final.txt").unwrap(), b"agent-a-draft");
    assert_eq!(vol_read_file(&vol2, "agent-a", "/shared_reflink.bin").unwrap().len(), 4096);
    assert_eq!(vol_read_file(&vol2, "main", "/shared.bin").unwrap().len(), 16384);
}

#[test]
fn live_linux_fuse_bug01_and_bug10_posix_regressions() {
    use std::ffi::CString;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let dir = tempdir().unwrap();
    let img = dir.path().join("fuse_posix_reg.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/eval/bench.py", 0, b"SCORE=100\n", true, None).unwrap();
    vol_write_file(&vol, "main", "/a.txt", 0, b"alpha", true, None).unwrap();
    vol_write_file(&vol, "main", "/b.txt", 0, b"beta", true, None).unwrap();
    vol_write_file(&vol, "main", "/log.txt", 0, b"line1\n", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "ro-eval".into(),
                scope: GuardScope::Volume,
                pattern: "/eval/**".into(),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(Duration::from_millis(80));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let m = mnt.join("main");

        // 1. open(O_WRONLY) on guardrailed file MUST fail immediately at open(2) with EROFS!
        let open_err = OpenOptions::new().write(true).open(m.join("eval/bench.py")).unwrap_err();
        assert_eq!(open_err.raw_os_error(), Some(libc::EROFS));

        // 2. O_APPEND appends to end even after seek(0)
        {
            let mut af = OpenOptions::new().append(true).open(m.join("log.txt")).unwrap();
            af.seek(SeekFrom::Start(0)).unwrap();
            af.write_all(b"line2\n").unwrap();
        }
        assert_eq!(fs::read(m.join("log.txt")).unwrap(), b"line1\nline2\n");

        // 3. O_CREAT without O_EXCL opens existing file; O_CREAT | O_EXCL returns EEXIST
        let _ok = OpenOptions::new().create(true).write(true).open(m.join("a.txt")).unwrap();
        let excl_err = OpenOptions::new().create_new(true).write(true).open(m.join("a.txt")).unwrap_err();
        assert_eq!(excl_err.raw_os_error(), Some(libc::EEXIST));

        // 4. renameat2 RENAME_NOREPLACE -> EEXIST, RENAME_EXCHANGE -> swaps contents atomically
        let c_a = CString::new(m.join("a.txt").as_os_str().as_bytes()).unwrap();
        let c_b = CString::new(m.join("b.txt").as_os_str().as_bytes()).unwrap();
        let rc_nr = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_a.as_ptr(),
                libc::AT_FDCWD,
                c_b.as_ptr(),
                1u32, // RENAME_NOREPLACE
            )
        };
        assert_eq!(rc_nr, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));

        let rc_ex = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_a.as_ptr(),
                libc::AT_FDCWD,
                c_b.as_ptr(),
                2u32, // RENAME_EXCHANGE
            )
        };
        assert_eq!(rc_ex, 0, "RENAME_EXCHANGE failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(fs::read(m.join("a.txt")).unwrap(), b"beta");
        assert_eq!(fs::read(m.join("b.txt")).unwrap(), b"alpha");

        // 5. POSIX open -> unlink -> write/read on detached fd + fresh file at same path without aliasing
        {
            fs::write(m.join("ephemeral.txt"), b"old-").unwrap();
            let mut df = OpenOptions::new().read(true).write(true).open(m.join("ephemeral.txt")).unwrap();
            fs::remove_file(m.join("ephemeral.txt")).unwrap();
            assert!(!m.join("ephemeral.txt").exists());
            df.seek(SeekFrom::End(0)).unwrap();
            df.write_all(b"detached").unwrap();
            df.seek(SeekFrom::Start(0)).unwrap();
            let mut buf = Vec::new();
            df.read_to_end(&mut buf).unwrap();
            assert_eq!(buf, b"old-detached");
            // Recreate fresh file at same path — must not alias detached fd!
            fs::write(m.join("ephemeral.txt"), b"brand-new").unwrap();
            assert_eq!(fs::read(m.join("ephemeral.txt")).unwrap(), b"brand-new");
            df.seek(SeekFrom::Start(0)).unwrap();
            buf.clear();
            df.read_to_end(&mut buf).unwrap();
            assert_eq!(buf, b"old-detached");
        }

        // 6. setattr utimensat persists mtime cleanly
        let c_log = CString::new(m.join("log.txt").as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec { tv_sec: 1_700_000_123, tv_nsec: 0 },
            libc::timespec { tv_sec: 1_700_000_123, tv_nsec: 0 },
        ];
        let rc_ut = unsafe { libc::utimensat(libc::AT_FDCWD, c_log.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc_ut, 0, "utimensat failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(fs::metadata(m.join("log.txt")).unwrap().mtime(), 1_700_000_123);
    }));

    stop_fuse_mount(running).unwrap();
    // 7. BUG-10: Idempotent second unmount returns Ok(()) with zero error/stderr
    rafs_fuse::unmount_fuse(&mnt).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r3_self_rename_and_xattr_flags_regressions() {
    use std::ffi::CString;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;

    let dir = tempdir().unwrap();
    let img = dir.path().join("r3_fuse.rafs");
    let mnt = dir.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/self.txt", 0, b"init-", true, None).unwrap();

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(Duration::from_millis(80));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let p = mnt.join("main/self.txt");

        // R3-BUG-02: self-rename rename(p, p) MUST NOT detach open fd or lose subsequent writes!
        let mut f = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        fs::rename(&p, &p).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"still-attached").unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"init-still-attached");
        drop(f);
        assert_eq!(fs::read(&p).unwrap(), b"init-still-attached");

        // R3-BUG-05: setxattr XATTR_CREATE -> EEXIST on duplicate; XATTR_REPLACE -> ENODATA on missing
        let cp = CString::new(p.as_os_str().as_bytes()).unwrap();
        let ck = CString::new("user.rafs.tag.tier").unwrap();
        let v1 = b"gold";
        let v2 = b"platinum";

        // XATTR_REPLACE on non-existent key MUST fail with ENODATA
        let rc = unsafe { libc::setxattr(cp.as_ptr(), ck.as_ptr(), v1.as_ptr() as *const _, v1.len(), libc::XATTR_REPLACE) };
        assert_eq!(rc, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

        // XATTR_CREATE on non-existent key succeeds
        let rc = unsafe { libc::setxattr(cp.as_ptr(), ck.as_ptr(), v1.as_ptr() as *const _, v1.len(), libc::XATTR_CREATE) };
        assert_eq!(rc, 0, "XATTR_CREATE failed: {:?}", std::io::Error::last_os_error());

        // Second XATTR_CREATE on existing key MUST fail with EEXIST
        let rc = unsafe { libc::setxattr(cp.as_ptr(), ck.as_ptr(), v2.as_ptr() as *const _, v2.len(), libc::XATTR_CREATE) };
        assert_eq!(rc, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));

        // XATTR_REPLACE on existing key succeeds and updates value
        let rc = unsafe { libc::setxattr(cp.as_ptr(), ck.as_ptr(), v2.as_ptr() as *const _, v2.len(), libc::XATTR_REPLACE) };
        assert_eq!(rc, 0);
        let mut got = [0u8; 32];
        let n = unsafe { libc::getxattr(cp.as_ptr(), ck.as_ptr(), got.as_mut_ptr() as *mut _, got.len()) };
        assert_eq!(n as usize, v2.len());
        assert_eq!(&got[..n as usize], v2);
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r4_detached_multifd_zero_write_cfr_and_ocreat_ro_regressions() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;

    let dir = tempdir().unwrap();
    let img = dir.path().join("r4_live_fuse.rafs");
    let mnt = dir.path().join("mnt_r4");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_write_file(&vol, "main", "/shared.dat", 0, b"head-", true, None).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/eval/key.txt", 0, b"readonly-ok", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "guard-eval-r4".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(Duration::from_millis(80));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. R4-BUG-03: Two open fds on unlinked file share the SAME detached buffer!
        let sp = mnt.join("main/shared.dat");
        let f1 = OpenOptions::new().read(true).write(true).open(&sp).unwrap();
        let f2 = OpenOptions::new().read(true).open(&sp).unwrap();
        fs::remove_file(&sp).unwrap();
        f1.write_all_at(b"tail!", 5).unwrap();
        let mut got = [0u8; 10];
        f2.read_exact_at(&mut got, 0).unwrap();
        assert_eq!(&got, b"head-tail!", "two fds on unlinked file must share detached data");

        // 2. R4-BUG-02: 0-byte pwrite at large offset must NOT extend file size
        let zp = mnt.join("main/zero_test.bin");
        let zf = OpenOptions::new().create(true).read(true).write(true).open(&zp).unwrap();
        zf.write_all_at(b"1234", 0).unwrap();
        let n = zf.write_at(b"", 50_000).unwrap();
        assert_eq!(n, 0);
        assert_eq!(fs::metadata(&zp).unwrap().len(), 4);

        // 3. R4-BUG-02: copy_file_range with non-zero flags MUST fail with EINVAL
        let dp = mnt.join("main/cfr_dst.bin");
        let df = OpenOptions::new().create(true).read(true).write(true).open(&dp).unwrap();
        let mut off_in: libc::loff_t = 0;
        let mut off_out: libc::loff_t = 0;
        let rc = unsafe {
            libc::copy_file_range(zf.as_raw_fd(), &mut off_in, df.as_raw_fd(), &mut off_out, 4, 1)
        };
        assert_eq!(rc, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));

        // 4. R4-BUG-03: open(guarded_existing_file, O_CREAT | O_RDONLY) MUST succeed!
        let gp = CString::new(mnt.join("main/eval/key.txt").as_os_str().as_bytes()).unwrap();
        let gfd = unsafe { libc::open(gp.as_ptr(), libc::O_CREAT | libc::O_RDONLY, 0o644) };
        assert!(gfd >= 0, "O_CREAT|O_RDONLY on existing guarded file failed: {:?}", std::io::Error::last_os_error());
        let mut kbuf = [0u8; 16];
        let kn = unsafe { libc::read(gfd, kbuf.as_mut_ptr() as *mut _, kbuf.len()) };
        unsafe { libc::close(gfd) };
        assert_eq!(&kbuf[..kn as usize], b"readonly-ok");
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r5_readdir_parent_ino_detached_setattr_cfr_and_mknod_regressions() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::os::unix::io::AsRawFd;

    let tmp = tempdir().unwrap();
    let img = tmp.path().join("live_r5.rafs");
    let mnt = tmp.path().join("mnt_r5");
    fs::create_dir_all(&mnt).unwrap();

    let vol = create_volume_handle(&img, None, false).unwrap();
    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. R5-BUG-03: nested dir '..' reports real parent inode (not hardcoded INO_ROOT=1)
        let dir_ab = mnt.join("main/a/b");
        let dir_abc = mnt.join("main/a/b/c");
        fs::create_dir_all(&dir_abc).unwrap();
        let ino_root = fs::metadata(&mnt).unwrap().ino();
        let ino_ab = fs::metadata(&dir_ab).unwrap().ino();
        let c_abc = CString::new(dir_abc.as_os_str().as_bytes()).unwrap();
        let dirp = unsafe { libc::opendir(c_abc.as_ptr()) };
        assert!(!dirp.is_null());
        let mut dotdot_ino = 0u64;
        loop {
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() { break; }
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            if name.to_bytes() == b".." {
                dotdot_ino = unsafe { (*ent).d_ino };
                break;
            }
        }
        unsafe { libc::closedir(dirp) };
        assert_eq!(dotdot_ino, ino_ab, "R5-BUG-03: '..' must match parent dir /a/b inode, not root {ino_root}");
        assert_ne!(dotdot_ino, ino_root);

        // 2. R5-BUG-04: open -> unlink -> copy_file_range works across detached src & detached dst
        let sp = mnt.join("main/cfr_u_src.bin");
        let dp = mnt.join("main/cfr_u_dst.bin");
        let sf = OpenOptions::new().create(true).read(true).write(true).open(&sp).unwrap();
        sf.write_all_at(b"DETACHED-CFR-PAYLOAD", 0).unwrap();
        fs::remove_file(&sp).unwrap();
        // Recreate unrelated file at old path to ensure detached fd is isolated!
        fs::write(&sp, b"UNRELATED-NEW-SOURCE").unwrap();

        let df = OpenOptions::new().create(true).read(true).write(true).open(&dp).unwrap();
        fs::remove_file(&dp).unwrap();
        let mut off_in: libc::loff_t = 0;
        let mut off_out: libc::loff_t = 0;
        let copied = unsafe {
            libc::copy_file_range(sf.as_raw_fd(), &mut off_in, df.as_raw_fd(), &mut off_out, 20, 0)
        };
        assert_eq!(copied, 20, "detached->detached copy_file_range failed: {:?}", std::io::Error::last_os_error());
        let mut out_buf = vec![0u8; 20];
        df.read_exact_at(&mut out_buf, 0).unwrap();
        assert_eq!(&out_buf, b"DETACHED-CFR-PAYLOAD");

        // 3. R5-BUG-05: fchmod on detached fd succeeds and does NOT mutate recreated path!
        let ap = mnt.join("main/det_attr.bin");
        let af = OpenOptions::new().create(true).read(true).write(true).open(&ap).unwrap();
        af.write_all_at(b"old", 0).unwrap();
        fs::remove_file(&ap).unwrap();
        fs::write(&ap, b"fresh-recreated").unwrap();
        let rc_ch = unsafe { libc::fchmod(af.as_raw_fd(), 0o600) };
        assert_eq!(rc_ch, 0, "fchmod on detached fd failed: {:?}", std::io::Error::last_os_error());
        let st_det = af.metadata().unwrap();
        assert_eq!(st_det.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&ap).unwrap().mode() & 0o777, 0o644);

        // 3b. R5 17-1: FOPEN_CACHE_DIR + paginated readdir must reflect create/rename/unlink immediately
        let cache_dir = mnt.join("main/cache_dir_test");
        fs::create_dir(&cache_dir).unwrap();
        let list_sorted = |d: &std::path::Path| -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert!(list_sorted(&cache_dir).is_empty());
        fs::write(cache_dir.join("a.txt"), b"x").unwrap();
        assert_eq!(list_sorted(&cache_dir), vec!["a.txt".to_string()]);
        fs::rename(cache_dir.join("a.txt"), cache_dir.join("b.txt")).unwrap();
        assert_eq!(list_sorted(&cache_dir), vec!["b.txt".to_string()]);
        fs::remove_file(cache_dir.join("b.txt")).unwrap();
        assert!(list_sorted(&cache_dir).is_empty());

        // 4. R5-BUG-08: mkfifo MUST fail with EOPNOTSUPP instead of silently creating a regular file!
        let fifo_p = CString::new(mnt.join("main/bad.fifo").as_os_str().as_bytes()).unwrap();
        let rc_fifo = unsafe { libc::mkfifo(fifo_p.as_ptr(), 0o644) };
        assert_eq!(rc_fifo, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EOPNOTSUPP));
        assert!(!mnt.join("main/bad.fifo").exists());
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r6_removexattr_enodata_detached_stat_and_hardlink_rename_noop() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r6_fuse.rafs");
    let mnt = dir.path().join("mnt");
    let vol = create_volume_handle(&img, None, true).unwrap();
    fs::create_dir_all(&mnt).unwrap();
    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        use std::ffi::CString;
        use std::fs::{self, OpenOptions};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};

        // 1. R6-BUG-05: removexattr on existing file with missing key MUST return ENODATA (not ENOENT)
        let xp = mnt.join("main/xattr_test.txt");
        fs::write(&xp, b"x").unwrap();
        let c_xp = CString::new(xp.as_os_str().as_bytes()).unwrap();
        let c_k = CString::new("user.does_not_exist").unwrap();
        let rc = unsafe { libc::removexattr(c_xp.as_ptr(), c_k.as_ptr()) };
        assert_eq!(rc, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

        // 2. R6-BUG-06: unlinking open file preserves real mode & mtime on fstat(fd)!
        let dp = mnt.join("main/preserve_attr.bin");
        fs::write(&dp, b"keep-my-attrs").unwrap();
        fs::set_permissions(&dp, fs::Permissions::from_mode(0o750)).unwrap();
        let c_dp = CString::new(dp.as_os_str().as_bytes()).unwrap();
        let ts = [
            libc::timespec { tv_sec: 1_700_001_234, tv_nsec: 0 },
            libc::timespec { tv_sec: 1_700_001_234, tv_nsec: 0 },
        ];
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c_dp.as_ptr(), ts.as_ptr(), 0) }, 0);
        let df = OpenOptions::new().read(true).write(true).open(&dp).unwrap();
        fs::remove_file(&dp).unwrap();
        let st = df.metadata().unwrap();
        assert_eq!(st.mode() & 0o777, 0o750);
        assert_eq!(st.mtime(), 1_700_001_234);
        let mut buf = vec![0u8; 13];
        df.read_exact_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"keep-my-attrs");

        // 3. R6-BUG-07 + R6-BUG-01: rename(hl_a, hl_b) on same inode is POSIX no-op & preserves open fd!
        let hla = mnt.join("main/hl_a.txt");
        let hlb = mnt.join("main/hl_b.txt");
        fs::write(&hla, b"hardlink-payload").unwrap();
        fs::hard_link(&hla, &hlb).unwrap();
        let fb = OpenOptions::new().read(true).write(true).open(&hlb).unwrap();
        fs::rename(&hla, &hlb).unwrap();
        assert!(hla.exists() && hlb.exists());
        assert_eq!(fs::metadata(&hla).unwrap().nlink(), 2);
        assert_eq!(fs::metadata(&hlb).unwrap().nlink(), 2);
        fb.write_all_at(b"UPDATED!", 0).unwrap();
        let mut chk = vec![0u8; 16];
        fb.read_exact_at(&mut chk, 0).unwrap();
        assert_eq!(&chk, b"UPDATED!-payload");
        // Directly proves fb stayed attached to volume (NOT detached into memory) and hla survived intact!
        assert_eq!(vol_read_file(&vol, "main", "/hl_b.txt").unwrap(), b"UPDATED!-payload");
        assert_eq!(vol_read_file(&vol, "main", "/hl_a.txt").unwrap(), b"UPDATED!-payload");
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r7_access_fallocate_hardlink_coherence_and_open_trunc_guardrail() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_fuse.rafs");
    let mnt = dir.path().join("mnt");
    let vol = create_volume_handle(&img, None, true).unwrap();
    vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/eval/guard.txt", 0, b"PROTECTED", true, None).unwrap();
    vol_write_file(&vol, "main", "/run.sh", 0, b"#!/bin/sh\n", true, None).unwrap();
    rafs_engine::vol_chmod(&vol, "main", "/run.sh", 0o755, None).unwrap();
    vol_write_file(&vol, "main", "/plain.txt", 0, b"hello", true, None).unwrap();
    vol_snapshot(&vol, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "ro-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    fs::create_dir_all(&mnt).unwrap();
    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(Duration::from_millis(60));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let cpath = |p: &std::path::Path| CString::new(p.as_os_str().as_bytes()).unwrap();

        // 1. R7-BUG-05: access(W_OK) denies snapshots & guardrails with EROFS; access(X_OK) respects mode bits
        let snap_f = mnt.join("snapshots/s1/plain.txt");
        assert_eq!(unsafe { libc::access(cpath(&snap_f).as_ptr(), libc::W_OK) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));

        let guard_f = mnt.join("main/eval/guard.txt");
        assert_eq!(unsafe { libc::access(cpath(&guard_f).as_ptr(), libc::W_OK) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));

        let plain_f = mnt.join("main/plain.txt");
        assert_eq!(unsafe { libc::access(cpath(&plain_f).as_ptr(), libc::W_OK) }, 0);
        assert_eq!(unsafe { libc::access(cpath(&plain_f).as_ptr(), libc::X_OK) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));

        let run_f = mnt.join("main/run.sh");
        assert_eq!(unsafe { libc::access(cpath(&run_f).as_ptr(), libc::X_OK) }, 0);

        // 2. R7-BUG-06: O_RDONLY | O_TRUNC on guardrailed/snapshot file is denied with EROFS
        let fd_g = unsafe { libc::open(cpath(&guard_f).as_ptr(), libc::O_RDONLY | libc::O_TRUNC) };
        assert_eq!(fd_g, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
        assert_eq!(fs::read(&guard_f).unwrap(), b"PROTECTED");

        // 3. R7-BUG-01 + R7-BUG-06: Live FUSE hardlink write/chmod/rename-overwrite immediate visibility (TTL=0)
        let hla = mnt.join("main/hl1.txt");
        let hlb = mnt.join("main/hl2.txt");
        fs::write(&hla, b"v1").unwrap();
        fs::hard_link(&hla, &hlb).unwrap();
        assert_eq!(fs::metadata(&hlb).unwrap().nlink(), 2);
        fs::write(&hla, b"UPDATED_OVER_FUSE").unwrap();
        assert_eq!(fs::read(&hlb).unwrap(), b"UPDATED_OVER_FUSE");
        assert_eq!(fs::metadata(&hlb).unwrap().len(), 17);
        fs::set_permissions(&hla, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::metadata(&hlb).unwrap().mode() & 0o777, 0o600);
        let repl = mnt.join("main/repl.txt");
        fs::write(&repl, b"replace").unwrap();
        fs::rename(&repl, &hla).unwrap();
        assert_eq!(fs::metadata(&hlb).unwrap().nlink(), 1);

        // 4. R7-BUG-07: fallocate mode=0 extends zero-filled file; KEEP_SIZE preserves size; unsupported -> EOPNOTSUPP
        let fa = mnt.join("main/falloc.bin");
        let f = OpenOptions::new().create(true).read(true).write(true).open(&fa).unwrap();
        assert_eq!(unsafe { libc::fallocate(f.as_raw_fd(), 0, 0, 8192) }, 0);
        assert_eq!(f.metadata().unwrap().len(), 8192);
        assert_eq!(unsafe { libc::fallocate(f.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 0, 16384) }, 0);
        assert_eq!(f.metadata().unwrap().len(), 8192);
        assert_eq!(unsafe { libc::fallocate(f.as_raw_fd(), libc::FALLOC_FL_COLLAPSE_RANGE, 0, 4096) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EOPNOTSUPP));
        assert_eq!(fs::read(&fa).unwrap(), vec![0u8; 8192]);
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
}

#[test]
fn live_linux_fuse_r7_fast_fuse_writeback_o_append_detached_and_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r7_wb.rafs");
    let mnt = dir.path().join("mnt");
    let vol = create_volume_handle(&img, None, true).unwrap();
    rafs_engine::set_durable_writes(&vol, false);
    vol_mkdir(&vol, "main", "/eval", 0o755, false, None).unwrap();
    vol_write_file(&vol, "main", "/eval/locked.txt", 0, b"LOCKED", true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "wb-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    fs::create_dir_all(&mnt).unwrap();
    let running = start_fuse_mount_background(vol.clone(), &mnt, MountMode::MultiBranch).unwrap();
    std::thread::sleep(Duration::from_millis(60));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. Streaming small writes + multi-open O_APPEND under FUSE_WRITEBACK_CACHE (R7-BUG-08)
        let logp = mnt.join("main/stream.log");
        {
            let mut f = OpenOptions::new().create(true).append(true).open(&logp).unwrap();
            for i in 0..100u32 {
                writeln!(f, "line-{i:03}").unwrap();
            }
        }
        {
            let mut f = OpenOptions::new().append(true).open(&logp).unwrap();
            writeln!(f, "tail-end").unwrap();
        }
        let body = fs::read_to_string(&logp).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 101);
        assert_eq!(lines[0], "line-000");
        assert_eq!(lines[99], "line-099");
        assert_eq!(lines[100], "tail-end");

        // 2. Guardrail & snapshot remain strictly EROFS even under --fast-fuse writeback
        let g_err = fs::write(mnt.join("main/eval/locked.txt"), b"BAD").unwrap_err();
        assert_eq!(g_err.raw_os_error(), Some(libc::EROFS));
        let s_err = fs::write(mnt.join("snapshots/base/eval/locked.txt"), b"BAD").unwrap_err();
        assert_eq!(s_err.raw_os_error(), Some(libc::EROFS));
        assert_eq!(fs::read(mnt.join("snapshots/base/eval/locked.txt")).unwrap(), b"LOCKED");

        // 3. Detached open-unlink-write-read under writeback
        let detp = mnt.join("main/det_wb.bin");
        let mut df = OpenOptions::new().create(true).read(true).write(true).open(&detp).unwrap();
        df.write_all(b"part1-").unwrap();
        fs::remove_file(&detp).unwrap();
        df.write_all(b"part2").unwrap();
        use std::io::{Read, Seek, SeekFrom};
        df.seek(SeekFrom::Start(0)).unwrap();
        let mut got = Vec::new();
        df.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"part1-part2");
    }));

    stop_fuse_mount(running).unwrap();
    res.unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);
    assert!(rafs_engine::run_fsck_image(&img).unwrap().ok);
}
