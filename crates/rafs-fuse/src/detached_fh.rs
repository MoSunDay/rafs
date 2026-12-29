use crate::inode_map::{fh_shard, DetachedAttr, DetachedState, InodeTable, NodeTarget, OpenFileEntry};
use parking_lot::RwLock;
use rafs_core::{now_ms, BLOCK_SIZE};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub fn has_open_fh_for_path(table: &InodeTable, ref_name: &str, path: &str) -> bool {
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return false;
    }
    let prefix = format!("{path}/");
    for shard in &table.open_fhs {
        let fhs = shard.read();
        for entry in fhs.values() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath {
                ref_name: r,
                is_snapshot: false,
                path: p,
            } = &entry.target
            {
                if r == ref_name && (p == path || p.starts_with(&prefix)) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn attach_detached_to_open_fhs(
    table: &InodeTable,
    ref_name: &str,
    path: &str,
    detached: Option<DetachedState>,
) {
    if table.open_fh_count.load(Ordering::SeqCst) == 0 {
        return;
    }
    let prefix = format!("{path}/");
    let shared_buf = detached.map(|d| Arc::new(RwLock::new(d)));
    let mut fallback_buf: Option<Arc<RwLock<DetachedState>>> = None;
    for shard in &table.open_fhs {
        let mut fhs = shard.write();
        for entry in fhs.values_mut() {
            if entry.detached_data.is_some() {
                continue;
            }
            if let NodeTarget::RefPath {
                ref_name: r,
                is_snapshot: false,
                path: p,
            } = &entry.target
            {
                if r == ref_name && (p == path || p.starts_with(&prefix)) {
                    let buf_arc = match &shared_buf {
                        Some(b) => Arc::clone(b),
                        None => Arc::clone(fallback_buf.get_or_insert_with(|| {
                            Arc::new(RwLock::new(DetachedState {
                                blocks: BTreeMap::new(),
                                size: 0,
                                mode: 0o644,
                                uid: 0,
                                gid: 0,
                                mtime_ms: 0,
                                xattrs: BTreeMap::new(),
                            }))
                        })),
                    };
                    entry.detached_data = Some(buf_arc);
                }
            }
        }
    }
}

fn find_detached_node_arc(table: &InodeTable, nodeid: u64) -> Option<Arc<RwLock<DetachedState>>> {
    for shard in &table.open_fhs {
        if let Some(st) = shard
            .read()
            .values()
            .find(|e| e.nodeid == nodeid && e.detached_data.is_some())
            .and_then(|e| e.detached_data.as_ref().map(Arc::clone))
        {
            return Some(st);
        }
    }
    None
}

pub fn is_detached_fh(table: &InodeTable, fh: u64) -> bool {
    table.open_fhs[fh_shard(fh)]
        .read()
        .get(&fh)
        .map(|e| e.detached_data.is_some())
        .unwrap_or(false)
}

pub fn detached_fh_len(table: &InodeTable, fh: u64) -> Option<u64> {
    let st_arc = {
        let g = table.open_fhs[fh_shard(fh)].read();
        Arc::clone(g.get(&fh)?.detached_data.as_ref()?)
    };
    let len = st_arc.read().size;
    Some(len)
}

pub fn get_detached_node_attr(table: &InodeTable, nodeid: u64) -> Option<DetachedAttr> {
    let st = find_detached_node_arc(table, nodeid)?;
    let g = st.read();
    Some(DetachedAttr {
        size: g.size,
        mode: g.mode,
        uid: g.uid,
        gid: g.gid,
        mtime_ms: g.mtime_ms,
    })
}

pub fn read_detached_fh(table: &InodeTable, fh: u64, offset: u64, size: usize) -> Option<Vec<u8>> {
    let st_arc = {
        let g = table.open_fhs[fh_shard(fh)].read();
        Arc::clone(g.get(&fh)?.detached_data.as_ref()?)
    };
    let st = st_arc.read();
    if offset >= st.size || size == 0 {
        return Some(Vec::new());
    }
    let to_read = (st.size - offset).min(size as u64) as usize;
    let mut out = vec![0u8; to_read];
    let read_end = offset + to_read as u64;
    let blk_sz = BLOCK_SIZE as u64;
    let first_blk = offset / blk_sz;
    let last_blk = (read_end - 1) / blk_sz;
    for (&blk_idx, blk) in st.blocks.range(first_blk..=last_blk) {
        let blk_start = blk_idx * blk_sz;
        let blk_data_end = blk_start + blk.len() as u64;
        let copy_start = offset.max(blk_start);
        let copy_end = read_end.min(blk_data_end);
        if copy_start < copy_end {
            let src_off = (copy_start - blk_start) as usize;
            let dst_off = (copy_start - offset) as usize;
            let len = (copy_end - copy_start) as usize;
            out[dst_off..dst_off + len].copy_from_slice(&blk[src_off..src_off + len]);
        }
    }
    Some(out)
}

pub fn write_detached_fh(
    table: &InodeTable,
    fh: u64,
    offset: u64,
    payload: &[u8],
    append: bool,
) -> Option<usize> {
    write_detached_fh_checked(table, fh, offset, payload, append).ok().flatten()
}

pub fn write_detached_fh_checked(
    table: &InodeTable,
    fh: u64,
    offset: u64,
    payload: &[u8],
    append: bool,
) -> Result<Option<usize>, i32> {
    let Some(st_arc) = ({
        let g = table.open_fhs[fh_shard(fh)].read();
        g.get(&fh).and_then(|e| e.detached_data.as_ref().map(Arc::clone))
    }) else {
        return Ok(None);
    };
    if payload.is_empty() {
        return Ok(Some(0));
    }
    let mut st = st_arc.write();
    let start = if append { st.size } else { offset };
    let Some(end) = start.checked_add(payload.len() as u64).filter(|&e| e <= i64::MAX as u64) else {
        return Err(libc::EFBIG);
    };
    let blk_sz = BLOCK_SIZE as u64;
    let first_blk = start / blk_sz;
    let last_blk = (end - 1) / blk_sz;
    for blk_idx in first_blk..=last_blk {
        let blk_start = blk_idx * blk_sz;
        let blk_end = blk_start + blk_sz;
        let wr_start = start.max(blk_start);
        let wr_end = end.min(blk_end);
        let in_blk_start = (wr_start - blk_start) as usize;
        let in_blk_end = (wr_end - blk_start) as usize;
        let pay_off = (wr_start - start) as usize;
        let pay_len = in_blk_end - in_blk_start;
        let blk = st.blocks.entry(blk_idx).or_insert_with(|| vec![0u8; in_blk_end]);
        if blk.len() < in_blk_end {
            blk.resize(in_blk_end, 0);
        }
        blk[in_blk_start..in_blk_end].copy_from_slice(&payload[pay_off..pay_off + pay_len]);
    }
    if end > st.size {
        st.size = end;
    }
    st.mtime_ms = now_ms();
    Ok(Some(payload.len()))
}

pub fn punch_hole_detached_fh(table: &InodeTable, fh: u64, offset: u64, length: u64) -> bool {
    let Some(st_arc) = ({
        let g = table.open_fhs[fh_shard(fh)].read();
        g.get(&fh).and_then(|e| e.detached_data.as_ref().map(Arc::clone))
    }) else {
        return false;
    };
    if length == 0 {
        return true;
    }
    let mut st = st_arc.write();
    let end = offset.saturating_add(length);
    if offset >= end {
        return true;
    }
    let blk_sz = BLOCK_SIZE as u64;
    let first_blk = offset / blk_sz;
    let last_blk = (end - 1) / blk_sz;
    let keys: Vec<u64> = st.blocks.range(first_blk..=last_blk).map(|(&k, _)| k).collect();
    for blk_idx in keys {
        let blk_start = blk_idx * blk_sz;
        let blk_end = blk_start + blk_sz;
        if blk_start >= offset && blk_end <= end {
            st.blocks.remove(&blk_idx);
            continue;
        }
        if let Some(blk) = st.blocks.get_mut(&blk_idx) {
            let z_start = (offset.saturating_sub(blk_start) as usize).min(blk.len());
            let z_end = (end.saturating_sub(blk_start) as usize).min(blk.len());
            if z_start < z_end {
                blk[z_start..z_end].fill(0);
            }
            if blk.iter().all(|&b| b == 0) {
                st.blocks.remove(&blk_idx);
            }
        }
    }
    st.mtime_ms = now_ms();
    true
}

fn apply_detached_setattr(
    st: &mut DetachedState,
    new_size: Option<u64>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
) -> DetachedAttr {
    if let Some(sz) = new_size {
        if sz == 0 {
            st.blocks.clear();
        } else if sz < st.size {
            let blk_sz = BLOCK_SIZE as u64;
            let last_blk = (sz - 1) / blk_sz;
            let keep_len = ((sz - 1) % blk_sz + 1) as usize;
            let _ = st.blocks.split_off(&(last_blk + 1));
            if let Some(blk) = st.blocks.get_mut(&last_blk) {
                if blk.len() > keep_len {
                    blk.truncate(keep_len);
                }
            }
        }
        st.size = sz;
    }
    if let Some(m) = mode { st.mode = m & 0o7777; }
    if let Some(u) = uid { st.uid = u; }
    if let Some(g) = gid { st.gid = g; }
    if let Some(mt) = mtime_ms {
        st.mtime_ms = mt;
    } else if new_size.is_some() {
        st.mtime_ms = now_ms();
    }
    DetachedAttr {
        size: st.size,
        mode: st.mode,
        uid: st.uid,
        gid: st.gid,
        mtime_ms: st.mtime_ms,
    }
}

pub fn setattr_detached_fh(
    table: &InodeTable,
    fh: u64,
    new_size: Option<u64>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
) -> Option<DetachedAttr> {
    let st_arc = {
        let g = table.open_fhs[fh_shard(fh)].read();
        Arc::clone(g.get(&fh)?.detached_data.as_ref()?)
    };
    let mut st = st_arc.write();
    Some(apply_detached_setattr(&mut st, new_size, mode, uid, gid, mtime_ms))
}

pub fn setattr_detached_node(
    table: &InodeTable,
    nodeid: u64,
    new_size: Option<u64>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
) -> Option<DetachedAttr> {
    let st_arc = find_detached_node_arc(table, nodeid)?;
    let mut st = st_arc.write();
    Some(apply_detached_setattr(&mut st, new_size, mode, uid, gid, mtime_ms))
}

pub fn get_detached_node_xattr(table: &InodeTable, nodeid: u64, key: &str) -> Option<Result<Vec<u8>, i32>> {
    let st_arc = find_detached_node_arc(table, nodeid)?;
    let st = st_arc.read();
    Some(st.xattrs.get(key).cloned().ok_or(libc::ENODATA))
}

pub fn list_detached_node_xattr(table: &InodeTable, nodeid: u64) -> Option<Vec<u8>> {
    let st_arc = find_detached_node_arc(table, nodeid)?;
    let st = st_arc.read();
    let mut raw = Vec::new();
    for k in st.xattrs.keys() {
        raw.extend_from_slice(k.as_bytes());
        raw.push(0);
    }
    Some(raw)
}

pub fn set_detached_node_xattr(
    table: &InodeTable,
    nodeid: u64,
    key: &str,
    val: Vec<u8>,
    create_only: bool,
    replace_only: bool,
) -> Option<Result<(), i32>> {
    let st_arc = find_detached_node_arc(table, nodeid)?;
    let mut st = st_arc.write();
    let exists = st.xattrs.contains_key(key);
    if create_only && exists { return Some(Err(libc::EEXIST)); }
    if replace_only && !exists { return Some(Err(libc::ENODATA)); }
    st.xattrs.insert(key.to_string(), val);
    Some(Ok(()))
}

pub fn remove_detached_node_xattr(table: &InodeTable, nodeid: u64, key: &str) -> Option<Result<(), i32>> {
    let st_arc = find_detached_node_arc(table, nodeid)?;
    let mut st = st_arc.write();
    if st.xattrs.remove(key).is_some() { Some(Ok(())) } else { Some(Err(libc::ENODATA)) }
}

pub fn alloc_detached_reopen_fh(
    table: &InodeTable,
    nodeid: u64,
    flags: u32,
    is_trunc: bool,
) -> Option<u64> {
    let mut found: Option<(NodeTarget, Arc<RwLock<DetachedState>>)> = None;
    for shard in &table.open_fhs {
        if let Some(hit) = shard
            .read()
            .values()
            .find(|e| e.nodeid == nodeid && e.detached_data.is_some())
            .and_then(|e| e.detached_data.as_ref().map(|d| (e.target.clone(), Arc::clone(d))))
        {
            found = Some(hit);
            break;
        }
    }
    let (target, st_arc) = found?;
    if is_trunc {
        let mut st = st_arc.write();
        st.blocks.clear();
        st.size = 0;
        st.mtime_ms = now_ms();
    }
    let fh = table.next_fh.fetch_add(1, Ordering::SeqCst);
    table.open_fhs[fh_shard(fh)].write().insert(
        fh,
        OpenFileEntry {
            nodeid,
            target,
            flags,
            detached_data: Some(st_arc),
            dir_cache: None,
        },
    );
    table.open_fh_count.fetch_add(1, Ordering::SeqCst);
    Some(fh)
}
