#!/usr/bin/env python3
"""Authenticated expected outputs and complete index preparation for finish."""
from copy import deepcopy
from hashlib import sha256
from pathlib import Path
import tempfile

from closeout_attempts import checkpoint_errors
from closeout_config import (BASE, ROOT, RUN, RUN_ID, RUN_REL, new_paths,
                             read_regular)
from _closeout_finish_identity import (EXECUTION_IDENTITIES_FORMAT,
    EXECUTION_IDENTITY_FIELDS, EXECUTION_IDENTITY_NAMES, SEALED_EXECUTION_FIELDS,
    validate_execution_identity_schema, validate_sealed_execution,
    validate_sealed_python_archive)
from _closeout_finish_outputs import (
    CURRENT_EVIDENCE_AUTHORITY, FINAL_DOCUMENTS, FINAL_PATHS,
    PUBLICATION_EXCHANGE_ORDER, PUBLICATION_MIXED_STATE,
    PUBLICATION_VISIBILITY_FORMAT, WRITE_ORDER, expected_entries,
    expected_outputs, finish_proof, receipt_object, visibility_contract)
from _closeout_finish_pin import receipt_generation, require_pinned_generation
from _closeout_finish_snapshot import capture_finish_snapshot
from _closeout_zip import build_python_archive, inspect_python_archive
from closeout_receipt import (encode_index_entries, git_bytes, load_receipt,
                              post_stage_state, validate_stage_command)
from closeout_runlib import (canonical_json, public_environment,
                             stage_execution_identities, tree_entries)
from closeout_transaction import transaction_area

GIT_STATE_KEYS = ("head",)


def authenticate_execution_receipt(payload, identity_collector=None, archive_builder=None,
                                   root=None, run=None):
    """Bind command and every executable identity to this finish invocation.

    This detects post-capture changes, not a malicious kernel or system binaries
    that were already replaced before capture; those remain explicit trust anchors.
    Optional paths default at call time so existing locked callers retain their
    dynamically patched module context.
    """
    root = ROOT if root is None else Path(root)
    run = RUN if run is None else Path(run)
    try:
        command = validate_stage_command(root, run, payload.get("command"))
    except (OSError, RuntimeError, ValueError) as error:
        raise ValueError("staged_receipt_command_identity_mismatch") from error
    if payload.get("command_sha256") != sha256(canonical_json(command)).hexdigest():
        raise ValueError("staged_receipt_command_digest_mismatch")
    recorded = validate_execution_identity_schema(payload.get("execution_identities"))
    collector = identity_collector or stage_execution_identities
    current = collector(run / "tools/run_stage.sh")
    validate_execution_identity_schema(current)
    if recorded != current:
        raise RuntimeError("staged_receipt_execution_identities_mismatch")
    sealed = validate_sealed_execution(payload.get("sealed_execution"), recorded["run_stage"],
                                      command, recorded["run_stage_helper"])
    builder = archive_builder or build_python_archive
    rebuilt = builder(run / "tools")
    if inspect_python_archive(rebuilt[0]) != rebuilt[1]:
        raise RuntimeError("staged_receipt_current_python_archive_not_deterministic")
    archive = validate_sealed_python_archive(sealed.get("python_zip"), rebuilt)
    if len({sealed["proc_path"], sealed["helper"]["proc_path"],
            archive["proc_path"]}) != 3:
        raise ValueError("staged_receipt_sealed_python_zip_command_mismatch")
    # Ordinary finish must seal these exact authenticated bytes, not rebuild a
    # potentially different generation between authentication and execution.
    return rebuilt


def receipt_path(value, run=None):
    run = RUN if run is None else Path(run)
    path = Path(value).resolve()
    if path == run or run in path.parents:
        raise ValueError("staged_receipt_must_be_independent_of_run")
    return path


