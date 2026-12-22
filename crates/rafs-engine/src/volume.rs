use crate::branch::{delete_branch, fork_branch, BranchForkOpts};
use crate::posix_ops::{read_symlink, readdir_entries, stat_path, DirEntryInfo, FileKind, StatInfo};
use crate::snapshot::{create_snapshot, SnapshotCreateOpts};
use crate::state::{
    create_volume_image, open_volume_image, open_volume_image_readonly, persist_full_checkpoint, resolve_ref_tree, VolumeState,
};
use crate::tree::{lookup_node, NodeKind};
use crate::wal_group::{group_commit_drain, new_wal_group_committer, WalGroupCommitter};
use parking_lot::RwLock;
use rafs_core::{BranchMeta, RafsError, RafsResult, SnapshotMeta, BLOCK_SIZE, EXTENT_HEADER_SIZE};
use rafs_storage::{
    cache_get, cache_put, decode_verify_extent_slice_meta, read_exact_at,
    ExtentCache, ExtentReadMeta, RecoveryReport, StorageState,
};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug)]
pub struct VolumeInner {
    pub store: StorageState,
    pub state: VolumeState,
    pub durable_writes: bool,
    pub wal_group: Arc<WalGroupCommitter>,
    pub dirty_since_checkpoint: bool,
}

pub type VolumeHandle = Arc<RwLock<VolumeInner>>;

pub fn create_volume_handle(
    path: &Path,
    wal_size: Option<u64>,
    dedup_enabled: bool,
) -> RafsResult<VolumeHandle> {
    let (store, state) = create_volume_image(path, wal_size, dedup_enabled)?;
    let wal_group = new_wal_group_committer(store.superblock.commit_seq);
    Ok(Arc::new(RwLock::new(VolumeInner {
        store,
        state,
        durable_writes: true,
        wal_group,
        dirty_since_checkpoint: false,
    })))
}

pub fn open_volume_handle(path: &Path) -> RafsResult<(VolumeHandle, RecoveryReport)> {
    let (store, state, report) = open_volume_image(path)?;
    let wal_group = new_wal_group_committer(store.superblock.commit_seq);
    Ok((
        Arc::new(RwLock::new(VolumeInner {
            store,
            state,
            durable_writes: true,
            wal_group,
            dirty_since_checkpoint: false,
        })),
        report,
    ))
}

pub fn open_volume_handle_readonly(path: &Path) -> RafsResult<(VolumeHandle, RecoveryReport)> {
    let (store, state, report) = open_volume_image_readonly(path)?;
    let wal_group = new_wal_group_committer(store.superblock.commit_seq);
    Ok((
        Arc::new(RwLock::new(VolumeInner {
            store,
            state,
            durable_writes: false,
            wal_group,
            dirty_since_checkpoint: false,
        })),
        report,
    ))
}

pub fn set_durable_writes(handle: &VolumeHandle, enabled: bool) {
    handle.write().durable_writes = enabled;
}

pub fn is_durable_writes(handle: &VolumeHandle) -> bool {
    handle.read().durable_writes
}

pub fn vol_sync_checkpoint(handle: &VolumeHandle) -> RafsResult<u64> {
    let mut g = handle.write();
    let VolumeInner { store, state, wal_group, dirty_since_checkpoint, .. } = &mut *g;
    group_commit_drain(wal_group, &store.file)?;
    let seq = persist_full_checkpoint(store, state)?;
    *dirty_since_checkpoint = false;
    Ok(seq)
}

pub fn vol_fsync_durable(handle: &VolumeHandle) -> RafsResult<()> {
    let (durable, dirty, file, wal_group) = {
        let g = handle.read();
        (
            g.durable_writes,
            g.dirty_since_checkpoint,
            Arc::clone(&g.store.file),
            Arc::clone(&g.wal_group),
        )
    };
    if dirty {
        let _ = vol_sync_checkpoint(handle)?;
        return Ok(());
    }
    if durable {
        group_commit_drain(&wal_group, &file)?;
    }
    Ok(())
}

enum BlockPlan {
    Cached { dst_off: usize, blk_off: usize, len: usize, data: Arc<[u8]> },
    Disk { dst_off: usize, blk_off: usize, len: usize, meta: ExtentReadMeta },
}

