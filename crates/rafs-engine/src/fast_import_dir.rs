use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::dedup_index_disk::{
    lookup_dedup_sha256_on_disk, probe_live_extent_for_dedup, replay_wal_for_fast_write,
    DedupProbe, RBIN3_FLAG_DEDUP_INDEX,
};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::state::{StorageDelta, WalMutation};
use crate::tree::{count_tree_inodes, lookup_node, BlockRef};
use crate::tree_reader::read_rbin3_trees_with_head;
use crate::volume::open_volume_handle;
use crate::volume_io::{vol_import_host_dir, ImportDirStats};
use crate::wal_codec::encode_wal_mutation;
use crate::wal_replay_r12::{ImportDirBatchWalOp, ImportDirFileEntry};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    compute_crc32c, compute_sha256, encode_extent_header, hash_to_hex, normalize_path, now_ms,
    split_path_components, ExtentHeader, ExtentId, HealthState, RafsError, RafsResult, BLOCK_SIZE,
    EXTENT_HEADER_SIZE, WAL_HEADER_SIZE,
};
use rafs_storage::{
    align_up, append_wal_record_raw, open_storage_rw_header, sync_container, write_all_at,
    ExtentRecord, EXTENT_ALIGN,
};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const MAX_FAST_IMPORT_DIR_ENTRIES: usize = 64;
const MAX_FAST_IMPORT_DIR_BYTES: u64 = 256 * 1024;

