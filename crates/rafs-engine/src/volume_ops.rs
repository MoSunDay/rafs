use crate::cow_io::{
    prehash_aligned_blocks, write_file_cow_in_place, WriteSummary,
};
use crate::guardrail::{enforce_guardrails, enforce_guardrails_with_tree, GuardOp};
use crate::hardlink_sync::{merge_own_deltas, sync_hardlink_content_siblings};
use crate::posix_dir_mut::{
    hardlink_file_in_place, mkdir_in_place, rename_path_in_place, rmdir_in_place, symlink_in_place,
};
use crate::posix_mut::{lookup_node_ref, set_node_meta_in_place, XattrPatch};
use crate::posix_ops::unlink_file_in_place;
use crate::quota::{check_branch_quota, estimate_exclusive_write_delta, estimate_exclusive_write_delta_prehashed};
use crate::reflink::{clone_file_cow_in_place, clone_range_from_node_in_place, ReflinkStats};
use crate::state::{ensure_writable, push_audit, WalMutation};
use crate::tree::{build_file_node, lookup_node, replace_node_at_mut};
use crate::volume::{VolumeHandle, VolumeInner};
use crate::volume_commit::{
    commit_clone_file_change,
    commit_reflink_range_change, commit_truncate_file_change,
    branch_tree_clone, commit_file_blocks_change,
    commit_in_place_node_change, commit_node_meta_change, commit_rename_or_hardlink_change, finish_pending_sync, stage_wal_mutation,
};
use rafs_core::{normalize_path, now_ms, AuditOp, RafsError, RafsResult};
use rafs_storage::{abort_delta_tracking, begin_delta_tracking};
use std::collections::BTreeMap;
use std::sync::Arc;

fn vol_write_internal(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    explicit_offset: Option<u64>,
    data: &[u8],
    create_if_missing: bool,
    agent_id: Option<String>,
) -> RafsResult<WriteSummary> {
    let norm = normalize_path(path)?;
    let pre = explicit_offset.and_then(|off| prehash_aligned_blocks(off, data));
    let (summary, pending) = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let dedup = state.dedup_enabled;
        let (offset, add_inodes, old_hash) = {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            match lookup_node(&br.tree, &norm).ok() {
                Some(n) => {
                    let off = match explicit_offset {
                        Some(o) => o,
                        None => match &n.kind {
                            crate::tree::NodeKind::File { size, .. } => *size,
                            k => return Err(crate::fast_bugfix_r18::non_file_kind_err(k, &norm)),
                        },
                    };
                    (off, 0u64, Some(n.tree_hash.clone()))
                }
                None => (explicit_offset.unwrap_or(0), 1u64, None),
            }
        };
        if offset.checked_add(data.len() as u64).map_or(true, |e| e > i64::MAX as u64) { return Err(RafsError::FileTooLarge("write range exceeds i64::MAX".into())); }
        let add_bytes = estimate_exclusive_write_delta_prehashed(
            store, state, branch, &norm, offset, data, pre.as_deref(),
        );
        check_branch_quota(store, state, branch, add_bytes, add_inodes, Some(&norm), agent_id.clone())?;
        if *durable_writes { begin_delta_tracking(store); }
        let ts = now_ms();
        let (summary, delta, next_inode) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let mut own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (sum, mut del) = match write_file_cow_in_place(
                &mut br.tree, store, own_opt.as_deref_mut(), &norm, offset, data, pre.as_deref(), create_if_missing, dedup, ts,
            ) {
                Ok(v) => v,
                Err(e) => { abort_delta_tracking(store); return Err(e); }
            };
            if del.nlink > 1 {
                let comps = rafs_core::split_path_components(&norm)?;
                let updated_arc = lookup_node(&br.tree, &norm)?;
                let sib_od = match sync_hardlink_content_siblings(&mut br.tree, store, &mut own_opt, &comps, &updated_arc, ts) {
                    Ok(v) => v,
                    Err(e) => { abort_delta_tracking(store); return Err(e); }
                };
                merge_own_deltas(&mut del.own_extents_delta, sib_od);
            }
            (sum, del, br.tree.next_inode_id)
        };
        let new_hash = Some(delta.tree_hash.clone());
        let verb = if explicit_offset.is_some() { "wrote" } else { "appended" };
        let detail = format!("{verb} {} bytes at offset {offset}", data.len());
        let pending = commit_file_blocks_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, delta,
            next_inode, add_inodes as i64, (agent_id, AuditOp::Write, old_hash, new_hash, detail), ts,
        )?;
        (summary, pending)
    };
    finish_pending_sync(pending)?;
    Ok(summary)
}

