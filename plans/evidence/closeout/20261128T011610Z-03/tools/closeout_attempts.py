#!/usr/bin/env python3
"""Safe raw-log initialization, execution, append-only sealing, and head update."""
from hashlib import sha256
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile

from closeout_body import CURRENT_FORMAT, decode_execution, execution_bytes
from closeout_config import (DEPS, HEADER_KEYS, RAW_MARKERS, ROOT, RUN,
                             STAGE_LOGS, body_definition, content_snapshot,
                             format_utc, index_digest, read_regular, utc_now)
from closeout_heads import (heads_exist, require_heads_for_history,
                            require_real_directory, update_heads, validate_heads)
from closeout_logs import input_tokens, parse_data, parse_log, parse_utc, validate_log

def raw_path(stage):
    if stage not in STAGE_LOGS:
        raise ValueError("unknown stage")
    return RUN / STAGE_LOGS[stage]

def prepare(stage):
    """Create only real directories/files; never follow a raw-log symlink."""
    require_real_directory(RUN)
    raw = RUN / "raw"
    if not os.path.lexists(raw):
        os.mkdir(raw, 0o755)
    require_real_directory(raw)
    path = raw_path(stage)
    if os.path.lexists(path):
        if not stat.S_ISREG(path.lstat().st_mode):
            raise RuntimeError(f"raw_log_not_regular={path}")
        return
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags, 0o600)
    os.close(descriptor)

def open_append(path):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError(f"raw_log_not_regular={path}")
    flags = os.O_WRONLY | os.O_APPEND | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags)
    if not stat.S_ISREG(os.fstat(descriptor).st_mode):
        os.close(descriptor)
        raise RuntimeError(f"raw_log_not_regular={path}")
    return descriptor

def begin_fields(stage):
    parsed = parse_log(STAGE_LOGS[stage])
    if parsed["errors"]:
        raise RuntimeError(f"invalid_existing_log={STAGE_LOGS[stage]}:{';'.join(parsed['errors'])}")
    head_errors = require_heads_for_history()
    if head_errors:
        raise RuntimeError(";".join(head_errors))
    for dependency in DEPS[stage]:
        _, errors = validate_log(STAGE_LOGS[dependency], True)
        if errors:
            raise RuntimeError(f"dependency_gate={STAGE_LOGS[dependency]}:{';'.join(errors)}")
    head_errors = validate_heads(allow_missing=True)
    if head_errors:
        raise RuntimeError(";".join(head_errors))
    records = parsed["records"]
    attempt = parsed["legacy_attempts"] + len(records) + 1
    previous = records[-1]["digest"] if records else parsed["legacy_sha256"] or "none"
    index = index_digest() if stage in ("verify", "review", "precommit") else "none"
    values = (str(attempt), stage, format_utc(utc_now()), content_snapshot(), previous,
              input_tokens(stage), index)
    return dict(zip(HEADER_KEYS, values))

def header_text(fields):
    return "".join(f"{key}={fields[key]}\n" for key in HEADER_KEYS)

def append_attempt(stage, data):
    descriptor = open_append(raw_path(stage))
    try:
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
    finally:
        os.close(descriptor)

def begin(stage):
    """Append a new unsealed header before any formal body is launched."""
    prepare(stage)
    fields = begin_fields(stage)
    append_attempt(stage, header_text(fields).encode("utf-8"))
    print(f"attempt_begin={stage}:{fields['attempt']}")

def run_body(stage):
    """Run only the registered stage body and append its bound receipt."""
    name, active, _prior = active_parts(stage)
    lines = active.decode("utf-8").splitlines(keepends=True)
    if len(lines) != len(HEADER_KEYS) or any(
            not line.startswith(key + "=") for line, key in zip(lines, HEADER_KEYS)):
        raise RuntimeError(f"active_attempt_not_fresh={name}")
    script = RUN / "tools/run_stage.sh"
    with tempfile.TemporaryFile(prefix="closeout-attempt-") as captured:
        result = subprocess.run(("bash", str(script), "--body", stage), cwd=ROOT,
                                stdout=captured, stderr=subprocess.STDOUT,
                                env=dict(os.environ, CLOSEOUT_ACTIVE_STAGE=stage))
        captured.seek(0)
        output = captured.read()
    status = result.returncode if result.returncode >= 0 else 128 - result.returncode
    append_attempt(stage, execution_bytes(stage, output, status))
    return status

def active_parts(stage):
    name = STAGE_LOGS[stage]
    data = read_regular(raw_path(stage))
    header_pattern = rb"(?m)^attempt=[1-9][0-9]*\n" + b"".join(
        key.encode("ascii") + rb"=[^\n]*\n" for key in HEADER_KEYS[1:])
    starts = list(re.finditer(header_pattern, data))
    if not starts:
        raise RuntimeError(f"missing_active_attempt={name}")
    start = starts[-1].start()
    prior, active = data[:start], data[start:]
    parsed = parse_data(name, prior)
    if parsed["errors"]:
        raise RuntimeError(f"invalid_prior_history={name}:{';'.join(parsed['errors'])}")
    complete = parse_data(name, data)
    if len(complete["records"]) > len(parsed["records"]):
        raise RuntimeError(f"current_attempt_already_sealed={name}")
    return name, active, parsed

def missing_heads_bootstrap_safe(stage, prior):
    if prior["records"]:
        return False
    for other, name in STAGE_LOGS.items():
        if other == stage:
            continue
        parsed = parse_log(name)
        if parsed["errors"] or parsed["records"]:
            return False
    return True