fn plan_file_read(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
    offset: u64,
    len_opt: Option<usize>,
) -> RafsResult<(Arc<File>, Arc<ExtentCache>, usize, Vec<BlockPlan>)> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    let node = lookup_node(tree, path)?;
    let NodeKind::File { size, blocks, .. } = &node.kind else {
        return Err(RafsError::IsADirectory(format!("'{path}' is not a regular file")));
    };
    let req_len = len_opt.unwrap_or(*size as usize);
    if offset >= *size || req_len == 0 {
        return Ok((Arc::clone(&g.store.file), Arc::clone(&g.store.cache), 0, Vec::new()));
    }
    let to_read = ((*size - offset).min(req_len as u64)) as usize;
    let use_cache = to_read <= 64 * 1024;
    let first_blk = offset / BLOCK_SIZE as u64;
    let last_blk = (offset + to_read as u64 - 1) / BLOCK_SIZE as u64;
    let mut plans = Vec::with_capacity((to_read / BLOCK_SIZE) + 2);
    for (&blk_idx, bref) in blocks.range(first_blk..=last_blk) {
        let blk_start = blk_idx * BLOCK_SIZE as u64;
        let read_start = blk_start.max(offset);
        let read_end = (blk_start + BLOCK_SIZE as u64).min(offset + to_read as u64);
        let dst_off = (read_start - offset) as usize;
        let blk_off = (read_start - blk_start) as usize;
        let chunk = (read_end - read_start) as usize;
        if use_cache {
            if let Some(hit) = cache_get(&g.store.cache, bref.extent_id) {
                plans.push(BlockPlan::Cached { dst_off, blk_off, len: chunk, data: hit });
                continue;
            }
        }
        let rec = g
            .store
            .extents
            .get(&bref.extent_id)
            .ok_or_else(|| RafsError::NotFound(format!("extent {} not found", bref.extent_id)))?;
        plans.push(BlockPlan::Disk { dst_off, blk_off, len: chunk, meta: ExtentReadMeta::from(rec) });
    }
    Ok((Arc::clone(&g.store.file), Arc::clone(&g.store.cache), to_read, plans))
}

const READ_COALESCE_MAX_BYTES: u64 = 1024 * 1024;

fn execute_read_plan(
    file: &File,
    cache: &ExtentCache,
    to_read: usize,
    plans: Vec<BlockPlan>,
) -> RafsResult<Vec<u8>> {
    if to_read == 0 {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; to_read];
    let populate_cache = to_read <= 64 * 1024;
    let mut run_buf: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < plans.len() {
        match &plans[i] {
            BlockPlan::Cached { dst_off, blk_off, len, data } => {
                let avail = data.len().saturating_sub(*blk_off).min(*len);
                if avail > 0 {
                    out[*dst_off..*dst_off + avail].copy_from_slice(&data[*blk_off..*blk_off + avail]);
                }
                i += 1;
            }
            BlockPlan::Disk { meta: first_meta, .. } => {
                let run_start = first_meta.offset;
                let mut alloc_end = run_start + first_meta.alloc_len;
                let mut read_end = run_start + EXTENT_HEADER_SIZE as u64 + first_meta.payload_len as u64;
                let mut j = i + 1;
                while j < plans.len() {
                    if let BlockPlan::Disk { meta, .. } = &plans[j] {
                        let next_read_end = meta.offset + EXTENT_HEADER_SIZE as u64 + meta.payload_len as u64;
                        let cand_read_end = read_end.max(next_read_end);
                        if meta.offset >= run_start
                            && meta.offset <= alloc_end
                            && (cand_read_end - run_start) <= READ_COALESCE_MAX_BYTES
                        {
                            alloc_end = alloc_end.max(meta.offset + meta.alloc_len);
                            read_end = cand_read_end;
                            j += 1;
                            continue;
                        }
                    }
                    break;
                }
                let run_len = (read_end - run_start) as usize;
                if run_buf.len() < run_len {
                    run_buf.resize(run_len, 0);
                }
                read_exact_at(file, run_start, &mut run_buf[..run_len])?;
                for step in &plans[i..j] {
                    if let BlockPlan::Disk { dst_off, blk_off, len, meta } = step {
                        let rel = (meta.offset - run_start) as usize;
                        let total = EXTENT_HEADER_SIZE + meta.payload_len as usize;
                        let payload = decode_verify_extent_slice_meta(&run_buf[rel..rel + total], *meta)?;
                        let avail = payload.len().saturating_sub(*blk_off).min(*len);
                        if avail > 0 {
                            out[*dst_off..*dst_off + avail].copy_from_slice(&payload[*blk_off..*blk_off + avail]);
                        }
                        if populate_cache {
                            cache_put(cache, meta.id, Arc::from(payload));
                        }
                    }
                }
                i = j;
            }
        }
    }
    Ok(out)
}

pub fn vol_read_file(handle: &VolumeHandle, ref_name: &str, path: &str) -> RafsResult<Vec<u8>> {
    let (file, cache, to_read, plans) = plan_file_read(handle, ref_name, path, 0, None)?;
    execute_read_plan(&file, &cache, to_read, plans)
}

