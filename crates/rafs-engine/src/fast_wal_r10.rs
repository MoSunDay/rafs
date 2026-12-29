use crate::bin_codec::RBIN3_HEADER_SIZE;
use crate::diff::{diff_trees, DiffKind};
use crate::guardrail::{enforce_guardrails, GuardOp};
use crate::merge::{apply_merge_plan_to_tree, compute_merge_plan, MergeReport};
use crate::reflink::ReflinkStats;
use crate::state::{MetaPolicyOp, VolumeState, WalMutation};
use crate::tree::{
    compute_node_tree_hash_with_owner, count_tree_inodes, lookup_node,
    validate_parent_dir_exists, NodeKind,
};
use crate::tree_reader::{read_rbin3_trees_with_header, try_replay_wal_tree_only, BlkSliceMap};
use crate::wal_codec::{decode_wal_mutation, encode_wal_mutation};
use rafs_core::{
    normalize_path, now_ms, split_path_components, AuditEvent, AuditOp, CommitSeq, HealthState,
    MergeStrategy, RafsError, RafsResult, SnapshotMeta, Superblock,
};
use rafs_storage::{append_wal_record_raw, open_storage_rw_header, scan_wal_records};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct FastTreeWalCtx {
    pub file: File,
    pub sb: Superblock,
    pub state: VolumeState,
    pub buf: Vec<u8>,
    pub blk_slices: BlkSliceMap,
    pub wal_cursor: u64,
    pub next_tx_id: u64,
    pub next_commit_seq: CommitSeq,
}

