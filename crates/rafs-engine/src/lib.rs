pub mod audit;
pub mod bin_codec;
mod bin_wire;
pub mod branch;
pub mod branch_accounting;
pub mod checkpoint;
pub mod checkpoint_codec;
pub mod cow_io;
pub mod diff;
pub mod dir_hash;
pub mod fsck;
pub mod scrub_salvage;
pub mod guardrail;
pub mod lease;
pub mod query;
pub mod quota;
pub mod merge;
pub mod posix_ops;
pub mod punch_hole;
pub(crate) mod posix_mut;
pub(crate) mod hardlink_sync;
pub(crate) mod posix_dir_mut;
pub mod reflink;
pub mod retention_gc;
pub mod rollback;
pub mod snapshot;
pub mod state;
pub mod fast_read_tag;
pub(crate) mod fast_bugfix_r18;
pub(crate) mod fast_bugfix_r19;
pub(crate) mod fast_import_r19;
pub(crate) mod fast_cancel_r19;
pub mod dedup_index_disk;
pub mod fast_delta_patch;
mod fast_export;
pub mod fast_export_wire;
pub mod fast_import;
pub mod fast_import_dir;
pub mod fast_retention;
mod fast_retention_dirty;
pub mod fast_large_delta;
mod fast_large_write;
mod fast_write_dedup;
pub mod fast_wal_cli;
mod fast_wal_dirty;
pub mod fast_wal_lease_snap;
pub mod fast_wal_r10;
pub mod fast_inspect_write;
mod fast_clone_large;
mod fast_retention_tree;
mod fast_snap_dirty_r18;
mod fast_delta_r18;
mod fast_slice_match_r19;
mod fast_diff_r18;
mod fast_clone_reset;
mod fast_rollback_chain;
mod fast_full_cancel;
mod fast_full_inspect;
mod fast_full_snap;
mod fast_quota_full;
mod fast_quota_merge;
mod fast_quota_inspect;
mod fast_snap_inspect;
mod fast_reap_dirty;
pub mod ref_metrics;
pub mod fast_wal_policy;
mod fast_summary_dirty;
mod summary_wal;
pub mod truncate_io;
mod wal_replay_r8;
mod wal_replay_r12;
pub mod transfer;
mod transfer_v2;
mod transfer_wire;
pub mod tree;
pub mod tree_reader;
pub mod volume;
pub mod volume_io;
mod volume_commit;
pub mod volume_ops;
pub mod wal_codec;
pub mod wal_group;

