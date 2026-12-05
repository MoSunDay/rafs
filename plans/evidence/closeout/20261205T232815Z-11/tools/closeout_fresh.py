#!/usr/bin/env python3
"""Schema-v2 manifest, immutable inputs, and history verification."""
from hashlib import sha256
import json
from pathlib import Path
import re
import stat

from closeout_config import (BASE, FRESH_RUN, MARKDOWN_PASS_INPUTS, NEW_REL,
                             README, ROOT, RUN, RUN_ID, RUN_REL, index_paths,
                             read_regular)
from closeout_runlib import (canonical_json, discover_run_sequence, identity_digest,
                             read_regular as safe_read, reconcile_history, safe_relative)
from closeout_state import is_current_pass, manifest_state_errors

REQUIRED_TOOLS = frozenset({
    "_closeout_finish_identity.py", "_closeout_finish_outputs.py",
    "_closeout_finish_pin.py", "_closeout_finish_snapshot.py",
    "_closeout_pidfd_ownership.py", "_closeout_pidfd_wait.py", "_closeout_zip.py",
    "_closeout_supervisor_decisions.py", "_closeout_supervisor_errors.py",
    "_closeout_supervisor_protocol.py", "_run_stage_actions.sh",
    "closeout_attempt_lifecycle.py", "closeout_attempt_recovery.py",
    "closeout_attempt_runtime.py", "closeout_attempt_store.py",
    "closeout_attempts.py", "closeout_body.py", "closeout_check.py",
    "closeout_check_final.py", "closeout_checks.py", "closeout_config.py",
    "closeout_execution.py", "closeout_execution_snapshot.py", "closeout_finish.py",
    "closeout_finish_prepare.py", "closeout_finish_publication.py", "closeout_fresh.py",
    "closeout_fresh_staging.py", "closeout_heads.py", "closeout_initialization.py",
    "closeout_launcher.sh", "closeout_logs.py", "closeout_manifest.py",
    "closeout_negative.py", "closeout_newrun.py", "closeout_process_supervisor.py",
    "closeout_publication.py", "closeout_receipt.py", "closeout_replay.py",
    "closeout_replay_bundle.py", "closeout_replay_git.py", "closeout_replay_layout.py",
    "closeout_replay_workspace.py", "closeout_runlib.py", "closeout_stage_supervisor.py",
    "closeout_state.py", "closeout_transaction.py", "markdown_check.py", "run_stage.sh",
})


def load_manifest():
    data = json.loads(read_regular(RUN / "manifest.json").decode("utf-8"))
    if not isinstance(data, dict):
        raise ValueError("fresh_manifest_not_object")
    return data


def pass_claim():
    """Read only the public static claim; never use this as evidence authority."""
    try:
        data = load_manifest()
    except (OSError, RuntimeError, ValueError, UnicodeError):
        return None
    return data if is_current_pass(data) else None


def current_pass():
    """Return a PASS only after the sole public RUN/index/receipt authority.

    ``is_current_pass`` is deliberately just a structural predicate.  Reading a
    worktree file, or an index blob through ``git show :...``, cannot establish
    current evidence without the complete receipt-bound publication check.
    """
    data = pass_claim()
    if data is None:
        return None
    from closeout_finish import bound_receipt_errors
    return None if bound_receipt_errors() else data


def copied_input_path(name):
    return RUN / ("tools/" + name[len("tools/"):] if name.startswith("tools/")
                  else "replay-inputs/" + name)


def expected_readme(manifest, original):
    from closeout_newrun import REGISTRY_END, REGISTRY_START, registry_text
    text = original.decode("utf-8")
    if text.count(REGISTRY_START) != 1 or text.count(REGISTRY_END) != 1:
        raise ValueError("starting_readme_registry_layout_mismatch")
    start = text.index(REGISTRY_START)
    end = text.index(REGISTRY_END, start) + len(REGISTRY_END)
    return (text[:start] + registry_text(manifest) + text[end:]).encode("utf-8")