def tree_for_entries(entries):
    """Ask Git for the tree of an authenticated, complete private index snapshot."""
    area = transaction_area(ROOT, "index-checks")
    with tempfile.TemporaryDirectory(prefix="closeout-finish-index-", dir=area) as directory:
        environment = public_environment()
        environment["GIT_INDEX_FILE"] = str(Path(directory) / "index")
        git_bytes(ROOT, "read-tree", "--empty", env=environment)
        git_bytes(ROOT, "update-index", "-z", "--index-info",
                  input_data=encode_index_entries(entries), env=environment)
        return git_bytes(ROOT, "write-tree", env=environment).stdout.decode("ascii").strip()


def receipt_index_entries(state, label):
    if not isinstance(state, dict) or not isinstance(state.get("index_entries"), list):
        raise ValueError(f"staged_receipt_{label}_index_entries_missing")
    entries = state["index_entries"]
    encoded = encode_index_entries(entries)
    keys = [(entry["path"].encode("utf-8"), entry["stage"]) for entry in entries]
    if keys != sorted(keys) or len(set(keys)) != len(keys):
        raise ValueError(f"staged_receipt_{label}_index_not_canonical")
    if sha256(encoded).hexdigest() != state.get("index_sha256"):
        raise RuntimeError(f"staged_receipt_{label}_index_sha256_mismatch")
    if tree_for_entries(entries) != state.get("index_tree"):
        raise RuntimeError(f"staged_receipt_{label}_index_tree_mismatch")
    return entries


def blob_oid(data, path):
    return git_bytes(ROOT, "hash-object", f"--path={path}", "--stdin",
                     input_data=data).stdout.decode("ascii").strip()


def worktree_states(payload, after_entries, directory=RUN, actual_items=None):
    """Authenticate every run entry and every independent final-file subset."""
    before_entries = payload["run_output_entries"]
    if len(before_entries) != len(after_entries):
        raise RuntimeError("staged_receipt_post_stage_run_changed")
    before = {(item["path"], item["type"]): item for item in before_entries}
    after = {(item["path"], item["type"]): item for item in after_entries}
    actual_items = tree_entries(directory) if actual_items is None else actual_items
    actual = {(item["path"], item["type"]): item for item in actual_items}
    if len(before) != len(before_entries) or set(actual) != set(before) or set(after) != set(before):
        raise RuntimeError("staged_receipt_post_stage_run_changed")
    states = {}
    for key, actual_entry in actual.items():
        name = key[0]
        if name not in FINAL_PATHS:
            if actual_entry != before[key]:
                raise RuntimeError("staged_receipt_post_stage_run_changed")
            continue
        if actual_entry == after[key]:
            states[name] = "after"
        elif actual_entry == before[key]:
            states[name] = "before"
        else:
            raise RuntimeError(f"staged_receipt_partial_output_mismatch={name}")
    if states["manifest.json"] == "before" and read_regular(directory / "manifest.json") != \
            canonical_json(payload["manifest_before"]):
        raise RuntimeError("staged_receipt_source_manifest_bytes_mismatch")
    if states["SHA256SUMS"] == "before" and read_regular(directory / "SHA256SUMS").decode("utf-8") != \
            payload["index_before"]:
        raise RuntimeError("staged_receipt_source_index_bytes_mismatch")
    return states


def split_staged_receipt(entries, post_entries, external, digest):
    """Permit only an exact, user-staged receipt in addition to its post-stage index."""
    try:
        relative = external.relative_to(ROOT).as_posix()
    except ValueError:
        return entries, None
    if relative.startswith(".git/") or any(item["path"] == relative for item in post_entries):
        return entries, None
    selected = [item for item in entries if item["path"] == relative]
    if not selected:
        return entries, None
    data = read_regular(external)
    if sha256(data).hexdigest() != digest or len(selected) != 1:
        raise RuntimeError("staged_receipt_staged_blob_mismatch=" + relative)
    entry = selected[0]
    mode = "100755" if external.lstat().st_mode & 0o111 else "100644"
    expected = {"path": relative, "mode": mode, "stage": 0, "oid": blob_oid(data, relative)}
    if entry != expected:
        raise RuntimeError("staged_receipt_staged_blob_mismatch=" + relative)
    return [item for item in entries if item["path"] != relative], entry


