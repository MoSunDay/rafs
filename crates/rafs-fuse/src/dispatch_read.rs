use crate::fuse_validate::{check_open_o_directory, reject_symlink_open, validate_fuse_entry_name};
use crate::abi::{
    FuseAccessIn, FuseAttr, FuseAttrOut, FuseEntryOut, FuseGetxattrIn, FuseGetxattrOut, FuseInitIn, FuseInitOut,
    FuseKstatfs, FuseOpenOut, FuseReadIn, FOPEN_CACHE_DIR, FOPEN_DIRECT_IO, FOPEN_KEEP_CACHE,
    FOPEN_NOFLUSH, FUSE_ASYNC_READ, FUSE_ATOMIC_O_TRUNC, FUSE_AUTO_INVAL_DATA, FUSE_BIG_WRITES,
    FUSE_CACHE_SYMLINKS, FUSE_DO_READDIRPLUS, FUSE_HANDLE_KILLPRIV, FUSE_HANDLE_KILLPRIV_V2, FUSE_KERNEL_MINOR_VERSION,
    FUSE_KERNEL_VERSION, FUSE_MAX_PAGES, FUSE_PARALLEL_DIROPS, FUSE_WRITEBACK_CACHE,
};
use crate::abi_util::*;
use crate::inode_map::{
    alloc_detached_reopen_fh, alloc_fh, child_path, get_detached_node_attr, get_detached_node_xattr,
    get_fh_dir_cache, get_fh_target_and_flags, get_target, intern_ref_target,
    intern_ref_targets_batch, intern_target, intern_targets_batch, list_detached_node_xattr,
    read_detached_fh, release_fh, resolve_parent_ino, set_fh_dir_cache, InodeTable, NodeTarget,
    INO_BRANCHES_DIR, INO_MAIN_ROOT, INO_META_DIR, INO_META_STATUS, INO_ROOT, INO_SNAPSHOTS_DIR,
};
use rafs_core::error_to_errno;
use rafs_engine::{
    is_durable_writes, list_branches, list_snapshots, lookup_node, resolve_ref_tree, vol_check_write_access, vol_check_write_open,
    vol_read_file_range, vol_readdir_page, vol_readdir_page_stats, vol_readlink, vol_fsync_durable, vol_stat, vol_sync_checkpoint, vol_truncate, FileKind,
    VolumeHandle,
};

pub type FuseReply = Result<Vec<u8>, i32>;

pub fn build_status_json(vol: &VolumeHandle) -> Vec<u8> {
    let g = vol.read();
    let payload = serde_json::json!({
        "health": g.state.health,
        "branches": g.state.branches.keys().collect::<Vec<_>>(),
        "snapshots": g.state.snapshots.keys().collect::<Vec<_>>(),
        "extents": g.store.extents.len(),
        "dedup_hits": g.store.dedup_hits,
        "dedup_saved_bytes": g.store.dedup_saved_bytes,
        "guardrails": g.state.guardrails.len(),
        "commit_seq": g.store.superblock.commit_seq,
    });
    let mut out = serde_json::to_vec_pretty(&payload).unwrap_or_default();
    out.push(b'\n');
    out
}

pub fn handle_init(vol: &VolumeHandle, table: &InodeTable, body: &[u8]) -> FuseReply {
    let req: FuseInitIn = read_struct(body).ok_or(libc::EINVAL)?;
    let enable_wb = !is_durable_writes(vol) && (req.flags & FUSE_WRITEBACK_CACHE) != 0;
    table.writeback_cache.store(enable_wb, std::sync::atomic::Ordering::Release);
    let mut want = FUSE_ASYNC_READ
        | FUSE_ATOMIC_O_TRUNC
        | FUSE_AUTO_INVAL_DATA
        | FUSE_BIG_WRITES
        | FUSE_DO_READDIRPLUS
        | FUSE_PARALLEL_DIROPS
        | FUSE_HANDLE_KILLPRIV
        | FUSE_HANDLE_KILLPRIV_V2
        | FUSE_MAX_PAGES
        | FUSE_CACHE_SYMLINKS;
    if enable_wb {
        want |= FUSE_WRITEBACK_CACHE;
    }
    let out = FuseInitOut {
        major: FUSE_KERNEL_VERSION,
        minor: req.minor.min(FUSE_KERNEL_MINOR_VERSION),
        max_readahead: req.max_readahead.min(1_048_576),
        flags: req.flags & want,
        max_background: 64,
        congestion_threshold: 48,
        max_write: 1_048_576,
        time_gran: 1_000_000,
        max_pages: 256,
        map_alignment: 0,
        unused: [0; 8],
    };
    Ok(struct_to_bytes(&out))
}

