#!/usr/bin/env python3
"""Public authenticated-replay API; implementation is split by responsibility."""
from closeout_replay_layout import (DIRECTORY_FORMAT, GIT_BUNDLE_PATH,
    GIT_BUNDLE_REF, MARKER, MATERIALIZED_FORMAT, REPLAY_FORMAT, expand_inputs,
    final_entries, replay_path)
from closeout_replay_git import (base_tree, create_git_bundle, git_bytes, git_text,
    restore_base, verify_commit_files, verify_git_bundle, verify_repository_root,
    verify_restored_base)
from closeout_replay_bundle import capture_bundle, load_bundle, validate_entry
from closeout_replay_workspace import (apply_overlays, authenticate_materialized,
    materialization_receipt, materialize_bundle, verify_materialized_files)

__all__ = (
    "REPLAY_FORMAT", "MATERIALIZED_FORMAT", "DIRECTORY_FORMAT", "GIT_BUNDLE_PATH",
    "GIT_BUNDLE_REF", "MARKER", "git_bytes", "git_text", "replay_path", "base_tree",
    "expand_inputs", "create_git_bundle", "capture_bundle", "validate_entry",
    "load_bundle", "verify_git_bundle", "verify_commit_files", "verify_repository_root",
    "verify_restored_base", "restore_base", "final_entries", "materialization_receipt",
    "apply_overlays", "verify_materialized_files", "authenticate_materialized",
    "materialize_bundle",
)