def validate_command_inputs(payload):
    """Reject malformed command-input collections before iterating them."""
    inputs = payload.get("command_inputs")
    if not isinstance(inputs, list):
        raise ValueError("staged_receipt_command_inputs_not_list")
    return inputs


def validate_git_receipt(payload, outputs, external, digest, actual=None):
    recorded = payload.get("post_stage_state")
    before = payload.get("pre_stage_state")
    if not isinstance(recorded, dict) or not isinstance(before, dict):
        raise ValueError("staged_receipt_git_state_missing")
    if before.get("head") != BASE or recorded.get("head") != BASE:
        raise RuntimeError("staged_receipt_git_boundary_mismatch")
    receipt_index_entries(before, "pre_stage")
    post_entries = receipt_index_entries(recorded, "post_stage")
    actual = post_stage_state(ROOT) if actual is None else actual
    for key in GIT_STATE_KEYS:
        if actual.get(key) != recorded.get(key):
            raise RuntimeError(f"staged_receipt_post_stage_git_changed={key}")
    if not set(new_paths()) <= set(recorded.get("staged_paths", [])):
        raise RuntimeError("staged_receipt_run_not_completely_staged")
    script = str(RUN_REL / "tools/run_stage.sh")
    command_inputs = validate_command_inputs(payload)
    inputs = [item for item in command_inputs
              if isinstance(item, dict) and item.get("path") == script]
    if len(inputs) != 1 or inputs[0].get("sha256") != sha256(
            read_regular(ROOT / script)).hexdigest():
        raise RuntimeError("staged_receipt_command_identity_mismatch")

    actual_entries, receipt_entry = split_staged_receipt(
        actual["index_entries"], post_entries, external, digest)
    if tree_for_entries(actual["index_entries"]) != actual.get("index_tree"):
        raise RuntimeError("staged_receipt_current_index_not_coherent")
    final_paths = {str(RUN_REL / name): name for name in FINAL_PATHS}
    positions = {}
    for position, entry in enumerate(post_entries):
        name = final_paths.get(entry["path"])
        if name:
            if entry["stage"] != 0 or name in positions:
                raise RuntimeError(f"staged_receipt_final_index_entry_invalid={name}")
            positions[name] = position
    if set(positions) != set(FINAL_PATHS):
        raise RuntimeError("staged_receipt_final_index_path_set_mismatch")
    final_entries = deepcopy(post_entries)
    for name, position in positions.items():
        final_entries[position]["oid"] = blob_oid(outputs[name], str(RUN_REL / name))
    if [item["path"] for item in actual_entries] != [item["path"] for item in post_entries]:
        raise RuntimeError("staged_receipt_full_index_path_mismatch")
    states = {}
    for current, original, final in zip(actual_entries, post_entries, final_entries):
        name = final_paths.get(current["path"])
        if name is None:
            if current != original:
                raise RuntimeError(f"staged_receipt_full_index_entry_mismatch={current['path']}")
        elif current == final:
            states[name] = "after"
        elif current == original:
            states[name] = "before"
        else:
            raise RuntimeError(f"staged_receipt_full_index_entry_mismatch={current['path']}")
    if all(item == "after" for item in states.values()):
        expected = deepcopy(final_entries)
        if receipt_entry is not None:
            expected.append(receipt_entry)
            expected.sort(key=lambda item: (item["path"].encode("utf-8"), item["stage"]))
        if actual["index_tree"] != tree_for_entries(expected):
            raise RuntimeError("staged_receipt_final_index_tree_mismatch")
    return states


