#!/usr/bin/env python3
"""Deterministic, atomically replaced internal execution-head anchor."""
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import stat

from closeout_config import (HEAD_FORMAT, HEAD_TRUST_NOTE, HEADER_KEYS, RUN,
                             STAGE_LOGS, read_regular)
from closeout_logs import parse_data
from closeout_runlib import atomic_replace

HEAD_PATH = RUN / "execution-heads.json"

def head_bytes(document):
    return (json.dumps(document, sort_keys=True, indent=2, ensure_ascii=True,
                       allow_nan=False) + "\n").encode("ascii")

def sealed_head_input(name, raw):
    """Return sealed bytes, ignoring only an unsealed active-attempt suffix.

    Heads authenticate sealed execution history. An active header/body has not
    finished, so it must not make dependency gates stale. No stage is omitted:
    every stage's last sealed bytes remain reconciled. Footer-like or malformed
    sealed history is never hidden by this exception.
    """
    parsed = parse_data(name, raw)
    if not parsed["errors"]:
        return raw, parsed
    header = rb"attempt=[1-9][0-9]*\n" + b"".join(
        key.encode("ascii") + rb"=[^\n]*\n" for key in HEADER_KEYS[1:])
    starts = list(re.finditer(rb"(?m)^" + header, raw))
    if starts:
        active = raw[starts[-1].start():]
        sealed = raw[:starts[-1].start()]
        prior = parse_data(name, sealed)
        footer = rb"(?m)^(attempt_sha256|finished_at_utc|exit_status)="
        if (re.match(header, active) and not re.search(footer, active)
                and not prior["errors"]):
            return sealed, prior
    return raw, parsed


def build_heads():
    stages = {}
    for stage, name in STAGE_LOGS.items():
        raw = read_regular(RUN / name)
        sealed, parsed = sealed_head_input(name, raw)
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
            "raw_sha256": sha256(sealed).hexdigest(),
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
    """Atomically write through the private Git transaction area."""
    require_real_directory(RUN)
    require_real_directory(path.parent)
    mode = stat.S_IMODE(path.lstat().st_mode) if os.path.lexists(path) else 0o644
    atomic_replace(path, data, mode)

def update_heads():
    document = build_heads()
    atomic_write(HEAD_PATH, head_bytes(document))
    print("execution_heads_updated_atomically=true")
    print("execution_heads_trust=internal_tamper_evident_only")
    print("execution_heads_outer_anchor=outer_git_or_independent_anchor_required_for_colluding_rewrite")

def validate_heads(allow_missing=False):
    if not heads_exist():
        return [] if allow_missing else ["execution_heads_missing"]
    try:
        data = read_regular(HEAD_PATH)
        actual = decode_heads(data)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return [f"execution_heads_malformed={exc}"]
    try:
        expected = build_heads()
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
        if actual_stages.get(stage) != expected["stages"][stage]:
            errors.append(f"execution_heads_stale={stage}")
    if set(actual) != {"format", "stages", "trust"}:
        errors.append("execution_heads_key_set_mismatch")
    if not errors and data != head_bytes(expected):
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