pub fn vol_write_file(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    offset: u64,
    data: &[u8],
    create_if_missing: bool,
    agent_id: Option<String>,
) -> RafsResult<WriteSummary> {
    vol_write_internal(handle, branch, path, Some(offset), data, create_if_missing, agent_id)
}

pub fn vol_create_file(handle: &VolumeHandle, branch: &str, path: &str, mode: u32, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let comps = rafs_core::split_path_components(&norm)?;
    if comps.is_empty() {
        return Err(RafsError::IsADirectory("cannot create file at '/'".into()));
    }
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            if lookup_node(&br.tree, &norm).is_ok() {
                return Err(RafsError::AlreadyExists(format!("'{norm}' already exists")));
            }
        }
        let ts = now_ms();
        check_branch_quota(store, state, branch, 0, 1, Some(&norm), agent_id.clone())?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let (node, next_inode) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let id = br.tree.next_inode_id;
            let file_node = build_file_node(id, mode & 0o7777, 0, BTreeMap::new(), BTreeMap::new(), ts);
            replace_node_at_mut(&mut br.tree.root, &comps, Some(Arc::clone(&file_node)), ts)?;
            br.tree.next_inode_id = id + 1;
            br.meta.updated_at_ms = ts;
            if let Some(ref mut cache) = br.usage_cache {
                cache.inode_count = cache.inode_count.saturating_add(1);
                cache.valid_content_seq = state.content_seq.saturating_add(1);
            }
            (file_node, id + 1)
        };
        state.content_seq = state.content_seq.saturating_add(1);
        let cseq = state.content_seq;
        let new_hash = Some(node.tree_hash.clone());
        let audit = Some(push_audit(
            state, branch, agent_id, AuditOp::Create, Some(norm.clone()), None, new_hash, "create file",
        ));
        if *durable_writes {
            let wal_mut = WalMutation::ApplyNode {
                branch: branch.to_string(),
                path: norm,
                node: Some(node),
                next_inode_id: next_inode,
                updated_at_ms: ts,
                content_seq: cseq,
                audit,
                storage_delta: None,
                own_extents_delta: Vec::new(),
            };
            stage_wal_mutation(store, state, wal_group, &wal_mut)?
        } else {
            *dirty_since_checkpoint = true;
            None
        }
    };
    finish_pending_sync(pending)
}

