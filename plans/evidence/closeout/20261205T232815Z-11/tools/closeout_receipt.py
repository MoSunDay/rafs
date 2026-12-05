#!/usr/bin/env python3
"""Independent post-stage execution receipts; never sourced from raw07."""
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import subprocess

from closeout_execution_snapshot import (attach_close_failure, close_execution_snapshot,
    create_execution_snapshot, launch_command, launch_environment, snapshot_fds,
    verify_execution_snapshot)
from closeout_runlib import (TRUSTED_BASH, canonical_json, executable_identity,
    fsync_parents, git_command, git_environment, identity_digest, public_environment,
    read_regular, reconcile_history, stage_execution_identities, tree_entries, write_new)
from closeout_stage_supervisor import (DEFAULT_TIMEOUT as STAGE_TIMEOUT_SECONDS,
                                       run_stage_supervised)

RECEIPT_FORMAT = "closeout-staged-final-execution-receipt-v1"


def git_bytes(root, *arguments, check=True, input_data=None, env=None):
    # Finish may add one deliberate temporary index to the exact public
    # environment. Any other override, including a caller GIT_DIR, is rejected.
    if env is None:
        environment = git_environment()
    else:
        safe = public_environment()
        for key, value in env.items():
            if key != "GIT_INDEX_FILE" and (key not in safe or safe[key] != value):
                raise ValueError(f"untrusted_git_environment_override={key}")
        environment = git_environment(env.get("GIT_INDEX_FILE"))
    environment["GIT_OPTIONAL_LOCKS"] = "0"
    result = subprocess.run(git_command(*arguments), cwd=root, input=input_data,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False,
                            env=environment)
    if check and result.returncode:
        raise RuntimeError("git_failed=" + " ".join(arguments) + ":" +
                           result.stderr.decode("utf-8", "replace").strip())
    return result


def encode_index_entries(entries):
    """Encode the complete index exactly as ls-files --stage -z."""
    encoded = bytearray()
    for entry in entries:
        if not isinstance(entry, dict) or set(entry) != {"mode", "oid", "stage", "path"}:
            raise ValueError("git_index_entry_shape_invalid")
        mode, oid, stage, path = (entry.get(key) for key in ("mode", "oid", "stage", "path"))
        if not isinstance(mode, str) or not re.fullmatch(r"[0-7]{6}", mode) \
                or not isinstance(oid, str) or not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", oid) \
                or type(stage) is not int or not 0 <= stage <= 3 \
                or not isinstance(path, str) or not path or path.startswith("/") \
                or "\x00" in path or any(part in ("", ".", "..") for part in path.split("/")):
            raise ValueError("git_index_entry_invalid")
        encoded.extend(f"{mode} {oid} {stage}\t".encode("ascii"))
        encoded.extend(path.encode("utf-8") + b"\0")
    return bytes(encoded)


def parse_index_entries(data):
    entries = []
    for record in data.split(b"\0"):
        if not record:
            continue
        header, separator, name = record.partition(b"\t")
        fields = header.split(b" ")
        if not separator or len(fields) != 3:
            raise RuntimeError("git_index_record_malformed")
        try:
            entry = {"mode": fields[0].decode("ascii"), "oid": fields[1].decode("ascii"),
                     "stage": int(fields[2].decode("ascii")), "path": name.decode("utf-8")}
            encoded = encode_index_entries([entry])
        except (ValueError, UnicodeError) as exc:
            raise RuntimeError("git_index_record_invalid") from exc
        if encoded != record + b"\0":
            raise RuntimeError("git_index_record_noncanonical")
        entries.append(entry)
    if encode_index_entries(entries) != data:
        raise RuntimeError("git_index_encoding_mismatch")
    return entries


def null_lines(data):
    return [item.decode("utf-8") for item in data.split(b"\0") if item]


def post_stage_state(root):
    index = git_bytes(root, "ls-files", "--stage", "-z").stdout
    entries = parse_index_entries(index)
    tree = git_bytes(root, "write-tree").stdout.decode("ascii").strip()
    staged = null_lines(git_bytes(root, "diff", "--cached", "--name-only", "-z",
                                  "--no-renames").stdout)
    status = null_lines(git_bytes(root, "status", "--porcelain=v1", "-z",
                                  "--untracked-files=all").stdout)
    whitespace = git_bytes(root, "diff", "--cached", "--check", check=False)
    return {"head": git_bytes(root, "rev-parse", "HEAD").stdout.decode("ascii").strip(),
            "index_sha256": sha256(index).hexdigest(), "index_entries": entries,
            "index_tree": tree, "staged_paths": sorted(staged),
            "status_paths": sorted(status),
            "cached_diff_check_exit_code": whitespace.returncode,
            "cached_diff_stderr_sha256": sha256(whitespace.stderr).hexdigest()}


