use rafs_core::{RafsError, RafsResult};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::Path;
use std::process::Stdio;

pub fn is_mountpoint_active(mountpoint: &Path) -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return true;
    };
    let canon = std::fs::canonicalize(mountpoint).unwrap_or_else(|_| mountpoint.to_path_buf());
    let target_raw = mountpoint.to_string_lossy();
    let target_canon = canon.to_string_lossy();
    for line in mounts.lines() {
        let mut cols = line.split_whitespace();
        let _src = cols.next();
        let Some(mp) = cols.next() else {
            continue;
        };
        let unescaped = mp.replace("\\040", " ");
        if unescaped == target_raw || unescaped == target_canon {
            return true;
        }
    }
    false
}

pub fn mount_fuse_dev(mountpoint: &Path) -> RafsResult<OwnedFd> {
    std::fs::create_dir_all(mountpoint)?;
    let dev_path = CString::new("/dev/fuse").unwrap();
    let raw_fd = unsafe { libc::open(dev_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if raw_fd < 0 {
        return Err(RafsError::Io(format!(
            "failed to open /dev/fuse: {}",
            std::io::Error::last_os_error()
        )));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let source = CString::new("rafs").unwrap();
    let target = CString::new(mountpoint.as_os_str().as_bytes())
        .map_err(|_| RafsError::InvalidArgument("mountpoint contains NUL".into()))?;
    let fstype = CString::new("fuse.rafs").unwrap();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let opts_str = format!(
        "fd={raw_fd},rootmode=40000,user_id={uid},group_id={gid}"
    );
    let opts = CString::new(opts_str).unwrap();

    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            0,
            opts.as_ptr() as *const libc::c_void,
        )
    };
    if rc != 0 {
        return Err(RafsError::Io(format!(
            "mount(fuse.rafs, {}) failed: {}",
            mountpoint.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(owned)
}

pub fn unmount_fuse(mountpoint: &Path) -> RafsResult<()> {
    if !is_mountpoint_active(mountpoint) {
        return Ok(());
    }
    let target = CString::new(mountpoint.as_os_str().as_bytes())
        .map_err(|_| RafsError::InvalidArgument("mountpoint contains NUL".into()))?;
    let rc = unsafe { libc::umount2(target.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let rc_lazy = unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
    if rc_lazy == 0 {
        return Ok(());
    }
    if !is_mountpoint_active(mountpoint) {
        return Ok(());
    }
    let status = std::process::Command::new("fusermount3")
        .args(["-u", "-z"])
        .arg(mountpoint)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        _ if !is_mountpoint_active(mountpoint) => Ok(()),
        _ => Err(RafsError::Io(format!(
            "failed to unmount {}",
            mountpoint.display()
        ))),
    }
}
