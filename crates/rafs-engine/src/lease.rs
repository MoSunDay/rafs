use crate::branch::delete_branch_in_mem;
use crate::retention_gc::run_gc;
use crate::state::{
    append_wal_mutation, ensure_writable, push_audit, MetaPolicyOp,
    VolumeState, WalMutation,
};
use rafs_core::{now_ms, AuditOp, BranchLease, RafsError, RafsResult};
use rafs_storage::{GcReclaimStats, StorageState};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReapReport {
    pub reaped_branches: Vec<String>,
    pub skipped_pinned: Vec<String>,
    pub gc: GcReclaimStats,
}

pub fn set_branch_lease(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch: &str,
    ttl_secs: u64,
    owner: String,
) -> RafsResult<BranchLease> {
    ensure_writable(store, state)?;
    if branch == "main" {
        return Err(RafsError::InvalidArgument(
            "cannot attach expiring lease to primary branch 'main'".into(),
        ));
    }
    let br = state
        .branches
        .get_mut(branch)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
    let lease = BranchLease {
        expires_at_ms: now_ms().saturating_add(ttl_secs.saturating_mul(1000)),
        ttl_secs,
        owner,
    };
    br.meta.lease = Some(lease.clone());
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchLease { branch: branch.to_string(), lease: Some(lease.clone()) },
        updated_at_ms: now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(lease)
}

pub fn renew_branch_lease(
    store: &mut StorageState,
    state: &mut VolumeState,
    branch: &str,
    ttl_secs: Option<u64>,
) -> RafsResult<BranchLease> {
    ensure_writable(store, state)?;
    let br = state
        .branches
        .get_mut(branch)
        .ok_or_else(|| RafsError::NotFound(format!("branch '{branch}' not found")))?;
    let current = br.meta.lease.clone().ok_or_else(|| {
        RafsError::NotFound(format!("branch '{branch}' does not have an active lease"))
    })?;
    let eff_ttl = ttl_secs.unwrap_or(current.ttl_secs);
    let renewed = BranchLease {
        expires_at_ms: now_ms().saturating_add(eff_ttl.saturating_mul(1000)),
        ttl_secs: eff_ttl,
        owner: current.owner,
    };
    br.meta.lease = Some(renewed.clone());
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::SetBranchLease { branch: branch.to_string(), lease: Some(renewed.clone()) },
        updated_at_ms: now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(renewed)
}

pub fn list_expired_branches(state: &VolumeState, now_override_ms: Option<u64>) -> Vec<String> {
    let now = now_override_ms.unwrap_or_else(now_ms);
    state
        .branches
        .values()
        .filter(|b| b.meta.name != "main")
        .filter(|b| {
            b.meta
                .lease
                .as_ref()
                .map(|l| l.expires_at_ms <= now)
                .unwrap_or(false)
        })
        .map(|b| b.meta.name.clone())
        .collect()
}

