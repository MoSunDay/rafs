use crate::state::{collect_all_reachable_extents, open_volume_image_readonly, VolumeState};
use crate::tree::{compute_file_content_hash, compute_node_tree_hash_with_owner, FsNode, NodeKind};
use ahash::AHashSet;
use rafs_core::{ExtentId, HealthState, RafsResult, EXTENT_HEADER_SIZE};
use rafs_storage::{
    audit_refcounts, decode_verify_extent_slice_full, read_exact_at, verify_extent_raw_full,
    ExtentRecord, RecoveryReport, StorageState,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

const VERIFY_COALESCE_MAX_BYTES: u64 = 256 * 1024;
const VERIFY_COALESCE_MAX_GAP: u64 = 16 * 1024;

pub(crate) fn verify_extents_coalesced_parallel(
    file: &File,
    records: &[&ExtentRecord],
) -> Vec<(ExtentId, String)> {
    if records.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<&ExtentRecord> = records.to_vec();
    sorted.sort_unstable_by_key(|r| r.offset);

    let mut runs: Vec<(u64, u64, usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < sorted.len() {
        let first = sorted[i];
        let run_start = first.offset;
        let mut run_end = first.offset + EXTENT_HEADER_SIZE as u64 + first.payload_len as u64;
        let mut run_alloc_end = first.offset + first.alloc_len as u64;
        let mut j = i + 1;
        while j < sorted.len() {
            let next = sorted[j];
            let next_end = next.offset + EXTENT_HEADER_SIZE as u64 + next.payload_len as u64;
            let gap = next.offset.saturating_sub(run_alloc_end);
            if next.offset >= run_end
                && gap <= VERIFY_COALESCE_MAX_GAP
                && next_end.saturating_sub(run_start) <= VERIFY_COALESCE_MAX_BYTES
            {
                run_end = next_end;
                run_alloc_end = next.offset + next.alloc_len as u64;
                j += 1;
            } else {
                break;
            }
        }
        runs.push((run_start, run_end, i, j));
        i = j;
    }

    let mut corrupted: Vec<(ExtentId, String)> = runs
        .par_iter()
        .flat_map_iter(|&(run_start, run_end, lo, hi)| {
            let mut local = Vec::new();
            let slice = &sorted[lo..hi];
            if slice.len() == 1 {
                let rec = slice[0];
                if let Err(e) = verify_extent_raw_full(file, rec) {
                    local.push((rec.id, e.to_string()));
                }
                return local;
            }
            let span = (run_end - run_start) as usize;
            let mut buf = vec![0u8; span];
            if read_exact_at(file, run_start, &mut buf).is_ok() {
                for rec in slice {
                    let rel = (rec.offset - run_start) as usize;
                    let need = EXTENT_HEADER_SIZE + rec.payload_len as usize;
                    if let Err(e) = decode_verify_extent_slice_full(&buf[rel..rel + need], rec) {
                        local.push((rec.id, e.to_string()));
                    }
                }
            } else {
                for rec in slice {
                    if let Err(e) = verify_extent_raw_full(file, rec) {
                        local.push((rec.id, e.to_string()));
                    }
                }
            }
            local
        })
        .collect();
    corrupted.sort_by_key(|(eid, _)| *eid);
    corrupted
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsckReport {
    pub ok: bool,
    pub active_superblock_slot: u8,
    pub generation: u64,
    pub wal_epoch: u64,
    pub commit_seq: u64,
    pub bad_wal_tail_detected: bool,
    pub degraded_ro: bool,
    pub branches_checked: usize,
    pub snapshots_checked: usize,
    pub extents_checked: usize,
    pub missing_extents: Vec<ExtentId>,
    pub orphan_extents: Vec<ExtentId>,
    pub refcount_mismatches: Vec<(ExtentId, u64, u64)>,
    pub corrupted_extents: Vec<(ExtentId, String)>,
    pub tree_hash_errors: Vec<String>,
}

pub(crate) fn verify_tree_hashes(node: &FsNode, scope: &str, path: &str, errs: &mut Vec<String>) {
    let mut visited = AHashSet::new();
    verify_tree_hashes_dedup(node, scope, path, &mut visited, errs);
}

fn verify_tree_hashes_dedup(
    node: &FsNode,
    scope: &str,
    path: &str,
    visited: &mut AHashSet<*const FsNode>,
    errs: &mut Vec<String>,
) {
    if !visited.insert(node as *const FsNode) {
        return;
    }
    if let NodeKind::File {
        size,
        blocks,
        content_hash,
    } = &node.kind
    {
        let expected = compute_file_content_hash(*size, blocks);
        if &expected != content_hash {
            errs.push(format!("{scope}:{path}: content_hash mismatch"));
        }
    }
    let expected_tree = compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &node.kind);
    if expected_tree != node.tree_hash {
        errs.push(format!("{scope}:{path}: tree_hash mismatch"));
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for (name, child) in entries {
            let cp = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            verify_tree_hashes_dedup(Arc::as_ref(child), scope, &cp, visited, errs);
        }
    }
}

pub fn run_fsck_on_state(
    store: &StorageState,
    state: &VolumeState,
    recovery: Option<&RecoveryReport>,
) -> FsckReport {
    let mut unique_nodes: Vec<(&FsNode, String, String)> = Vec::new();
    let mut visited_nodes: AHashSet<*const FsNode> = AHashSet::new();
    fn collect_unique<'a>(
        node: &'a FsNode,
        scope: &str,
        path: String,
        visited: &mut AHashSet<*const FsNode>,
        out: &mut Vec<(&'a FsNode, String, String)>,
    ) {
        if !visited.insert(node as *const FsNode) {
            return;
        }
        if let NodeKind::Dir { entries } = &node.kind {
            for (name, child) in entries {
                let cp = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
                collect_unique(Arc::as_ref(child), scope, cp, visited, out);
            }
        }
        out.push((node, scope.to_string(), path));
    }
    for (name, br) in &state.branches {
        collect_unique(Arc::as_ref(&br.tree.root), &format!("branch:{name}"), "/".into(), &mut visited_nodes, &mut unique_nodes);
    }
    for (name, sn) in &state.snapshots {
        collect_unique(Arc::as_ref(&sn.tree.root), &format!("snap:{name}"), "/".into(), &mut visited_nodes, &mut unique_nodes);
    }
    let tree_hash_errors: Vec<String> = unique_nodes
        .par_iter()
        .flat_map_iter(|(node, scope, path)| {
            let mut local = Vec::new();
            if let NodeKind::File { size, blocks, content_hash } = &node.kind {
                if &compute_file_content_hash(*size, blocks) != content_hash {
                    local.push(format!("{scope}:{path}: content_hash mismatch"));
                }
            }
            if compute_node_tree_hash_with_owner(node.mode, node.uid, node.gid, &node.xattrs, &node.kind) != node.tree_hash {
                local.push(format!("{scope}:{path}: tree_hash mismatch"));
            }
            local
        })
        .collect();

    let reachable = collect_all_reachable_extents(state);
    let rc_audit = audit_refcounts(store, &reachable);
    let to_verify: Vec<&ExtentRecord> = reachable
        .keys()
        .filter_map(|eid| store.extents.get(eid))
        .collect();
    let extents_checked = to_verify.len();

    let corrupted_extents = verify_extents_coalesced_parallel(&store.file, &to_verify);

    let degraded_ro = store.superblock.degraded_ro
        || matches!(state.health, HealthState::DegradedReadOnly { .. });
    let bad_wal = recovery.map(|r| r.bad_tail_detected).unwrap_or(false);
    let ok = rc_audit.missing_extents.is_empty()
        && rc_audit.orphan_extents.is_empty()
        && rc_audit.mismatched_refcounts.is_empty()
        && corrupted_extents.is_empty()
        && tree_hash_errors.is_empty()
        && !degraded_ro;

    FsckReport {
        ok,
        active_superblock_slot: store.active_slot,
        generation: store.superblock.generation,
        wal_epoch: store.superblock.wal_epoch,
        commit_seq: store.superblock.commit_seq,
        bad_wal_tail_detected: bad_wal,
        degraded_ro,
        branches_checked: state.branches.len(),
        snapshots_checked: state.snapshots.len(),
        extents_checked,
        missing_extents: rc_audit.missing_extents,
        orphan_extents: rc_audit.orphan_extents,
        refcount_mismatches: rc_audit.mismatched_refcounts,
        corrupted_extents,
        tree_hash_errors,
    }
}

pub fn run_fsck_image(path: &Path) -> RafsResult<FsckReport> {
    let (store, state, report) = open_volume_image_readonly(path)?;
    Ok(run_fsck_on_state(&store, &state, Some(&report)))
}
