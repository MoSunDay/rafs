use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "rafs", version, about = "RAFS: AI-Native Copy-on-Write & Snapshot Filesystem")]
pub struct Cli {
    /// Path to the RAFS volume container image
    #[arg(short, long, global = true, default_value = "rafs.img")]
    pub volume: PathBuf,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MergeStrategyArg {
    Abort,
    Ours,
    Theirs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a new RAFS volume image
    Mkfs {
        #[arg(long, default_value_t = 4)]
        wal_mb: u64,
        #[arg(long)]
        no_dedup: bool,
    },
    /// Import a host directory tree into a RAFS branch
    ImportDir {
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        src: PathBuf,
        #[arg(long, default_value = "/")]
        prefix: String,
    },
    /// Export a RAFS branch or snapshot to a host directory
    ExportDir {
        #[arg(long = "ref")]
        ref_name: String,
        #[arg(long)]
        dst: PathBuf,
    },
    /// Mount RAFS via Linux /dev/fuse (unified multi-branch view by default)
    Mount {
        #[arg(long)]
        mountpoint: PathBuf,
        /// Optional single branch name; omit for unified /main, /branches/*, /snapshots/* view
        #[arg(long)]
        branch: Option<String>,
        /// Keep WAL sync batched until fsync/unmount for higher FUSE throughput
        #[arg(long)]
        fast_fuse: bool,
    },
    /// Write bytes to a file inside a branch
    Write {
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        input_file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Read file content from a branch or snapshot
    Read {
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        #[arg(long)]
        path: String,
    },
    /// List directory entries
    Ls {
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        #[arg(long, default_value = "/")]
        path: String,
    },
    /// O(1) COW file reflink inside a branch
    Clone {
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        src: String,
        #[arg(long)]
        dst: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show volume statistics, health, and dedup savings
    Stats,
    /// Manage immutable snapshots
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCmd,
    },
    /// Manage O(1) writable COW branches for multi-agent concurrency
    Branch {
        #[command(subcommand)]
        action: BranchCmd,
    },
    /// O(changed) Merkle structural diff between two refs
    Diff {
        from_ref: String,
        to_ref: String,
    },
    /// 3-way LCA merge from source branch into target branch
    Merge {
        source: String,
        #[arg(long, default_value = "main")]
        into: String,
        #[arg(long, value_enum, default_value_t = MergeStrategyArg::Abort)]
        strategy: MergeStrategyArg,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Safely rollback a branch (default main) to a verified snapshot
    Rollback {
        #[arg(long)]
        target: String,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// AI step-level semantic checkpoints
    Checkpoint {
        #[command(subcommand)]
        action: CheckpointCmd,
    },
    /// Query immutable audit & mutation event feed
    Log {
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        path_prefix: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Manage per-branch exclusive COW quotas
    Quota {
        #[command(subcommand)]
        action: QuotaCmd,
    },
    /// Manage branch TTL leases & expired sandbox reaping
    Lease {
        #[command(subcommand)]
        action: LeaseCmd,
    },
    /// Manage read-only / immutable path guardrails
    Guard {
        #[command(subcommand)]
        action: GuardCmd,
    },
    /// Fast metadata, tag, content-hash, and changed-since query
    Query {
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        glob: Option<String>,
        #[arg(long)]
        ext: Option<String>,
        #[arg(long)]
        tag_key: Option<String>,
        #[arg(long)]
        tag_value: Option<String>,
        #[arg(long)]
        changed_since: Option<String>,
        #[arg(long)]
        duplicates: bool,
    },
    /// Manage semantic xattr tags on files
    Tag {
        #[command(subcommand)]
        action: TagCmd,
    },
    /// Run full filesystem consistency check
    Fsck,
    /// Scan extents for bit-rot and map blast radius
    Scrub,
    /// Salvage only verified healthy files from a ref to a clean directory
    Salvage {
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Export full or incremental RAFS delta archive
    Export {
        #[arg(long = "ref")]
        ref_name: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Import full or incremental RAFS delta archive
    Import {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        as_branch: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SnapshotCmd {
    Create {
        name: String,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        pin: bool,
        #[arg(long)]
        agent: Option<String>,
    },
    List,
    Inspect { name: String },
    Pin { name: String },
    Unpin { name: String },
    Delete {
        name: String,
        #[arg(long)]
        force: bool,
    },
    At {
        #[arg(long)]
        ts_ms: Option<u64>,
        #[arg(long)]
        seq: Option<u64>,
    },
    Retention {
        #[arg(long)]
        keep_last: Option<usize>,
        #[arg(long)]
        max_age_secs: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
pub enum BranchCmd {
    Fork {
        source: String,
        name: String,
        #[arg(long)]
        max_bytes: Option<u64>,
        #[arg(long)]
        max_inodes: Option<u64>,
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[arg(long)]
        agent: Option<String>,
    },
    ForkBatch {
        source: String,
        #[arg(long)]
        prefix: String,
        #[arg(long)]
        count: usize,
        #[arg(long)]
        width: Option<usize>,
        #[arg(long)]
        max_bytes: Option<u64>,
        #[arg(long)]
        max_inodes: Option<u64>,
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[arg(long)]
        agent: Option<String>,
    },
    List,
    Inspect { name: String },
    Delete {
        name: String,
        #[arg(long)]
        force: bool,
    },
    Reset { name: String },
    Promote {
        source: String,
        #[arg(long, default_value = "main")]
        into: String,
        #[arg(long)]
        agent: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CheckpointCmd {
    Create {
        #[arg(long)]
        branch: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        step: u64,
        #[arg(long)]
        tool: String,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long)]
        pin: bool,
    },
    List {
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        task: Option<String>,
    },
    Restore {
        id: String,
        #[arg(long)]
        agent: Option<String>,
    },
    ChangedSince {
        #[arg(long)]
        branch: String,
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum QuotaCmd {
    Set {
        branch: String,
        #[arg(long)]
        max_bytes: Option<u64>,
        #[arg(long)]
        max_inodes: Option<u64>,
    },
    Show { branch: String },
}

#[derive(Debug, Subcommand)]
pub enum LeaseCmd {
    Set {
        branch: String,
        #[arg(long)]
        ttl_secs: u64,
        #[arg(long, default_value = "cli")]
        owner: String,
    },
    Renew {
        branch: String,
        #[arg(long)]
        ttl_secs: Option<u64>,
    },
    Reap,
}

#[derive(Debug, Subcommand)]
pub enum GuardCmd {
    Add {
        #[arg(long)]
        id: String,
        #[arg(long)]
        pattern: String,
        #[arg(long)]
        branch: Option<String>,
    },
    List {
        #[arg(long)]
        branch: Option<String>,
    },
    Remove { id: String },
}

#[derive(Debug, Subcommand)]
pub enum TagCmd {
    Set {
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        value: String,
        #[arg(long)]
        agent: Option<String>,
    },
    Get {
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
        #[arg(long)]
        path: String,
    },
}
