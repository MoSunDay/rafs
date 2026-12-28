use crate::bin_codec::{parse_rbin3_header, BinTailV2, Rbin3Header, RBIN3_HEADER_SIZE, RBIN3_MAGIC};
use crate::bin_wire::{decode_blocks_slice, read_bytes, read_node_wire_tree_only, read_u32};
use crate::checkpoint::changed_since_checkpoint;
use crate::diff::{diff_refs, DiffKind, TreeDiff};
use crate::state::{
    open_volume_image_readonly, resolve_ref_tree, BranchRecord, MetaPolicyOp, SnapshotRecord,
    VolumeState, WalMutation,
};
use crate::summary_wal::apply_wal_file_blocks_mut;
use crate::tree::{
    lookup_node, replace_node_at_mut, validate_parent_dir_exists, BlockMap, BlockRef, FsNode,
    FsTree, NodeKind,
};
use crate::wal_codec::decode_wal_mutation;
use ahash::AHashMap;
use rafs_core::{
    compute_crc32c, split_path_components, AuditEvent, RafsError, RafsResult, Superblock,
};
use rafs_storage::{probe_storage_readonly_header, read_exact_at, scan_wal_records, RecoveryReport};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub(crate) type BlkSliceMap = AHashMap<*const FsNode, (usize, u32)>;

fn push_opt_audit(state: &mut VolumeState, ev: Option<AuditEvent>) {
    if let Some(ev) = ev {
        state.next_audit_seq = state.next_audit_seq.max(ev.seq + 1);
        state.audit_log.push(ev);
    }
}

pub(crate) fn read_rbin3_trees_with_header(
    file: &File,
    sb: &Superblock,
    include_blocks: bool,
    require_dedup: bool,
) -> RafsResult<Option<(Rbin3Header, VolumeState, Vec<u8>, BlkSliceMap)>> {
    Ok(read_rbin3_trees_with_head(file, sb, include_blocks, if require_dedup { Some(true) } else { None })?
        .map(|(h, s, b, m, _)| (h, s, b, m)))
}