def command_inputs(root, command, snapshot=None):
    inputs = []
    for argument in command:
        candidate = Path(argument)
        if not candidate.is_absolute():
            candidate = Path(root) / candidate
        try:
            candidate.relative_to(root)
            if snapshot is not None and candidate == Path(snapshot["identity"]["realpath"]):
                data = snapshot["data"]
            else:
                data = read_regular(candidate)
        except (OSError, RuntimeError, ValueError):
            continue
        inputs.append({"argument": argument, "path": candidate.relative_to(root).as_posix(),
                       "sha256": sha256(data).hexdigest(), "size": len(data)})
    return inputs


def receipt_status(root, run, command, returncode, stdout, stderr, before, after, post):
    errors = []
    if returncode != 0:
        errors.append(f"stage_command_exit={returncode}")
    for marker in ("final_exact_staging_result=PASS", "git_commit_invoked=false"):
        if marker not in stdout.decode("utf-8", "replace").splitlines():
            errors.append(f"missing_post_stage_marker={marker}")
    lines = stdout.decode("utf-8", "replace").splitlines()
    if "final_staged_result=PASS" not in lines \
            and "final_staged_receipt_pending=true" not in lines:
        errors.append("missing_post_stage_marker=final_staged_receipt_decision")
    if before != after:
        errors.append("run_bytes_changed_during_exact_staging")
    if post.get("collection_error"):
        errors.append(post["collection_error"])
        return errors
    if post["cached_diff_check_exit_code"] != 0:
        errors.append("post_stage_cached_diff_check_failed")
    run_relative = run.relative_to(root).as_posix()
    for required in ("manifest.json", "artifact-paths.txt", "SHA256SUMS"):
        if f"{run_relative}/{required}" not in post["staged_paths"]:
            errors.append(f"post_stage_required_path_missing={required}")
    try:
        manifest = json.loads(read_regular(run / "manifest.json").decode("utf-8"))
        errors.extend(reconcile_history(manifest["history_baseline"],
                                       root / "plans/evidence/closeout"))
    except (KeyError, OSError, RuntimeError, ValueError, UnicodeError, json.JSONDecodeError) as exc:
        errors.append(f"post_stage_history_reconciliation_failed={exc}")
    return errors


def canonical_stage_command(root, run):
    """Return the sole command accepted at the staged-receipt execution boundary."""
    root, run = Path(root).resolve(), Path(run).resolve()
    run.relative_to(root)
    script = run / "tools/run_stage.sh"
    if script.resolve(strict=True) != script:
        raise ValueError("receipt_stage_script_must_be_canonical_regular_file")
    executable_identity(script, require_executable=False)
    return (TRUSTED_BASH, str(script), "stage")


def validate_stage_command(root, run, command):
    expected = canonical_stage_command(root, run)
    if not isinstance(command, (list, tuple)) or tuple(command) != expected:
        raise ValueError("receipt_requires_canonical_absolute_bash_stage_command")
    return expected


def execute_staged_receipt(root, run, output, command, timeout=None):
    """Execute one canonical stage from immutable, authenticated source bytes."""
    root, run, output = Path(root).resolve(), Path(run).resolve(), Path(output).resolve()
    if timeout is None:
        timeout = STAGE_TIMEOUT_SECONDS
    run.relative_to(root)
    if not command or command[0] in ("", "raw/07-final-state.txt"):
        raise ValueError("exact_stage_command_required")
    command = validate_stage_command(root, run, command)
    identities = stage_execution_identities(command[1])
    if output == run or run in output.parents:
        raise ValueError("staged_receipt_must_be_outside_staged_run")
    if os.path.lexists(output):
        raise RuntimeError("staged_receipt_already_exists")
    snapshot = create_execution_snapshot(command[1], identities["run_stage"],
                                        identities["run_stage_helper"])
    try:
        result = _execute_sealed_receipt(root, run, output, command, identities, snapshot,
                                         timeout)
    except BaseException as primary:
        try:
            close_execution_snapshot(snapshot)
        except BaseException as close_error:
            attach_close_failure(primary, close_error)
        raise
    close_execution_snapshot(snapshot)
    return result