pub fn vol_mkdir(handle: &VolumeHandle, branch: &str, path: &str, mode: u32, recursive: bool, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let comps = rafs_core::split_path_components(&norm)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        let add_inodes = {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            if recursive {
                let mut missing = 0u64;
                for d in 1..=comps.len() {
                    match lookup_node_ref(&br.tree.root, &comps[..d]) {
                        Ok(n) => {
                            if !matches!(n.kind, crate::tree::NodeKind::Dir { .. }) {
                                let sub = format!("/{}", comps[..d].join("/"));
                                return Err(RafsError::NotADirectory(format!("'{sub}' is not a dir")));
                            }
                        }
                        Err(RafsError::NotFound(_)) => missing += 1,
                        Err(e) => return Err(e),
                    }
                }
                if missing == 0 {
                    return Ok(());
                }
                missing
            } else if comps.is_empty() || lookup_node_ref(&br.tree.root, &comps).is_ok() {
                return Err(RafsError::AlreadyExists(format!("'{norm}' already exists")));
            } else {
                1
            }
        };
        check_branch_quota(store, state, branch, 0, add_inodes, Some(&norm), agent_id.clone())?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let ts = now_ms();
        let (commit_path, commit_node, added, next_inode) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let (cp, cn, add) = mkdir_in_place(&mut br.tree, &norm, mode, recursive, ts)?;
            (cp, cn, add, br.tree.next_inode_id)
        };
        let new_hash = Some(commit_node.tree_hash.clone());
        commit_in_place_node_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, commit_path,
            Some(commit_node), next_inode, false, true, Vec::new(), added as i64,
            Some((agent_id, AuditOp::Mkdir, None, new_hash, "mkdir".into())), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_unlink(handle: &VolumeHandle, branch: &str, path: &str, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        if !state.guardrails.is_empty() {
            let br_tree = branch_tree_clone(state, branch)?;
            enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Delete, &norm, agent_id.clone())?;
        }
        if *durable_writes { begin_delta_tracking(store); }
        let ts = now_ms();
        let (old_hash, own_delta, next_inode) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (oh, od) = match unlink_file_in_place(&mut br.tree, store, own_opt, &norm, ts) {
                Ok(v) => v,
                Err(e) => { abort_delta_tracking(store); return Err(e); }
            };
            (oh, od, br.tree.next_inode_id)
        };
        commit_in_place_node_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, None, next_inode,
            true, true, own_delta, -1,
            Some((agent_id, AuditOp::Unlink, Some(old_hash), None, "unlink".into())), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_rmdir(handle: &VolumeHandle, branch: &str, path: &str, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        if !state.guardrails.is_empty() {
            let br_tree = branch_tree_clone(state, branch)?;
            enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Delete, &norm, agent_id.clone())?;
        }
        let ts = now_ms();
        let next_inode = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            rmdir_in_place(&mut br.tree, &norm, ts)?;
            br.tree.next_inode_id
        };
        commit_in_place_node_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, None,
            next_inode, false, true, Vec::new(), -1,
            Some((agent_id, AuditOp::Rmdir, None, None, "rmdir".into())), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_rename(handle: &VolumeHandle, branch: &str, from: &str, to: &str, agent_id: Option<String>) -> RafsResult<()> {
    vol_rename_with_flags(handle, branch, from, to, false, false, agent_id)
}

