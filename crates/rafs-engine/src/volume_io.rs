use crate::branch_accounting::OwnExtentMap;
use crate::branch_accounting::{record_own_acquire, release_node_with_owner};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::quota::check_branch_quota;
use crate::tree::lookup_node;
use crate::state::{ensure_writable, persist_full_checkpoint, resolve_ref_tree};
use crate::tree::{
    build_dir_node, build_file_node, build_symlink_node, BlockRef, FsNode, NodeKind,
};
use crate::volume::{VolumeHandle, VolumeInner};
use rafs_core::{
    compute_crc32c, compute_sha256, hash_to_hex, normalize_path, now_ms, split_path_components,
    Hash32, InodeId, RafsError, RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE,
};
use rafs_storage::{
    decode_verify_extent_slice_meta, put_extents_batch_prehashed_slices, read_exact_at,
    ExtentReadMeta, PrehashedSlice, StorageState,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDirStats {
    pub dirs_created: usize,
    pub files_imported: usize,
    pub bytes_imported: u64,
    pub dedup_hits: u64,
}

struct PreparedFile {
    comps: Vec<String>,
    mode: u32,
    size: u64,
    data: Vec<u8>,
    hashes: Vec<(Hash32, String, u32)>,
}

enum StageEntry {
    Dir(Option<u32>, BTreeMap<String, StageEntry>),
    Leaf(Arc<FsNode>),
}

fn insert_stage_dir(root: &mut BTreeMap<String, StageEntry>, comps: &[String], mode: Option<u32>) {
    if comps.is_empty() {
        return;
    }
    let mut cur = root;
    for (idx, seg) in comps.iter().enumerate() {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| StageEntry::Dir(None, BTreeMap::new()));
        if !matches!(entry, StageEntry::Dir(_, _)) {
            *entry = StageEntry::Dir(None, BTreeMap::new());
        }
        let StageEntry::Dir(dir_mode, next) = entry else { unreachable!() };
        if idx + 1 == comps.len() && mode.is_some() {
            *dir_mode = mode;
        }
        cur = next;
    }
}

fn insert_stage_leaf(root: &mut BTreeMap<String, StageEntry>, comps: &[String], leaf: Arc<FsNode>) {
    if comps.is_empty() {
        return;
    }
    let mut cur = root;
    for seg in &comps[..comps.len() - 1] {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| StageEntry::Dir(None, BTreeMap::new()));
        if !matches!(entry, StageEntry::Dir(_, _)) {
            *entry = StageEntry::Dir(None, BTreeMap::new());
        }
        let StageEntry::Dir(_, next) = entry else { unreachable!() };
        cur = next;
    }
    cur.insert(comps[comps.len() - 1].clone(), StageEntry::Leaf(leaf));
}

fn collect_hardlink_inodes(node: &FsNode, out: &mut Vec<InodeId>) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            for c in entries.values() {
                collect_hardlink_inodes(c, out);
            }
        }
        NodeKind::File { .. } | NodeKind::Symlink { .. } => {
            if node.nlink > 1 {
                out.push(node.inode_id);
            }
        }
    }
}