pub(crate) fn load_fast_tree_wal_ctx(path: &Path, keep_slices: bool) -> RafsResult<Option<FastTreeWalCtx>> {
    let (file, sb) = open_storage_rw_header(path)?;
    if sb.degraded_ro || sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some((_, mut state, buf, mut blk_slices)) =
        read_rbin3_trees_with_header(&file, &sb, false, false)?
    else {
        return Ok(None);
    };
    if !matches!(state.health, HealthState::Healthy) {
        return Ok(None);
    }
    let scan = scan_wal_records(&file, &sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    let wal_used = scan.valid_end_offset.saturating_sub(sb.wal_region_offset);
    if wal_used >= (sb.wal_region_size * 3) / 4 {
        return Ok(None);
    }
    let mut last_seq = sb.commit_seq;
    let mut max_tx_id = 0u64;
    for rec in scan.records {
        last_seq = rec.commit_seq;
        max_tx_id = max_tx_id.max(rec.tx_id);
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        let h = if keep_slices { Some((buf.as_slice(), &mut blk_slices)) } else { None };
        if !try_replay_wal_tree_only(&mut state, mutation, h)? {
            return Ok(None);
        }
    }
    Ok(Some(FastTreeWalCtx {
        file,
        sb,
        state,
        buf,
        blk_slices,
        wal_cursor: scan.valid_end_offset,
        next_tx_id: max_tx_id.saturating_add(1),
        next_commit_seq: last_seq.saturating_add(1),
    }))
}

pub(crate) fn commit_fast_tree_wal(ctx: &FastTreeWalCtx, wal_mut: &WalMutation) -> RafsResult<bool> {
    let payload = encode_wal_mutation(wal_mut)?;
    match append_wal_record_raw(
        &ctx.file,
        &ctx.sb,
        ctx.wal_cursor,
        ctx.next_tx_id,
        ctx.next_commit_seq,
        &payload,
    ) {
        Ok(Some(_)) => Ok(true),
        Ok(None) | Err(RafsError::NoSpace(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn try_fast_clone_file(
    path: &Path,
    branch: &str,
    src: &str,
    dst: &str,
    agent_id: Option<String>,
) -> RafsResult<Option<ReflinkStats>> {
    let src_norm = normalize_path(src)?;
    let dst_norm = normalize_path(dst)?;
    let dst_comps = split_path_components(&dst_norm)?;
    let Some(mut ctx) = load_fast_tree_wal_ctx(path, true)? else {
        return Ok(None);
    };
    if !ctx.state.branches.contains_key(branch) {
        return Ok(None);
    }
    enforce_guardrails(&mut ctx.state, branch, GuardOp::Write, &dst_norm, agent_id.clone())?;
    let br = ctx.state.branches.get(branch).unwrap();
    let src_node = lookup_node(&br.tree, &src_norm)?;
    let NodeKind::File { size, blocks, content_hash } = &src_node.kind else {
        return Err(crate::fast_bugfix_r18::non_file_kind_err(&src_node.kind, &src_norm));
    };
    let shared_blocks = if let Some(lref) = ctx.blk_slices.get(&Arc::as_ptr(&src_node)) {
        crate::fast_large_delta::lazy_exact_block_count(&ctx.buf, lref)?
    } else if !blocks.is_empty() {
        blocks.len()
    } else if *size == 0 {
        0
    } else {
        return Ok(None);
    };
    let stats = ReflinkStats {
        shared_blocks,
        copied_edge_bytes: 0,
        cloned_bytes: *size,
    };
    if src_norm == dst_norm {
        return Ok(Some(stats));
    }
    validate_parent_dir_exists(&br.tree.root, &dst_comps)?;
    let existing_dst = lookup_node(&br.tree, &dst_norm).ok();
    if let Some(ref existing) = existing_dst {
        if matches!(existing.kind, NodeKind::Dir { .. }) {
            return Err(RafsError::IsADirectory(format!(
                "reflink target '{dst_norm}' is a directory"
            )));
        }
    }
    let add_ino = if existing_dst.is_none() { 1u64 } else { 0u64 };
    if let Some(max_inodes) = br.meta.quota.max_inodes {
        let cur_inodes = count_tree_inodes(&br.tree.root);
        let req = cur_inodes.saturating_add(add_ino);
        if req > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: branch.to_string(),
                limit: max_inodes,
                requested: req,
            });
        }
    }
    let kind_for_hash = NodeKind::File {
        size: *size,
        blocks: Default::default(),
        content_hash: content_hash.clone(),
    };
    let new_hash = compute_node_tree_hash_with_owner(
        src_node.mode, src_node.uid, src_node.gid, &src_node.xattrs, &kind_for_hash,
    );
    let ts = now_ms();
    let cseq = ctx.state.content_seq.saturating_add(1);
    let audit = AuditEvent {
        seq: ctx.state.next_audit_seq,
        ts_ms: ts,
        branch: branch.to_string(),
        agent_id,
        op: AuditOp::Reflink,
        path: Some(dst_norm.clone()),
        old_hash: None,
        new_hash: Some(new_hash),
        detail: format!("reflink {src_norm} -> {dst_norm} ({shared_blocks} shared blocks)"),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::CloneFile {
            branch: branch.to_string(),
            src_path: src_norm,
            dst_path: dst_norm,
        },
        updated_at_ms: ts,
        content_seq: cseq,
        audit: Some(audit),
    };
    if commit_fast_tree_wal(&ctx, &wal_mut)? {
        Ok(Some(stats))
    } else {
        Ok(None)
    }
}

fn build_safety_snap_and_audit(
    state: &VolumeState,
    target_branch: &str,
    safety_name: &str,
    old_hash: &str,
    label_key: &str,
    label_val: &str,
    agent_id: Option<String>,
    ts: u64,
) -> (SnapshotMeta, AuditEvent) {
    let snap_seq = state.next_snapshot_seq;
    let meta = SnapshotMeta {
        name: safety_name.to_string(),
        snapshot_seq: snap_seq,
        root_content_seq: state.content_seq,
        created_at_ms: ts,
        source_branch: target_branch.to_string(),
        root_hash: old_hash.to_string(),
        pinned: true,
        is_safety_snapshot: true,
        application_consistent: false,
        labels: std::collections::BTreeMap::from([(label_key.into(), label_val.into())]),
    };
    let audit = AuditEvent {
        seq: state.next_audit_seq,
        ts_ms: ts,
        branch: target_branch.to_string(),
        agent_id,
        op: AuditOp::SnapshotCreate,
        path: None,
        old_hash: None,
        new_hash: Some(old_hash.to_string()),
        detail: format!("created snapshot '{safety_name}' (seq={snap_seq})"),
    };
    (meta, audit)
}

pub fn try_fast_promote_branch(
    path: &Path,
    source_branch: &str,
    target_branch: &str,
    agent_id: Option<String>,
) -> RafsResult<Option<String>> {
    if source_branch == target_branch {
        return Err(RafsError::InvalidArgument("source and target branches must differ".into()));
    }
    let Some(mut q) = crate::fast_quota_full::load_fast_quota_tree_wal(path, &[source_branch, target_branch])? else {
        return Ok(None);
    };
    if !q.ctx.state.branches.contains_key(source_branch) || !q.ctx.state.branches.contains_key(target_branch) {
        return Ok(None);
    }
    let target_tree = q.ctx.state.branches[target_branch].tree.clone();
    let src_tree = q.ctx.state.branches[source_branch].tree.clone();
    let promo_diff = diff_trees(target_branch, &target_tree, source_branch, &src_tree);
    for entry in &promo_diff.entries {
        let gop = if entry.kind == DiffKind::Deleted { GuardOp::Delete } else { GuardOp::Write };
        enforce_guardrails(&mut q.ctx.state, target_branch, gop, &entry.path, agent_id.clone())?;
    }
    if let Some(max_inodes) = q.ctx.state.branches[target_branch].meta.quota.max_inodes {
        let src_inodes = count_tree_inodes(&src_tree.root);
        if src_inodes > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(), limit: max_inodes, requested: src_inodes,
            });
        }
    }
    if let Some(max_bytes) = q.ctx.state.branches[target_branch].meta.quota.max_exclusive_bytes {
        if crate::fast_quota_full::check_fast_promote_exclusive_quota(
            &q, source_branch, target_branch, max_bytes,
        )?
        .is_none()
        {
            return Ok(None);
        }
    }
    let ctx = q.ctx;
    let ts = now_ms();
    let safety_name = format!("safety-promote-{target_branch}-{}", ctx.state.next_snapshot_seq);
    if ctx.state.snapshots.contains_key(&safety_name) || ctx.state.branches.contains_key(&safety_name) {
        return Err(RafsError::AlreadyExists(format!("ref '{safety_name}' already exists")));
    }
    let old_hash = target_tree.root.tree_hash.clone();
    let new_hash = src_tree.root.tree_hash.clone();
    let (safety_meta, safety_audit) = build_safety_snap_and_audit(
        &ctx.state, target_branch, &safety_name, &old_hash, "promoted_from", source_branch, agent_id.clone(), ts,
    );
    let promote_audit = AuditEvent {
        seq: ctx.state.next_audit_seq.saturating_add(1),
        ts_ms: ts,
        branch: target_branch.to_string(),
        agent_id,
        op: AuditOp::BranchPromote,
        path: None,
        old_hash: Some(old_hash),
        new_hash: Some(new_hash),
        detail: format!("promoted '{source_branch}' onto '{target_branch}' (safety='{safety_name}')"),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::PromoteBranch(Box::new(crate::wal_replay_r8::PromoteWalOp {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            safety_snap_name: safety_name.clone(),
            safety_snap_meta: safety_meta,
            safety_audit,
            promote_audit,
        })),
        updated_at_ms: ts,
        content_seq: ctx.state.content_seq.saturating_add(1),
        audit: None,
    };
    if commit_fast_tree_wal(&ctx, &wal_mut)? { Ok(Some(safety_name)) } else { Ok(None) }
}