pub fn vol_truncate(handle: &VolumeHandle, branch: &str, path: &str, new_size: u64, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        let dedup = state.dedup_enabled;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let add_bytes = {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            if br.meta.quota.max_exclusive_bytes.is_some() {
                match lookup_node(&br.tree, &norm).ok().as_deref().map(|n| &n.kind) {
                    Some(crate::tree::NodeKind::File { size, blocks, .. }) if new_size < *size && new_size > 0 => {
                        let bs = rafs_core::BLOCK_SIZE as u64;
                        let rem = (new_size % bs) as usize;
                        let last = (new_size - 1) / bs;
                        if rem > 0 {
                            blocks.get(&last).filter(|b| (b.len as usize) > rem).map(|b| {
                                let rc = store.extents.get(&b.extent_id).map(|e| e.refcount).unwrap_or(0);
                                if rc > 1 { rem as u64 } else { 0 }
                            }).unwrap_or(0)
                        } else { 0 }
                    }
                    _ => 0,
                }
            } else { 0 }
        };
        check_branch_quota(store, state, branch, add_bytes, 0, Some(&norm), agent_id.clone())?;
        let ts = now_ms();
        let (node, wal_tail, tail_delta) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let mut own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (n, _, wt, td) = crate::truncate_io::truncate_file_cow_in_place_wal_info(
                &mut br.tree, store, own_opt.as_deref_mut(), &norm, new_size, dedup, *durable_writes, ts,
            )?;
            if n.nlink > 1 {
                let comps = rafs_core::split_path_components(&norm)?;
                let _ = sync_hardlink_content_siblings(&mut br.tree, store, &mut own_opt, &comps, &n, ts)?;
            }
            (n, wt, td)
        };
        let new_hash = Some(node.tree_hash.clone());
        commit_truncate_file_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm,
            new_size, wal_tail, tail_delta, new_hash, agent_id, ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_symlink(handle: &VolumeHandle, branch: &str, path: &str, target: &str, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let comps = rafs_core::split_path_components(&norm)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            if comps.is_empty() || lookup_node_ref(&br.tree.root, &comps).is_ok() {
                return Err(RafsError::AlreadyExists(format!("'{norm}' already exists")));
            }
        }
        check_branch_quota(store, state, branch, 0, 1, Some(&norm), agent_id.clone())?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let ts = now_ms();
        let (node, next_inode) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let n = symlink_in_place(&mut br.tree, &norm, target, ts)?;
            (n, br.tree.next_inode_id)
        };
        let new_hash = Some(node.tree_hash.clone());
        commit_in_place_node_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm,
            Some(node), next_inode, false, true, Vec::new(), 1,
            Some((agent_id, AuditOp::Symlink, None, new_hash, format!("symlink -> {target}"))), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_hardlink(handle: &VolumeHandle, branch: &str, src: &str, dst: &str, agent_id: Option<String>) -> RafsResult<()> {
    let norm_src = normalize_path(src)?;
    let norm_dst = normalize_path(dst)?;
    let src_comps = rafs_core::split_path_components(&norm_src)?;
    let dst_comps = rafs_core::split_path_components(&norm_dst)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let src_ref = lookup_node_ref(&br.tree.root, &src_comps)?;
            if matches!(src_ref.kind, crate::tree::NodeKind::Dir { .. }) {
                return Err(RafsError::PermissionDenied("cannot hardlink directory".into()));
            }
            if dst_comps.is_empty() || lookup_node_ref(&br.tree.root, &dst_comps).is_ok() {
                return Err(RafsError::AlreadyExists(format!("'{norm_dst}' already exists")));
            }
        }
        enforce_guardrails(state, branch, GuardOp::Write, &norm_src, agent_id.clone())?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm_dst, agent_id.clone())?;
        check_branch_quota(store, state, branch, 0, 1, Some(&norm_dst), agent_id.clone())?;
        if *durable_writes { begin_delta_tracking(store); }
        let ts = now_ms();
        let own_delta = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            match hardlink_file_in_place(&mut br.tree, store, own_opt, &norm_src, &norm_dst, ts) {
                Ok(v) => v,
                Err(e) => { abort_delta_tracking(store); return Err(e); }
            }
        };
        commit_rename_or_hardlink_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch,
            norm_src, norm_dst, true, false, own_delta, 1, agent_id, ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_chmod(handle: &VolumeHandle, branch: &str, path: &str, mode: u32, agent_id: Option<String>) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let ts = now_ms();
        let snap = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            set_node_meta_in_place(&mut br.tree, &norm, Some(mode), None, None, None, XattrPatch::None, ts)?
        };
        commit_node_meta_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, snap,
            (agent_id, AuditOp::Chmod, format!("chmod {mode:#o}")), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_set_xattr(handle: &VolumeHandle, branch: &str, path: &str, key: &str, val: Vec<u8>, agent_id: Option<String>) -> RafsResult<()> {
    vol_set_xattr_checked(handle, branch, path, key, val, false, false, agent_id)
}

pub fn vol_remove_xattr(handle: &VolumeHandle, branch: &str, path: &str, key: &str) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, None)?;
        let ts = now_ms();
        let snap = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            set_node_meta_in_place(
                &mut br.tree, &norm, None, None, None, None,
                XattrPatch::Remove { key: key.to_string() }, ts,
            )?
        };
        commit_node_meta_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, snap,
            (None, AuditOp::SetXattr, format!("removexattr {key}")), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_reflink(handle: &VolumeHandle, branch: &str, src: &str, dst: &str, agent_id: Option<String>) -> RafsResult<ReflinkStats> {
    let src_norm = normalize_path(src)?;
    let dst_norm = normalize_path(dst)?;
    let dst_comps = rafs_core::split_path_components(&dst_norm)?;
    let (stats, pending) = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &dst_norm, agent_id.clone())?;
        let add_ino = {
            let br = state.branches.get(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            if lookup_node_ref(&br.tree.root, &dst_comps).is_err() { 1 } else { 0 }
        };
        check_branch_quota(store, state, branch, 0, add_ino, Some(&dst_norm), agent_id.clone())?;
        let ts = now_ms();
        let (stats, node_opt) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (st, n, _) = clone_file_cow_in_place(&mut br.tree, store, own_opt, &src_norm, &dst_norm, ts)?;
            (st, n)
        };
        let Some(node) = node_opt else {
            return Ok(stats);
        };
        let new_hash = Some(node.tree_hash.clone());
        let detail = format!("reflink {src_norm} -> {dst_norm} ({} shared blocks)", stats.shared_blocks);
        let pending = commit_clone_file_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, src_norm, dst_norm,
            add_ino as i64, new_hash, agent_id, detail, ts,
        )?;
        (stats, pending)
    };
    finish_pending_sync(pending)?;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