fn merge_stage_dir(
    existing: Option<&Arc<FsNode>>,
    stage_mode: Option<u32>,
    stage: BTreeMap<String, StageEntry>,
    store: &mut StorageState,
    own: &mut Option<&mut OwnExtentMap>,
    next_inode_id: &mut InodeId,
    touched_hl: &mut Vec<InodeId>,
    ts: u64,
) -> RafsResult<Arc<FsNode>> {
    let (inode_id, mode, uid, gid, mut entries, xattrs) = match existing {
        Some(node) => match &node.kind {
            NodeKind::Dir { entries } => (
                node.inode_id,
                stage_mode.unwrap_or(node.mode),
                node.uid,
                node.gid,
                entries.clone(),
                node.xattrs.clone(),
            ),
            _ => {
                collect_hardlink_inodes(node, touched_hl);
                release_node_with_owner(store, own, node)?;
                let id = *next_inode_id;
                *next_inode_id = next_inode_id.saturating_add(1);
                (id, stage_mode.unwrap_or(0o755), 0, 0, BTreeMap::new(), BTreeMap::new())
            }
        },
        None => {
            let id = *next_inode_id;
            *next_inode_id = next_inode_id.saturating_add(1);
            (id, stage_mode.unwrap_or(0o755), 0, 0, BTreeMap::new(), BTreeMap::new())
        }
    };

    for (name, item) in stage {
        match item {
            StageEntry::Dir(sub_mode, sub_stage) => {
                let prev = entries.get(&name);
                let merged = merge_stage_dir(prev, sub_mode, sub_stage, store, own, next_inode_id, touched_hl, ts)?;
                entries.insert(name, merged);
            }
            StageEntry::Leaf(new_node) => {
                if let Some(old_node) = entries.insert(name, new_node) {
                    collect_hardlink_inodes(&old_node, touched_hl);
                    release_node_with_owner(store, own, &old_node)?;
                }
            }
        }
    }
    let mut dir_arc = build_dir_node(inode_id, mode, entries, xattrs, ts);
    if uid != 0 || gid != 0 {
        let d = Arc::make_mut(&mut dir_arc);
        d.uid = uid;
        d.gid = gid;
        crate::posix_mut::recompute_node_tree_hash_in_place(d);
    }
    Ok(dir_arc)
}

fn hash_host_file(comps: Vec<String>, host_path: &Path) -> RafsResult<PreparedFile> {
    let mode = std::fs::metadata(host_path)?.permissions().mode() & 0o7777;
    let data = std::fs::read(host_path)?;
    let size = data.len() as u64;
    let hashes: Vec<(Hash32, String, u32)> = if data.len() >= 64 * 1024 {
        data.par_chunks(BLOCK_SIZE)
            .map(|chunk| {
                let sha = compute_sha256(chunk);
                (sha, hash_to_hex(&sha), compute_crc32c(chunk))
            })
            .collect()
    } else {
        data.chunks(BLOCK_SIZE)
            .map(|chunk| {
                let sha = compute_sha256(chunk);
                (sha, hash_to_hex(&sha), compute_crc32c(chunk))
            })
            .collect()
    };
    Ok(PreparedFile { comps, mode, size, data, hashes })
}

