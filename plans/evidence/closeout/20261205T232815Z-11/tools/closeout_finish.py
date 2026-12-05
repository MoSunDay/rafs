#!/usr/bin/env python3
"""Compatibility facade and orchestration for receipt-bound recoverable finish."""
import json
import os

from closeout_attempts import attempt_lock
from closeout_finish_prepare import (EXECUTION_IDENTITIES_FORMAT,
    EXECUTION_IDENTITY_FIELDS, EXECUTION_IDENTITY_NAMES, FINAL_DOCUMENTS,
    FINAL_PATHS, GIT_STATE_KEYS, WRITE_ORDER, authenticate_execution_receipt,
    authenticated_index_entries, blob_oid, expected_entries, expected_outputs,
    finish_proof, prepare_finish as prepare_authenticated_finish,
    prepare_finish_details as prepare_authenticated_details, receipt_index_entries,
    receipt_path, split_staged_receipt, tree_for_entries, validate_execution_identity_schema,
    validate_git_receipt, worktree_states)
from closeout_finish_publication import (ensure_finish_request,
    finish_transaction_directory, index_entries_at, index_matches, lock_final_index,
    prepare_final_index, public_index_state, public_run_state, publish_finish as publish_snapshot,
    recover_final_index_lock, release_final_index, retain_private, sync_private_run)
from closeout_fresh import load_manifest
from closeout_runlib import atomic_replace, stage_execution_identities
from closeout_state import is_current_pass
from closeout_transaction import rename_exchange
from closeout_execution_snapshot import safe_exception_text
from _closeout_finish_pin import (authenticate_finish_pin, load_finish_pin,
    pin_finish_receipt, pin_published_snapshot, require_published_snapshot)
from _closeout_finish_snapshot import require_same_snapshot


def _receipt_arguments(path, digest):
    if not isinstance(path, (str, os.PathLike)) or isinstance(path, bytes):
        raise ValueError("staged_receipt_path_not_path_like")
    if type(digest) is not str:
        raise ValueError("expected_receipt_sha256_required")
    return path, digest


def _finish_containers(payload, outputs):
    if not isinstance(payload, dict) or not isinstance(outputs, dict):
        raise ValueError("controlled_finish_preparation_containers_invalid")
    return payload, outputs


def prepare_finish(path, digest, locked=True):
    """Keep the original API and its identity collector monkeypatch boundary."""
    path, digest = _receipt_arguments(path, digest)
    if type(locked) is not bool:
        raise ValueError("controlled_finish_locked_flag_not_boolean")
    return prepare_authenticated_finish(path, digest, locked, stage_execution_identities)


def publish_finish(external, digest, payload, outputs, before, after,
                   before_index, final_index, *, prepared_snapshot=None, receipt_pin=None):
    """Forward the original fault-injection hooks into the publication core."""
    external, digest = _receipt_arguments(external, digest)
    _finish_containers(payload, outputs)
    if any(not isinstance(entries, list)
           for entries in (before, after, before_index, final_index)):
        raise ValueError("controlled_finish_entry_containers_invalid")
    return publish_snapshot(external, digest, payload, outputs, before, after,
        before_index, final_index, replace=atomic_replace, exchange=rename_exchange,
        prepare_index=prepare_final_index, release_index=release_final_index,
        prepared_snapshot=prepared_snapshot, receipt_pin=receipt_pin)


def apply_controlled_finish(path, digest):
    """Publish one pinned receipt generation with stable snapshot continuation."""
    path, digest = _receipt_arguments(path, digest)
    with attempt_lock():
        external = receipt_path(path)
        receipt_pin = authenticate_finish_pin(external, digest)
        new_pin = receipt_pin is None
        if receipt_pin is not None:
            recover_final_index_lock(external, digest)
        details = prepare_authenticated_details(
            external, digest, False, stage_execution_identities, receipt_pin)
        phase, outputs, payload = (details[key] for key in ("phase", "outputs", "payload"))
        _finish_containers(payload, outputs)
        if phase not in ("before", "intermediate", "after"):
            raise ValueError("controlled_finish_phase_invalid")
        if receipt_pin is None:
            receipt_pin = pin_finish_receipt(external, digest, payload, details["snapshot"])
        after = details["after_entries"]
        before_index, final_index = details["before_index"], details["final_index"]
        directory = finish_transaction_directory(external, digest)
        retained = os.path.lexists(directory)
        published_snapshot = details["snapshot"]
        publication_attempted = phase != "after" or retained
        if publication_attempted:
            published_snapshot = publish_finish(
                external, digest, payload, outputs, payload["run_output_entries"], after,
                before_index, final_index, prepared_snapshot=details["snapshot"],
                receipt_pin=receipt_pin)
            retained = True
        final = prepare_authenticated_details(
            external, digest, False, stage_execution_identities, receipt_pin)
        if final["phase"] != "after":
            raise RuntimeError("controlled_finish_did_not_reach_authenticated_final_state")
        if final["payload"] != payload or final["outputs"] != outputs \
                or final["after_entries"] != after or final["final_index"] != final_index:
            raise RuntimeError("controlled_finish_preparation_generation_mismatch")
        require_same_snapshot(published_snapshot, final["snapshot"],
                              "controlled_finish_post_publication_snapshot_changed")
        if new_pin or publication_attempted:
            pin_published_snapshot(receipt_pin, final["snapshot"])
        else:
            require_published_snapshot(receipt_pin, final["snapshot"])
    print("controlled_finish_transition=AUTHENTICATED run_body_status=0 owner_checkpoints=SEALED")
    print(f"controlled_finish_exchange_order=INDEX_FIRST old_run_retained={str(retained).lower()}")
    print("controlled_finish_intermediate_state=RECOVERABLE_MIXED_NOT_CURRENT_EVIDENCE")
    print("controlled_finish_cross_index_worktree_atomic=false")
    print("controlled_finish_current_evidence=PUBLIC_RUN_COMPLETE_INDEX_TREE_RECEIPT_ONLY")
    print("receipt_post_stage_identity=UNCHANGED historical_pass_inherited=false")
    return []


def bound_receipt_errors():
    """The sole authority for consuming ``current_evidence_valid`` as true.

    Callers cannot supply static manifest bytes here.  This path reads the
    public RUN and requires its bound receipt, every final worktree entry, the
    complete public index, and that index's tree to reach ``after`` together.
    Thus ``git show :manifest`` (or any other static file read) is only a claim,
    including while the index-first exchange has left a mixed public state.
    """
    try:
        manifest = load_manifest()
        if not is_current_pass(manifest):
            return ["fresh_bound_receipt_requires_pass"]
        binding = manifest.get("staged_receipt")
        if not isinstance(binding, dict):
            return ["fresh_bound_receipt_invalid=fresh_manifest_staged_receipt_not_object"]
        binding_path = binding.get("path", "")
        binding_digest = binding.get("sha256", "")
        receipt_pin = load_finish_pin(binding_path, binding_digest, required=True)
        details = prepare_authenticated_details(
            receipt_path(binding_path), binding_digest, True,
            stage_execution_identities, receipt_pin)
        if details["phase"] != "after":
            return ["fresh_bound_receipt_incomplete_finish"]
        require_published_snapshot(receipt_pin, details["snapshot"])
        return []
    except (OSError, RuntimeError, ValueError, TypeError, AttributeError, KeyError,
            UnicodeError, RecursionError, json.JSONDecodeError) as exc:
        detail = safe_exception_text(exc).encode(
            "unicode_escape", "replace").decode("ascii")
        return [f"fresh_bound_receipt_invalid={detail}"]