def prepare_finish_details(path, digest, locked=True, identity_collector=None,
                           expected_pin=None):
    """Authenticate all finish inputs and outputs from one stable public snapshot."""
    external = receipt_path(path)
    snapshot = capture_finish_snapshot(external, digest)
    payload = load_receipt(external, digest)
    if not isinstance(payload, dict):
        raise ValueError("staged_receipt_payload_not_object")
    if payload.get("stage_protocol") != "receipt-pending-v1" \
            or payload.get("run_id") != RUN_ID or payload.get("run_path") != str(RUN_REL):
        raise RuntimeError("staged_receipt_protocol_or_run_identity_mismatch")
    receipt_object(payload, "pre_stage_state")
    post_state = receipt_object(payload, "post_stage_state")
    staged_paths = post_state.get("staged_paths")
    if not isinstance(staged_paths, list) \
            or not all(isinstance(item, str) for item in staged_paths):
        raise ValueError("staged_receipt_staged_paths_not_list")
    authenticate_execution_receipt(payload, identity_collector)
    if staged_paths != sorted(staged_paths):
        raise ValueError("staged_receipt_staged_paths_not_canonical")
    if expected_pin is not None:
        require_pinned_generation(expected_pin, receipt_generation(
            external, digest, payload, snapshot))
    outputs = expected_outputs(payload, external, digest)
    after_entries = expected_entries(payload, outputs)
    git_state = snapshot["git_state"]
    worktree = worktree_states(payload, after_entries,
                               actual_items=snapshot["run_entries"])
    index = validate_git_receipt(payload, outputs, external, digest, actual=git_state)
    before_index, final_index = authenticated_index_entries(
        payload, outputs, external, digest, actual=git_state)
    worktree_after = all(state == "after" for state in worktree.values())
    index_after = all(state == "after" for state in index.values())
    if worktree_after and index_after:
        phase = "after"
    elif all(state == "before" for state in worktree.values()) \
            and all(state == "before" for state in index.values()):
        phase = "before"
    else:
        phase = "intermediate"
    checkpoint_failures = checkpoint_errors(locked=locked)
    if checkpoint_failures:
        raise RuntimeError("controlled_finish_checkpoints=" + ";".join(checkpoint_failures))
    final_snapshot = capture_finish_snapshot(external, digest)
    if snapshot != final_snapshot:
        raise RuntimeError("controlled_finish_prepare_snapshot_changed")
    return {
        "phase": phase, "outputs": outputs, "payload": payload,
        "snapshot": snapshot, "before_index": before_index, "final_index": final_index,
        "after_entries": after_entries,
    }


def prepare_finish(path, digest, locked=True, identity_collector=None):
    """Preserve the public three-value API around snapshot-bound preparation."""
    details = prepare_finish_details(path, digest, locked, identity_collector)
    return details["phase"], details["outputs"], details["payload"]


def authenticated_index_entries(payload, outputs, external, digest, actual=None):
    """Return complete before/final indices from one authenticated index snapshot."""
    post = receipt_index_entries(payload["post_stage_state"], "post_stage")
    actual = post_stage_state(ROOT) if actual is None else actual
    _entries, receipt_entry = split_staged_receipt(
        actual["index_entries"], post, external, digest)
    final = deepcopy(post)
    paths = {str(RUN_REL / name): name for name in FINAL_PATHS}
    found = set()
    for entry in final:
        name = paths.get(entry["path"])
        if name:
            entry["oid"] = blob_oid(outputs[name], entry["path"])
            found.add(name)
    if found != set(FINAL_PATHS):
        raise RuntimeError("controlled_finish_final_index_path_set_mismatch")
    before = deepcopy(post)
    for entries in (before, final):
        if receipt_entry is not None:
            entries.append(deepcopy(receipt_entry))
            entries.sort(key=lambda item: (item["path"].encode("utf-8"), item["stage"]))
    return before, final