pub fn attr_for_target(vol: &VolumeHandle, ino: u64, target: &NodeTarget) -> Result<FuseAttr, i32> {
    match target {
        NodeTarget::MultiRoot => Ok(make_dir_attr(INO_ROOT, 5, 0o755)),
        NodeTarget::BranchesDir => Ok(make_dir_attr(INO_BRANCHES_DIR, 2, 0o755)),
        NodeTarget::SnapshotsDir => Ok(make_dir_attr(INO_SNAPSHOTS_DIR, 2, 0o555)),
        NodeTarget::MetaDir => Ok(make_dir_attr(INO_META_DIR, 2, 0o555)),
        NodeTarget::MetaStatus => {
            let sz = build_status_json(vol).len() as u64;
            Ok(make_file_attr_raw(INO_META_STATUS, sz, 0o444))
        }
        NodeTarget::RefPath {
            ref_name,
            is_snapshot,
            path,
        } => {
            let st = vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
            Ok(stat_to_fuse_attr(ino, &st, *is_snapshot))
        }
    }
}

pub fn entry_out_ttl(nodeid: u64, attr: FuseAttr, ttl_secs: u64) -> FuseReply {
    let out = FuseEntryOut {
        nodeid,
        generation: 1,
        entry_valid: ttl_secs,
        attr_valid: ttl_secs,
        entry_valid_nsec: 0,
        attr_valid_nsec: 0,
        attr,
    };
    Ok(struct_to_bytes(&out))
}

pub fn entry_out(nodeid: u64, attr: FuseAttr) -> FuseReply {
    entry_out_ttl(nodeid, attr, 0)
}

pub fn target_cache_ttl(target: &NodeTarget) -> u64 {
    match target {
        NodeTarget::RefPath { is_snapshot: true, .. } => 3600,
        NodeTarget::MultiRoot
        | NodeTarget::BranchesDir
        | NodeTarget::SnapshotsDir
        | NodeTarget::MetaDir => 60,
        NodeTarget::MetaStatus => 0,
        NodeTarget::RefPath { is_snapshot: false, .. } => 1,
    }
}

pub fn handle_getattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64) -> FuseReply {
    let (attr, ttl) = match get_target(table, nodeid) {
        Some(target) => {
            let attr = attr_for_target(vol, nodeid, &target)?;
            let ttl = target_cache_ttl(&target);
            (attr, ttl)
        }
        None => {
            let d = get_detached_node_attr(table, nodeid).ok_or(libc::ENOENT)?;
            let mut attr = make_file_attr_raw(nodeid, d.size, d.mode);
            attr.nlink = 0;
            attr.uid = d.uid;
            attr.gid = d.gid;
            attr.mtime = d.mtime_ms / 1000;
            attr.mtimensec = ((d.mtime_ms % 1000) * 1_000_000) as u32;
            (attr, 0)
        }
    };
    let out = FuseAttrOut {
        attr_valid: ttl,
        attr_valid_nsec: 0,
        dummy: 0,
        attr,
    };
    Ok(struct_to_bytes(&out))
}