def finish(stage):
    require_real_directory(RUN / "raw")
    name, active, prior = active_parts(stage)
    lines = active.decode("utf-8").splitlines(keepends=True)
    if len(lines) < len(HEADER_KEYS):
        raise RuntimeError(f"truncated_active_attempt={name}")
    fields = {}
    for line, key in zip(lines, HEADER_KEYS):
        if not line.startswith(key + "="):
            raise RuntimeError(f"invalid_active_header={name}:{key}")
        fields[key] = line[len(key) + 1:].rstrip("\n")
    number = prior["legacy_attempts"] + len(prior["records"]) + 1
    previous_list = prior["records"]
    previous = previous_list[-1]["digest"] if previous_list else prior["legacy_sha256"] or "none"
    errors = []
    if fields["attempt"] != str(number) or fields["stage"] != stage:
        errors.append("active_identity_mismatch")
    if fields["previous_attempt_sha256"] != previous:
        errors.append("active_previous_hash_mismatch")
    if fields["content_snapshot_sha256"] != content_snapshot():
        errors.append("content_snapshot_changed_during_attempt")
    try:
        if fields["inputs"] != input_tokens(stage):
            errors.append("dependencies_changed_during_attempt")
    except RuntimeError as exc:
        errors.append(str(exc))
    if stage in ("verify", "review", "precommit") and fields["index_sha256"] != index_digest():
        errors.append("index_changed_during_attempt")
    if heads_exist():
        other_heads = validate_heads(exclude_stage=stage)
    else:
        other_heads = [] if missing_heads_bootstrap_safe(stage, prior) else ["execution_heads_missing"]
    if other_heads:
        raise RuntimeError("refusing_finish_with_stale_other_heads=" + ";".join(other_heads))
    body_lines = lines[len(HEADER_KEYS):]
    execution = decode_execution(body_lines)
    if not execution["present"]:
        errors.append("missing_formal_body_execution")
    else:
        if execution["format"] != CURRENT_FORMAT:
            errors.append("formal_body_format_not_current")
        errors.extend(execution["errors"])
        if execution["valid"]:
            if not execution["utf8_valid"]:
                errors.append("formal_body_output_not_utf8")
            expected_identity, expected_digest = body_definition(stage)
            if execution["identity"] != expected_identity:
                errors.append("formal_body_identity_mismatch")
            if execution["digest"] != expected_digest:
                errors.append("formal_body_digest_mismatch")
    rc = execution["status"] if execution["valid"] else 2
    if rc == 0 and execution["output_text"] is not None:
        body = execution["output_text"].splitlines()
        for marker in RAW_MARKERS[name]:
            if marker not in body:
                errors.append("missing_pass_marker=" + marker)
    if errors:
        rc = rc or 2
    finished = utc_now()
    try:
        if parse_utc(fields["started_at_utc"]) > finished:
            errors.append("clock_moved_backwards")
            rc = rc or 2
    except ValueError:
        errors.append("invalid_active_started_at_utc")
        rc = rc or 2
    suffix = "".join(f"finish_error={error}\n" for error in sorted(set(errors)))
    suffix += f"finished_at_utc={format_utc(finished)}\n"
    exit_line = f"exit_status={rc}\n"
    seal = sha256(active + (suffix + exit_line).encode("utf-8")).hexdigest()
    descriptor = open_append(raw_path(stage))
    try:
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(suffix.encode("utf-8"))
            stream.write(f"attempt_sha256={seal}\n".encode("ascii"))
            stream.write(exit_line.encode("ascii"))
            stream.flush()
            os.fsync(stream.fileno())
    finally:
        os.close(descriptor)
    _, sealed_errors = validate_log(name, False)
    if sealed_errors:
        print(f"finish_validation_errors={';'.join(sealed_errors)}")
        return 2
    update_heads()
    remaining = validate_heads()
    if remaining:
        print(f"execution_heads_update_validation={';'.join(remaining)}")
        return 2
    return rc


def recover_begin(stage, size_text, expected_sha256):
    """Seal only the exact unsealed attempt appended by this failed begin."""
    if not re.fullmatch(r"[0-9]+", size_text) or not re.fullmatch(
            r"[0-9a-f]{64}", expected_sha256):
        raise ValueError("invalid_begin_recovery_state")
    size = int(size_text)
    data = read_regular(raw_path(stage))
    if len(data) < size or sha256(data[:size]).hexdigest() != expected_sha256:
        raise RuntimeError("begin_recovery_prefix_mismatch")
    if len(data) == size:
        print("begin_recovery=not_needed_no_header")
        return 0
    name, _active, prior = active_parts(stage)
    finish_status = finish(stage)
    parsed = parse_log(name)
    expected_count = len(prior["records"]) + 1
    if parsed["errors"] or len(parsed["records"]) != expected_count:
        raise RuntimeError("begin_recovery_seal_invalid=" + ";".join(parsed["errors"]))
    latest = parsed["records"][-1]
    if finish_status == 0 or latest["status"] == 0:
        raise RuntimeError("begin_recovery_did_not_seal_failure")
    remaining = validate_heads()
    if remaining:
        raise RuntimeError("begin_recovery_heads_invalid=" + ";".join(remaining))
    print(f"begin_recovery=sealed_failed stage={stage} attempt={latest['attempt']} "
          f"attempt_sha256={latest['digest']} original_finish_status={finish_status}")
    return 0