pub fn vol_reflink_range(handle: &VolumeHandle, branch: &str, src: &str, src_off: u64, dst: &str, dst_off: u64, len: u64, agent_id: Option<String>) -> RafsResult<ReflinkStats> {
    vol_reflink_range_cross_ref(handle, branch, src, src_off, branch, dst, dst_off, len, agent_id)
}

#[allow(clippy::too_many_arguments)]
pub fn vol_reflink_range_cross_ref(
    handle: &VolumeHandle,
    src_ref: &str,
    src: &str,
    src_off: u64,
    dst_branch: &str,
    dst: &str,
    dst_off: u64,
    len: u64,
    agent_id: Option<String>,
) -> RafsResult<ReflinkStats> {
    let src_norm = normalize_path(src)?;
    let dst_norm = normalize_path(dst)?;
    let dst_comps = rafs_core::split_path_components(&dst_norm)?;
    let same_file = src_ref == dst_branch && src_norm == dst_norm;
    let (stats, pending) = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        let dedup = state.dedup_enabled;
        enforce_guardrails(state, dst_branch, GuardOp::Write, &dst_norm, agent_id.clone())?;
        let src_node = {
            let src_tree = crate::state::resolve_ref_tree(state, src_ref)?;
            lookup_node(src_tree, &src_norm)?
        };
        let (add_ino, pure_zero_copy, unaligned_eff) = {
            let br = state.branches.get(dst_branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{dst_branch}' not found")))?;
            let ai = if lookup_node_ref(&br.tree.root, &dst_comps).is_err() { 1u64 } else { 0u64 };
            let old_dst_size = match lookup_node_ref(&br.tree.root, &dst_comps).ok().map(|n| &n.kind) {
                Some(crate::tree::NodeKind::File { size, .. }) => *size,
                _ => 0,
            };
            let (pzc, eff_opt) = match &src_node.kind {
                crate::tree::NodeKind::File { size: src_size, .. } if src_off < *src_size && len > 0 => {
                    let eff = (*src_size - src_off).min(len);
                    let bs = rafs_core::BLOCK_SIZE as u64;
                    let aligned = src_off % bs == 0
                        && dst_off % bs == 0
                        && (eff % bs == 0 || (src_off + eff == *src_size && dst_off + eff >= old_dst_size));
                    (aligned, if !aligned && br.meta.quota.max_exclusive_bytes.is_some() { Some(eff as usize) } else { None })
                }
                _ => (false, None),
            };
            (ai, pzc, eff_opt)
        };
        let add_bytes = if let Some(eff_len) = unaligned_eff {
            let bytes = crate::cow_io::read_node_range(&src_node, store, src_off, eff_len)?;
            estimate_exclusive_write_delta(store, state, dst_branch, &dst_norm, dst_off, &bytes)
        } else {
            0
        };
        check_branch_quota(store, state, dst_branch, add_bytes, add_ino, Some(&dst_norm), agent_id.clone())?;
        let use_compact_wal = *durable_writes && pure_zero_copy;
        if *durable_writes && !use_compact_wal { begin_delta_tracking(store); }
        let ts = now_ms();
        let (stats, node_opt, own_delta, next_inode) = {
            let br = state.branches.get_mut(dst_branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{dst_branch}' not found")))?;
            let mut own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            let (st, n, mut od) = match clone_range_from_node_in_place(
                &src_node, same_file, &mut br.tree, store, own_opt.as_deref_mut(),
                src_off, &dst_norm, dst_off, len, dedup, *durable_writes && !use_compact_wal, ts,
            ) {
                Ok(v) => v,
                Err(e) => { abort_delta_tracking(store); return Err(e); }
            };
            if let Some(ref updated_arc) = n {
                if updated_arc.nlink > 1 {
                    let sib_od = sync_hardlink_content_siblings(&mut br.tree, store, &mut own_opt, &dst_comps, updated_arc, ts)?;
                    if !use_compact_wal { merge_own_deltas(&mut od, sib_od); }
                }
            }
            (st, n, od, br.tree.next_inode_id)
        };
        let Some(node) = node_opt else {
            if *durable_writes && !use_compact_wal { let _ = rafs_storage::take_delta_tracking(store); }
            return Ok(stats);
        };
        let new_hash = Some(node.tree_hash.clone());
        let detail = format!("clone_range {src_ref}:{src_norm} -> {dst_branch}:{dst_norm} ({} bytes)", stats.cloned_bytes);
        let pending = if use_compact_wal && stats.copied_edge_bytes == 0 {
            commit_reflink_range_change(
                store, state, wal_group, true, dirty_since_checkpoint,
                src_ref.to_string(), src_norm, src_off, dst_branch, dst_norm, dst_off, len,
                add_ino as i64, new_hash, agent_id, detail, ts,
            )?
        } else {
            commit_in_place_node_change(
                store, state, wal_group, *durable_writes, dirty_since_checkpoint, dst_branch, dst_norm, Some(node),
                next_inode, true, true, own_delta, add_ino as i64,
                Some((agent_id, AuditOp::Reflink, None, new_hash, detail)), ts,
            )?
        };
        (stats, pending)
    };
    finish_pending_sync(pending)?;
    Ok(stats)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenameOutcome {
    pub applied: bool,
    pub src_is_dir: bool,
    pub dst_is_dir: bool,
}

pub fn vol_rename_with_flags(
    handle: &VolumeHandle,
    branch: &str,
    from: &str,
    to: &str,
    noreplace: bool,
    exchange: bool,
    agent_id: Option<String>,
) -> RafsResult<()> {
    vol_rename_with_outcome(handle, branch, from, to, noreplace, exchange, agent_id).map(|_| ())
}

pub fn vol_rename_with_outcome(
    handle: &VolumeHandle,
    branch: &str,
    from: &str,
    to: &str,
    noreplace: bool,
    exchange: bool,
    agent_id: Option<String>,
) -> RafsResult<RenameOutcome> {
    let norm_from = normalize_path(from)?;
    let norm_to = normalize_path(to)?;
    let (outcome, pending) = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        if !state.guardrails.is_empty() {
            let br_tree = branch_tree_clone(state, branch)?;
            enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Rename, &norm_from, agent_id.clone())?;
            if exchange {
                enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Write, &norm_from, agent_id.clone())?;
                enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Rename, &norm_to, agent_id.clone())?;
                enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Write, &norm_to, agent_id.clone())?;
            } else {
                enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Write, &norm_to, agent_id.clone())?;
                if lookup_node(&br_tree, &norm_to).is_ok() {
                    enforce_guardrails_with_tree(state, &br_tree, branch, GuardOp::Delete, &norm_to, agent_id.clone())?;
                }
            }
            drop(br_tree);
        }
        if *durable_writes { begin_delta_tracking(store); }
        let ts = now_ms();
        let (outcome, own_delta, inode_delta) = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            let own_opt = if br.overlay_base_snap.is_some() { Some(&mut br.own_extents) } else { None };
            match rename_path_in_place(&mut br.tree, store, own_opt, &norm_from, &norm_to, noreplace, exchange, ts) {
                Ok(v) => v,
                Err(e) => { abort_delta_tracking(store); return Err(e); }
            }
        };
        if !outcome.applied {
            if *durable_writes { let _ = rafs_storage::take_delta_tracking(store); }
            return Ok(outcome);
        }
        let pending = commit_rename_or_hardlink_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch,
            norm_from, norm_to, false, exchange, own_delta, inode_delta, agent_id, ts,
        )?;
        (outcome, pending)
    };
    finish_pending_sync(pending)?;
    Ok(outcome)
}