pub fn handle_lookup(vol: &VolumeHandle, table: &InodeTable, parent_id: u64, body: &[u8]) -> FuseReply {
    let (name, _) = parse_cstr(body).ok_or(libc::EINVAL)?;
    validate_fuse_entry_name(name)?;
    let parent = get_target(table, parent_id).ok_or(libc::ENOENT)?;
    let child_target = match parent {
        NodeTarget::MultiRoot => match name {
            "main" => NodeTarget::RefPath {
                ref_name: "main".into(),
                is_snapshot: false,
                path: "/".into(),
            },
            "branches" => NodeTarget::BranchesDir,
            "snapshots" => NodeTarget::SnapshotsDir,
            ".rafs" => NodeTarget::MetaDir,
            _ => return Err(libc::ENOENT),
        },
        NodeTarget::BranchesDir => {
            let exists = vol.read().state.branches.contains_key(name);
            if !exists {
                return Err(libc::ENOENT);
            }
            NodeTarget::RefPath {
                ref_name: name.to_string(),
                is_snapshot: false,
                path: "/".into(),
            }
        }
        NodeTarget::SnapshotsDir => {
            let exists = vol.read().state.snapshots.contains_key(name);
            if !exists {
                return Err(libc::ENOENT);
            }
            NodeTarget::RefPath {
                ref_name: name.to_string(),
                is_snapshot: true,
                path: "/".into(),
            }
        }
        NodeTarget::MetaDir => match name {
            "status.json" => NodeTarget::MetaStatus,
            _ => return Err(libc::ENOENT),
        },
        NodeTarget::RefPath {
            ref_name,
            is_snapshot,
            path,
        } => {
            let cp = child_path(&path, name);
            let st = vol_stat(vol, &ref_name, &cp).map_err(|e| error_to_errno(&e))?;
            let child_target = NodeTarget::RefPath {
                ref_name,
                is_snapshot,
                path: cp,
            };
            let ino = intern_ref_target(table, child_target, st.kind != FileKind::Dir, st.inode_id);
            let attr = stat_to_fuse_attr(ino, &st, is_snapshot);
            let ttl = if is_snapshot { 3600 } else { 1 };
            return entry_out_ttl(ino, attr, ttl);
        }
        NodeTarget::MetaStatus => return Err(libc::ENOTDIR),
    };
    let ino = intern_target(table, child_target.clone());
    let attr = attr_for_target(vol, ino, &child_target)?;
    let ttl = target_cache_ttl(&child_target);
    entry_out_ttl(ino, attr, ttl)
}