pub fn try_fast_import_host_dir(
    path: &Path,
    branch: &str,
    host_dir: &Path,
    prefix: &str,
) -> RafsResult<Option<ImportDirStats>> {
    if !host_dir.exists() {
        return Err(RafsError::NotFound(format!("host dir '{}' not found", host_dir.display())));
    }
    if !host_dir.is_dir() {
        return Err(RafsError::NotADirectory(format!("'{}' is not a directory", host_dir.display())));
    }
    let norm_prefix = normalize_path(prefix)?;
    let prefix_comps = split_path_components(&norm_prefix)?;
    let mut dirs_to_create: Vec<(Vec<String>, Option<u32>)> = Vec::new();
    let mut files_to_read: Vec<(Vec<String>, PathBuf)> = Vec::new();
    let mut symlinks: Vec<(Vec<String>, String)> = Vec::new();
    if !prefix_comps.is_empty() {
        dirs_to_create.push((prefix_comps.clone(), None));
    }
    let mut est_bytes = 0u64;
    for entry in WalkDir::new(host_dir).follow_links(false) {
        let entry = entry.map_err(|e| RafsError::Io(e.to_string()))?;
        let rel = entry.path().strip_prefix(host_dir).unwrap();
        if rel.as_os_str().is_empty() { continue; }
        let mut comps = prefix_comps.clone();
        for part in rel.components() {
            comps.push(part.as_os_str().to_string_lossy().into_owned());
        }
        let ft = entry.file_type();
        if ft.is_dir() {
            let dmode = entry.metadata().ok().map(|m| m.permissions().mode() & 0o7777);
            dirs_to_create.push((comps, dmode));
        } else if ft.is_file() {
            est_bytes = est_bytes.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            files_to_read.push((comps, entry.path().to_path_buf()));
        } else if ft.is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            symlinks.push((comps, target.to_string_lossy().into_owned()));
        }
        if dirs_to_create.len() + files_to_read.len() + symlinks.len() > MAX_FAST_IMPORT_DIR_ENTRIES
            || est_bytes > MAX_FAST_IMPORT_DIR_BYTES
        {
            return Ok(None);
        }
    }

    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(&file, &sb, false, None)?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) {
        return Ok(None);
    }
    if state.dedup_enabled
        && ((hdr.flags & RBIN3_FLAG_DEDUP_INDEX) == 0 || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0)
    {
        return Ok(None);
    }
    let ckpt_br_root = state.branches.get(branch).map(|b| std::sync::Arc::clone(&b.tree.root));
    let Some(mut wal) = replay_wal_for_fast_write(
        &file, &sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved,
    )? else {
        return Ok(None);
    };
    if !state.branches.contains_key(branch) {
        return Err(RafsError::NotFound(format!("branch '{branch}' not found")));
    }
    let quota_excl_cur = if state.branches[branch].meta.quota.max_exclusive_bytes.is_some() {
        match crate::fast_quota_full::compute_fast_branch_exclusive_bytes(
            &file, &sb, &hdr, &state, &wal, &buf, &blk_slices, init_eid, ckpt_br_root.as_ref(), branch,
        )? {
            Some(cur) => Some(cur),
            None => return Ok(None),
        }
    } else {
        None
    };
    let mut checked_guards: AHashSet<String> = AHashSet::new();
    for comps in dirs_to_create.iter().map(|(c, _)| c)
        .chain(files_to_read.iter().map(|(c, _)| c))
        .chain(symlinks.iter().map(|(c, _)| c))
    {
        for d in 1..=comps.len() {
            let sub = format!("/{}", comps[..d].join("/"));
            if checked_guards.insert(sub.clone()) {
                enforce_guardrails(&mut state, branch, GuardOp::Write, &sub, None)?;
            }
        }
    }
    let br = &state.branches[branch];
    let allow_overwrite = (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) != 0
        && wal.rc_dec_uncertain_below_eid == 0
        && (br.overlay_base_snap.is_none() || !wal.uncertain_own_branches.contains(branch));
    let Some(replaced_extents) = crate::fast_quota_merge::collect_fast_import_replaced_extents(
        &br.tree, &dirs_to_create, &files_to_read, &symlinks,
        &buf, &blk_slices, allow_overwrite, MAX_FAST_IMPORT_DIR_BYTES,
    )? else {
        return Ok(None);
    };

    // Count & pre-allocate inodes deterministically for all new dirs, files, symlinks
    let mut new_dir_paths: AHashSet<String> = AHashSet::new();
    let mut alloc_dirs: Vec<(Vec<String>, Option<u32>, Option<u64>)> = Vec::new();
    let mut next_ino = br.tree.next_inode_id;
    let mut add_inodes = 0u64;
    for (comps, dmode) in &dirs_to_create {
        for d in 1..=comps.len() {
            let sub_comps = comps[..d].to_vec();
            let sub = format!("/{}", sub_comps.join("/"));
            let m = if d == comps.len() { *dmode } else { None };
            if lookup_node(&br.tree, &sub).is_err() && new_dir_paths.insert(sub) {
                let id = next_ino;
                next_ino = next_ino.saturating_add(1);
                add_inodes += 1;
                alloc_dirs.push((sub_comps, m, Some(id)));
            } else if d == comps.len() && m.is_some() {
                alloc_dirs.push((sub_comps, m, None));
            }
        }
    }
    for comps in files_to_read.iter().map(|(c, _)| c).chain(symlinks.iter().map(|(c, _)| c)) {
        for d in 1..comps.len() {
            let sub_comps = comps[..d].to_vec();
            let sub = format!("/{}", sub_comps.join("/"));
            if lookup_node(&br.tree, &sub).is_err() && new_dir_paths.insert(sub) {
                let id = next_ino;
                next_ino = next_ino.saturating_add(1);
                add_inodes += 1;
                alloc_dirs.push((sub_comps, None, Some(id)));
            }
        }
        if lookup_node(&br.tree, &format!("/{}", comps.join("/"))).is_err() {
            add_inodes += 1;
        }
    }
    if let Some(max_inodes) = br.meta.quota.max_inodes {
        let req = count_tree_inodes(&br.tree.root).saturating_add(add_inodes);
        if req > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: branch.to_string(), limit: max_inodes, requested: req,
            });
        }
    }

    let is_overlay = br.overlay_base_snap.is_some();
    let dedup_before = wal.dedup_hits;
    let mut new_extents: AHashMap<ExtentId, ExtentRecord> = AHashMap::new();
    let mut new_order: Vec<ExtentId> = Vec::new();
    let mut local_dedup: AHashMap<String, ExtentId> = AHashMap::new();
    let mut local_own = if is_overlay { br.own_extents.clone() } else { Default::default() };
    let mut refcount_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();
    let mut own_delta_map: BTreeMap<ExtentId, i64> = BTreeMap::new();

    let first_off = align_up(wal.next_off, EXTENT_ALIGN);
    let mut batch_buf: Vec<u8> = Vec::new();
    let mut bytes_imported = 0u64;
    let mut file_entries: Vec<ImportDirFileEntry> = Vec::with_capacity(files_to_read.len());

    for (comps, fpath) in &files_to_read {
        let data = std::fs::read(fpath)?;
        let fmode = std::fs::metadata(fpath).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o644);
        let size = data.len() as u64;
        bytes_imported = bytes_imported.saturating_add(size);
        let mut blks: Vec<(u64, BlockRef)> = Vec::new();
        for (idx, chunk) in data.chunks(BLOCK_SIZE).enumerate() {
            let sha = compute_sha256(chunk);
            let sha_hex = hash_to_hex(&sha);
            let crc = compute_crc32c(chunk);
            let eid = if state.dedup_enabled {
                if let Some(&e) = local_dedup.get(&sha_hex) {
                    if let Some(rec) = new_extents.get_mut(&e) { rec.refcount += 1; }
                    wal.dedup_hits += 1;
                    wal.dedup_saved += chunk.len() as u64;
                    e
                } else {
                    let cand = match wal.wal_dedup.get(&sha_hex) {
                        Some(&e) => Some(e),
                        None => lookup_dedup_sha256_on_disk(&file, &sb, &hdr, &sha)?,
                    };
                    let mut hit = None;
                    if let Some(e) = cand {
                        match probe_live_extent_for_dedup(&file, &sb, &hdr, e, &wal)? {
                            DedupProbe::Live(rec)
                                if rec.sha256_hex == sha_hex && rec.payload_len == chunk.len() as u32 =>
                            {
                                hit = Some(e);
                            }
                            DedupProbe::Uncertain => return Ok(None),
                            _ => {}
                        }
                    }
                    if let Some(e) = hit {
                        *refcount_delta_map.entry(e).or_insert(0) += 1;
                        wal.dedup_hits += 1;
                        wal.dedup_saved += chunk.len() as u64;
                        e
                    } else {
                        let e = wal.next_eid;
                        wal.next_eid += 1;
                        let off = align_up(wal.next_off, EXTENT_ALIGN);
                        let alloc_len = align_up((EXTENT_HEADER_SIZE + chunk.len()) as u64, EXTENT_ALIGN);
                        let rel = (off - first_off) as usize;
                        if batch_buf.len() < rel { batch_buf.resize(rel, 0); }
                        let eh = ExtentHeader { extent_id: e, payload_len: chunk.len() as u32, crc32c: crc, sha256: sha, flags: 0 };
                        batch_buf.extend_from_slice(&encode_extent_header(&eh));
                        batch_buf.extend_from_slice(chunk);
                        wal.next_off = off + alloc_len;
                        new_extents.insert(e, ExtentRecord {
                            id: e, offset: off, alloc_len, payload_len: chunk.len() as u32,
                            crc32c: crc, sha256_hex: sha_hex.clone(), refcount: 1,
                        });
                        new_order.push(e);
                        local_dedup.insert(sha_hex.clone(), e);
                        e
                    }
                }
            } else {
                let e = wal.next_eid;
                wal.next_eid += 1;
                let off = align_up(wal.next_off, EXTENT_ALIGN);
                let alloc_len = align_up((EXTENT_HEADER_SIZE + chunk.len()) as u64, EXTENT_ALIGN);
                let rel = (off - first_off) as usize;
                if batch_buf.len() < rel { batch_buf.resize(rel, 0); }
                let eh = ExtentHeader { extent_id: e, payload_len: chunk.len() as u32, crc32c: crc, sha256: sha, flags: 0 };
                batch_buf.extend_from_slice(&encode_extent_header(&eh));
                batch_buf.extend_from_slice(chunk);
                wal.next_off = off + alloc_len;
                new_extents.insert(e, ExtentRecord {
                    id: e, offset: off, alloc_len, payload_len: chunk.len() as u32,
                    crc32c: crc, sha256_hex: sha_hex.clone(), refcount: 1,
                });
                new_order.push(e);
                e
            };
            if is_overlay { *local_own.entry(eid).or_insert(0) += 1; *own_delta_map.entry(eid).or_insert(0) += 1; }
            blks.push((idx as u64, BlockRef { extent_id: eid, len: chunk.len() as u32, sha256_hex: sha_hex }));
        }
        let inode_id = match lookup_node(&br.tree, &format!("/{}", comps.join("/"))) {
            Ok(existing) => existing.inode_id,
            Err(_) => { let id = next_ino; next_ino = next_ino.saturating_add(1); id }
        };
        file_entries.push(ImportDirFileEntry { comps: comps.clone(), inode_id, mode: fmode, size, blocks: blks });
    }

    if !replaced_extents.is_empty() {
        crate::fast_quota_merge::release_fast_import_replaced_extents(
            is_overlay, &mut local_own, &mut own_delta_map, &mut refcount_delta_map, &replaced_extents,
        );
    }
    let mut sym_entries = Vec::with_capacity(symlinks.len());
    for (comps, target) in symlinks {
        let inode_id = next_ino;
        next_ino = next_ino.saturating_add(1);
        sym_entries.push((comps, target, inode_id));
    }

    let ts = now_ms();
    let cseq = state.content_seq.saturating_add(1);
    let upserted_extents: Vec<ExtentRecord> = new_order.into_iter().filter_map(|e| new_extents.remove(&e)).collect();
    if let (Some(limit), Some(cur_excl)) = (state.branches[branch].meta.quota.max_exclusive_bytes, quota_excl_cur) {
        let add_excl: u64 = upserted_extents.iter().map(|r| r.payload_len as u64).sum();
        let Some(freed_excl) = crate::fast_quota_merge::compute_freed_solo_bytes_for_import(
            &file, &sb, &hdr, &wal, &refcount_delta_map, &replaced_extents,
        )? else {
            return Ok(None);
        };
        let req = cur_excl.saturating_sub(freed_excl).saturating_add(add_excl);
        if req > limit {
            return Err(RafsError::QuotaExceeded { branch: branch.to_string(), limit, requested: req });
        }
    }
    let refcount_deltas: Vec<(ExtentId, i64)> = refcount_delta_map.into_iter().filter(|&(_, d)| d != 0).collect();
    let dedup_hits = wal.dedup_hits.saturating_sub(dedup_before);
    let storage_delta = if upserted_extents.is_empty() && refcount_deltas.is_empty() && dedup_hits == 0 {
        None
    } else {
        Some(StorageDelta {
            upserted_extents, removed_extents: Vec::new(), free_slots: None,
            next_extent_id: wal.next_eid, dedup_hits: wal.dedup_hits,
            dedup_saved_bytes: wal.dedup_saved, refcount_deltas,
        })
    };
    let wal_mut = WalMutation::ImportDirBatch(Box::new(ImportDirBatchWalOp {
        branch: branch.to_string(),
        dirs: alloc_dirs,
        files: file_entries,
        symlinks: sym_entries,
        next_inode_id: next_ino,
        updated_at_ms: ts,
        content_seq: cseq,
        storage_delta,
        own_extents_delta: own_delta_map.into_iter().filter(|&(_, d)| d != 0).collect(),
    }));
    let payload = encode_wal_mutation(&wal_mut)?;
    let frame_size = WAL_HEADER_SIZE as u64 + payload.len() as u64 + 4;
    let wal_end = sb.wal_region_offset + sb.wal_region_size;
    if wal.valid_end_offset.saturating_add(frame_size).saturating_add(4) > wal_end {
        return Ok(None);
    }
    if !batch_buf.is_empty() {
        write_all_at(&file, first_off, &batch_buf)?;
        sync_container(&file)?;
    }
    match append_wal_record_raw(
        &file, &sb, wal.valid_end_offset, wal.max_tx.saturating_add(1), wal.last_seq.saturating_add(1), &payload,
    ) {
        Ok(Some(_)) => Ok(Some(ImportDirStats {
            dirs_created: dirs_to_create.len(),
            files_imported: files_to_read.len(),
            bytes_imported,
            dedup_hits,
        })),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn import_host_dir_fast(
    path: &Path,
    branch: &str,
    host_dir: &Path,
    prefix: &str,
) -> RafsResult<ImportDirStats> {
    if let Some(stats) = try_fast_import_host_dir(path, branch, host_dir, prefix)? {
        return Ok(stats);
    }
    let (vol, _) = open_volume_handle(path)?;
    vol_import_host_dir(&vol, branch, host_dir, prefix)
}
