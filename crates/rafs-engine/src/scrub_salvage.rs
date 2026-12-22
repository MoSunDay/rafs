use crate::state::{push_audit, resolve_ref_tree, VolumeState};
use crate::tree::{FsNode, NodeKind};
use rafs_core::{now_ms, AuditOp, ExtentId, HealthState, RafsResult, BLOCK_SIZE, EXTENT_HEADER_SIZE};
use rafs_storage::{
    decode_verify_extent_slice_full, persist_degraded_ro, read_exact_at,
    read_extent_into_buf_verified_full, ExtentRecord, StorageState,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};

const SALVAGE_COALESCE_MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorruptBlastRadius {
    pub extent_id: ExtentId,
    pub error: String,
    pub affected_refs: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubReport {
    pub checked_extents: usize,
    pub healthy_extents: usize,
    pub corrupted: Vec<CorruptBlastRadius>,
    pub latched_degraded_ro: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SalvageReport {
    pub ref_name: String,
    pub output_dir: String,
    pub salvaged_files: Vec<String>,
    pub skipped_corrupted: Vec<(String, String)>,
    pub bytes_salvaged: u64,
}

fn index_extent_references(
    node: &FsNode,
    ref_label: &str,
    path: &str,
    target_ids: &BTreeSet<ExtentId>,
    index: &mut BTreeMap<ExtentId, BTreeSet<(String, String)>>,
) {
    match &node.kind {
        NodeKind::File { blocks, .. } => {
            for blk in blocks.values() {
                if target_ids.contains(&blk.extent_id) {
                    index
                        .entry(blk.extent_id)
                        .or_default()
                        .insert((ref_label.to_string(), path.to_string()));
                }
            }
        }
        NodeKind::Dir { entries } => {
            for (name, child) in entries {
                let cp = if path == "/" {
                    format!("/{name}")
                } else {
                    format!("{path}/{name}")
                };
                index_extent_references(child, ref_label, &cp, target_ids, index);
            }
        }
        NodeKind::Symlink { .. } => {}
    }
}

pub fn run_scrub(store: &mut StorageState, state: &mut VolumeState) -> RafsResult<ScrubReport> {
    let records: Vec<&ExtentRecord> = store.extents.values().collect();
    let checked_extents = records.len();

    let raw_corrupted = crate::fsck::verify_extents_coalesced_parallel(&store.file, &records);

    let healthy = checked_extents.saturating_sub(raw_corrupted.len());
    let mut corrupted = Vec::with_capacity(raw_corrupted.len());

    if !raw_corrupted.is_empty() {
        let target_ids: BTreeSet<ExtentId> = raw_corrupted.iter().map(|(eid, _)| *eid).collect();
        let mut ref_index: BTreeMap<ExtentId, BTreeSet<(String, String)>> = BTreeMap::new();
        for (name, br) in &state.branches {
            index_extent_references(
                &br.tree.root,
                &format!("branch:{name}"),
                "/",
                &target_ids,
                &mut ref_index,
            );
        }
        for (name, sn) in &state.snapshots {
            index_extent_references(
                &sn.tree.root,
                &format!("snapshot:{name}"),
                "/",
                &target_ids,
                &mut ref_index,
            );
        }
        for (eid, err) in raw_corrupted {
            let affected = ref_index
                .get(&eid)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            corrupted.push(CorruptBlastRadius {
                extent_id: eid,
                error: err,
                affected_refs: affected,
            });
        }
    }

    let mut latched_degraded_ro = store.superblock.degraded_ro;
    if !corrupted.is_empty() {
        let reason = format!(
            "scrub detected {} corrupted extent(s): {:?}",
            corrupted.len(),
            corrupted.iter().map(|c| c.extent_id).collect::<Vec<_>>()
        );
        state.health = HealthState::DegradedReadOnly {
            reason: reason.clone(),
            detected_at_ms: now_ms(),
        };
        push_audit(
            state,
            "main",
            None,
            AuditOp::ScrubCorruption,
            None,
            None,
            None,
            reason,
        );
        persist_degraded_ro(store)?;
        latched_degraded_ro = true;
    }

    Ok(ScrubReport {
        checked_extents,
        healthy_extents: healthy,
        corrupted,
        latched_degraded_ro,
    })
}

struct SalvageFileTask {
    rel_path: String,
    dst: PathBuf,
    size: u64,
    mode: u32,
    blocks: Vec<(u64, ExtentRecord)>,
}

struct SalvagePlan {
    dirs: Vec<(PathBuf, u32)>,
    symlinks: Vec<(String, PathBuf, String)>,
    files: Vec<SalvageFileTask>,
    skipped_corrupted: Vec<(String, String)>,
}

fn collect_salvage_plan(
    node: &FsNode,
    store: &StorageState,
    out_dir: &Path,
    path: &str,
    plan: &mut SalvagePlan,
) {
    match &node.kind {
        NodeKind::Dir { entries } => {
            if path != "/" {
                plan.dirs.push((out_dir.join(&path[1..]), node.mode));
            }
            for (name, child) in entries {
                let cp = if path == "/" {
                    format!("/{name}")
                } else {
                    format!("{path}/{name}")
                };
                collect_salvage_plan(child, store, out_dir, &cp, plan);
            }
        }
        NodeKind::File { size, blocks, .. } => {
            let mut blk_recs = Vec::with_capacity(blocks.len());
            for (&blk_idx, bref) in blocks {
                match store.extents.get(&bref.extent_id) {
                    Some(rec) => blk_recs.push((blk_idx, rec.clone())),
                    None => {
                        plan.skipped_corrupted.push((
                            path.to_string(),
                            format!("not found: extent {} not found", bref.extent_id),
                        ));
                        return;
                    }
                }
            }
            blk_recs.sort_unstable_by_key(|(_, r)| r.offset);
            plan.files.push(SalvageFileTask {
                rel_path: path.to_string(),
                dst: out_dir.join(&path[1..]),
                size: *size,
                mode: node.mode,
                blocks: blk_recs,
            });
        }
        NodeKind::Symlink { target } => {
            plan.symlinks
                .push((path.to_string(), out_dir.join(&path[1..]), target.clone()));
        }
    }
}

fn salvage_single_file(file: &File, task: &SalvageFileTask) -> Result<(String, u64), (String, String)> {
    let out_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&task.dst)
        .map_err(|e| (task.rel_path.clone(), format!("io error: {e}")))?;
    if let Err(e) = out_file.set_len(task.size) {
        drop(out_file);
        let _ = std::fs::remove_file(&task.dst);
        return Err((task.rel_path.clone(), format!("io error: {e}")));
    }
    let fail = |out_f: File, msg: String| {
        drop(out_f);
        let _ = std::fs::remove_file(&task.dst);
        Err((task.rel_path.clone(), msg))
    };

    let mut run_buf: Vec<u8> = Vec::new();
    let mut single_buf: Vec<u8> = Vec::new();
    let blocks = &task.blocks;
    let mut i = 0usize;
    while i < blocks.len() {
        let mut j = i + 1;
        let run_start = blocks[i].1.offset;
        let mut alloc_end = run_start + blocks[i].1.alloc_len;
        let mut read_end = run_start + EXTENT_HEADER_SIZE as u64 + blocks[i].1.payload_len as u64;
        while j < blocks.len() {
            let next = &blocks[j].1;
            let next_alloc_end = next.offset + next.alloc_len;
            let next_read_end = next.offset + EXTENT_HEADER_SIZE as u64 + next.payload_len as u64;
            if next.offset == alloc_end && (next_read_end - run_start) <= SALVAGE_COALESCE_MAX_BYTES {
                alloc_end = next_alloc_end;
                read_end = read_end.max(next_read_end);
                j += 1;
            } else {
                break;
            }
        }

        if j - i >= 2 {
            let run_len = (read_end - run_start) as usize;
            if run_buf.len() < run_len {
                run_buf.resize(run_len, 0);
            }
            if let Err(e) = read_exact_at(file, run_start, &mut run_buf[..run_len]) {
                return fail(out_file, e.to_string());
            }
            for (blk_idx, rec) in &blocks[i..j] {
                let rel = (rec.offset - run_start) as usize;
                let total = EXTENT_HEADER_SIZE + rec.payload_len as usize;
                let payload = match decode_verify_extent_slice_full(&run_buf[rel..rel + total], rec) {
                    Ok(p) => p,
                    Err(e) => return fail(out_file, e.to_string()),
                };
                let start = (*blk_idx).saturating_mul(BLOCK_SIZE as u64);
                if start < task.size {
                    let len = (payload.len() as u64).min(task.size - start) as usize;
                    if len > 0 {
                        if let Err(e) = out_file.write_all_at(&payload[..len], start) {
                            return fail(out_file, format!("io error: {e}"));
                        }
                    }
                }
            }
        } else {
            let (blk_idx, rec) = &blocks[i];
            let plen = rec.payload_len as usize;
            if single_buf.len() < plen {
                single_buf.resize(plen, 0);
            }
            if let Err(e) = read_extent_into_buf_verified_full(file, rec, &mut single_buf[..plen]) {
                return fail(out_file, e.to_string());
            }
            let start = (*blk_idx).saturating_mul(BLOCK_SIZE as u64);
            if start < task.size {
                let len = (plen as u64).min(task.size - start) as usize;
                if len > 0 {
                    if let Err(e) = out_file.write_all_at(&single_buf[..len], start) {
                        return fail(out_file, format!("io error: {e}"));
                    }
                }
            }
        }
        i = j;
    }
    let _ = out_file.set_permissions(std::fs::Permissions::from_mode(task.mode & 0o7777));
    Ok((task.rel_path.clone(), task.size))
}

pub fn run_salvage(
    store: &StorageState,
    state: &VolumeState,
    ref_name: &str,
    output_dir: &Path,
) -> RafsResult<SalvageReport> {
    let tree = resolve_ref_tree(state, ref_name)?;
    std::fs::create_dir_all(output_dir)?;

    let mut plan = SalvagePlan {
        dirs: Vec::new(),
        symlinks: Vec::new(),
        files: Vec::new(),
        skipped_corrupted: Vec::new(),
    };
    collect_salvage_plan(&tree.root, store, output_dir, "/", &mut plan);

    for (dir, _) in &plan.dirs {
        std::fs::create_dir_all(dir)?;
    }
    let mut report = SalvageReport {
        ref_name: ref_name.to_string(),
        output_dir: output_dir.display().to_string(),
        salvaged_files: Vec::with_capacity(plan.files.len() + plan.symlinks.len()),
        skipped_corrupted: plan.skipped_corrupted,
        bytes_salvaged: 0,
    };
    for (rel_path, dst, target) in &plan.symlinks {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        let _ = std::fs::remove_file(dst);
        std::os::unix::fs::symlink(target, dst)?;
        report.salvaged_files.push(rel_path.clone());
    }

    let results: Vec<Result<(String, u64), (String, String)>> = plan
        .files
        .par_iter()
        .map(|task| salvage_single_file(&store.file, task))
        .collect();

    for res in results {
        match res {
            Ok((path, bytes)) => {
                report.bytes_salvaged += bytes;
                report.salvaged_files.push(path);
            }
            Err((path, err)) => {
                report.skipped_corrupted.push((path, err));
            }
        }
    }
    for (dir, mode) in plan.dirs.iter().rev() {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode & 0o7777));
    }
    report.salvaged_files.sort();
    report.skipped_corrupted.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(report)
}