pub fn handle_open(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let _open_guard = table.open_gate.read();
    let req_flags = read_struct::<crate::abi::FuseOpenIn>(body)
        .map(|o| o.flags)
        .unwrap_or(0);
    let acc = (req_flags as i32) & libc::O_ACCMODE;
    let is_trunc = (req_flags as i32 & libc::O_TRUNC) != 0;
    let wants_write = acc == libc::O_WRONLY || acc == libc::O_RDWR || is_trunc;
    let Some(target) = get_target(table, nodeid) else {
        if ((req_flags as i32) & libc::O_DIRECTORY) != 0 { return Err(libc::ENOTDIR); }
        if wants_write {
            let g = vol.read();
            if g.store.superblock.degraded_ro
                || matches!(g.state.health, rafs_core::HealthState::DegradedReadOnly { .. })
            {
                return Err(libc::EROFS);
            }
        }
        let fh = alloc_detached_reopen_fh(table, nodeid, req_flags, is_trunc).ok_or(libc::ENOENT)?;
        let open_flags = if is_trunc {
            0
        } else if !wants_write {
            FOPEN_KEEP_CACHE | FOPEN_NOFLUSH
        } else {
            FOPEN_KEEP_CACHE
        };
        return Ok(struct_to_bytes(&FuseOpenOut { fh, open_flags, padding: 0 }));
    };
    check_open_o_directory(vol, &target, req_flags)?;
    reject_symlink_open(vol, &target)?;
    if matches!(target, NodeTarget::RefPath { is_snapshot: true, .. }) {
        if wants_write {
            return Err(libc::EROFS);
        }
        return Ok(struct_to_bytes(&FuseOpenOut {
            fh: 0,
            open_flags: FOPEN_KEEP_CACHE | FOPEN_NOFLUSH,
            padding: 0,
        }));
    }
    if wants_write {
        match &target {
            NodeTarget::MetaStatus => return Err(libc::EROFS),
            NodeTarget::MultiRoot
            | NodeTarget::BranchesDir
            | NodeTarget::SnapshotsDir
            | NodeTarget::MetaDir => return Err(libc::EISDIR),
            NodeTarget::RefPath { ref_name, is_snapshot: false, path } => {
                if is_trunc {
                    vol_truncate(vol, ref_name, path, 0, None).map_err(|e| error_to_errno(&e))?;
                } else {
                    vol_check_write_open(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
                }
            }
            NodeTarget::RefPath { is_snapshot: true, .. } => return Err(libc::EROFS),
        }
    }
    let open_flags = match &target {
        NodeTarget::MetaStatus => FOPEN_DIRECT_IO | FOPEN_NOFLUSH,
        NodeTarget::RefPath { is_snapshot: false, .. } => {
            if is_trunc {
                0
            } else if !wants_write {
                FOPEN_KEEP_CACHE | FOPEN_NOFLUSH
            } else {
                FOPEN_KEEP_CACHE
            }
        }
        _ => 0,
    };
    let fh = alloc_fh(table, nodeid, target, req_flags);
    Ok(struct_to_bytes(&FuseOpenOut { fh, open_flags, padding: 0 }))
}

pub fn handle_opendir(vol: &VolumeHandle, table: &InodeTable, nodeid: u64) -> FuseReply {
    let target = match get_target(table, nodeid) {
        Some(t) => t,
        None if get_detached_node_attr(table, nodeid).is_some() => return Err(libc::ENOTDIR),
        None => return Err(libc::ENOENT),
    };
    match &target {
        NodeTarget::MetaStatus => return Err(libc::ENOTDIR),
        NodeTarget::RefPath { ref_name, path, .. } => {
            if vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?.kind != FileKind::Dir {
                return Err(libc::ENOTDIR);
            }
        }
        _ => {}
    }
    let open_flags = match &target {
        NodeTarget::RefPath { is_snapshot: true, .. } => FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE,
        _ => 0,
    };
    let fh = alloc_fh(table, nodeid, target, 0);
    Ok(struct_to_bytes(&FuseOpenOut { fh, open_flags, padding: 0 }))
}

pub fn handle_read(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseReadIn = read_struct(body).ok_or(libc::EINVAL)?;
    if (req.offset as i64) < 0 {
        return Err(libc::EINVAL);
    }
    let wb = table.writeback_cache.load(std::sync::atomic::Ordering::Relaxed);
    if !wb {
        if let Some((_, f)) = get_fh_target_and_flags(table, req.fh) {
            if ((f as i32) & libc::O_ACCMODE) == libc::O_WRONLY {
                return Err(libc::EBADF);
            }
        }
    }
    if let Some(detached) = read_detached_fh(table, req.fh, req.offset, req.size as usize) {
        return Ok(detached);
    }
    let target = get_fh_target_and_flags(table, req.fh)
        .map(|(t, _)| t)
        .or_else(|| get_target(table, nodeid))
        .ok_or(libc::ENOENT)?;
    match target {
        NodeTarget::MetaStatus => {
            let data = build_status_json(vol);
            let off = (req.offset as usize).min(data.len());
            let end = (off + req.size as usize).min(data.len());
            Ok(data[off..end].to_vec())
        }
        NodeTarget::RefPath { ref_name, path, .. } => {
            vol_read_file_range(vol, &ref_name, &path, req.offset, req.size as usize)
                .map_err(|e| error_to_errno(&e))
        }
        _ => Err(libc::EISDIR),
    }
}

pub fn handle_readdir(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseReadIn = read_struct(body).ok_or(libc::EINVAL)?;
    let target = get_target(table, nodeid).ok_or(libc::ENOENT)?;
    let max_len = req.size as usize;
    let start = req.offset as usize;

    if let NodeTarget::RefPath { ref_name, is_snapshot, path } = &target {
        let mut out = Vec::with_capacity(max_len.min(65536));
        if start == 0 {
            if !append_dirent(&mut out, max_len, nodeid, 1, libc::DT_DIR as u32, ".") {
                return Ok(out);
            }
        }
        if start <= 1 {
            let parent_ino = resolve_parent_ino(table, &target);
            if !append_dirent(&mut out, max_len, parent_ino, 2, libc::DT_DIR as u32, "..") {
                return Ok(out);
            }
        }
        let rem = max_len.saturating_sub(out.len());
        if rem < 32 {
            return Ok(out);
        }
        let dir_skip = start.saturating_sub(2);
        let page_limit = (rem / 32) + 1;
        let page = vol_readdir_page(vol, ref_name, path, dir_skip, page_limit)
            .map_err(|e| error_to_errno(&e))?;
        if page.is_empty() {
            return Ok(out);
        }
        let hdr_sz = std::mem::size_of::<crate::abi::FuseDirentHeader>();
        let mut used = out.len();
        let mut fit_count = 0usize;
        for (name, _, _) in &page {
            let rec_len = (hdr_sz + name.len() + 7) & !7;
            if used + rec_len > max_len {
                break;
            }
            used += rec_len;
            fit_count += 1;
        }
        if fit_count == 0 {
            return Ok(out);
        }
        let mut child_items = Vec::with_capacity(fit_count);
        for (name, kind, eid) in &page[..fit_count] {
            child_items.push((
                NodeTarget::RefPath {
                    ref_name: ref_name.clone(),
                    is_snapshot: *is_snapshot,
                    path: child_path(path, name),
                },
                *kind != FileKind::Dir,
                *eid,
            ));
        }
        let inos = intern_ref_targets_batch(table, &child_items);
        for (i, ((name, kind, _), ino)) in page[..fit_count].iter().zip(inos.into_iter()).enumerate() {
            let off = (dir_skip + i + 3) as u64;
            if !append_dirent(&mut out, max_len, ino, off, dirent_type(*kind), name) {
                break;
            }
        }
        return Ok(out);
    }

    let parent_ino = resolve_parent_ino(table, &target);
    let mut items: Vec<(u64, u32, String)> = vec![
        (nodeid, libc::DT_DIR as u32, ".".into()),
        (parent_ino, libc::DT_DIR as u32, "..".into()),
    ];
    match target {
        NodeTarget::MultiRoot => {
            items.push((INO_MAIN_ROOT, libc::DT_DIR as u32, "main".into()));
            items.push((INO_BRANCHES_DIR, libc::DT_DIR as u32, "branches".into()));
            items.push((INO_SNAPSHOTS_DIR, libc::DT_DIR as u32, "snapshots".into()));
            items.push((INO_META_DIR, libc::DT_DIR as u32, ".rafs".into()));
        }
        NodeTarget::BranchesDir => {
            let branches = list_branches(&vol.read().state);
            let targets: Vec<NodeTarget> = branches
                .iter()
                .map(|b| NodeTarget::RefPath {
                    ref_name: b.name.clone(),
                    is_snapshot: false,
                    path: "/".into(),
                })
                .collect();
            let inos = intern_targets_batch(table, &targets);
            for (b, ino) in branches.into_iter().zip(inos) {
                items.push((ino, libc::DT_DIR as u32, b.name));
            }
        }
        NodeTarget::SnapshotsDir => {
            let snaps = list_snapshots(&vol.read().state);
            let targets: Vec<NodeTarget> = snaps
                .iter()
                .map(|s| NodeTarget::RefPath {
                    ref_name: s.name.clone(),
                    is_snapshot: true,
                    path: "/".into(),
                })
                .collect();
            let inos = intern_targets_batch(table, &targets);
            for (s, ino) in snaps.into_iter().zip(inos) {
                items.push((ino, libc::DT_DIR as u32, s.name));
            }
        }
        NodeTarget::MetaDir => {
            items.push((INO_META_STATUS, libc::DT_REG as u32, "status.json".into()));
        }
        NodeTarget::RefPath { .. } => unreachable!(),
        NodeTarget::MetaStatus => return Err(libc::ENOTDIR),
    }

    let mut out = Vec::new();
    for (idx, (ino, typ, name)) in items.into_iter().enumerate().skip(start) {
        if !append_dirent(&mut out, max_len, ino, (idx + 1) as u64, typ, &name) {
            break;
        }
    }
    Ok(out)
}

fn zero_entry_out() -> FuseEntryOut {
    unsafe { std::mem::zeroed() }
}

pub fn handle_readdirplus(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseReadIn = read_struct(body).ok_or(libc::EINVAL)?;
    let target = get_target(table, nodeid).ok_or(libc::ENOENT)?;
    let max_len = req.size as usize;
    let start = req.offset as usize;
    let zero_ent = zero_entry_out();

    if let NodeTarget::RefPath { ref_name, is_snapshot, path } = &target {
        let mut out = Vec::with_capacity(max_len.min(131_072));
        if start == 0 && !append_direntplus(&mut out, max_len, &zero_ent, nodeid, 1, libc::DT_DIR as u32, ".") {
            return Ok(out);
        }
        if start <= 1 {
            let parent_ino = resolve_parent_ino(table, &target);
            if !append_direntplus(&mut out, max_len, &zero_ent, parent_ino, 2, libc::DT_DIR as u32, "..") {
                return Ok(out);
            }
        }
        let ent_hdr_sz = std::mem::size_of::<FuseEntryOut>() + std::mem::size_of::<crate::abi::FuseDirentHeader>();
        let rem = max_len.saturating_sub(out.len());
        if rem < ent_hdr_sz + 8 {
            return Ok(out);
        }
        let dir_skip = start.saturating_sub(2);
        let cached = if start == 0 {
            None
        } else {
            get_fh_dir_cache(table, req.fh)
        };
        let all_entries = match cached {
            Some(c) => c,
            None => {
                let raw = vol_readdir_page_stats(vol, ref_name, path, 0, usize::MAX)
                    .map_err(|e| error_to_errno(&e))?;
                let mut child_items = Vec::with_capacity(raw.len());
                for (name, st) in &raw {
                    child_items.push((
                        NodeTarget::RefPath {
                            ref_name: ref_name.clone(),
                            is_snapshot: *is_snapshot,
                            path: child_path(path, name),
                        },
                        st.kind != FileKind::Dir,
                        st.inode_id,
                    ));
                }
                let inos = intern_ref_targets_batch(table, &child_items);
                let built: std::sync::Arc<Vec<(String, u64, rafs_engine::StatInfo)>> = std::sync::Arc::new(
                    raw.into_iter().zip(inos).map(|((nm, st), ino)| (nm, ino, st)).collect()
                );
                set_fh_dir_cache(table, req.fh, std::sync::Arc::clone(&built));
                built
            }
        };
        if dir_skip >= all_entries.len() {
            return Ok(out);
        }
        for (i, (name, ino, st)) in all_entries[dir_skip..].iter().enumerate() {
            let off = (dir_skip + i + 3) as u64;
            let ttl = if *is_snapshot { 3600 } else { 1 };
            let entry = FuseEntryOut {
                nodeid: *ino,
                generation: 1,
                entry_valid: ttl,
                attr_valid: ttl,
                entry_valid_nsec: 0,
                attr_valid_nsec: 0,
                attr: stat_to_fuse_attr(*ino, st, *is_snapshot),
            };
            if !append_direntplus(&mut out, max_len, &entry, *ino, off, dirent_type(st.kind), name) {
                break;
            }
        }
        return Ok(out);
    }

    let parent_ino = resolve_parent_ino(table, &target);
    let mut items: Vec<(u64, u32, String, FuseEntryOut)> = vec![
        (nodeid, libc::DT_DIR as u32, ".".into(), zero_ent),
        (parent_ino, libc::DT_DIR as u32, "..".into(), zero_ent),
    ];
    match target {
        NodeTarget::MultiRoot => {
            let entries = [
                (INO_MAIN_ROOT, "main", NodeTarget::RefPath { ref_name: "main".into(), is_snapshot: false, path: "/".into() }),
                (INO_BRANCHES_DIR, "branches", NodeTarget::BranchesDir),
                (INO_SNAPSHOTS_DIR, "snapshots", NodeTarget::SnapshotsDir),
                (INO_META_DIR, ".rafs", NodeTarget::MetaDir),
            ];
            for (ino, nm, tgt) in entries {
                let attr = attr_for_target(vol, ino, &tgt)?;
                let ttl = target_cache_ttl(&tgt);
                let ent = FuseEntryOut { nodeid: ino, generation: 1, entry_valid: ttl, attr_valid: ttl, entry_valid_nsec: 0, attr_valid_nsec: 0, attr };
                items.push((ino, libc::DT_DIR as u32, nm.into(), ent));
            }
        }
        NodeTarget::BranchesDir => {
            let branches = list_branches(&vol.read().state);
            let targets: Vec<NodeTarget> = branches.iter().map(|b| NodeTarget::RefPath { ref_name: b.name.clone(), is_snapshot: false, path: "/".into() }).collect();
            let inos = intern_targets_batch(table, &targets);
            for ((b, tgt), ino) in branches.into_iter().zip(targets).zip(inos) {
                let attr = attr_for_target(vol, ino, &tgt)?;
                let ent = FuseEntryOut { nodeid: ino, generation: 1, entry_valid: 1, attr_valid: 1, entry_valid_nsec: 0, attr_valid_nsec: 0, attr };
                items.push((ino, libc::DT_DIR as u32, b.name, ent));
            }
        }
        NodeTarget::SnapshotsDir => {
            let snaps = list_snapshots(&vol.read().state);
            let targets: Vec<NodeTarget> = snaps.iter().map(|s| NodeTarget::RefPath { ref_name: s.name.clone(), is_snapshot: true, path: "/".into() }).collect();
            let inos = intern_targets_batch(table, &targets);
            for ((s, tgt), ino) in snaps.into_iter().zip(targets).zip(inos) {
                let attr = attr_for_target(vol, ino, &tgt)?;
                let ent = FuseEntryOut { nodeid: ino, generation: 1, entry_valid: 3600, attr_valid: 3600, entry_valid_nsec: 0, attr_valid_nsec: 0, attr };
                items.push((ino, libc::DT_DIR as u32, s.name, ent));
            }
        }
        NodeTarget::MetaDir => {
            let attr = attr_for_target(vol, INO_META_STATUS, &NodeTarget::MetaStatus)?;
            let ent = FuseEntryOut { nodeid: INO_META_STATUS, generation: 1, entry_valid: 0, attr_valid: 0, entry_valid_nsec: 0, attr_valid_nsec: 0, attr };
            items.push((INO_META_STATUS, libc::DT_REG as u32, "status.json".into(), ent));
        }
        NodeTarget::RefPath { .. } => unreachable!(),
        NodeTarget::MetaStatus => return Err(libc::ENOTDIR),
    }

    let mut out = Vec::new();
    for (idx, (ino, typ, name, ent)) in items.into_iter().enumerate().skip(start) {
        if !append_direntplus(&mut out, max_len, &ent, ino, (idx + 1) as u64, typ, &name) {
            break;
        }
    }
    Ok(out)
}

pub fn handle_readlink(vol: &VolumeHandle, table: &InodeTable, nodeid: u64) -> FuseReply {
    let Some(target) = get_target(table, nodeid) else {
        return Err(if get_detached_node_attr(table, nodeid).is_some() { libc::EINVAL } else { libc::ENOENT });
    };
    match target {
        NodeTarget::RefPath { ref_name, path, .. } => {
            let link = vol_readlink(vol, &ref_name, &path).map_err(|e| error_to_errno(&e))?;
            Ok(link.into_bytes())
        }
        _ => Err(libc::EINVAL),
    }
}

pub fn handle_getxattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseGetxattrIn = read_struct(body).ok_or(libc::EINVAL)?;
    let (key, _) = parse_cstr(&body[std::mem::size_of::<FuseGetxattrIn>()..]).ok_or(libc::EINVAL)?;
    if key.is_empty() {
        return Err(libc::EINVAL);
    }
    let val = match get_target(table, nodeid) {
        Some(NodeTarget::RefPath { ref_name, path, .. }) => {
            let g = vol.read();
            let tree = resolve_ref_tree(&g.state, &ref_name).map_err(|e| error_to_errno(&e))?;
            let node = lookup_node(tree, &path).map_err(|e| error_to_errno(&e))?;
            node.xattrs.get(key).cloned().ok_or(libc::ENODATA)?
        }
        Some(_) => return Err(libc::ENODATA),
        None => get_detached_node_xattr(table, nodeid, key).ok_or(libc::ENOENT)??,
    };
    if req.size == 0 {
        return Ok(struct_to_bytes(&FuseGetxattrOut {
            size: val.len() as u32,
            padding: 0,
        }));
    }
    if (req.size as usize) < val.len() {
        return Err(libc::ERANGE);
    }
    Ok(val)
}