pub fn try_fast_merge_branches(
    path: &Path,
    source_branch: &str,
    target_branch: &str,
    strategy: MergeStrategy,
    agent_id: Option<String>,
) -> RafsResult<Option<MergeReport>> {
    if source_branch == target_branch {
        return Err(RafsError::InvalidArgument("cannot merge a branch into itself".into()));
    }
    let Some(mut q) = crate::fast_quota_full::load_fast_quota_tree_wal(path, &[source_branch, target_branch])? else {
        return Ok(None);
    };
    if !q.ctx.state.branches.contains_key(source_branch) || !q.ctx.state.branches.contains_key(target_branch) {
        return Ok(None);
    }
    let plan = compute_merge_plan(&q.ctx.state, source_branch, target_branch, strategy)?;
    let lca_seq = plan.lca_seq;
    let conflicts = plan.conflicts.clone();
    if !conflicts.is_empty() && strategy == MergeStrategy::Abort {
        return Ok(Some(MergeReport {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            lca_snapshot_seq: lca_seq,
            strategy,
            committed: false,
            safety_snapshot: None,
            applied_paths: Vec::new(),
            conflicts,
            new_root_hash: plan.target_tree.root.tree_hash.clone(),
        }));
    }
    for entry in plan.adds_mods.iter().chain(plan.dels.iter()) {
        let gop = if entry.kind == DiffKind::Deleted { GuardOp::Delete } else { GuardOp::Write };
        enforce_guardrails(&mut q.ctx.state, target_branch, gop, &entry.path, agent_id.clone())?;
    }
    let ts = now_ms();
    let (merged, applied_paths) = apply_merge_plan_to_tree(&plan, ts)?;
    if let Some(max_inodes) = q.ctx.state.branches[target_branch].meta.quota.max_inodes {
        let merged_inodes = count_tree_inodes(&merged.root);
        if merged_inodes > max_inodes {
            return Err(RafsError::QuotaExceeded {
                branch: target_branch.to_string(), limit: max_inodes, requested: merged_inodes,
            });
        }
    }
    if let Some(max_bytes) = q.ctx.state.branches[target_branch].meta.quota.max_exclusive_bytes {
        if crate::fast_quota_full::check_fast_merge_exclusive_quota(
            &q, source_branch, target_branch, &merged.root, max_bytes,
        )?
        .is_none()
        {
            return Ok(None);
        }
    }
    let ctx = q.ctx;
    let safety_name = format!("safety-merge-{target_branch}-{}", ctx.state.next_snapshot_seq);
    if ctx.state.snapshots.contains_key(&safety_name) || ctx.state.branches.contains_key(&safety_name) {
        return Err(RafsError::AlreadyExists(format!("ref '{safety_name}' already exists")));
    }
    let old_hash = plan.target_tree.root.tree_hash.clone();
    let new_hash = merged.root.tree_hash.clone();
    let (safety_meta, safety_audit) = build_safety_snap_and_audit(
        &ctx.state, target_branch, &safety_name, &old_hash, "merge_source", source_branch, agent_id.clone(), ts,
    );
    let merge_audit = AuditEvent {
        seq: ctx.state.next_audit_seq.saturating_add(1),
        ts_ms: ts,
        branch: target_branch.to_string(),
        agent_id,
        op: AuditOp::Merge,
        path: None,
        old_hash: Some(old_hash),
        new_hash: Some(new_hash.clone()),
        detail: format!(
            "merged '{source_branch}' into '{target_branch}' (strategy={strategy:?}, applied={}, conflicts={})",
            applied_paths.len(),
            conflicts.len()
        ),
    };
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::MergeBranch(Box::new(crate::wal_replay_r8::MergeWalOp {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            strategy,
            safety_snap_name: safety_name.clone(),
            safety_snap_meta: safety_meta,
            safety_audit,
            merge_audit,
        })),
        updated_at_ms: ts,
        content_seq: ctx.state.content_seq.saturating_add(1),
        audit: None,
    };
    if commit_fast_tree_wal(&ctx, &wal_mut)? {
        Ok(Some(MergeReport {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            lca_snapshot_seq: lca_seq,
            strategy,
            committed: true,
            safety_snapshot: Some(safety_name),
            applied_paths,
            conflicts,
            new_root_hash: new_hash,
        }))
    } else {
        Ok(None)
    }
}