pub use branch_accounting::BranchUsageCache;
pub use branch::{
    delete_branch, fork_branch, fork_branch_batch, inspect_branch, list_branches, promote_branch, reset_branch,
    BranchForkOpts, BranchInspect,
};
pub use checkpoint_codec::{pack_volume_payload, unpack_volume_payload, PackedVolumePayload};
pub use cow_io::{read_file_all, read_file_range, truncate_file_cow, write_file_cow, WriteSummary};
pub use posix_ops::{
    chmod_path, create_file, create_symlink, hardlink_file, mkdir_at, read_symlink,
    readdir_entries, remove_xattr_path, rename_path, rename_path_with_flags, rmdir_at, set_attrs_path, set_xattr_path, stat_path,
    unlink_file, DirEntryInfo, FileKind, StatInfo,
};
pub use reflink::{clone_file_cow, clone_range_cow, ReflinkStats};
pub use fast_retention::try_fast_apply_retention;
pub use fast_retention_dirty::try_fast_apply_retention_v2;
pub use retention_gc::{apply_retention, run_gc, RetentionReport};
pub use rollback::{rollback_branch_to_snapshot, rollback_volume_offline, RollbackReport};
pub use snapshot::{
    create_snapshot, delete_snapshot, inspect_snapshot, list_snapshots, read_snapshot_file,
    readdir_snapshot, set_snapshot_pin, snapshot_at_seq, snapshot_at_time, stat_snapshot_path,
    SnapshotCreateOpts, SnapshotInspect,
};
pub use fast_import::{import_stream_fast, try_fast_import_stream_v3};
pub use fast_import_dir::{import_host_dir_fast, try_fast_import_host_dir};
pub use fast_read_tag::{get_tags_fast, read_file_fast, try_fast_set_tag};
pub use fast_wal_cli::{try_fast_create_checkpoint, try_fast_create_snapshot, try_fast_fork_branch};
pub use fast_wal_r10::{try_fast_clone_file, try_fast_merge_branches, try_fast_promote_branch};
pub use fast_reap_dirty::try_fast_reap_expired_branches_v2;
pub use fast_write_dedup::try_fast_write_file_v2;
pub use fast_inspect_write::{compute_branch_usage_fast, inspect_branch_fast, inspect_snapshot_fast, try_fast_reap_expired_branches, try_fast_write_file};
pub use fast_wal_lease_snap::{
    try_fast_delete_snapshot, try_fast_renew_branch_lease, try_fast_set_branch_lease,
};
pub use fast_wal_policy::{
    try_fast_add_guardrail, try_fast_delete_branch, try_fast_fork_branch_batch,
    try_fast_remove_guardrail, try_fast_reset_branch, try_fast_set_branch_quota,
    try_fast_set_snapshot_pin,
};
pub use hardlink_sync::vol_find_hardlink_sibling;
pub use punch_hole::{punch_hole_cow_in_place, vol_punch_hole};
pub use summary_wal::{open_volume_summary_meta_readonly, open_volume_summary_readonly};
pub use tree_reader::{changed_since_checkpoint_fast, diff_refs_fast, open_volume_trees_readonly};
pub use state::{
    active_ancestor_snapshot_seqs, append_wal_mutation,
    collect_all_reachable_extents, create_volume_image, ensure_writable, initial_volume_state,
    open_volume_image, open_volume_image_readonly, persist_full_checkpoint, push_audit, release_tree_extents,
    resolve_ref_tree, BranchRecord, MetaPolicyOp, SnapshotRecord, StorageDelta, VolumeState, WalMutation,
};
pub use tree::{
    build_dir_node, build_file_node, build_symlink_node, collect_tree_extents, count_tree_inodes,
    dec_node_refs, empty_tree, inc_node_refs, lookup_node, replace_node_at, BlockRef, FsNode,
    FsTree, NodeKind,
};
pub use volume::{
    create_volume_handle, is_durable_writes, open_volume_handle, open_volume_handle_readonly, set_durable_writes, vol_delete_branch,
    vol_fork_branch, vol_read_file, vol_read_file_range, vol_readdir, vol_readdir_page, vol_readdir_page_stats, vol_readlink, vol_snapshot, vol_snapshot_sparse_blocks, SparseFileSnapshot,
    vol_fsync_durable, vol_stat, vol_sync_checkpoint, VolumeHandle, VolumeInner,
};
pub use volume_io::{vol_export_to_host_dir, vol_import_host_dir, ImportDirStats};
pub use volume_ops::{
    vol_chmod, vol_create_file, vol_hardlink, vol_mkdir, vol_reflink, vol_reflink_range, vol_reflink_range_cross_ref,
    vol_remove_xattr, vol_rename, vol_rename_with_flags, vol_rename_with_outcome, vol_rmdir, RenameOutcome, vol_set_attrs, vol_set_xattr, vol_set_xattr_checked, vol_symlink, vol_truncate, vol_unlink,
    vol_append_file, vol_check_write_access, vol_check_write_open, vol_write_file,
};

pub use diff::{diff_refs, diff_trees, DiffEntry, DiffKind, TreeDiff};
pub use merge::{find_lca_tree, merge_branches, MergeConflict, MergeReport};
pub use audit::{audit_summary_by_agent, filter_audit_events, query_audit_log, AuditFilter};
pub use checkpoint::{changed_since_checkpoint, create_step_checkpoint, find_checkpoint, list_checkpoints, restore_step_checkpoint, CheckpointRequest};
pub use lease::{list_expired_branches, reap_expired_branches, renew_branch_lease, set_branch_lease, LeaseReapReport};
pub use quota::{check_branch_quota, compute_branch_usage, estimate_exclusive_write_delta, set_branch_quota, BranchUsage};
pub use guardrail::{add_guardrail, enforce_guardrails, enforce_guardrails_with_tree, list_guardrails, matches_guard_pattern, remove_guardrail, GuardOp};
pub use query::{extract_node_tags, find_duplicate_files, query_ref_files, vol_get_tags, vol_set_tag, QueryFilter, QueryHit, TAG_XATTR_PREFIX};
pub use fsck::{run_fsck_image, run_fsck_on_state, FsckReport};
pub use scrub_salvage::{run_salvage, run_scrub, CorruptBlastRadius, SalvageReport, ScrubReport};
pub use fast_export::{export_stream_fast, try_export_stream_fast};
pub use transfer::{export_stream, export_stream_v1, import_stream, ExportReport, ImportReport};
pub use wal_codec::{decode_wal_mutation, encode_wal_mutation, RWAL2_MAGIC};
pub use bin_codec::{decode_volume_into_state, decode_volume_into_state_opts, encode_volume_rbin2, encode_volume_rbin3, VolumeSummary};