pub fn handle_listxattr(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, body: &[u8]) -> FuseReply {
    let req: FuseGetxattrIn = read_struct(body).ok_or(libc::EINVAL)?;
    let raw = match get_target(table, nodeid) {
        Some(NodeTarget::RefPath { ref_name, path, .. }) => {
            let g = vol.read();
            let tree = resolve_ref_tree(&g.state, &ref_name).map_err(|e| error_to_errno(&e))?;
            let node = lookup_node(tree, &path).map_err(|e| error_to_errno(&e))?;
            let mut buf = Vec::new();
            for k in node.xattrs.keys() {
                buf.extend_from_slice(k.as_bytes());
                buf.push(0);
            }
            buf
        }
        Some(_) => Vec::new(),
        None => list_detached_node_xattr(table, nodeid).ok_or(libc::ENOENT)?,
    };
    if req.size == 0 {
        return Ok(struct_to_bytes(&FuseGetxattrOut {
            size: raw.len() as u32,
            padding: 0,
        }));
    }
    if (req.size as usize) < raw.len() {
        return Err(libc::ERANGE);
    }
    Ok(raw)
}

pub fn handle_statfs(vol: &VolumeHandle) -> FuseReply {
    let g = vol.read();
    let used_blocks = (g.store.live_extent_bytes + 4095) / 4096;
    let total_blocks = 1_048_576u64.max(used_blocks + 65_536);
    let used_files: u64 = g
        .state
        .branches
        .values()
        .map(|b| b.tree.next_inode_id.saturating_sub(1))
        .sum();
    let total_files = 1_048_576u64.max(used_files + 65_536);
    let st = FuseKstatfs {
        blocks: total_blocks,
        bfree: total_blocks.saturating_sub(used_blocks),
        bavail: total_blocks.saturating_sub(used_blocks),
        files: total_files,
        ffree: total_files.saturating_sub(used_files),
        bsize: 4096,
        namelen: 255,
        frsize: 4096,
        padding: 0,
        spare: [0; 6],
    };
    Ok(struct_to_bytes(&st))
}