pub fn vol_read_file_range(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
    offset: u64,
    len: usize,
) -> RafsResult<Vec<u8>> {
    let (file, cache, to_read, plans) = plan_file_read(handle, ref_name, path, offset, Some(len))?;
    execute_read_plan(&file, &cache, to_read, plans)
}

pub fn vol_stat(handle: &VolumeHandle, ref_name: &str, path: &str) -> RafsResult<StatInfo> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    stat_path(tree, path)
}

pub fn vol_readdir(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
) -> RafsResult<Vec<DirEntryInfo>> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    readdir_entries(tree, path)
}

pub fn vol_readdir_page(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
    skip: usize,
    limit: usize,
) -> RafsResult<Vec<(String, FileKind, rafs_core::InodeId)>> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    let node = lookup_node(tree, path)?;
    match &node.kind {
        NodeKind::Dir { entries } => {
            if skip >= entries.len() || limit == 0 {
                return Ok(Vec::new());
            }
            let cap = (entries.len() - skip).min(limit);
            let mut out = Vec::with_capacity(cap);
            for (name, child) in entries.iter().skip(skip).take(limit) {
                let kind = match &child.kind {
                    NodeKind::File { .. } => FileKind::File,
                    NodeKind::Dir { .. } => FileKind::Dir,
                    NodeKind::Symlink { .. } => FileKind::Symlink,
                };
                out.push((name.clone(), kind, child.inode_id));
            }
            Ok(out)
        }
        _ => Err(RafsError::NotADirectory(path.to_string())),
    }
}

pub fn vol_readdir_page_stats(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
    skip: usize,
    limit: usize,
) -> RafsResult<Vec<(String, StatInfo)>> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    let node = lookup_node(tree, path)?;
    match &node.kind {
        NodeKind::Dir { entries } => {
            if skip >= entries.len() || limit == 0 {
                return Ok(Vec::new());
            }
            let cap = (entries.len() - skip).min(limit);
            let mut out = Vec::with_capacity(cap);
            for (name, child) in entries.iter().skip(skip).take(limit) {
                out.push((name.clone(), crate::posix_ops::stat_node(child)));
            }
            Ok(out)
        }
        _ => Err(RafsError::NotADirectory(path.to_string())),
    }
}

pub fn vol_readlink(handle: &VolumeHandle, ref_name: &str, path: &str) -> RafsResult<String> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    read_symlink(tree, path)
}

pub fn vol_fork_branch(
    handle: &VolumeHandle,
    source_ref: &str,
    new_name: &str,
    opts: BranchForkOpts,
) -> RafsResult<BranchMeta> {
    let mut g = handle.write();
    let VolumeInner { store, state, wal_group, .. } = &mut *g;
    group_commit_drain(wal_group, &store.file)?;
    fork_branch(store, state, source_ref, new_name, opts)
}

pub fn vol_snapshot(
    handle: &VolumeHandle,
    branch: &str,
    name: &str,
    opts: SnapshotCreateOpts,
) -> RafsResult<SnapshotMeta> {
    let mut g = handle.write();
    let VolumeInner { store, state, wal_group, .. } = &mut *g;
    group_commit_drain(wal_group, &store.file)?;
    create_snapshot(store, state, branch, name, opts)
}

pub fn vol_delete_branch(handle: &VolumeHandle, name: &str, force: bool) -> RafsResult<BranchMeta> {
    let mut g = handle.write();
    let VolumeInner { store, state, wal_group, .. } = &mut *g;
    group_commit_drain(wal_group, &store.file)?;
    delete_branch(store, state, name, force)
}


#[derive(Debug, Clone)]
pub struct SparseFileSnapshot {
    pub blocks: std::collections::BTreeMap<u64, Vec<u8>>,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_ms: u64,
    pub xattrs: std::collections::BTreeMap<String, Vec<u8>>,
}

pub fn vol_snapshot_sparse_blocks(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
) -> RafsResult<SparseFileSnapshot> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    let node = crate::tree::lookup_node(tree, path)?;
    let mut blocks = std::collections::BTreeMap::new();
    let size = match &node.kind {
        crate::tree::NodeKind::File { size, blocks: blk_map, .. } => {
            for (&blk_idx, bref) in blk_map.iter() {
                let data = rafs_storage::get_extent(&g.store, bref.extent_id)?;
                blocks.insert(blk_idx, data);
            }
            *size
        }
        _ => 0,
    };
    Ok(SparseFileSnapshot {
        blocks,
        size,
        mode: node.mode & 0o7777,
        uid: node.uid,
        gid: node.gid,
        mtime_ms: node.mtime_ms,
        xattrs: node.xattrs.clone(),
    })
}