def _execute_sealed_receipt(root, run, output, command, identities, snapshot, timeout):
    before_entries = tree_entries(run)
    before_identity = identity_digest(before_entries)
    state_before = post_stage_state(root)
    authenticated_command_inputs = command_inputs(root, command, snapshot)
    environment = launch_environment(public_environment(), snapshot, run)
    environment["CLOSEOUT_RECEIPT_CAPTURE"] = "1"
    started = datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
    completed = run_stage_supervised(
        launch_command(snapshot), cwd=root, timeout=timeout, environment=environment,
        pass_fds=snapshot_fds(snapshot))
    ended = datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
    try:
        verify_execution_snapshot(snapshot)
        sealed_error = None
    except (OSError, RuntimeError, ValueError) as exc:
        sealed_error = f"sealed_execution_verification_failed={exc}"
    try:
        after_entries = tree_entries(run)
        after_identity = identity_digest(after_entries)
        collection_error = None
    except (OSError, RuntimeError, ValueError) as exc:
        after_entries, after_identity = [], None
        collection_error = f"post_stage_run_scan_failed={exc}"
    try:
        manifest_before = json.loads(read_regular(run / "manifest.json").decode("utf-8"))
        index_before = read_regular(run / "SHA256SUMS").decode("utf-8")
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        manifest_before, index_before = None, None
        detail = f"post_stage_finish_inputs_failed={exc}"
        collection_error = (collection_error + ";" + detail) if collection_error else detail
    try:
        post = post_stage_state(root)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        post = {"collection_error": f"post_stage_git_state_failed={exc}"}
    errors = receipt_status(root, run, command, completed.returncode, completed.stdout,
                            completed.stderr, before_identity, after_identity, post)
    if collection_error:
        errors.append(collection_error)
    if sealed_error:
        errors.append(sealed_error)
    payload = {
        "format": RECEIPT_FORMAT, "run_id": run.name, "run_path": run.relative_to(root).as_posix(),
        "started_at_utc": started, "completed_at_utc": ended,
        "command": list(command), "command_sha256": sha256(canonical_json(list(command))).hexdigest(),
        "execution_identities": identities, "sealed_execution": snapshot["record"],
        "public_environment_sha256": sha256(canonical_json(environment)).hexdigest(),
        "command_inputs": authenticated_command_inputs,
        "run_input_identity_sha256": before_identity,
        "run_output_identity_sha256": after_identity,
        "run_output_entries": after_entries,
        "manifest_before": manifest_before, "index_before": index_before,
        "stage_protocol": ("receipt-pending-v1" if
            "final_staged_receipt_pending=true" in completed.stdout.decode("utf-8", "replace").splitlines()
            and "final_staged_result=PASS" not in completed.stdout.decode("utf-8", "replace").splitlines()
            else "legacy-stage-markers-v1"),
        "stdout_sha256": sha256(completed.stdout).hexdigest(), "stdout_bytes": len(completed.stdout),
        "stderr_sha256": sha256(completed.stderr).hexdigest(), "stderr_bytes": len(completed.stderr),
        "exit_code": completed.returncode, "pre_stage_state": state_before,
        "post_stage_state": post, "post_stage_errors": errors,
        "post_stage_status": "PASS" if not errors else "FAIL",
        "source_raw07": False, "current_evidence_valid": False,
        "finish_rule": "A controlled checker/finish must authenticate this receipt and revalidate before any run PASS transition.",
    }
    receipt = {"payload": payload, "payload_sha256": sha256(canonical_json(payload)).hexdigest()}
    encoded = canonical_json(receipt)
    write_new(output, encoded)
    fsync_parents(output.parent)
    return receipt, sha256(encoded).hexdigest()


def load_receipt(path, expected_sha256):
    """Authenticate a receipt against an external digest and verify its payload digest."""
    if not re.fullmatch(r"[0-9a-f]{64}", expected_sha256):
        raise ValueError("expected_receipt_sha256_required")
    encoded = read_regular(path)
    if sha256(encoded).hexdigest() != expected_sha256:
        raise RuntimeError("staged_receipt_digest_mismatch")
    receipt = json.loads(encoded.decode("utf-8"))
    if not isinstance(receipt, dict):
        raise ValueError("staged_receipt_format_mismatch")
    payload = receipt.get("payload")
    if not isinstance(payload, dict) or payload.get("format") != RECEIPT_FORMAT:
        raise ValueError("staged_receipt_format_mismatch")
    if sha256(canonical_json(payload)).hexdigest() != receipt.get("payload_sha256"):
        raise RuntimeError("staged_receipt_payload_digest_mismatch")
    if payload.get("post_stage_status") != "PASS" or payload.get("exit_code") != 0 \
            or payload.get("post_stage_errors") != [] or payload.get("source_raw07") is not False:
        raise RuntimeError("staged_receipt_not_successful")
    return payload
