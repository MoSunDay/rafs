#!/usr/bin/env python3
"""Deterministic, atomically replaced internal execution-head anchor."""
from hashlib import sha256
import json
import os
from pathlib import Path
import stat
import tempfile

from closeout_config import (HEAD_FORMAT, HEAD_TRUST_NOTE, RUN, STAGE_LOGS,
                             read_regular)
from closeout_logs import parse_data

HEAD_PATH = RUN / "execution-heads.json"

def head_bytes(document):
    return (json.dumps(document, sort_keys=True, indent=2, ensure_ascii=True,
                       allow_nan=False) + "\n").encode("ascii")

def build_heads(exclude_stage=None):
    stages = {}
    for stage, name in STAGE_LOGS.items():
        if stage == exclude_stage:
            continue
        raw = read_regular(RUN / name)
        parsed = parse_data(name, raw)
        if parsed["errors"]:
            raise RuntimeError(f"execution_heads_raw_invalid={name}:{';'.join(parsed['errors'])}")
        records = parsed["records"]
        latest = records[-1] if records else None
        legacy_count = parsed["legacy_attempts"]
        latest_attempt = latest["attempt"] if latest else legacy_count or None
        stages[stage] = {
            "attempt_sha256": latest["digest"] if latest else None,
            "latest_attempt": latest_attempt,
            "latest_attempt_kind": "sealed" if latest else "legacy_unverified" if legacy_count else "empty",
            "legacy_attempts": legacy_count,
            "legacy_history_sha256": parsed["legacy_sha256"],
            "raw_log": name,
            "raw_sha256": sha256(raw).hexdigest(),
        }
    return {"format": HEAD_FORMAT, "stages": stages, "trust": HEAD_TRUST_NOTE}

def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate key {key}")
        result[key] = value
    return result

def decode_heads(data):
    def invalid(_value):
        raise ValueError("non-finite number")
    document = json.loads(data.decode("ascii"), object_pairs_hook=unique_object,
                          parse_constant=invalid)
    if not isinstance(document, dict):
        raise ValueError("execution_heads_top_level_not_object")
    return document

def heads_exist():
    return os.path.lexists(HEAD_PATH)

def require_real_directory(path):
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise RuntimeError(f"not_a_real_directory={path}")

def atomic_write(path, data):
    """Atomically write a run-root file without following its destination."""
    require_real_directory(RUN)
    require_real_directory(path.parent)
    if os.path.lexists(path) and not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError(f"refusing_non_regular_write_target={path}")
    descriptor, temporary_name = tempfile.mkstemp(prefix=".closeout-write-", dir=path.parent)
    temporary = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        directory_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
        directory_fd = os.open(path.parent, directory_flags)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    finally:
        if os.path.lexists(temporary):
            temporary.unlink()

def update_heads():
    document = build_heads()
    atomic_write(HEAD_PATH, head_bytes(document))
    print("execution_heads_updated_atomically=true")
    print("execution_heads_trust=internal_tamper_evident_only")
    print("execution_heads_outer_anchor=outer_git_or_independent_anchor_required_for_colluding_rewrite")

def validate_heads(allow_missing=False, exclude_stage=None):
    if not heads_exist():
        return [] if allow_missing else ["execution_heads_missing"]
    try:
        data = read_regular(HEAD_PATH)
        actual = decode_heads(data)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return [f"execution_heads_malformed={exc}"]
    try:
        expected = build_heads(exclude_stage)
    except (OSError, RuntimeError, ValueError) as exc:
        return [str(exc)]
    errors = []
    if actual.get("format") != HEAD_FORMAT or actual.get("trust") != HEAD_TRUST_NOTE:
        errors.append("execution_heads_metadata_mismatch")
    actual_stages = actual.get("stages")
    if not isinstance(actual_stages, dict):
        return errors + ["execution_heads_stages_malformed"]
    if set(actual_stages) != set(STAGE_LOGS):
        errors.append("execution_heads_stage_set_mismatch")
    for stage in STAGE_LOGS:
        if stage == exclude_stage:
            continue
        if actual_stages.get(stage) != expected["stages"][stage]:
            errors.append(f"execution_heads_stale={stage}")
    if set(actual) != {"format", "stages", "trust"}:
        errors.append("execution_heads_key_set_mismatch")
    if not errors and data != head_bytes(actual if exclude_stage else expected):
        errors.append("execution_heads_noncanonical_or_stale")
    return errors

def require_heads_for_history():
    """Missing heads are only bootstrappable when every attempt is legacy."""
    if heads_exist():
        return validate_heads()
    for name in STAGE_LOGS.values():
        parsed = parse_data(name, read_regular(RUN / name))
        if parsed["errors"]:
            return [f"invalid_existing_log={name}:{';'.join(parsed['errors'])}"]
        if parsed["records"]:
            return [f"execution_heads_missing_with_sealed_history={name}"]
    return []
