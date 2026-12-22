use crate::abi::{FuseAttr, FuseDirentHeader, FuseEntryOut};
use rafs_engine::{FileKind, StatInfo};
use std::mem::{size_of, zeroed};

pub fn struct_to_bytes<T: Copy>(val: &T) -> Vec<u8> {
    let ptr = (val as *const T) as *const u8;
    unsafe { std::slice::from_raw_parts(ptr, size_of::<T>()).to_vec() }
}

pub fn read_struct<T: Copy>(buf: &[u8]) -> Option<T> {
    if buf.len() < size_of::<T>() {
        return None;
    }
    let mut out: T = unsafe { zeroed() };
    unsafe {
        std::ptr::copy_nonoverlapping(buf.as_ptr(), (&mut out as *mut T) as *mut u8, size_of::<T>());
    }
    Some(out)
}

pub fn parse_cstr(buf: &[u8]) -> Option<(&str, &[u8])> {
    let nul = buf.iter().position(|&b| b == 0)?;
    let s = std::str::from_utf8(&buf[..nul]).ok()?;
    Some((s, &buf[nul + 1..]))
}

pub fn make_dir_attr(ino: u64, nlink: u32, mode: u32) -> FuseAttr {
    FuseAttr {
        ino,
        size: 4096,
        blocks: 8,
        atime: 0,
        mtime: 0,
        ctime: 0,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: libc::S_IFDIR | (mode & 0o7777),
        nlink,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 131_072,
        flags: 0,
    }
}

pub fn make_file_attr_raw(ino: u64, size: u64, mode: u32) -> FuseAttr {
    FuseAttr {
        ino,
        size,
        blocks: (size + 511) / 512,
        atime: 0,
        mtime: 0,
        ctime: 0,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: libc::S_IFREG | (mode & 0o7777),
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 131_072,
        flags: 0,
    }
}

pub fn stat_to_fuse_attr(ino: u64, st: &StatInfo, read_only: bool) -> FuseAttr {
    let ftype = match st.kind {
        FileKind::Dir => libc::S_IFDIR,
        FileKind::File => libc::S_IFREG,
        FileKind::Symlink => libc::S_IFLNK,
    };
    let perm = if read_only { st.mode & !0o222 } else { st.mode };
    let sec = st.mtime_ms / 1000;
    let nsec = ((st.mtime_ms % 1000) * 1_000_000) as u32;
    let csec = st.ctime_ms / 1000;
    let cnsec = ((st.ctime_ms % 1000) * 1_000_000) as u32;
    FuseAttr {
        ino,
        size: st.size,
        blocks: (st.size + 511) / 512,
        atime: sec,
        mtime: sec,
        ctime: csec,
        atimensec: nsec,
        mtimensec: nsec,
        ctimensec: cnsec,
        mode: ftype | (perm & 0o7777),
        nlink: st.nlink.max(1),
        uid: st.uid,
        gid: st.gid,
        rdev: 0,
        blksize: 131_072,
        flags: 0,
    }
}

pub fn dirent_type(kind: FileKind) -> u32 {
    match kind {
        FileKind::Dir => libc::DT_DIR as u32,
        FileKind::File => libc::DT_REG as u32,
        FileKind::Symlink => libc::DT_LNK as u32,
    }
}

pub fn append_dirent(buf: &mut Vec<u8>, max_len: usize, ino: u64, off: u64, typ: u32, name: &str) -> bool {
    let hdr_sz = size_of::<FuseDirentHeader>();
    let rec_len = (hdr_sz + name.len() + 7) & !7;
    if buf.len() + rec_len > max_len {
        return false;
    }
    let hdr = FuseDirentHeader {
        ino,
        off,
        namelen: name.len() as u32,
        typ,
    };
    let hdr_bytes = unsafe { std::slice::from_raw_parts((&hdr as *const FuseDirentHeader) as *const u8, hdr_sz) };
    buf.extend_from_slice(hdr_bytes);
    buf.extend_from_slice(name.as_bytes());
    let pad = rec_len - (hdr_sz + name.len());
    buf.resize(buf.len() + pad, 0);
    true
}

pub fn append_direntplus(
    buf: &mut Vec<u8>,
    max_len: usize,
    entry: &FuseEntryOut,
    ino: u64,
    off: u64,
    typ: u32,
    name: &str,
) -> bool {
    let ent_sz = size_of::<FuseEntryOut>();
    let hdr_sz = size_of::<FuseDirentHeader>();
    let rec_len = (ent_sz + hdr_sz + name.len() + 7) & !7;
    if buf.len() + rec_len > max_len {
        return false;
    }
    let ent_bytes = unsafe { std::slice::from_raw_parts((entry as *const FuseEntryOut) as *const u8, ent_sz) };
    let hdr = FuseDirentHeader { ino, off, namelen: name.len() as u32, typ };
    let hdr_bytes = unsafe { std::slice::from_raw_parts((&hdr as *const FuseDirentHeader) as *const u8, hdr_sz) };
    buf.extend_from_slice(ent_bytes);
    buf.extend_from_slice(hdr_bytes);
    buf.extend_from_slice(name.as_bytes());
    let pad = rec_len - (ent_sz + hdr_sz + name.len());
    buf.resize(buf.len() + pad, 0);
    true
}