pub fn vol_import_host_dir(
    handle: &VolumeHandle,
    branch: &str,
    host_dir: &Path,
    target_prefix: &str,
) -> RafsResult<ImportDirStats> {
    crate::fast_bugfix_r19::validate_import_host_dir(host_dir)?;
    let prefix = normalize_path(target_prefix)?;
    let prefix_comps = split_path_components(&prefix)?;

    // Phase 1: walk host directory and read/chunk/hash all files in parallel outside volume lock
    let mut dirs_to_create: Vec<(Vec<String>, Option<u32>)> = Vec::new();
    let mut files_to_read: Vec<(Vec<String>, PathBuf)> = Vec::new();
    let mut symlinks: Vec<(Vec<String>, String)> = Vec::new();

    if !prefix_comps.is_empty() {
        dirs_to_create.push((prefix_comps.clone(), None));
    }
    for entry in WalkDir::new(host_dir).follow_links(false) {
        let entry = entry.map_err(|e| RafsError::Io(e.to_string()))?;
        let rel = entry.path().strip_prefix(host_dir).unwrap();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let mut comps = prefix_comps.clone();
        for part in rel.components() {
            comps.push(part.as_os_str().to_string_lossy().into_owned());
        }
        let ft = entry.file_type();
        if ft.is_dir() {
            let dmode = entry.metadata().ok().map(|m| m.permissions().mode() & 0o7777);
            dirs_to_create.push((comps, dmode));
        } else if ft.is_file() {
            files_to_read.push((comps, entry.path().to_path_buf()));
        } else if ft.is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            symlinks.push((comps, target.to_string_lossy().into_owned()));
        }
    }

    let prepared_files: Vec<PreparedFile> = files_to_read
        .into_par_iter()
        .map(|(comps, path)| hash_host_file(comps, &path))
        .collect::<RafsResult<Vec<_>>>()?;

    // Phase 2: batch-write extents & merge bottom-up Merkle tree once per directory
    let mut g = handle.write();
    let VolumeInner { store, state, wal_group, .. } = &mut *g;
    crate::wal_group::group_commit_drain(wal_group, &store.file)?;
    ensure_writable(store, state)?;
    let dedup = state.dedup_enabled;
    if !state.branches.contains_key(branch) {
        return Err(RafsError::NotFound(format!("branch '{branch}' not found")));
    }
    // R4-BUG-04 + R15-BUG-04: Enforce ancestor-segment guardrails and exact intermediate-dir inode quota!
    let mut checked_guards = ahash::AHashSet::new();
    for comps in dirs_to_create
        .iter()
        .map(|(c, _)| c)
        .chain(prepared_files.iter().map(|pf| &pf.comps))
        .chain(symlinks.iter().map(|(c, _)| c))
    {
        for d in 1..=comps.len() {
            let sub = format!("/{}", comps[..d].join("/"));
            if checked_guards.insert(sub.clone()) {
                enforce_guardrails(state, branch, GuardOp::Write, &sub, None)?;
            }
        }
    }
    {
        let br_tree = state.branches[branch].tree.clone();
        let mut add_inodes = 0u64;
        let mut new_dirs = ahash::AHashSet::new();
        for (comps, _) in &dirs_to_create {
            for d in 1..=comps.len() {
                let sub = format!("/{}", comps[..d].join("/"));
                if lookup_node(&br_tree, &sub).is_err() && new_dirs.insert(sub) {
                    add_inodes += 1;
                }
            }
        }
        for comps in prepared_files.iter().map(|pf| &pf.comps).chain(symlinks.iter().map(|(c, _)| c)) {
            for d in 1..comps.len() {
                let sub = format!("/{}", comps[..d].join("/"));
                if lookup_node(&br_tree, &sub).is_err() && new_dirs.insert(sub) {
                    add_inodes += 1;
                }
            }
            let pstr = format!("/{}", comps.join("/"));
            if lookup_node(&br_tree, &pstr).is_err() {
                add_inodes += 1;
            }
        }
        let mut add_bytes = 0u64;
        if state.branches[branch].meta.quota.max_exclusive_bytes.is_some() {
            let mut seen_new = ahash::AHashSet::new();
            let mut all_new_shas = ahash::AHashSet::new();
            let mut replaced_cnts: ahash::AHashMap<rafs_core::ExtentId, u64> = ahash::AHashMap::new();
            for pf in &prepared_files {
                let pstr = format!("/{}", pf.comps.join("/"));
                if let Ok(old_n) = lookup_node(&br_tree, &pstr) {
                    crate::fast_bugfix_r19::collect_subtree_replaced_extents(&old_n, &mut replaced_cnts);
                }
                for (chunk, (_, sha_hex, _)) in pf.data.chunks(BLOCK_SIZE).zip(pf.hashes.iter()) {
                    all_new_shas.insert(sha_hex.as_str());
                    if dedup && (store.dedup_index.contains_key(sha_hex) || !seen_new.insert(sha_hex.as_str())) {
                        continue;
                    }
                    add_bytes = add_bytes.saturating_add(chunk.len() as u64);
                }
            }
            for (comps, _) in &symlinks {
                let pstr = format!("/{}", comps.join("/"));
                if let Ok(old_n) = lookup_node(&br_tree, &pstr) {
                    crate::fast_bugfix_r19::collect_subtree_replaced_extents(&old_n, &mut replaced_cnts);
                }
            }
            for (comps, _) in &dirs_to_create {
                let pstr = format!("/{}", comps.join("/"));
                if let Ok(old_n) = lookup_node(&br_tree, &pstr) {
                    if !matches!(old_n.kind, NodeKind::Dir { .. }) {
                        crate::fast_bugfix_r19::collect_subtree_replaced_extents(&old_n, &mut replaced_cnts);
                    }
                }
            }
            let mut freed_solo = 0u64;
            for (eid, cnt) in replaced_cnts {
                if let Some(ext) = store.extents.get(&eid) {
                    if ext.refcount == cnt && !(dedup && all_new_shas.contains(ext.sha256_hex.as_str())) {
                        freed_solo = freed_solo.saturating_add(ext.payload_len as u64);
                    }
                }
            }
            add_bytes = add_bytes.saturating_sub(freed_solo);
        }
        check_branch_quota(store, state, branch, add_bytes, add_inodes, Some(&prefix), None)?;
    }
    let br_ref = state.branches.get(branch).unwrap();
    let mut next_inode_id = br_ref.tree.next_inode_id;
    let existing_root = Arc::clone(&br_ref.tree.root);
    let mut own = if br_ref.overlay_base_snap.is_some() {
        Some(br_ref.own_extents.clone())
    } else {
        None
    };

    let ts = now_ms();
    let dedup_before = store.dedup_hits;
    let dirs_created = dirs_to_create.len();
    let files_imported = prepared_files.len();
    let mut bytes_imported = 0u64;

    let total_blocks: usize = prepared_files.iter().map(|f| f.hashes.len()).sum();
    let stored = {
        let mut flat_slices: Vec<PrehashedSlice<'_>> = Vec::with_capacity(total_blocks);
        for pf in &prepared_files {
            bytes_imported += pf.size;
            for (chunk, (sha, sha_hex, crc)) in pf.data.chunks(BLOCK_SIZE).zip(pf.hashes.iter()) {
                flat_slices.push(PrehashedSlice { data: chunk, sha: *sha, sha_hex: sha_hex.as_str(), crc: *crc });
            }
        }
        put_extents_batch_prehashed_slices(store, &flat_slices, dedup)?
    };
    let mut file_meta: Vec<(Vec<String>, u32, u64, Vec<(u64, u32, String)>)> =
        Vec::with_capacity(prepared_files.len());
    for pf in prepared_files {
        let mut blk_meta = Vec::with_capacity(pf.hashes.len());
        for (idx, (chunk, (_, sha_hex, _))) in pf.data.chunks(BLOCK_SIZE).zip(pf.hashes.into_iter()).enumerate() {
            blk_meta.push((idx as u64, chunk.len() as u32, sha_hex));
        }
        file_meta.push((pf.comps, pf.mode, pf.size, blk_meta));
    }
    let mut own_opt = own.as_mut();
    let mut stage_root: BTreeMap<String, StageEntry> = BTreeMap::new();

    for (comps, dmode) in &dirs_to_create {
        insert_stage_dir(&mut stage_root, comps, *dmode);
    }

    let mut cursor = 0usize;
    for (comps, fmode, size, blk_meta) in file_meta {
        let mut blocks = BTreeMap::new();
        for (blk_idx, len, sha256_hex) in blk_meta {
            let (extent_id, _) = stored[cursor];
            cursor += 1;
            record_own_acquire(&mut own_opt, extent_id);
            blocks.insert(blk_idx, BlockRef { extent_id, len, sha256_hex });
        }
        let inode_id = next_inode_id;
        next_inode_id = next_inode_id.saturating_add(1);
        let file_node = build_file_node(inode_id, fmode, size, blocks, BTreeMap::new(), ts);
        insert_stage_leaf(&mut stage_root, &comps, file_node);
    }

    for (comps, target) in symlinks {
        let inode_id = next_inode_id;
        next_inode_id = next_inode_id.saturating_add(1);
        let sym_node = build_symlink_node(inode_id, target, BTreeMap::new(), ts);
        insert_stage_leaf(&mut stage_root, &comps, sym_node);
    }

    let mut touched_hl = Vec::new();
    let mut new_root = if stage_root.is_empty() {
        existing_root
    } else {
        merge_stage_dir(Some(&existing_root), None, stage_root, store, &mut own_opt, &mut next_inode_id, &mut touched_hl, ts)?
    };
    if !touched_hl.is_empty() {
        crate::hardlink_sync::recalibrate_nlinks_for_inodes(&mut new_root, &touched_hl, ts);
    }
    let _ = own_opt;

    if let Some(br) = state.branches.get_mut(branch) {
        br.tree.root = new_root;
        br.tree.next_inode_id = next_inode_id;
        if let Some(o) = own {
            br.own_extents = o;
        }
        br.usage_cache = None;
        br.meta.updated_at_ms = ts;
    }
    state.content_seq = state.content_seq.saturating_add(1);
    persist_full_checkpoint(store, state)?;
    Ok(ImportDirStats {
        dirs_created,
        files_imported,
        bytes_imported,
        dedup_hits: store.dedup_hits.saturating_sub(dedup_before),
    })
}

