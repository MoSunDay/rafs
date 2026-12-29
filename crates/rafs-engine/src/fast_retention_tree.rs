use crate::bin_codec::{RBIN3_FLAG_EXTENTS_SORTED, RBIN3_HEADER_SIZE};
use crate::ref_metrics::read_rbin3_tail_v2;
use crate::dedup_index_disk::{bsearch_extent_record_on_disk, replay_wal_for_fast_write_opts};
use crate::fast_quota_inspect::resolve_live_refcount_bound;
use crate::fast_retention_dirty::commit_coalesced_retention_wal;
use crate::retention_gc::RetentionReport;
use crate::state::{MetaPolicyOp, WalMutation};
use crate::tree_reader::read_rbin3_trees_with_head;
use ahash::{AHashMap, AHashSet};
use rafs_core::{
    now_ms, AuditEvent, AuditOp, ExtentId, HealthState, RafsResult, SnapshotMeta,
    RetentionPolicy, Superblock,
};
use rafs_storage::GcReclaimStats;
use std::collections::BTreeSet;
use std::fs::File;

/// Tree-assisted dirty retention fallback when tail-only `ExactDirtyState` bails (e.g. WAL has `CloneFile` / `ResetBranch`).
pub(crate) fn try_fast_apply_retention_tree_dirty(
    file: &File,
    sb: &Superblock,
    policy: &RetentionPolicy,
    now_override_ms: Option<u64>,
) -> RafsResult<Option<RetentionReport>> {
    if sb.wal_fenced || sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let Some(tail) = read_rbin3_tail_v2(file, sb)? else { return Ok(None); };
    let Some((hdr, mut state, buf, mut blk_slices, (init_eid, init_hits, init_saved))) =
        read_rbin3_trees_with_head(file, sb, false, None)?
    else { return Ok(None); };
    if !matches!(state.health, HealthState::Healthy) || (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
        return Ok(None);
    }
    let Some(wal) = replay_wal_for_fast_write_opts(
        file, sb, &mut state, &buf, &mut blk_slices, init_eid, init_hits, init_saved, false,
    )? else { return Ok(None); };
    if wal.live_count_uncertain
        || wal.rc_dec_uncertain_below_eid > 0
        || !wal.wal_removed.is_empty()
    {
        return Ok(None);
    }

    let mut touched: AHashSet<ExtentId> = AHashSet::new();
    touched.extend(wal.wal_upserted.keys().copied());
    touched.extend(wal.wal_rc_deltas.keys().copied());
    if touched.len() > 2048 { return Ok(None); }

    let mut live_extents = hdr.extent_count as i64;
    let mut live_bytes = hdr.live_extent_bytes as i64;
    for eid in touched {
        let disk_rec = if eid < init_eid { bsearch_extent_record_on_disk(file, sb, &hdr, eid)? } else { None };
        let was_live = disk_rec.is_some();
        let Some((rc_lb, is_exact, cur_plen)) = resolve_live_refcount_bound(file, sb, &hdr, eid, &wal)? else {
            return Ok(None);
        };
        if rc_lb == 0 && !is_exact { return Ok(None); }
        if was_live && rc_lb == 0 {
            let dr = disk_rec.unwrap();
            live_extents -= 1;
            live_bytes -= dr.payload_len as i64;
        } else if !was_live && rc_lb > 0 {
            live_extents += 1;
            live_bytes += cur_plen as i64;
        }
    }

    let now = now_override_ms.unwrap_or_else(now_ms);
    let mut ordered: Vec<SnapshotMeta> = state.snapshots.values().map(|s| s.meta.clone()).collect();
    ordered.sort_by_key(|m| m.snapshot_seq);
    let protected_ancestors = crate::state::active_ancestor_snapshot_seqs(&state);
    let mut keep_set: BTreeSet<String> = BTreeSet::new();
    let mut protected_list: Vec<String> = Vec::new();
    for meta in &ordered {
        if meta.pinned || protected_ancestors.contains(&meta.snapshot_seq) {
            keep_set.insert(meta.name.clone());
            protected_list.push(meta.name.clone());
        }
    }
    if let Some(n) = policy.keep_last_n {
        for meta in ordered.iter().rev().take(n) { keep_set.insert(meta.name.clone()); }
    }
    if let Some(max_age_secs) = policy.max_age_secs {
        let cutoff = now.saturating_sub(max_age_secs.saturating_mul(1000));
        for meta in &ordered {
            if meta.created_at_ms >= cutoff { keep_set.insert(meta.name.clone()); }
        }
    }
    let mut to_delete: Vec<SnapshotMeta> = Vec::new();
    let mut kept_snapshots: Vec<String> = Vec::new();
    for meta in &ordered {
        if keep_set.contains(&meta.name) { kept_snapshots.push(meta.name.clone()); }
        else { to_delete.push(meta.clone()); }
    }
    if to_delete.is_empty() {
        return Ok(Some(RetentionReport {
            kept_snapshots,
            deleted_snapshots: Vec::new(),
            protected_pinned_or_ancestor: protected_list,
            gc: GcReclaimStats {
                reclaimed_extents: 0,
                reclaimed_bytes: 0,
                live_extents: live_extents.max(0) as u64,
                live_bytes: live_bytes.max(0) as u64,
            },
        }));
    }

    // Handle deleting known overlay snapshots (zero or exact post-ckpt own_extents) cleanly.
    let mut extra_dec: AHashMap<ExtentId, i64> = AHashMap::new();
    let mut reclaimed_ext = 0u64;
    let mut reclaimed_bytes = 0u64;
    for meta in &to_delete {
        let Some(sn) = state.snapshots.get(&meta.name) else { return Ok(None); };
        let has_dep = state.branches.values().any(|b| b.overlay_base_snap.as_deref() == Some(meta.name.as_str()))
            || state.snapshots.values().any(|s| s.overlay_base_snap.as_deref() == Some(meta.name.as_str()));
        if has_dep {
            return Ok(None);
        }
        let dec_extents: crate::branch_accounting::OwnExtentMap = if sn.overlay_base_snap.is_none() {
            let Some(post) = crate::fast_cancel_r19::collect_full_snap_retention_post_extents(
                &state, &tail, &hdr, &buf, &blk_slices, init_eid, &keep_set, &meta.name,
            )? else {
                return Ok(None);
            };
            post
        } else {
            if wal.uncertain_own_snaps.contains(&meta.name) {
                return Ok(None);
            }
            if wal.large_clones.has_snap(&meta.name) {
                let base_ok = sn.overlay_base_snap.as_deref().map(|b| keep_set.contains(b)).unwrap_or(false);
                if !base_ok { return Ok(None); }
            }
            sn.own_extents.clone()
        };
        for (&eid, &cnt) in &dec_extents {
            if cnt == 0 { continue; }
            let Some((rc_lb, is_exact, plen)) = resolve_live_refcount_bound(file, sb, &hdr, eid, &wal)? else {
                return Ok(None);
            };
            let prev_d = extra_dec.get(&eid).copied().unwrap_or(0);
            let new_rc = (rc_lb as i64) + prev_d - (cnt as i64);
            if new_rc <= 0 && !is_exact { return Ok(None); }
            *extra_dec.entry(eid).or_insert(0) -= cnt as i64;
            if (rc_lb as i64) + prev_d > 0 && new_rc <= 0 {
                reclaimed_ext += 1;
                reclaimed_bytes += plen as u64;
            }
        }
    }
    let mut next_audit = state.next_audit_seq;
    let mut frames = Vec::with_capacity(to_delete.len());
    let mut deleted_snapshots = Vec::with_capacity(to_delete.len());
    for meta in &to_delete {
        let audit = AuditEvent {
            seq: next_audit, ts_ms: now, branch: meta.source_branch.clone(), agent_id: None,
            op: AuditOp::SnapshotDelete, path: None, old_hash: Some(meta.root_hash.clone()), new_hash: None,
            detail: format!("deleted snapshot '{}' via retention", meta.name),
        };
        next_audit = next_audit.saturating_add(1);
        frames.push(WalMutation::MetaPolicy {
            op: MetaPolicyOp::DeleteSnapshot { name: meta.name.clone(), force_unpin: false },
            updated_at_ms: now, content_seq: state.content_seq, audit: Some(audit),
        });
        deleted_snapshots.push(meta.name.clone());
    }
    if !commit_coalesced_retention_wal(file, sb, wal.valid_end_offset, wal.max_tx.saturating_add(1), wal.last_seq.saturating_add(1), &frames)? {
        return Ok(None);
    }
    Ok(Some(RetentionReport {
        kept_snapshots,
        deleted_snapshots,
        protected_pinned_or_ancestor: protected_list,
        gc: GcReclaimStats {
            reclaimed_extents: reclaimed_ext,
            reclaimed_bytes,
            live_extents: (live_extents.max(0) as u64).saturating_sub(reclaimed_ext),
            live_bytes: (live_bytes.max(0) as u64).saturating_sub(reclaimed_bytes),
        },
    }))
}
