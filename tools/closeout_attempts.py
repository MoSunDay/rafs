#!/usr/bin/env python3
"""Public compatibility facade for owned, serialized, append-only attempts."""
from functools import wraps
import sys

from closeout_body import CURRENT_FORMAT, decode_execution, execution_bytes
from closeout_config import (DEPS, HEADER_KEYS, RAW_MARKERS, ROOT, RUN,
                             STAGE_LOGS, body_definition, content_snapshot,
                             format_utc, fresh_current_pass, index_digest,
                             read_regular, utc_now)
from closeout_heads import (heads_exist, require_heads_for_history,
                            require_real_directory, update_heads, validate_heads)
from closeout_logs import input_tokens, parse_data, parse_log, parse_utc, validate_log
from closeout_attempt_runtime import (
    BODY_TIMEOUT_ENV, LOCK_TIMEOUT_ENV, BODY_TIMEOUT_STATUS,
    DEFAULT_BODY_TIMEOUT, DEFAULT_LOCK_TIMEOUT,
    declared_owner_identity, execute_body, flock_exclusive, fsync_ancestors,
    owner_is_dead, technical_timeout)
import closeout_attempt_lifecycle as _lifecycle
import closeout_attempt_recovery as _recovery
import closeout_attempt_store as _store

OWNER_ENV = "CLOSEOUT_ATTEMPT_OWNER"
BODY_STATUS_ENV = "CLOSEOUT_RUN_BODY_STATUS"
RECOVERY_ENV = "CLOSEOUT_ATTEMPT_RECOVER_ORPHAN"
STATE_FORMAT = "closeout-attempt-owner-v2"
LEGACY_STATE_FORMAT = "closeout-attempt-owner-v1"
LEGACY_STATE_KEYS = {"format", "stage", "owner", "attempt", "prefix_size",
                     "prefix_sha256", "header_size", "header_sha256", "header_hex",
                     "phase", "record_sha256", "raw_sha256", "status"}
STATE_KEYS = LEGACY_STATE_KEYS | {"owner_pid", "owner_start"}
HASH = r"[0-9a-f]{64}"
_API = sys.modules[__name__]


def _forward(module, name):
    """Inject this facade so legacy monkeypatches still govern every operation."""
    function = getattr(module, name)
    @wraps(function)
    def forwarded(*args, **kwargs):
        return function(*args, _api=_API, **kwargs)
    return forwarded


def _export(module, names):
    for name in names:
        globals()[name] = _forward(module, name)


_export(_store, (
    "_is_hash", "raw_path", "owner_token", "prepare", "open_append",
    "_real_directory", "_control_dir", "_state_path", "attempt_lock",
    "_unique_pairs", "_read_state", "_write_state", "_remove_state",
    "_require_owner", "append_attempt", "_fresh_state"))
_export(_recovery, (
    "_attempt_view", "_state_view", "_sealed_state", "_reconcile_heads",
    "_reconcile_for_begin", "_header_absent", "_require_dead_owner",
    "_recover_orphan_locked", "recover_orphan", "checkpoint_errors"))
_export(_lifecycle, (
    "begin_fields", "header_text", "begin", "run_body", "active_parts",
    "missing_heads_bootstrap_safe", "_expected_body_status", "_seal_active",
    "_finish_locked", "finish", "recover_begin"))