pub fn vol_export_to_host_dir(
    handle: &VolumeHandle,
    ref_name: &str,
    host_dir: &Path,
) -> RafsResult<usize> {
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();
    let mut symlinks: Vec<(PathBuf, String)> = Vec::new();
    let mut files: Vec<(PathBuf, u32, u64, Vec<(u64, ExtentReadMeta)>)> = Vec::new();

    let (file_arc, cache_arc) = {
        let g = handle.read();
        let tree = resolve_ref_tree(&g.state, ref_name)?;
        fn collect_export(
            node: &FsNode,
            store: &StorageState,
            out_root: &Path,
            cur_path: &str,
            dirs: &mut Vec<(PathBuf, u32)>,
            symlinks: &mut Vec<(PathBuf, String)>,
            files: &mut Vec<(PathBuf, u32, u64, Vec<(u64, ExtentReadMeta)>)>,
        ) -> RafsResult<()> {
            match &node.kind {
                NodeKind::Dir { entries } => {
                    if cur_path != "/" {
                        dirs.push((out_root.join(&cur_path[1..]), node.mode));
                    }
                    for (name, child) in entries {
                        let cp = if cur_path == "/" { format!("/{name}") } else { format!("{cur_path}/{name}") };
                        collect_export(child, store, out_root, &cp, dirs, symlinks, files)?;
                    }
                }
                NodeKind::File { size, blocks, .. } => {
                    let mut recs = Vec::with_capacity(blocks.len());
                    for (&blk_idx, bref) in blocks {
                        let rec = store
                            .extents
                            .get(&bref.extent_id)
                            .ok_or_else(|| RafsError::NotFound(format!("extent {} not found", bref.extent_id)))?
;
                        recs.push((blk_idx, ExtentReadMeta::from(rec)));
                    }
                    files.push((out_root.join(&cur_path[1..]), node.mode, *size, recs));
                }
                NodeKind::Symlink { target } => {
                    symlinks.push((out_root.join(&cur_path[1..]), target.clone()));
                }
            }
            Ok(())
        }
        collect_export(&tree.root, &g.store, host_dir, "/", &mut dirs, &mut symlinks, &mut files)?;
        (Arc::clone(&g.store.file), Arc::clone(&g.store.cache))
    };

    std::fs::create_dir_all(host_dir)?;
    for (d, _) in &dirs {
        std::fs::create_dir_all(d)?;
    }
    for (dst, target) in &symlinks {
        let _ = std::fs::remove_file(dst);
        std::os::unix::fs::symlink(target, dst)?;
    }
    let export_chunk = |out_file: &std::fs::File, size: u64, chunk_blks: &[(u64, ExtentReadMeta)]| -> RafsResult<()> {
        if chunk_blks.is_empty() {
            return Ok(());
        }
        let base_blk = chunk_blks[0].0;
        let is_dense = chunk_blks.iter().enumerate().all(|(k, (b, _))| *b == base_blk + k as u64);
        let mut by_off: Vec<(usize, u64, &ExtentReadMeta)> = chunk_blks
            .iter()
            .enumerate()
            .map(|(k, (b, r))| (k, *b, r))
            .collect();
        by_off.sort_unstable_by_key(|x| x.2.offset);

        let mut run_buf: Vec<u8> = Vec::new();
        let mut dense_buf: Vec<u8> = if is_dense {
            let end_off = ((base_blk + chunk_blks.len() as u64) * BLOCK_SIZE as u64).min(size);
            let start_off = base_blk * BLOCK_SIZE as u64;
            vec![0u8; end_off.saturating_sub(start_off) as usize]
        } else {
            Vec::new()
        };

        let mut i = 0usize;
        while i < by_off.len() {
            let run_start = by_off[i].2.offset;
            let mut alloc_end = run_start + by_off[i].2.alloc_len;
            let mut read_end = run_start + EXTENT_HEADER_SIZE as u64 + by_off[i].2.payload_len as u64;
            let mut j = i + 1;
            while j < by_off.len() {
                let next = by_off[j].2;
                let next_read_end = next.offset + EXTENT_HEADER_SIZE as u64 + next.payload_len as u64;
                let cand_read_end = read_end.max(next_read_end);
                if next.offset <= alloc_end && cand_read_end - run_start <= 256 * 1024 {
                    alloc_end = alloc_end.max(next.offset + next.alloc_len);
                    read_end = cand_read_end;
                    j += 1;
                } else {
                    break;
                }
            }
            let run_len = (read_end - run_start) as usize;
            if run_buf.len() < run_len {
                run_buf.resize(run_len, 0);
            }
            read_exact_at(&file_arc, run_start, &mut run_buf[..run_len])?;
            for &(k, blk_idx, rec) in &by_off[i..j] {
                let rel = (rec.offset - run_start) as usize;
                let used = EXTENT_HEADER_SIZE + rec.payload_len as usize;
                let payload = decode_verify_extent_slice_meta(&run_buf[rel..rel + used], *rec)?;
                let start = blk_idx.saturating_mul(BLOCK_SIZE as u64);
                if start < size {
                    let len = (payload.len() as u64).min(size - start) as usize;
                    if len > 0 {
                        if is_dense {
                            let dpos = k * BLOCK_SIZE;
                            dense_buf[dpos..dpos + len].copy_from_slice(&payload[..len]);
                        } else {
                            out_file.write_all_at(&payload[..len], start)?;
                        }
                    }
                }
            }
            i = j;
        }
        if is_dense && !dense_buf.is_empty() {
            out_file.write_all_at(&dense_buf, base_blk * BLOCK_SIZE as u64)?;
        }
        Ok(())
    };

    let _ = &cache_arc;
    files.par_iter().try_for_each(|(dst, fmode, size, recs)| -> RafsResult<()> {
        let out_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dst)?;
        out_file.set_len(*size)?;
        if recs.len() >= 256 {
            recs.par_chunks(64).try_for_each(|chunk| export_chunk(&out_file, *size, chunk))?;
        } else {
            for chunk in recs.chunks(64) {
                export_chunk(&out_file, *size, chunk)?;
            }
        }
        out_file.set_permissions(std::fs::Permissions::from_mode(*fmode & 0o7777))?;
        Ok(())
    })?;
    for (d, dmode) in dirs.iter().rev() {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(*dmode & 0o7777))?;
    }
    Ok(files.len() + symlinks.len())
}
