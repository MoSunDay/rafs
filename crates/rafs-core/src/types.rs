use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type ExtentId = u64;
pub type InodeId = u64;
pub type SnapSeq = u64;
pub type CommitSeq = u64;
pub type Hash32 = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HealthState {
    Healthy,
    DegradedReadOnly {
        reason: String,
        detected_at_ms: u64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaPolicy {
    pub max_exclusive_bytes: Option<u64>,
    pub max_inodes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchLease {
    pub expires_at_ms: u64,
    pub ttl_secs: u64,
    pub owner: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuardScope {
    Volume,
    Branch(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardRule {
    pub id: String,
    pub pattern: String,
    pub scope: GuardScope,
    pub deny_write: bool,
    pub deny_delete: bool,
    pub deny_rename: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub name: String,
    pub snapshot_seq: SnapSeq,
    pub root_content_seq: CommitSeq,
    pub created_at_ms: u64,
    pub source_branch: String,
    pub root_hash: String,
    pub pinned: bool,
    pub is_safety_snapshot: bool,
    pub application_consistent: bool,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchMeta {
    pub name: String,
    pub parent_branch: Option<String>,
    pub base_snapshot_seq: SnapSeq,
    pub base_tree_hash: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub quota: QuotaPolicy,
    pub lease: Option<BranchLease>,
    pub pinned: bool,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub id: String,
    pub snapshot_name: String,
    pub branch: String,
    pub agent_id: String,
    pub task_id: String,
    pub step: u64,
    pub tool_name: String,
    pub reason: String,
    pub created_at_ms: u64,
    pub tree_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditOp {
    Write,
    Create,
    Truncate,
    Mkdir,
    Unlink,
    Rmdir,
    Rename,
    Symlink,
    Hardlink,
    Chmod,
    SetXattr,
    Reflink,
    SnapshotCreate,
    SnapshotDelete,
    BranchFork,
    BranchDelete,
    BranchReset,
    BranchPromote,
    Merge,
    Rollback,
    CheckpointCreate,
    CheckpointRestore,
    QuotaExceeded,
    GuardrailDenied,
    LeaseExpiredReap,
    ScrubCorruption,
    Export,
    Import,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub branch: String,
    pub agent_id: Option<String>,
    pub op: AuditOp,
    pub path: Option<String>,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub keep_last_n: Option<usize>,
    pub max_age_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStrategy {
    Abort,
    Ours,
    Theirs,
}
