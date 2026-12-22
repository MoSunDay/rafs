use crate::bin_wire::{
    push_bytes, push_hash32, push_u32, read_hash32_hex, read_string, read_u32, read_u8, take,
};
use crate::state::{
    ensure_writable, persist_full_checkpoint, push_audit, resolve_ref_tree, BranchRecord,
    SnapshotRecord, VolumeState,
};
use crate::transfer::{ExportReport, ImportReport};
use crate::transfer_wire::{
    collect_sha_to_extent_fast, decode_tree_v2, encode_tree_v2, max_tree_inode, rebind_with_map,
    verify_tree_parallel,
};
use crate::tree::{FsNode, FsTree, NodeKind};
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    EXTENT_HEADER_SIZE,
    compute_crc32c, compute_sha256, hash_to_hex, hex_to_hash, now_ms, validate_ref_name, AuditOp,
    BranchMeta, ExtentId, Hash32, QuotaPolicy, RafsError, RafsResult, SnapshotMeta,
};
use rafs_storage::{
    dec_ref, decode_verify_extent_slice_full, put_extents_batch_prehashed, read_exact_at,
    ExtentRecord, PrehashedBlock, StorageState,
};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub const TRANSFER_V2_MAGIC: &[u8; 10] = b"RAFSDELTA2";


fn unique_file_extent_count(blocks: &BTreeMap<u64, crate::tree::BlockRef>) -> usize {
    if blocks.len() <= 1 {
        return blocks.len();
    }
    let mut first_sha: Option<&str> = None;
    let mut all_same = true;
    for b in blocks.values() {
        match first_sha {
            None => first_sha = Some(b.sha256_hex.as_str()),
            Some(s) if s == b.sha256_hex.as_str() => {}
            Some(_) => {
                all_same = false;
                break;
            }
        }
    }
    if all_same {
        return 1;
    }
    let mut uniq: AHashSet<&str> = AHashSet::with_capacity(blocks.len());
    for b in blocks.values() {
        uniq.insert(b.sha256_hex.as_str());
    }
    uniq.len()
}

fn collect_subtree_shas_ref<'a>(node: &'a FsNode, out: &mut AHashMap<&'a str, ExtentId>) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                out.entry(blk.sha256_hex.as_str()).or_insert(blk.extent_id);
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                collect_subtree_shas_ref(child, out);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

fn collect_incremental_diff_extents<'a>(
    base: &'a Arc<FsNode>,
    target: &'a Arc<FsNode>,
    changed_candidates: &mut AHashMap<&'a str, ExtentId>,
    skipped_pruned: &mut usize,
) {
    if Arc::ptr_eq(base, target) || base.tree_hash == target.tree_hash {
        match &target.kind {
            NodeKind::File { blocks, .. } => *skipped_pruned += unique_file_extent_count(blocks),
            NodeKind::Dir { entries } => *skipped_pruned += entries.len(),
            NodeKind::Symlink { .. } => {}
        }
        return;
    }
    match (&base.kind, &target.kind) {
        (NodeKind::Dir { entries: b_ent }, NodeKind::Dir { entries: t_ent }) => {
            for (name, t_child) in t_ent {
                if let Some(b_child) = b_ent.get(name) {
                    collect_incremental_diff_extents(b_child, t_child, changed_candidates, skipped_pruned);
                } else {
                    collect_subtree_shas_ref(t_child, changed_candidates);
                }
            }
        }
        (NodeKind::File { blocks: b_blks, .. }, NodeKind::File { blocks: t_blks, .. }) => {
            let mut b_shas: AHashSet<&str> = AHashSet::with_capacity(b_blks.len());
            for blk in b_blks.values() {
                b_shas.insert(blk.sha256_hex.as_str());
            }
            let mut local_skipped: AHashSet<&str> = AHashSet::new();
            for blk in t_blks.values() {
                let s = blk.sha256_hex.as_str();
                if b_shas.contains(s) {
                    local_skipped.insert(s);
                } else {
                    changed_candidates.entry(s).or_insert(blk.extent_id);
                }
            }
            *skipped_pruned += local_skipped.len();
        }
        _ => {
            collect_subtree_shas_ref(target, changed_candidates);
        }
    }
}