def input_entries(manifest):
    if not isinstance(manifest, dict):
        raise ValueError("fresh_manifest_not_object")
    starting = manifest.get("starting_inputs", {})
    if not isinstance(starting, dict):
        raise ValueError("fresh_starting_inputs_format_mismatch")
    files = starting.get("files")
    if starting.get("format") != "closeout-authenticated-inputs-v1" or not isinstance(files, list):
        raise ValueError("fresh_starting_inputs_format_mismatch")
    result = {}
    for item in files:
        if not isinstance(item, dict):
            raise ValueError("fresh_starting_input_not_object")
        name = str(safe_relative(item.get("path", "")))
        if name in result or not name.startswith(("tools/", "tests/", "plans/")) \
                or name.startswith("plans/evidence/closeout/"):
            raise ValueError(f"fresh_starting_input_path_invalid={name}")
        if not re.fullmatch(r"[0-9a-f]{64}", str(item.get("sha256", ""))) \
                or type(item.get("size")) is not int or item["size"] < 0 \
                or item.get("mode") not in (0o644, 0o755):
            raise ValueError(f"fresh_starting_input_identity_invalid={name}")
        result[name] = item
    if files != [item for name, item in sorted(result.items())]:
        raise ValueError("fresh_starting_inputs_not_canonical_sorted")
    return result


def check_starting_inputs():
    from closeout_newrun import source_files
    errors = []
    try:
        manifest = load_manifest()
        declared = input_entries(manifest)
        current = source_files(ROOT)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return [f"fresh_starting_inputs_invalid={exc}"]
    for name in sorted(set(declared) ^ set(current)):
        errors.append(f"fresh_starting_input_set_mismatch={name}")
    for name, item in sorted(declared.items()):
        try:
            copied = safe_read(copied_input_path(name))
            if sha256(copied).hexdigest() != item["sha256"] or len(copied) != item["size"]:
                errors.append(f"fresh_starting_input_copy_changed={name}")
            mode = 0o755 if copied_input_path(name).lstat().st_mode & 0o111 else 0o644
            if mode != item["mode"]:
                errors.append(f"fresh_starting_input_copy_mode_changed={name}")
            if name not in current:
                continue
            data = read_regular(current[name])
            if name == str(README):
                data = expected_readme(manifest, copied)
                actual = read_regular(current[name])
                if actual != data:
                    errors.append("fresh_readme_registry_mismatch")
            elif sha256(data).hexdigest() != item["sha256"] or len(data) != item["size"]:
                errors.append(f"fresh_starting_input_changed={name}")
            actual_mode = stat.S_IMODE(current[name].lstat().st_mode)
            normalized = 0o755 if actual_mode & 0o111 else 0o644
            if normalized != item["mode"]:
                errors.append(f"fresh_starting_input_mode_changed={name}")
        except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
            errors.append(f"fresh_starting_input_unreadable={name}:{exc}")
    try:
        replay_inputs = canonical_json(manifest["starting_inputs"])
        if read_regular(RUN / "replay-inputs.json") != replay_inputs:
            errors.append("fresh_replay_inputs_file_mismatch")
    except (OSError, RuntimeError, ValueError, KeyError) as exc:
        errors.append(f"fresh_replay_inputs_unreadable={exc}")
    print(f"fresh_authenticated_inputs={len(declared)} input_errors={len(errors)}")
    return errors


def history_errors():
    try:
        manifest = load_manifest()
        baseline = manifest["history_baseline"]
        provenance = manifest["run_provenance"]
        if not isinstance(baseline, dict):
            raise ValueError("fresh_history_baseline_not_object")
        if not isinstance(provenance, list) \
                or not all(isinstance(item, dict) for item in provenance):
            raise ValueError("fresh_history_provenance_not_object_list")
        runs = baseline.get("runs")
        if not isinstance(runs, list) or not all(isinstance(item, dict) for item in runs):
            raise ValueError("fresh_history_runs_not_object_list")
        sequence = discover_run_sequence(RUN.parent)
        if not sequence or sequence[-1][2] != RUN_ID:
            raise ValueError("fresh_history_current_run_not_latest")
        # The persisted sequence, never either manifest-controlled list, is the
        # authority for completeness and continuity of the historical baseline.
        actual = [item[2] for item in sequence[:-1]]
        expected = actual
        recorded = [item["run_id"] for item in runs]
        declared = [item["run_id"] for item in provenance]
        errors = []
        if not runs:
            errors.append("fresh_history_baseline_empty")
        if recorded != actual or declared != expected:
            errors.append("fresh_history_baseline_run_set_mismatch")
        previous = manifest.get("previous_run_id")
        expected_previous = actual[-1] if actual else None
        if actual and (not isinstance(previous, str) or not previous):
            errors.append("fresh_history_previous_run_id_required")
        elif previous != expected_previous:
            errors.append("fresh_history_previous_run_id_mismatch")
        for item in runs:
            if identity_digest(item.get("entries", [])) != item.get("identity_sha256"):
                errors.append(f"fresh_history_identity_invalid={item.get('run_id')}")
        errors.extend(reconcile_history(baseline, RUN.parent))
        for item in provenance:
            if item.get("current_evidence_valid") is not False \
                    or item.get("pass_inherited") is not False:
                errors.append(f"fresh_historical_pass_inherited={item.get('run_id')}")
    except (OSError, RuntimeError, ValueError, UnicodeError, KeyError, TypeError) as exc:
        return [f"fresh_history_baseline_invalid={exc}"]
    print(f"fresh_history_runs={len(actual)} history_errors={len(errors)}")
    return errors


