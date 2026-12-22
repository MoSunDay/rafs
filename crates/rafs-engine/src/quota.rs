use crate::branch_accounting::{compute_overlay_exclusive_bytes, BranchUsageCache};
use crate::state::{append_wal_mutation, ensure_writable, push_audit, MetaPolicyOp, VolumeState, WalMutation};
use crate::tree::{collect_tree_extents, count_tree_inodes, lookup_node, NodeKind};
use rafs_core::{
    compute_sha256, hash_to_hex, AuditOp, BranchMeta, Hash32, QuotaPolicy, RafsError, RafsResult, BLOCK_SIZE,
};
use rafs_storage::StorageState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchUsage {
    pub branch: String,
    pub logical_bytes: u64,
    pub shared_bytes: u64,
    pub exclusive_cow_bytes: u64,
    pub inode_count: u64,
    pub policy: QuotaPolicy,
}

pub fn compute_branch_usage(
    store: &StorageState,
    state: &VolumeState,
    branch: &str,
) -> RafsResult<BranchUsage> {
    let rec = state
        .branches
        .get(branch)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
    let mut local_extents = BTreeMap::new();
    collect_tree_extents(&rec.tree.root, &mut local_extents);

    let mut logical_bytes = 0u64;
    let mut shared_bytes = 0u64;
    let mut exclusive_cow_bytes = 0u64;
    if rec.overlay_base_snap.is_some() {
        exclusive_cow_bytes = compute_overlay_exclusive_bytes(store, &rec.own_extents);
        for (eid, cnt) in &local_extents {
            if let Some(ext) = store.extents.get(eid) {
                logical_bytes += ext.payload_len as u64 * cnt;
                let own_cnt = rec.own_extents.get(eid).copied().unwrap_or(0);
                if !(own_cnt > 0 && ext.refcount == own_cnt) {
                    shared_bytes += ext.payload_len as u64;
                }
            }
        }
    } else {
        for (eid, cnt) in &local_extents {
            if let Some(ext) = store.extents.get(eid) {
                logical_bytes += ext.payload_len as u64 * cnt;
                if ext.refcount == *cnt {
                    exclusive_cow_bytes += ext.payload_len as u64;
                } else {
                    shared_bytes += ext.payload_len as u64;
                }
            }
        }
    }
    Ok(BranchUsage {
        branch: branch.to_string(),
        logical_bytes,
        shared_bytes,
        exclusive_cow_bytes,
        inode_count: count_tree_inodes(&rec.tree.root),
        policy: rec.meta.quota.clone(),
    })
}

pub fn set_branch_quota(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch: &str,
    policy: QuotaPolicy,
) -> RafsResult<BranchMeta> {
    ensure_writable(store, state)?;
    let br = state
        .branches
        .get_mut(branch)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
    br.meta.quota = policy.clone();
    let meta = br.meta.clone();
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchQuota { branch: branch.to_string(), policy },
        updated_at_ms: rafs_core::now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(meta)
}

pub fn estimate_exclusive_write_delta(
    store: &StorageState,
    state: &VolumeState,
    branch: &str,
    path: &str,
    offset: u64,
    data: &[u8],
) -> u64 {
    estimate_exclusive_write_delta_prehashed(store, state, branch, path, offset, data, None)
}

pub fn estimate_exclusive_write_delta_prehashed(
    store: &StorageState,
    state: &VolumeState,
    branch: &str,
    path: &str,
    offset: u64,
    data: &[u8],
    prehashed: Option<&[(Hash32, String, u32)]>,
) -> u64 {
    if data.is_empty() {
        return 0;
    }
    let Some(br) = state.branches.get(branch) else {
        return data.len() as u64;
    };
    if br.meta.quota.max_exclusive_bytes.is_none() {
        return 0;
    }
    let existing_node = lookup_node(&br.tree, path).ok();
    let existing_blocks = existing_node.as_deref().and_then(|n| match &n.kind {
        NodeKind::File { blocks, .. } => Some(blocks),
        _ => None,
    });
    let dedup = state.dedup_enabled;
    let mut delta = 0u64;
    let mut pos = 0usize;
    while pos < data.len() {
        let cur_off = offset + pos as u64;
        let blk_idx = cur_off / BLOCK_SIZE as u64;
        let blk_off = (cur_off % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - blk_off).min(data.len() - pos);
        let slice = &data[pos..pos + chunk];

        let existing_ref = existing_blocks.and_then(|m| m.get(&blk_idx));
        let full_overwrite = blk_off == 0 && (chunk == BLOCK_SIZE || existing_ref.map(|b| (b.len as usize) <= chunk).unwrap_or(true));
        if dedup && full_overwrite {
            let hit = if let Some((_, ref hex, _)) = prehashed.and_then(|v| v.get(pos / BLOCK_SIZE)) {
                store.dedup_index.contains_key(hex)
            } else {
                store.dedup_index.contains_key(&hash_to_hex(&compute_sha256(slice)))
            };
            if hit {
                pos += chunk;
                continue;
            }
        }
        let target_blk_len = existing_ref
            .map(|b| (b.len as usize).max(blk_off + chunk))
            .unwrap_or(blk_off + chunk) as u64;
        if let Some(bref) = existing_ref {
            let global_cnt = store.extents.get(&bref.extent_id).map(|e| e.refcount).unwrap_or(0);
            if global_cnt == 1 {
                delta += target_blk_len.saturating_sub(bref.len as u64);
                pos += chunk;
                continue;
            }
        }
        delta += target_blk_len;
        pos += chunk;
    }
    delta
}