fn find_shas_in_tree<'a>(
    node: &'a FsNode,
    need: &AHashSet<&str>,
    found: &mut AHashSet<&'a str>,
) {
    if found.len() >= need.len() {
        return;
    }
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                let s = blk.sha256_hex.as_str();
                if need.contains(s) {
                    found.insert(s);
                    if found.len() >= need.len() {
                        return;
                    }
                }
            }
        }
        NodeKind::Dir { entries } => {
            for child in entries.values() {
                find_shas_in_tree(child, need, found);
                if found.len() >= need.len() {
                    return;
                }
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub fn export_stream_v2(
    store: &StorageState,
    state: &mut VolumeState,
    target_ref: &str,
    base_ref: Option<&str>,
    out_path: &Path,
) -> RafsResult<ExportReport> {
    let target_tree = resolve_ref_tree(state, target_ref)?.clone();
    let mut to_export: Vec<(String, &ExtentRecord)> = Vec::new();
    let mut skipped_base = 0usize;
    let base_root_hash: Option<String> = match base_ref {
        Some(bname) => {
            let btree = resolve_ref_tree(state, bname)?;
            let bhash = btree.root.tree_hash.clone();
            let mut candidates: AHashMap<&str, ExtentId> = AHashMap::new();
            collect_incremental_diff_extents(
                &btree.root,
                &target_tree.root,
                &mut candidates,
                &mut skipped_base,
            );
            let mut ambiguous: AHashSet<&str> = AHashSet::new();
            let mut resolved: Vec<(&str, &ExtentRecord)> = Vec::with_capacity(candidates.len());
            for (sha_hex, eid) in candidates {
                let rec = store
                    .extents
                    .get(&eid)
                    .ok_or_else(|| RafsError::NotFound(format!("extent {eid} not found")))?;
                if !state.dedup_enabled || rec.refcount > 1 {
                    ambiguous.insert(sha_hex);
                }
                resolved.push((sha_hex, rec));
            }
            let mut present_in_base: AHashSet<&str> = AHashSet::new();
            if !ambiguous.is_empty() {
                find_shas_in_tree(&btree.root, &ambiguous, &mut present_in_base);
            }
            to_export.reserve(resolved.len());
            for (sha_hex, rec) in resolved {
                if present_in_base.contains(sha_hex) {
                    skipped_base += 1;
                    continue;
                }
                to_export.push((sha_hex.to_string(), rec));
            }
            Some(bhash)
        }
        None => {
            let mut target_shas = AHashMap::new();
            collect_sha_to_extent_fast(&target_tree.root, &mut target_shas);
            to_export.reserve(target_shas.len());
            for (sha_hex, eid) in target_shas {
                let rec = store
                    .extents
                    .get(&eid)
                    .ok_or_else(|| RafsError::NotFound(format!("extent {eid} not found")))?;
                to_export.push((sha_hex, rec));
            }
            None
        }
    };
    to_export.sort_unstable_by(|a, b| a.1.offset.cmp(&b.1.offset).then_with(|| a.0.cmp(&b.0)));

    let mut manifest = Vec::with_capacity(128 + to_export.len() * 40);
    push_bytes(&mut manifest, target_ref.as_bytes());
    push_hash32(&mut manifest, &target_tree.root.tree_hash)?;
    match &base_root_hash {
        Some(bh) => {
            manifest.push(1);
            push_hash32(&mut manifest, bh)?;
        }
        None => manifest.push(0),
    }
    manifest.push(if base_ref.is_some() { 1 } else { 0 });
    encode_tree_v2(&mut manifest, &target_tree)?;
    push_u32(&mut manifest, to_export.len() as u32);
    let mut total_payload = 0usize;
    for (sha_hex, rec) in &to_export {
        let sha = hex_to_hash(sha_hex)?;
        manifest.extend_from_slice(&sha);
        push_u32(&mut manifest, rec.payload_len);
        push_u32(&mut manifest, rec.crc32c);
        total_payload += rec.payload_len as usize;
    }

    let payload_start = 14 + manifest.len() + 32;
    let mut stream = vec![0u8; payload_start + total_payload];
    stream[..10].copy_from_slice(TRANSFER_V2_MAGIC);
    stream[10..14].copy_from_slice(&(manifest.len() as u32).to_le_bytes());
    stream[14..14 + manifest.len()].copy_from_slice(&manifest);
    let seal = compute_sha256(&stream[..14 + manifest.len()]);
    let seal_hex = hash_to_hex(&seal);
    stream[14 + manifest.len()..payload_start].copy_from_slice(&seal);

    // Coalesced 256 KiB parallel sequential read+verify straight into final archive buffer!
    const MAX_EXPORT_RUN: u64 = 256 * 1024;
    let mut runs: Vec<(u64, u64, u64, Vec<(&ExtentRecord, &mut [u8])>)> = Vec::new();
    let mut rem = &mut stream[payload_start..];
    for &(_, rec) in &to_export {
        let (head, tail) = rem.split_at_mut(rec.payload_len as usize);
        rem = tail;
        let rec_read_end = rec.offset + EXTENT_HEADER_SIZE as u64 + rec.payload_len as u64;
        let can_merge = runs.last().map(|(rs, ae, re, _)| {
            rec.offset <= *ae && rec.offset >= *rs && (*re).max(rec_read_end) - *rs <= MAX_EXPORT_RUN
        }).unwrap_or(false);
        if can_merge {
            let last = runs.last_mut().unwrap();
            last.1 = last.1.max(rec.offset + rec.alloc_len);
            last.2 = last.2.max(rec_read_end);
            last.3.push((rec, head));
        } else {
            runs.push((rec.offset, rec.offset + rec.alloc_len, rec_read_end, vec![(rec, head)]));
        }
    }
    runs.into_par_iter().try_for_each_init(
        || vec![0u8; MAX_EXPORT_RUN as usize],
        |run_buf, (run_start, _, read_end, items)| -> RafsResult<()> {
            let need = (read_end - run_start) as usize;
            if run_buf.len() < need {
                run_buf.resize(need, 0);
            }
            read_exact_at(&store.file, run_start, &mut run_buf[..need])?;
            for (rec, dst) in items {
                let rel = (rec.offset - run_start) as usize;
                let used = EXTENT_HEADER_SIZE + rec.payload_len as usize;
                let payload = decode_verify_extent_slice_full(&run_buf[rel..rel + used], rec)?;
                dst.copy_from_slice(payload);
            }
            Ok(())
        },
    )?;
    let verified_chunks_len = to_export.len();

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &stream)?;
    push_audit(
        state,
        target_ref,
        None,
        AuditOp::Export,
        Some(out_path.display().to_string()),
        None,
        Some(target_tree.root.tree_hash.clone()),
        format!(
            "exported {} extents (v2, incremental={}, skipped_base={})",
            verified_chunks_len,
            base_ref.is_some(),
            skipped_base
        ),
    );
    Ok(ExportReport {
        source_ref: target_ref.to_string(),
        base_ref: base_ref.map(|s| s.to_string()),
        is_incremental: base_ref.is_some(),
        exported_extents: verified_chunks_len,
        skipped_base_extents: skipped_base,
        archive_bytes: stream.len() as u64,
        archive_sha256: seal_hex,
    })
}

fn find_root_by_hash(state: &VolumeState, want: &str) -> Option<Arc<FsNode>> {
    if let Some(b) = state.branches.values().find(|b| b.tree.root.tree_hash == want) {
        return Some(Arc::clone(&b.tree.root));
    }
    state.snapshots.values().find(|s| s.tree.root.tree_hash == want).map(|s| Arc::clone(&s.tree.root))
}

fn has_root_hash(state: &VolumeState, want: &str) -> bool {
    find_root_by_hash(state, want).is_some()
}

pub fn import_stream_v2(
    store: &mut StorageState,
    state: &mut VolumeState,
    raw: &[u8],
    in_path: &Path,
    import_as_name: &str,
    as_branch: bool,
) -> RafsResult<ImportReport> {
    ensure_writable(store, state)?;
    validate_ref_name(import_as_name)?;
    if state.branches.contains_key(import_as_name) || state.snapshots.contains_key(import_as_name) {
        return Err(RafsError::AlreadyExists(format!("ref '{import_as_name}' already exists")));
    }
    if raw.len() < 14 + 32 {
        return Err(RafsError::Corruption("truncated delta2 archive".into()));
    }
    let mlen = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
    let sig_start = 14usize.checked_add(mlen).ok_or_else(|| RafsError::Corruption("delta2 overflow".into()))?;
    let payload_start = sig_start.checked_add(32).ok_or_else(|| RafsError::Corruption("delta2 overflow".into()))?;
    if payload_start > raw.len() {
        return Err(RafsError::Corruption("truncated delta2 manifest".into()));
    }
    if &raw[sig_start..payload_start] != compute_sha256(&raw[..sig_start]).as_slice() {
        return Err(RafsError::Corruption("delta2 manifest SHA-256 verification failed".into()));
    }

    let mbuf = &raw[14..sig_start];
    let mut pos = 0usize;
    let source_ref = read_string(mbuf, &mut pos)?;
    let target_root_hash = read_hash32_hex(mbuf, &mut pos)?;
    let base_root_hash = if read_u8(mbuf, &mut pos)? != 0 {
        Some(read_hash32_hex(mbuf, &mut pos)?)
    } else {
        None
    };
    let is_incremental = read_u8(mbuf, &mut pos)? != 0;
    if is_incremental {
        let bh = base_root_hash
            .as_deref()
            .ok_or_else(|| RafsError::Corruption("incremental archive missing base_root_hash".into()))?;
        if !has_root_hash(state, bh) {
            return Err(RafsError::Conflict(format!(
                "broken incremental chain: required base root_hash '{bh}' not found on destination volume"
            )));
        }
    }
    let tree = if raw.starts_with(crate::fast_export_wire::TRANSFER_V3_MAGIC) {
        let bh = base_root_hash
            .as_deref()
            .ok_or_else(|| RafsError::Corruption("delta3 archive missing base_root_hash".into()))?;
        let base_root = find_root_by_hash(state, bh).ok_or_else(|| {
            RafsError::Conflict(format!("delta3 base root_hash '{bh}' not found on destination volume"))
        })?;
        crate::fast_export_wire::decode_tree_v3(mbuf, &mut pos, &base_root)?
    } else {
        decode_tree_v2(mbuf, &mut pos)?
    };
    let ext_cnt = read_u32(mbuf, &mut pos)? as usize;
    let mut ext_specs: Vec<(Hash32, u32, usize, usize)> = Vec::with_capacity(ext_cnt);
    let mut cursor = payload_start;
    for _ in 0..ext_cnt {
        let sha: Hash32 = take(mbuf, &mut pos, 32)?.try_into().unwrap();
        let plen = read_u32(mbuf, &mut pos)?;
        let crc = read_u32(mbuf, &mut pos)?;
        let end = cursor.checked_add(plen as usize).ok_or_else(|| RafsError::Corruption("delta2 payload overflow".into()))?;
        if end > raw.len() {
            return Err(RafsError::Corruption("truncated extent payload in delta2 archive".into()));
        }
        ext_specs.push((sha, crc, cursor, end));
        cursor = end;
    }
    if cursor != raw.len() {
        return Err(RafsError::Corruption(format!(
            "unexpected trailing bytes in delta2 archive: cursor={} len={}",
            cursor,
            raw.len()
        )));
    }

    let verified: Vec<PrehashedBlock> = ext_specs
        .par_iter()
        .map(|&(sha, crc, start, end)| {
            let slice = &raw[start..end];
            if compute_crc32c(slice) != crc || compute_sha256(slice) != sha {
                return Err(RafsError::Corruption(format!(
                    "corrupted extent '{}' inside delta2 archive",
                    hash_to_hex(&sha)
                )));
            }
            Ok(PrehashedBlock {
                data: slice.to_vec(),
                sha,
                sha_hex: hash_to_hex(&sha),
                crc,
            })
        })
        .collect::<RafsResult<Vec<_>>>()?;

    let base_sha_map: Option<AHashMap<String, (ExtentId, u32)>> = if is_incremental && !state.dedup_enabled {
        let mut m = AHashMap::with_capacity(store.extents.len());
        for rec in store.extents.values() {
            if rec.refcount > 0 {
                m.entry(rec.sha256_hex.clone()).or_insert((rec.id, rec.payload_len));
            }
        }
        Some(m)
    } else {
        None
    };

    let batch_res = put_extents_batch_prehashed(store, &verified, state.dedup_enabled)?;
    let mut imported_cnt = 0usize;
    let mut reused_cnt = 0usize;
    let mut sha_to_eid: AHashMap<String, (ExtentId, u32)> = AHashMap::with_capacity(verified.len());
    let mut batch_eids: Vec<ExtentId> = Vec::with_capacity(batch_res.len());
    for (blk, (eid, hit)) in verified.iter().zip(batch_res.iter()) {
        if *hit { reused_cnt += 1; } else { imported_cnt += 1; }
        batch_eids.push(*eid);
        sha_to_eid.insert(blk.sha_hex.clone(), (*eid, blk.data.len() as u32));
    }

    let mut acquired = Vec::new();
    let new_root = match rebind_with_map(&tree.root, store, &sha_to_eid, base_sha_map.as_ref(), &mut acquired, &mut reused_cnt) {
        Ok(r) => r,
        Err(e) => {
            for eid in acquired { let _ = dec_ref(store, eid); }
            for eid in batch_eids { let _ = dec_ref(store, eid); }
            return Err(e);
        }
    };
    for eid in batch_eids {
        let _ = dec_ref(store, eid);
    }

    let safe_next_ino = tree.next_inode_id.max(max_tree_inode(&new_root).saturating_add(1));
    let rebound_tree = FsTree { root: new_root, next_inode_id: safe_next_ino };
    let hash_errs = verify_tree_parallel(&rebound_tree.root);
    if !hash_errs.is_empty() || rebound_tree.root.tree_hash != target_root_hash {
        for eid in acquired { let _ = dec_ref(store, eid); }
        return Err(RafsError::Corruption(format!(
            "imported tree failed Merkle integrity check: target={} actual={} errs={:?}",
            target_root_hash, rebound_tree.root.tree_hash, hash_errs
        )));
    }
    let root_hash = rebound_tree.root.tree_hash.clone();
    let ts = now_ms();
    if as_branch {
        state.branches.insert(import_as_name.to_string(), BranchRecord {
            meta: BranchMeta {
                name: import_as_name.to_string(),
                parent_branch: None,
                base_snapshot_seq: 0,
                base_tree_hash: root_hash.clone(),
                created_at_ms: ts,
                updated_at_ms: ts,
                quota: QuotaPolicy::default(),
                lease: None,
                pinned: false,
                labels: BTreeMap::from([("imported_from".into(), source_ref)]),
            },
            tree: rebound_tree,
            ancestor_snapshots: Vec::new(),
            overlay_base_snap: None,
            own_extents: crate::branch_accounting::OwnExtentMap::new(),
            usage_cache: None,
        });
    } else {
        let seq = state.next_snapshot_seq;
        state.next_snapshot_seq = state.next_snapshot_seq.saturating_add(1);
        state.snapshots.insert(import_as_name.to_string(), SnapshotRecord {
            meta: SnapshotMeta {
                name: import_as_name.to_string(),
                snapshot_seq: seq,
                root_content_seq: state.content_seq,
                created_at_ms: ts,
                source_branch: source_ref,
                root_hash: root_hash.clone(),
                pinned: false,
                is_safety_snapshot: false,
                application_consistent: false,
                labels: BTreeMap::from([("imported".into(), "true".into())]),
            },
            cached_inode_count: crate::tree::count_tree_inodes(&rebound_tree.root),
            tree: rebound_tree,
            overlay_base_snap: None,
            own_extents: crate::branch_accounting::OwnExtentMap::new(),
        });
    }
    push_audit(
        state,
        import_as_name,
        None,
        AuditOp::Import,
        Some(in_path.display().to_string()),
        None,
        Some(root_hash.clone()),
        format!(
            "imported '{}' (v2, as_branch={}, incremental={}, new_extents={}, reused={})",
            import_as_name, as_branch, is_incremental, imported_cnt, reused_cnt
        ),
    );
    persist_full_checkpoint(store, state)?;
    Ok(ImportReport {
        imported_name: import_as_name.to_string(),
        as_branch,
        is_incremental,
        root_hash,
        imported_extents: imported_cnt,
        reused_extents: reused_cnt,
    })
}