pub fn vol_set_attrs(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime_ms: Option<u64>,
    agent_id: Option<String>,
) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let ts = now_ms();
        let snap = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            set_node_meta_in_place(&mut br.tree, &norm, mode, uid, gid, mtime_ms, XattrPatch::None, ts)?
        };
        commit_node_meta_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, snap,
            (agent_id, AuditOp::Chmod, "setattr".into()), ts,
        )?
    };
    finish_pending_sync(pending)
}

pub fn vol_append_file(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    data: &[u8],
    create_if_missing: bool,
    agent_id: Option<String>,
) -> RafsResult<WriteSummary> {
    vol_write_internal(handle, branch, path, None, data, create_if_missing, agent_id)
}

fn vol_check_write_internal(handle: &VolumeHandle, branch: &str, path: &str, reject_dir: bool) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let comps = rafs_core::split_path_components(&norm)?;
    {
        let g = handle.read();
        let br = g.state.branches.get(branch)
            .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
        if reject_dir {
            if comps.is_empty() || matches!(crate::posix_mut::lookup_node_ref(&br.tree.root, &comps)?.kind, crate::tree::NodeKind::Dir { .. }) {
                return Err(RafsError::IsADirectory(format!("'{norm}' is a directory")));
            }
        } else if !comps.is_empty() {
            let _ = crate::posix_mut::lookup_node_ref(&br.tree.root, &comps)?;
        }
        if !g.store.superblock.degraded_ro
            && !matches!(g.state.health, rafs_core::HealthState::DegradedReadOnly { .. })
        {
            let blocked = g.state.guardrails.iter().any(|r| {
                let scope_ok = match &r.scope {
                    rafs_core::GuardScope::Volume => true,
                    rafs_core::GuardScope::Branch(b) => b == branch,
                };
                scope_ok
                    && r.deny_write
                    && crate::guardrail::matches_guard_pattern(&r.pattern, &norm, GuardOp::Write)
            });
            if !blocked {
                return Ok(());
            }
        }
    }
    let mut g = handle.write();
    let VolumeInner { store, state, .. } = &mut *g;
    ensure_writable(store, state)?;
    enforce_guardrails(state, branch, GuardOp::Write, &norm, None)
}