pub fn check_branch_quota(
    store: &StorageState,
    state: &mut VolumeState,
    branch: &str,
    additional_exclusive_bytes: u64,
    additional_inodes: u64,
    path: Option<&str>,
    agent_id: Option<String>,
) -> RafsResult<()> {
    let policy = state
        .branches
        .get(branch)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?
        .meta
        .quota
        .clone();
    if policy.max_exclusive_bytes.is_none() && policy.max_inodes.is_none() {
        return Ok(());
    }
    // O(1) fast-path using cached BranchUsageCache; exact slow-path refresh ONLY on miss or limit hit!
    let (mut cur_excl, mut cur_inodes) = {
        let br = &mut state.branches.get_mut(branch).unwrap();
        if let Some(ref c) = br.usage_cache.as_ref().filter(|c| c.valid_content_seq == state.content_seq) {
            (c.exclusive_cow_bytes, c.inode_count)
        } else {
            let ino_cnt = count_tree_inodes(&br.tree.root);
            let excl = if br.overlay_base_snap.is_some() {
                compute_overlay_exclusive_bytes(store, &br.own_extents)
            } else {
                let mut local = BTreeMap::new();
                collect_tree_extents(&br.tree.root, &mut local);
                local.iter().filter_map(|(eid, &cnt)| {
                    store.extents.get(eid).filter(|e| e.refcount == cnt).map(|e| e.payload_len as u64)
                }).sum()
            };
            br.usage_cache = Some(BranchUsageCache {
                inode_count: ino_cnt,
                exclusive_cow_bytes: excl,
                valid_content_seq: state.content_seq,
            });
            (excl, ino_cnt)
        }
    };
    if let Some(limit) = policy.max_exclusive_bytes {
        let mut requested = cur_excl.saturating_add(additional_exclusive_bytes);
        if requested > limit {
            // Exact recompute double-check before rejecting
            let exact = compute_branch_usage(store, state, branch)?;
            cur_excl = exact.exclusive_cow_bytes;
            cur_inodes = exact.inode_count;
            if let Some(br) = state.branches.get_mut(branch) {
                br.usage_cache = Some(BranchUsageCache {
                    inode_count: cur_inodes,
                    exclusive_cow_bytes: cur_excl,
                    valid_content_seq: state.content_seq,
                });
            }
            requested = cur_excl.saturating_add(additional_exclusive_bytes);
            if requested > limit {
                push_audit(
                    state,
                    branch,
                    agent_id,
                    AuditOp::QuotaExceeded,
                    path.map(|s| s.to_string()),
                    None,
                    None,
                    format!("exclusive bytes quota exceeded: limit={limit}, requested={requested}"),
                );
                return Err(RafsError::QuotaExceeded {
                    branch: branch.to_string(),
                    limit,
                    requested,
                });
            }
        }
    }
    if let Some(limit) = policy.max_inodes {
        let mut requested = cur_inodes.saturating_add(additional_inodes);
        if requested > limit {
            let exact = compute_branch_usage(store, state, branch)?;
            cur_inodes = exact.inode_count;
            if let Some(br) = state.branches.get_mut(branch) {
                br.usage_cache = Some(BranchUsageCache {
                    inode_count: cur_inodes,
                    exclusive_cow_bytes: exact.exclusive_cow_bytes,
                    valid_content_seq: state.content_seq,
                });
            }
            requested = cur_inodes.saturating_add(additional_inodes);
        }
        if requested > limit {
            push_audit(
                state,
                branch,
                agent_id,
                AuditOp::QuotaExceeded,
                path.map(|s| s.to_string()),
                None,
                None,
                format!("inode quota exceeded: limit={limit}, requested={requested}"),
            );
            return Err(RafsError::QuotaExceeded {
                branch: branch.to_string(),
                limit,
                requested,
            });
        }
    }
    Ok(())
}