pub fn reap_expired_branches(
    store: &mut StorageState,
    state: &mut VolumeState,
    now_override_ms: Option<u64>,
) -> RafsResult<LeaseReapReport> {
    ensure_writable(store, state)?;
    let expired = list_expired_branches(state, now_override_ms);
    let mut reaped = Vec::new();
    let mut skipped_pinned = Vec::new();

    for name in expired {
        if state.branches.get(&name).map(|b| b.meta.pinned).unwrap_or(false) {
            skipped_pinned.push(name);
            continue;
        }
        let _ = delete_branch_in_mem(store, state, &name, false)?;
        push_audit(
            state,
            &name,
            None,
            AuditOp::LeaseExpiredReap,
            None,
            None,
            None,
            format!("auto-reaped expired branch '{name}'"),
        );
        reaped.push(name);
    }

    let gc = if reaped.is_empty() { GcReclaimStats::default() } else { run_gc(store, state)? };
    Ok(LeaseReapReport {
        reaped_branches: reaped,
        skipped_pinned,
        gc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::BranchForkOpts;
    use crate::quota::{compute_branch_usage, set_branch_quota};
    use crate::volume::{create_volume_handle, vol_fork_branch, vol_read_file, VolumeInner};
    use crate::volume_ops::{vol_create_file, vol_write_file};
    use rafs_core::{error_to_errno, QuotaPolicy};
    use tempfile::tempdir;

    #[test]
    fn exclusive_cow_quota_isolates_runaway_agent_and_ttl_reaps_expired_branches() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("quota_lease.rafs");
        let vol = create_volume_handle(&img, None, true).unwrap();

        // Seed 32 KiB shared baseline on main
        let big = vec![b'Z'; 32768];
        vol_write_file(&vol, "main", "/dataset.bin", 0, &big, true, None).unwrap();

        // Fork runaway-agent with 8 KiB exclusive quota & 10s TTL, and healthy-agent without cap
        vol_fork_branch(
            &vol,
            "main",
            "runaway-agent",
            BranchForkOpts {
                quota: QuotaPolicy {
                    max_exclusive_bytes: Some(8192),
                    max_inodes: Some(5),
                },
                ttl_secs: Some(10),
                owner: Some("agent-r".into()),
                ..Default::default()
            },
        )
        .unwrap();
        vol_fork_branch(&vol, "main", "healthy-agent", BranchForkOpts::default()).unwrap();

        // Shared 32 KiB baseline MUST count as 0 exclusive bytes!
        {
            let g = vol.read();
            let usage = compute_branch_usage(&g.store, &g.state, "runaway-agent").unwrap();
            assert_eq!(usage.exclusive_cow_bytes, 0);
            assert!(usage.shared_bytes > 0);
        }

        // Writing 4 KiB fits under 8 KiB quota
        vol_write_file(&vol, "runaway-agent", "/small.log", 0, &vec![b'1'; 4096], true, Some("agent-r".into())).unwrap();

        // Writing 12 KiB exceeds 8 KiB exclusive quota -> EDQUOT, zero partial corruption
        let err = vol_write_file(&vol, "runaway-agent", "/boom.log", 0, &vec![b'9'; 12288], true, Some("agent-r".into())).unwrap_err();
        assert!(matches!(err, RafsError::QuotaExceeded { .. }));
        assert_eq!(error_to_errno(&err), libc::EDQUOT);
        assert!(vol_read_file(&vol, "runaway-agent", "/boom.log").is_err());

        // Inode cap also enforced cleanly
        vol_create_file(&vol, "runaway-agent", "/f1", 0o644, None).unwrap();
        vol_create_file(&vol, "runaway-agent", "/f2", 0o644, None).unwrap();
        let ino_err = vol_create_file(&vol, "runaway-agent", "/f3", 0o644, None).unwrap_err();
        assert_eq!(error_to_errno(&ino_err), libc::EDQUOT);

        // Healthy sibling branch & main remain 100% unaffected
        vol_write_file(&vol, "healthy-agent", "/ok.bin", 0, &vec![b'H'; 16384], true, None).unwrap();
        assert_eq!(vol_read_file(&vol, "healthy-agent", "/ok.bin").unwrap().len(), 16384);

        // Update quota dynamically works
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            set_branch_quota(store, state, "healthy-agent", QuotaPolicy { max_exclusive_bytes: Some(65536), max_inodes: None }).unwrap();
        }

        // Fast-forward time past TTL -> reap_expired_branches deletes runaway-agent & reclaims space
        let future = now_ms() + 60_000;
        let reap = {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            reap_expired_branches(store, state, Some(future)).unwrap()
        };
        assert_eq!(reap.reaped_branches, vec!["runaway-agent".to_string()]);
        assert!(!vol.read().state.branches.contains_key("runaway-agent"));
        assert!(vol.read().state.branches.contains_key("healthy-agent"));
    }
}