pub(crate) fn read_rbin3_trees_with_head(
    file: &File,
    sb: &Superblock,
    include_blocks: bool,
    dedup_filter: Option<bool>,
) -> RafsResult<Option<(Rbin3Header, VolumeState, Vec<u8>, BlkSliceMap, (u64, u64, u64))>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 { return Ok(None); }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC { return Ok(None); }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    if hdr.nodes_off < hdr.extents_off || hdr.nodes_off > hdr.tail_off {
        return Err(RafsError::Corruption("rbin3 nodes_off out of order".into()));
    }
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption("rbin3 tail out of checkpoint bounds".into()));
    }
    let mut buf = vec![0u8; (tail_end - hdr.nodes_off as u64) as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.nodes_off as u64, &mut buf)?;
    let tail_rel = (hdr.tail_off - hdr.nodes_off) as usize;
    let tail_slice = &buf[tail_rel..tail_rel + hdr.tail_byte_len as usize];
    let actual_tail_crc = compute_crc32c(tail_slice);
    if actual_tail_crc != hdr.tail_crc32c {
        return Err(RafsError::Corruption(format!(
            "rbin3 tail crc mismatch: expected={:#x} actual={actual_tail_crc:#x}",
            hdr.tail_crc32c
        )));
    }
    let mut tpos = 0usize;
    let tail: BinTailV2 = serde_json::from_slice(read_bytes(tail_slice, &mut tpos)?)?;
    if let Some(want_dedup) = dedup_filter { if tail.dedup_enabled != want_dedup { return Ok(None); } }

    let mut pos = 0usize;
    let node_count = read_u32(&buf, &mut pos)? as usize;
    let mut nodes: Vec<Arc<FsNode>> = Vec::with_capacity(node_count);
    let mut blk_slices: BlkSliceMap = AHashMap::new();
    for _ in 0..node_count {
        let (node, sl) = read_node_wire_tree_only(&buf, &mut pos, &nodes, include_blocks)?;
        let arc = Arc::new(node);
        if let Some(pair) = sl { blk_slices.insert(Arc::as_ptr(&arc), pair); }
        nodes.push(arc);
    }
    if pos != tail_rel {
        return Err(RafsError::Corruption(format!("rbin3 nodes length mismatch: {pos} != {tail_rel}")));
    }
    let mut branches = BTreeMap::new();
    for (name, pb) in tail.branches {
        let root = nodes.get(pb.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin3 branch root_idx out of bounds".into()))?;
        branches.insert(name, BranchRecord {
            meta: pb.meta,
            tree: FsTree { root: Arc::clone(root), next_inode_id: pb.next_inode_id },
            ancestor_snapshots: pb.ancestor_snapshots,
            overlay_base_snap: pb.overlay_base_snap,
            own_extents: pb.own_extents.into_iter().collect(),
            usage_cache: None,
        });
    }
    let mut snapshots = BTreeMap::new();
    for (name, ps) in tail.snapshots {
        let root = nodes.get(ps.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin3 snapshot root_idx out of bounds".into()))?;
        snapshots.insert(name, SnapshotRecord {
            meta: ps.meta,
            tree: FsTree { root: Arc::clone(root), next_inode_id: ps.next_inode_id },
            overlay_base_snap: ps.overlay_base_snap,
            own_extents: ps.own_extents.into_iter().collect(),
            cached_inode_count: ps.cached_inode_count,
        });
    }
    let head = (tail.next_extent_id, tail.dedup_hits, tail.dedup_saved_bytes);
    Ok(Some((
        hdr,
        VolumeState {
            branches, snapshots, checkpoints: tail.checkpoints, guardrails: tail.guardrails,
            audit_log: tail.audit_log, health: tail.health,
            next_snapshot_seq: tail.next_snapshot_seq, next_audit_seq: tail.next_audit_seq,
            content_seq: tail.content_seq, dedup_enabled: tail.dedup_enabled,
        },
        buf,
        blk_slices,
        head,
    )))
}

fn hydrate_file_blocks_at(
    dir: &mut Arc<FsNode>,
    comps: &[String],
    buf: &[u8],
    blk_slices: &mut BlkSliceMap,
) -> RafsResult<()> {
    let dir_mut = Arc::make_mut(dir);
    let NodeKind::Dir { entries } = &mut dir_mut.kind else { return Ok(()); };
    let Some(child) = entries.get_mut(&comps[0]) else { return Ok(()); };
    if comps.len() == 1 {
        let old_ptr = Arc::as_ptr(child);
        if let Some(&(off, cnt)) = blk_slices.get(&old_ptr) {
            let m = decode_blocks_slice(buf, off, cnt)?;
            let f = Arc::make_mut(child);
            if let NodeKind::File { blocks, .. } = &mut f.kind { *blocks = BlockMap::from(m); }
            if Arc::as_ptr(child) == old_ptr {
                blk_slices.remove(&old_ptr);
            }
        }
        return Ok(());
    }
    hydrate_file_blocks_at(child, &comps[1..], buf, blk_slices)
}

fn inherit_tree_overlay_state(
    state: &VolumeState,
    snap_name: &str,
) -> (Option<String>, crate::branch_accounting::OwnExtentMap) {
    match state.snapshots.get(snap_name) {
        Some(sn) => match sn.overlay_base_snap.as_deref() {
            Some(root_base) if state.snapshots.contains_key(root_base) => {
                (Some(root_base.to_string()), sn.own_extents.clone())
            }
            Some(_) => (None, Default::default()),
            None => (Some(snap_name.to_string()), Default::default()),
        },
        None => (None, Default::default()),
    }
}

fn apply_tree_own_delta(br: &mut BranchRecord, deltas: &[(rafs_core::ExtentId, i64)]) {
    if br.overlay_base_snap.is_none() || deltas.is_empty() { return; }
    for &(eid, d) in deltas {
        if d > 0 {
            *br.own_extents.entry(eid).or_insert(0) += d as u64;
        } else if d < 0 {
            let sub = (-d) as u64;
            if let Some(cur) = br.own_extents.get_mut(&eid) {
                if *cur <= sub { br.own_extents.remove(&eid); } else { *cur -= sub; }
            }
        }
    }
}

fn rebind_hardlink_slices(
    node: &Arc<FsNode>,
    target_ino: u64,
    sl: (usize, u32),
    slices: &mut BlkSliceMap,
) {
    if node.inode_id == target_ino {
        slices.insert(Arc::as_ptr(node), sl);
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for child in entries.values() {
            rebind_hardlink_slices(child, target_ino, sl, slices);
        }
    }
}

pub(crate) fn try_replay_wal_tree_only(
    state: &mut VolumeState,
    mutation: WalMutation,
    mut hydrate_buf: Option<(&[u8], &mut BlkSliceMap)>,
) -> RafsResult<bool> {
    match mutation {
        WalMutation::CreateSnapshot { meta, source_branch, audit } => {
            let Some(br) = state.branches.get(&source_branch).cloned() else { return Ok(false); };
            state.next_snapshot_seq = state.next_snapshot_seq.max(meta.snapshot_seq + 1);
            let own = if br.overlay_base_snap.is_some() { br.own_extents } else { Default::default() };
            state.snapshots.insert(meta.name.clone(), SnapshotRecord {
                meta, tree: br.tree, overlay_base_snap: br.overlay_base_snap,
                own_extents: own, cached_inode_count: 0,
            });
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit } => {
            if !try_replay_wal_tree_only(
                state,
                WalMutation::CreateSnapshot { meta: snap_meta, source_branch, audit: snap_audit },
                None,
            )? { return Ok(false); }
            state.checkpoints.push(meta);
            push_opt_audit(state, ckpt_audit);
            Ok(true)
        }
        WalMutation::ForkBranch { source_ref, meta, ancestor_snapshots, audit } => {
            let Ok(tree) = resolve_ref_tree(state, &source_ref).cloned() else { return Ok(false); };
            let (ov_base, ov_own) = inherit_tree_overlay_state(state, &source_ref);
            state.branches.insert(meta.name.clone(), BranchRecord {
                meta, tree, ancestor_snapshots, overlay_base_snap: ov_base,
                own_extents: ov_own, usage_cache: None,
            });
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::DeleteBranch { name, audit } => {
            state.branches.remove(&name);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::MetaPolicy { op, updated_at_ms, content_seq, audit } => {
            match op {
                MetaPolicyOp::SetSnapshotPin { name, pinned } => {
                    if let Some(s) = state.snapshots.get_mut(&name) { s.meta.pinned = pinned; }
                }
                MetaPolicyOp::AddGuardrail { rule } => {
                    state.guardrails.retain(|r| r.id != rule.id);
                    state.guardrails.push(rule);
                }
                MetaPolicyOp::RemoveGuardrail { rule_id } => {
                    state.guardrails.retain(|r| r.id != rule_id);
                }
                MetaPolicyOp::SetBranchQuota { branch, policy } => {
                    if let Some(b) = state.branches.get_mut(&branch) { b.meta.quota = policy; }
                }
                MetaPolicyOp::ResetBranch { name, base_snap_name } => {
                    let Some(sn) = state.snapshots.get(&base_snap_name).cloned() else { return Ok(false); };
                    let (ov_base, ov_own) = inherit_tree_overlay_state(state, &base_snap_name);
                    if let Some(b) = state.branches.get_mut(&name) {
                        b.tree = sn.tree;
                        b.overlay_base_snap = ov_base;
                        b.own_extents = ov_own;
                        b.meta.updated_at_ms = updated_at_ms;
                    }
                }
                MetaPolicyOp::ForkBranchBatch { effective_source, branches } => {
                    let Some(sn) = state.snapshots.get(&effective_source).cloned() else { return Ok(false); };
                    let (ov_base, ov_own) = inherit_tree_overlay_state(state, &effective_source);
                    for (meta, ancestor_snapshots, ev) in branches {
                        state.branches.insert(meta.name.clone(), BranchRecord {
                            meta, tree: sn.tree.clone(), ancestor_snapshots,
                            overlay_base_snap: ov_base.clone(), own_extents: ov_own.clone(), usage_cache: None,
                        });
                        push_opt_audit(state, ev);
                    }
                }
                MetaPolicyOp::SetBranchLease { branch, lease } => {
                    if let Some(b) = state.branches.get_mut(&branch) { b.meta.lease = lease; }
                }
                MetaPolicyOp::DeleteSnapshot { name, .. } => {
                    for b in state.branches.values_mut() {
                        if b.overlay_base_snap.as_deref() == Some(name.as_str()) {
                            b.overlay_base_snap = None;
                            b.own_extents.clear();
                        }
                    }
                    for s in state.snapshots.values_mut() {
                        if s.overlay_base_snap.as_deref() == Some(name.as_str()) {
                            s.overlay_base_snap = None;
                            s.own_extents.clear();
                        }
                    }
                    state.snapshots.remove(&name);
                    state.checkpoints.retain(|c| c.snapshot_name != name);
                }
                MetaPolicyOp::RollbackBranch {
                    branch,
                    target_snapshot,
                    safety_snap_name,
                    safety_snap_meta,
                    safety_audit,
                    rollback_audit,
                    restore_audit,
                } => {
                    let Some(old_br) = state.branches.get(&branch).cloned() else { return Ok(false); };
                    let Some(target_sn) = state.snapshots.get(&target_snapshot).cloned() else { return Ok(false); };
                    state.next_snapshot_seq = state.next_snapshot_seq.max(safety_snap_meta.snapshot_seq + 1);
                    let safety_own = if old_br.overlay_base_snap.is_some() { old_br.own_extents } else { Default::default() };
                    state.snapshots.insert(safety_snap_name, SnapshotRecord {
                        meta: safety_snap_meta,
                        tree: old_br.tree,
                        overlay_base_snap: old_br.overlay_base_snap,
                        own_extents: safety_own,
                        cached_inode_count: 0,
                    });
                    let (resolved_ov, resolved_own) = if branch == "main" {
                        (None, Default::default())
                    } else {
                        inherit_tree_overlay_state(state, &target_snapshot)
                    };
                    if let Some(b) = state.branches.get_mut(&branch) {
                        b.tree = target_sn.tree;
                        b.overlay_base_snap = resolved_ov;
                        b.own_extents = resolved_own;
                        if branch != "main" {
                            b.meta.base_snapshot_seq = target_sn.meta.snapshot_seq;
                            if !b.ancestor_snapshots.contains(&target_sn.meta.snapshot_seq) {
                                b.ancestor_snapshots.push(target_sn.meta.snapshot_seq);
                            }
                        }
                        b.meta.updated_at_ms = updated_at_ms;
                    }
                    push_opt_audit(state, Some(safety_audit));
                    push_opt_audit(state, Some(rollback_audit));
                    push_opt_audit(state, restore_audit);
                }
                MetaPolicyOp::CloneFile { branch, src_path, dst_path } => {
                    let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
                    let Ok(src_node) = lookup_node(&br.tree, &src_path) else { return Ok(false); };
                    let NodeKind::File { size, blocks, content_hash } = &src_node.kind else { return Ok(false); };
                    if src_path != dst_path {
                        let dst_comps = split_path_components(&dst_path)?;
                        let existing_dst = lookup_node(&br.tree, &dst_path).ok();
                        if existing_dst.as_ref().map(|d| d.nlink > 1).unwrap_or(false)
                            && hydrate_buf.as_ref().map(|(_, s)| !s.is_empty()).unwrap_or(false)
                        {
                            return Ok(false);
                        }
                        let src_slice = hydrate_buf
                            .as_ref()
                            .and_then(|(_, s)| s.get(&Arc::as_ptr(&src_node)).copied());
                        let id = br.tree.next_inode_id;
                        let kind = NodeKind::File {
                            size: *size, blocks: blocks.clone(), content_hash: content_hash.clone(),
                        };
                        let tree_hash = crate::tree::compute_node_tree_hash_with_owner(
                            src_node.mode, src_node.uid, src_node.gid, &src_node.xattrs, &kind,
                        );
                        let new_node = Arc::new(FsNode {
                            inode_id: id,
                            mode: src_node.mode,
                            uid: src_node.uid,
                            gid: src_node.gid,
                            ctime_ms: updated_at_ms,
                            mtime_ms: updated_at_ms,
                            nlink: 1,
                            xattrs: src_node.xattrs.clone(),
                            kind,
                            tree_hash,
                            chunk_hashes: src_node.chunk_hashes.clone(),
                            dir_acc: Default::default(),
                        });
                        if let (Some(sl), Some((_, ref mut slices))) = (src_slice, hydrate_buf.as_mut()) {
                            slices.insert(Arc::as_ptr(&new_node), sl);
                        }
                        replace_node_at_mut(&mut br.tree.root, &dst_comps, Some(new_node), updated_at_ms)?;
                        br.tree.next_inode_id = id + 1;
                        if let Some(old_dst) = existing_dst {
                            if old_dst.nlink > 1 {
                                crate::posix_dir_mut::sync_inode_nlink_in_place(
                                    &mut br.tree.root, old_dst.inode_id, old_dst.nlink.saturating_sub(1).max(1), updated_at_ms,
                                );
                            }
                        }
                        br.meta.updated_at_ms = updated_at_ms;
                    }
                }
                MetaPolicyOp::PromoteBranch(op) => {
                    let Some(old_target) = state.branches.get(&op.target_branch).cloned() else { return Ok(false); };
                    let Some(src_tree) = state.branches.get(&op.source_branch).map(|b| b.tree.clone()) else { return Ok(false); };
                    state.next_snapshot_seq = state.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
                    let safety_own = if old_target.overlay_base_snap.is_some() { old_target.own_extents } else { Default::default() };
                    state.snapshots.insert(op.safety_snap_name, SnapshotRecord {
                        meta: op.safety_snap_meta,
                        tree: old_target.tree,
                        overlay_base_snap: old_target.overlay_base_snap,
                        own_extents: safety_own,
                        cached_inode_count: 0,
                    });
                    if let Some(tbr) = state.branches.get_mut(&op.target_branch) {
                        tbr.tree = src_tree;
                        tbr.overlay_base_snap = None;
                        tbr.own_extents.clear();
                        tbr.meta.updated_at_ms = updated_at_ms;
                    }
                    push_opt_audit(state, Some(op.safety_audit));
                    push_opt_audit(state, Some(op.promote_audit));
                }
                MetaPolicyOp::MergeBranch(op) => {
                    let Ok(plan) = crate::merge::compute_merge_plan(state, &op.source_branch, &op.target_branch, op.strategy) else {
                        return Ok(false);
                    };
                    let mut saved_slices: Vec<(String, (usize, u32))> = Vec::new();
                    if let Some((_, ref slices)) = hydrate_buf {
                        if !slices.is_empty() {
                            for entry in plan.dels.iter().chain(plan.adds_mods.iter()) {
                                if let Ok(old_n) = lookup_node(&plan.target_tree, &entry.path) {
                                    if old_n.nlink > 1 {
                                        return Ok(false);
                                    }
                                }
                            }
                            for entry in &plan.adds_mods {
                                if let Ok(src_n) = lookup_node(&plan.source_tree, &entry.path) {
                                    crate::fast_wal_dirty::collect_subtree_blk_slices(&src_n, &entry.path, slices, &mut saved_slices);
                                }
                            }
                        }
                    }
                    let Ok((merged, _)) = crate::merge::apply_merge_plan_to_tree(&plan, updated_at_ms) else {
                        return Ok(false);
                    };
                    if let Some((_, ref mut slices)) = hydrate_buf {
                        for (p, sl) in saved_slices {
                            if let Ok(new_n) = lookup_node(&merged, &p) {
                                slices.insert(Arc::as_ptr(&new_n), sl);
                            }
                        }
                    }
                    let Some(old_target) = state.branches.get(&op.target_branch).cloned() else { return Ok(false); };
                    state.next_snapshot_seq = state.next_snapshot_seq.max(op.safety_snap_meta.snapshot_seq + 1);
                    let safety_own = if old_target.overlay_base_snap.is_some() { old_target.own_extents } else { Default::default() };
                    state.snapshots.insert(op.safety_snap_name, SnapshotRecord {
                        meta: op.safety_snap_meta,
                        tree: old_target.tree,
                        overlay_base_snap: old_target.overlay_base_snap,
                        own_extents: safety_own,
                        cached_inode_count: 0,
                    });
                    if let Some(tbr) = state.branches.get_mut(&op.target_branch) {
                        tbr.tree = merged;
                        tbr.overlay_base_snap = None;
                        tbr.own_extents.clear();
                        tbr.meta.updated_at_ms = updated_at_ms;
                    }
                    push_opt_audit(state, Some(op.safety_audit));
                    push_opt_audit(state, Some(op.merge_audit));
                }
            }
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::SetNodeMeta {
            branch, path, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash,
            updated_at_ms, content_seq, audit,
        } => {
            let comps = split_path_components(&path)?;
            let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
            let old_info = hydrate_buf.as_ref().and_then(|(_, s)| {
                lookup_node(&br.tree, &path).ok().and_then(|n| {
                    s.get(&Arc::as_ptr(&n)).copied().map(|sl| (n.inode_id, n.nlink, sl))
                })
            });
            crate::posix_mut::apply_wal_set_node_meta_mut(
                &mut br.tree.root, &comps, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash, updated_at_ms,
            )?;
            if let (Some((ino, nlink, sl)), Some((_, ref mut slices))) = (old_info, hydrate_buf.as_mut()) {
                if nlink > 1 {
                    rebind_hardlink_slices(&br.tree.root, ino, sl, slices);
                } else if let Ok(new_arc) = lookup_node(&br.tree, &path) {
                    slices.insert(Arc::as_ptr(&new_arc), sl);
                }
            }
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::ApplyNode {
            branch, path, node, next_inode_id, updated_at_ms, content_seq, audit, own_extents_delta, ..
        } => {
            let comps = split_path_components(&path)?;
            let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
            if let Some((_, ref mut slices)) = hydrate_buf {
                if let Ok(old_arc) = lookup_node(&br.tree, &path) {
                    // strong_count == 2 means only br.tree + our local old_arc hold it (not shared with snapshots/other branches).
                    if Arc::strong_count(&old_arc) == 2 {
                        slices.remove(&Arc::as_ptr(&old_arc));
                    }
                }
            }
            let old_hl = crate::posix_mut::lookup_node_ref(&br.tree.root, &comps)
                .ok().filter(|n| n.nlink > 1).map(|n| (n.inode_id, n.nlink));
            let old_hl_slice = old_hl.and_then(|(ino, _)| {
                hydrate_buf.as_ref().and_then(|(_, s)| {
                    lookup_node(&br.tree, &path).ok().and_then(|n| s.get(&Arc::as_ptr(&n)).copied().map(|sl| (ino, sl)))
                })
            });
            let new_hl = node.as_ref().filter(|n| n.nlink > 1).cloned();
            replace_node_at_mut(&mut br.tree.root, &comps, node, updated_at_ms)?;
            crate::hardlink_sync::apply_node_hardlink_post_wal(
                &mut br.tree.root, &comps, old_hl, new_hl.as_ref(), updated_at_ms,
            )?;
            let same_hl = old_hl.map(|(i, _)| i) == new_hl.as_ref().map(|n| n.inode_id);
            if !same_hl {
                if let (Some((ino, sl)), Some((_, ref mut slices))) = (old_hl_slice, hydrate_buf.as_mut()) {
                    rebind_hardlink_slices(&br.tree.root, ino, sl, slices);
                }
            }
            apply_tree_own_delta(br, &own_extents_delta);
            br.tree.next_inode_id = br.tree.next_inode_id.max(next_inode_id);
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::WriteFileBlocks {
            branch, path, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, size,
            updated_blocks, content_hash, tree_hash, next_inode_id, updated_at_ms, content_seq, audit, own_extents_delta, ..
        } => {
            let comps = split_path_components(&path)?;
            let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
            validate_parent_dir_exists(&br.tree.root, &comps)?;
            if let Some((buf, ref mut slices)) = hydrate_buf {
                hydrate_file_blocks_at(&mut br.tree.root, &comps, buf, slices)?;
            }
            apply_wal_file_blocks_mut(
                &mut br.tree.root, &comps, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink,
                xattrs, size, updated_blocks, content_hash, tree_hash, updated_at_ms,
            );
            if nlink > 1 {
                if let Ok(updated_arc) = lookup_node(&br.tree, &path) {
                    crate::hardlink_sync::sync_hardlink_content_siblings_wal(
                        &mut br.tree.root, &comps, &updated_arc, updated_at_ms,
                    )?;
                }
            }
            apply_tree_own_delta(br, &own_extents_delta);
            br.tree.next_inode_id = br.tree.next_inode_id.max(next_inode_id);
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::RenamePath {
            branch, from, to, exchange, updated_at_ms, content_seq, audit, own_extents_delta, ..
        } => {
            let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
            if !exchange {
                if let Ok(ov) = lookup_node(&br.tree, &to) {
                    if ov.nlink > 1 && hydrate_buf.as_ref().map(|(_, s)| !s.is_empty()).unwrap_or(false) {
                        return Ok(false);
                    }
                }
            }
            let _ = crate::posix_dir_mut::apply_wal_rename_mut(
                &mut br.tree, &from, &to, exchange, updated_at_ms,
            )?;
            apply_tree_own_delta(br, &own_extents_delta);
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::Hardlink {
            branch, src, dst, updated_at_ms, content_seq, audit, own_extents_delta, ..
        } => {
            let Some(br) = state.branches.get_mut(&branch) else { return Ok(false); };
            let Ok(src_arc) = lookup_node(&br.tree, &src) else { return Ok(false); };
            let src_ino = src_arc.inode_id;
            let src_slice = hydrate_buf
                .as_ref()
                .and_then(|(_, s)| s.get(&Arc::as_ptr(&src_arc)).copied());
            crate::posix_dir_mut::apply_wal_hardlink_mut(&mut br.tree, &src, &dst, updated_at_ms)?;
            if let (Some(sl), Some((_, ref mut slices))) = (src_slice, hydrate_buf.as_mut()) {
                rebind_hardlink_slices(&br.tree.root, src_ino, sl, slices);
            }
            apply_tree_own_delta(br, &own_extents_delta);
            br.meta.updated_at_ms = updated_at_ms;
            state.content_seq = state.content_seq.max(content_seq);
            push_opt_audit(state, audit);
            Ok(true)
        }
        WalMutation::ImportDelta3(op) => crate::wal_replay_r12::replay_import_delta3_tree_only(state, *op),
        WalMutation::ImportDirBatch(op) => {
            let bname = op.branch.clone();
            let odelta = op.own_extents_delta.clone();
            let ok = crate::wal_replay_r12::replay_import_dir_batch_tree_only(state, *op)?;
            if ok { if let Some(br) = state.branches.get_mut(&bname) { apply_tree_own_delta(br, &odelta); } }
            Ok(ok)
        }
        _ => Ok(false),
    }
}

fn load_trees_with_lazy_blocks(
    path: &Path,
    include_blocks: bool,
    require_dedup: bool,
) -> RafsResult<Option<(VolumeState, RecoveryReport, Vec<u8>, BlkSliceMap)>> {
    let (file, sb, mut report, has_clean_empty_wal) = probe_storage_readonly_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((_, mut state, buf, mut blk_slices)) =
        read_rbin3_trees_with_header(&file, &sb, include_blocks, require_dedup)?
    else { return Ok(None); };
    if has_clean_empty_wal {
        return Ok(Some((state, report, buf, blk_slices)));
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected { return Ok(None); }
    let mut last_seq = sb.commit_seq;
    let n_frames = scan.records.len();
    let do_hydrate = require_dedup && !include_blocks;
    for rec in scan.records {
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else { return Ok(None); };
        let h = if do_hydrate { Some((buf.as_slice(), &mut blk_slices)) } else { None };
        if !try_replay_wal_tree_only(&mut state, mutation, h)? { return Ok(None); }
        last_seq = rec.commit_seq;
    }
    report.replayed_wal_frames = n_frames;
    report.final_commit_seq = last_seq;
    Ok(Some((state, report, buf, blk_slices)))
}

pub fn open_volume_trees_readonly(
    path: &Path,
    include_blocks: bool,
) -> RafsResult<(VolumeState, RecoveryReport)> {
    if let Some((state, report, _, _)) = load_trees_with_lazy_blocks(path, include_blocks, include_blocks)? {
        return Ok((state, report));
    }
    let (_, state, full_report) = open_volume_image_readonly(path)?;
    Ok((state, full_report))
}

pub(crate) fn resolve_node_blocks(node: &Arc<FsNode>, buf: &[u8], slices: &BlkSliceMap) -> RafsResult<BTreeMap<u64, BlockRef>> {
    if let NodeKind::File { blocks, .. } = &node.kind {
        if !blocks.is_empty() {
            return Ok(blocks.inner.as_ref().clone());
        }
    }
    if let Some(&(off, cnt)) = slices.get(&Arc::as_ptr(node)) {
        return decode_blocks_slice(buf, off, cnt);
    }
    Ok(BTreeMap::new())
}

fn fill_lazy_diff_blocks(
    state: &VolumeState, from_ref: &str, to_ref: &str, diff: &mut TreeDiff, buf: &[u8], slices: &BlkSliceMap,
) -> RafsResult<()> {
    let (from_tree, to_tree) = (resolve_ref_tree(state, from_ref)?, resolve_ref_tree(state, to_ref)?);
    for entry in &mut diff.entries {
        match entry.kind {
            DiffKind::Added | DiffKind::Deleted => {
                let t = if entry.kind == DiffKind::Added { to_tree } else { from_tree };
                if let Ok(n) = lookup_node(t, &entry.path) {
                    if matches!(n.kind, NodeKind::File { .. }) {
                        entry.changed_blocks = resolve_node_blocks(&n, buf, slices)?.keys().copied().collect();
                    }
                }
            }
            DiffKind::Modified => {
                if let (Ok(bn), Ok(tn)) = (lookup_node(from_tree, &entry.path), lookup_node(to_tree, &entry.path)) {
                    let bb = resolve_node_blocks(&bn, buf, slices)?;
                    let tb = resolve_node_blocks(&tn, buf, slices)?;
                    let all: BTreeSet<u64> = bb.keys().chain(tb.keys()).copied().collect();
                    let mut changed = Vec::new();
                    for idx in all {
                        let eq = match (bb.get(&idx), tb.get(&idx)) {
                            (None, None) => true,
                            (Some(a), Some(b)) => a.len == b.len && if !a.sha256_hex.is_empty() && !b.sha256_hex.is_empty() {
                                a.sha256_hex == b.sha256_hex
                            } else { a.extent_id == b.extent_id },
                            _ => false,
                        };
                        if !eq { changed.push(idx); }
                    }
                    entry.changed_blocks = changed;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn diff_refs_fast(path: &Path, from_ref: &str, to_ref: &str) -> RafsResult<TreeDiff> {
    if let Some((state, _, buf, slices)) = load_trees_with_lazy_blocks(path, false, true)? {
        let mut diff = diff_refs(&state, from_ref, to_ref)?;
        fill_lazy_diff_blocks(&state, from_ref, to_ref, &mut diff, &buf, &slices)?;
        return Ok(diff);
    }
    let (_, state, _) = open_volume_image_readonly(path)?;
    diff_refs(&state, from_ref, to_ref)
}

pub fn changed_since_checkpoint_fast(path: &Path, branch: &str, ckpt_id: &str) -> RafsResult<TreeDiff> {
    if let Some((state, _, buf, slices)) = load_trees_with_lazy_blocks(path, false, true)? {
        let ck = crate::checkpoint::find_checkpoint(&state, ckpt_id)?;
        let mut diff = diff_refs(&state, &ck.snapshot_name, branch)?;
        fill_lazy_diff_blocks(&state, &ck.snapshot_name, branch, &mut diff, &buf, &slices)?;
        return Ok(diff);
    }
    let (_, state, _) = open_volume_image_readonly(path)?;
    changed_since_checkpoint(&state, branch, ckpt_id)
}