pub fn handle_release(table: &InodeTable, body: &[u8]) -> FuseReply {
    if let Some(fh) = read_struct::<u64>(body) {
        release_fh(table, fh);
    }
    Ok(Vec::new())
}

pub fn handle_fsync(vol: &VolumeHandle) -> FuseReply {
    vol_fsync_durable(vol).map_err(|e| error_to_errno(&e))?;
    Ok(Vec::new())
}

pub fn handle_syncfs(vol: &VolumeHandle) -> FuseReply {
    let _ = vol_sync_checkpoint(vol).map_err(|e| error_to_errno(&e))?;
    Ok(Vec::new())
}

fn check_posix_mode_bits(mode: u32, file_uid: u32, file_gid: u32, uid: u32, gid: u32, mask: u32, is_file: bool) -> Result<(), i32> {
    if uid == 0 {
        if (mask & (libc::X_OK as u32)) != 0 && is_file && (mode & 0o111) == 0 {
            return Err(libc::EACCES);
        }
        return Ok(());
    }
    let shift = if uid == file_uid { 6 } else if gid == file_gid { 3 } else { 0 };
    let perms = (mode >> shift) & 0o7;
    if (mask & (libc::R_OK as u32)) != 0 && (perms & 0o4) == 0 {
        return Err(libc::EACCES);
    }
    if (mask & (libc::W_OK as u32)) != 0 && (perms & 0o2) == 0 {
        return Err(libc::EACCES);
    }
    if (mask & (libc::X_OK as u32)) != 0 && (perms & 0o1) == 0 {
        return Err(libc::EACCES);
    }
    Ok(())
}