def check_fresh_manifest():
    errors = []
    try:
        data = load_manifest()
        declared_inputs = input_entries(data)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return [f"fresh_manifest_unreadable={exc}"]
    errors.extend(manifest_state_errors(data))
    refs = data.get("artifact_refs")
    if not isinstance(refs, list) or not all(isinstance(name, str) for name in refs):
        errors.append("fresh_manifest_artifact_refs_not_string_list")
        refs = []
    if refs != sorted(NEW_REL) or len(refs) != len(set(refs)):
        errors.append("fresh_manifest_artifact_refs_mismatch")
    for name in refs:
        try:
            safe_relative(name)
        except ValueError:
            errors.append(f"fresh_manifest_artifact_unsafe={name}")
    missing_tools = sorted("tools/" + name for name in REQUIRED_TOOLS
                           if "tools/" + name not in refs)
    if missing_tools:
        errors.append("fresh_manifest_required_tools_missing=" + ",".join(missing_tools))
    expected = {"schema_version": "closeout-fresh-run-v2", "run_id": RUN_ID,
                "formal_evidence": False, "release_ready": False,
                "historical_repair_claim": False}
    for key, value in expected.items():
        if data.get(key) != value:
            errors.append(f"fresh_manifest_{key}_mismatch")
    replay_base = data.get("replay_base", {})
    if not isinstance(replay_base, dict):
        errors.append("fresh_manifest_replay_base_not_object")
        replay_base = {}
    if replay_base.get("base_commit") != BASE or not re.fullmatch(r"[0-9a-f]{40}", BASE):
        errors.append("fresh_manifest_replay_base_mismatch")
    integrity = data.get("integrity", {})
    if not isinstance(integrity, dict):
        errors.append("fresh_manifest_integrity_not_object")
        integrity = {}
    if integrity.get("new_record_file_count") != len(NEW_REL):
        errors.append("fresh_manifest_artifact_count_mismatch")
    passed = is_current_pass(data)
    expected_verified = len(index_paths()) if passed else 0
    if integrity.get("verified") != expected_verified:
        errors.append(f"fresh_manifest_verified_count_mismatch={integrity.get('verified')}")
    markdown = {name for name in declared_inputs if name.startswith("plans/")
                and name.endswith(".md")}
    if markdown != set(MARKDOWN_PASS_INPUTS):
        errors.append("fresh_manifest_markdown_input_set_mismatch")
    if passed:
        if data.get("execution_state") != "finished":
            errors.append("fresh_manifest_pass_execution_state_mismatch")
        binding = data.get("staged_receipt", {})
        if not isinstance(binding, dict):
            errors.append("fresh_manifest_staged_receipt_not_object")
            binding = {}
        if not re.fullmatch(r"[0-9a-f]{64}", str(binding.get("sha256", ""))) \
                or not isinstance(binding.get("path"), str) \
                or not re.fullmatch(r"[0-9a-f]{64}", str(binding.get("payload_sha256", ""))):
            errors.append("fresh_manifest_receipt_binding_mismatch")
        finish = data.get("finish_binding", {})
        if not isinstance(finish, dict):
            errors.append("fresh_manifest_finish_binding_not_object")
            finish = {}
        for key in ("content_snapshot_sha256", "index_sha256", "precommit_attempt_sha256"):
            if not re.fullmatch(r"[0-9a-f]{64}", str(finish.get(key, ""))):
                errors.append(f"fresh_manifest_finish_binding_{key}_mismatch")
        errors.extend(manifest_state_errors(data))
        from closeout_manifest import pass_finish_errors
        errors.extend(pass_finish_errors(data))
    elif data.get("state") == "initialized" and data.get("execution_state") != "not_started":
        errors.append("fresh_manifest_initialized_execution_state_mismatch")
    print(f"fresh_manifest_artifacts={len(NEW_REL)} manifest_errors={len(errors)}")
    return errors


def unexecuted_errors(allow=False):
    if allow or not FRESH_RUN or current_pass() is not None:
        return []
    return ["fresh_run_not_current_pass"]