pub fn vol_check_write_open(handle: &VolumeHandle, branch: &str, path: &str) -> RafsResult<()> {
    vol_check_write_internal(handle, branch, path, true)
}

pub fn vol_check_write_access(handle: &VolumeHandle, branch: &str, path: &str) -> RafsResult<()> {
    vol_check_write_internal(handle, branch, path, false)
}

pub fn vol_set_xattr_checked(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    key: &str,
    val: Vec<u8>,
    create_only: bool,
    replace_only: bool,
    agent_id: Option<String>,
) -> RafsResult<()> {
    let norm = normalize_path(path)?;
    let pending = {
        let mut g = handle.write();
        let VolumeInner { store, state, durable_writes, wal_group, dirty_since_checkpoint } = &mut *g;
        ensure_writable(store, state)?;
        enforce_guardrails(state, branch, GuardOp::Write, &norm, agent_id.clone())?;
        let ts = now_ms();
        let snap = {
            let br = state.branches.get_mut(branch)
                .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
            set_node_meta_in_place(
                &mut br.tree, &norm, None, None, None, None,
                XattrPatch::Set { key: key.to_string(), val, create_only, replace_only }, ts,
            )?
        };
        commit_node_meta_change(
            store, state, wal_group, *durable_writes, dirty_since_checkpoint, branch, norm, snap,
            (agent_id, AuditOp::SetXattr, format!("setxattr {key}")), ts,
        )?
    };
    finish_pending_sync(pending)
}