pub fn handle_access(vol: &VolumeHandle, table: &InodeTable, nodeid: u64, uid: u32, gid: u32, body: &[u8]) -> FuseReply {
    let req: FuseAccessIn = read_struct(body).ok_or(libc::EINVAL)?;
    let valid_mask = (libc::R_OK | libc::W_OK | libc::X_OK) as u32;
    if (req.mask & !valid_mask) != 0 {
        return Err(libc::EINVAL);
    }
    if let Some(da) = get_detached_node_attr(table, nodeid) {
        if (req.mask & (libc::W_OK as u32)) != 0 {
            let g = vol.read();
            if g.store.superblock.degraded_ro
                || matches!(g.state.health, rafs_core::HealthState::DegradedReadOnly { .. })
            {
                return Err(libc::EROFS);
            }
        }
        check_posix_mode_bits(da.mode, da.uid, da.gid, uid, gid, req.mask, true)?;
        return ok_empty();
    }
    let target = get_target(table, nodeid).ok_or(libc::ENOENT)?;
    if (req.mask & (libc::W_OK as u32)) != 0 {
        match &target {
            NodeTarget::RefPath { ref_name, is_snapshot: false, path } => {
                vol_check_write_access(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
            }
            _ => return Err(libc::EROFS),
        }
    }
    match &target {
        NodeTarget::MetaStatus => check_posix_mode_bits(0o444, 0, 0, uid, gid, req.mask, true)?,
        NodeTarget::RefPath { ref_name, is_snapshot, path } => {
            let st = vol_stat(vol, ref_name, path).map_err(|e| error_to_errno(&e))?;
            let eff_mode = if *is_snapshot { st.mode & !0o222 } else { st.mode };
            check_posix_mode_bits(eff_mode, st.uid, st.gid, uid, gid, req.mask, st.kind == FileKind::File)?;
        }
        NodeTarget::SnapshotsDir | NodeTarget::MetaDir => {
            check_posix_mode_bits(0o555, 0, 0, uid, gid, req.mask, false)?;
        }
        NodeTarget::MultiRoot | NodeTarget::BranchesDir => {
            check_posix_mode_bits(0o755, 0, 0, uid, gid, req.mask, false)?;
        }
    }
    ok_empty()
}

pub fn ok_empty() -> FuseReply {
    Ok(Vec::new())
}

#[allow(dead_code)]
fn _unused_kind(_k: FileKind) {}
