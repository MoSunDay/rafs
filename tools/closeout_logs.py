#!/usr/bin/env python3
"""Parse unverified legacy prefixes and cryptographically sealed attempts."""
from datetime import datetime, timedelta, timezone
from hashlib import sha256
import re

from closeout_body import CURRENT_FORMAT, decode_execution
from closeout_config import (DEPS, HEADER_KEYS, LOG_STAGES, RAW_MARKERS, RUN,
                             STAGE_LOGS, body_definition, content_snapshot,
                             index_digest, log_index_digest, log_snapshot,
                             read_regular, utc_now)

UTC_PATTERN = r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z"

def parse_utc(value):
    if not re.fullmatch(UTC_PATTERN, value):
        raise ValueError("not strict UTC")
    return datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)

def legacy_digest(data):
    return sha256(b"closeout-legacy-history-v1\0" + len(data).to_bytes(8, "big") + data).hexdigest()

def sealed_header_at(lines, start):
    if start + len(HEADER_KEYS) > len(lines):
        return False
    if not re.fullmatch(r"attempt=[1-9][0-9]*\n", lines[start]):
        return False
    return all(lines[start + offset].startswith(key + "=")
               for offset, key in enumerate(HEADER_KEYS[1:], 1))

def attempt_starts(lines):
    return [i for i, line in enumerate(lines)
            if re.fullmatch(r"attempt=[1-9][0-9]*\n", line)]

def parse_legacy(name, lines, raw):
    if not lines:
        return 0, None, []
    errors = []
    starts = attempt_starts(lines)
    if not starts or starts[0] != 0:
        return 0, None, [f"raw_legacy_attempt_header={name}"]
    starts.append(len(lines))
    count = len(starts) - 1
    for position, (start, end) in enumerate(zip(starts, starts[1:]), 1):
        chunk = lines[start:end]
        label = f"{name}:legacy:{position}"
        if len(chunk) < 5 or chunk[0] != f"attempt={position}\n":
            errors.append(f"raw_legacy_attempt_sequence={label}")
            continue
        if chunk[1] != f"stage={LOG_STAGES[name]}\n":
            errors.append(f"raw_legacy_stage={label}")
        if not chunk[2].startswith("started_at_utc="):
            errors.append(f"raw_legacy_started={label}")
        else:
            try:
                started = parse_utc(chunk[2][len("started_at_utc="):].rstrip("\n"))
                if started > utc_now() + timedelta(minutes=5):
                    errors.append(f"raw_legacy_future_utc={label}")
            except ValueError:
                errors.append(f"raw_legacy_started={label}")
        if not re.fullmatch(r"finished_at_utc=.*\n", chunk[-2]):
            errors.append(f"raw_legacy_finished={label}")
        else:
            try:
                parse_utc(chunk[-2][len("finished_at_utc="):].rstrip("\n"))
            except ValueError:
                errors.append(f"raw_legacy_finished={label}")
        match = re.fullmatch(r"exit_status=([0-9]+)\n", chunk[-1])
        if not match or not 0 <= int(match.group(1)) <= 255:
            errors.append(f"raw_legacy_exit_status={label}")
    return count, legacy_digest(raw), errors

def parse_sealed(name, lines, first_number, first_previous):
    records = []
    errors = []
    starts = [i for i in range(len(lines)) if sealed_header_at(lines, i)]
    if not starts:
        return records, [f"raw_sealed_header={name}"] if lines else []
    if starts[0] != 0 or attempt_starts(lines) != starts:
        errors.append(f"raw_sealed_attempt_layout={name}")
    starts.append(len(lines))
    for offset, (start, end) in enumerate(zip(starts, starts[1:])):
        chunk = lines[start:end]
        number = first_number + offset
        label = f"{name}:{number}"
        if len(chunk) < len(HEADER_KEYS) + 3 or chunk[0] != f"attempt={number}\n":
            errors.append(f"raw_attempt_shape={label}")
            continue
        fields = {}
        for line, key in zip(chunk, HEADER_KEYS):
            prefix = key + "="
            if not line.startswith(prefix):
                errors.append(f"raw_header={label}:{key}")
                break
            fields[key] = line[len(prefix):].rstrip("\n")
        if len(fields) != len(HEADER_KEYS):
            continue
        if fields["stage"] != LOG_STAGES[name]:
            errors.append(f"raw_stage_identity={label}")
        if not re.fullmatch(r"[0-9a-f]{64}", fields["content_snapshot_sha256"]):
            errors.append(f"raw_snapshot_shape={label}")
        early = list(STAGE_LOGS).index(LOG_STAGES[name]) < 4
        if early and fields["index_sha256"] != "none":
            errors.append(f"raw_early_index_binding={label}")
        if not early and not re.fullmatch(r"[0-9a-f]{64}", fields["index_sha256"]):
            errors.append(f"raw_late_index_binding={label}")
        try:
            started = parse_utc(fields["started_at_utc"])
        except ValueError:
            started = None
            errors.append(f"raw_started_utc={label}")
        if (not re.fullmatch(r"finished_at_utc=.*\n", chunk[-3])
                or not re.fullmatch(r"attempt_sha256=[0-9a-f]{64}\n", chunk[-2])
                or not re.fullmatch(r"exit_status=[0-9]+\n", chunk[-1])):
            errors.append(f"raw_footer={label}")
            continue
        try:
            finished = parse_utc(chunk[-3][len("finished_at_utc="):].rstrip("\n"))
        except ValueError:
            finished = None
            errors.append(f"raw_finished_utc={label}")
        status = int(chunk[-1][len("exit_status="):].strip())
        if not 0 <= status <= 255:
            errors.append(f"raw_exit_status={label}")
        digest = chunk[-2][len("attempt_sha256="):].strip()
        canonical = "".join(chunk[:-2] + chunk[-1:]).encode("utf-8")
        if sha256(canonical).hexdigest() != digest:
            errors.append(f"raw_attempt_hash_mismatch={label}")
        expected_previous = first_previous if offset == 0 else records[-1]["digest"] if records else "invalid"
        if fields["previous_attempt_sha256"] != expected_previous:
            errors.append(f"raw_previous_hash={label}")
        if started and finished:
            if started > finished:
                errors.append(f"raw_time_order={label}")
            future = utc_now() + timedelta(minutes=5)
            if started > future or finished > future:
                errors.append(f"raw_future_utc={label}")
            previous_times = [r["finished_dt"] for r in records if r["finished_dt"]]
            if previous_times and previous_times[-1] > started:
                errors.append(f"raw_attempt_time_order={label}")
        body = [line.rstrip("\n") for line in chunk[len(HEADER_KEYS):-3]]
        execution = decode_execution(chunk[len(HEADER_KEYS):-3])
        if any(re.match(r"(finished_at_utc|exit_status|attempt_sha256)=", line) for line in body):
            errors.append(f"raw_duplicate_footer={label}")
        if execution["format"] == CURRENT_FORMAT and execution["valid"]:
            expected_status = execution["status"]
            if execution["status"] == 0 and execution["finish_errors"]:
                expected_status = 2
            if status != expected_status:
                errors.append(f"raw_body_exit_mismatch={label}")
        if status == 0 and execution["format"] == CURRENT_FORMAT:
            output_text = execution["output_text"]
            body_output = output_text.splitlines() if output_text is not None else []
            if not execution["utf8_valid"]:
                errors.append(f"raw_body_output_not_utf8={label}")
            for marker in RAW_MARKERS[name]:
                if marker not in body_output:
                    errors.append(f"raw_marker_missing={label}:{marker}")
        try:
            inputs = parse_inputs(fields["inputs"])
        except ValueError:
            inputs = ()
            errors.append(f"raw_inputs={label}")
        records.append({"attempt": number, "digest": digest, "status": status,
                        "started_dt": started, "finished_dt": finished,
                        "snapshot": fields["content_snapshot_sha256"], "inputs": inputs,
                        "inputs_text": fields["inputs"], "index": fields["index_sha256"],
                        "body": body, "execution": execution})
    return records, errors

def parse_data(name, data):
    if name not in LOG_STAGES:
        raise ValueError(f"unknown raw log {name}")
    empty = {"records": [], "legacy_attempts": 0, "legacy_sha256": None, "errors": []}
    if not data:
        return empty
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        return dict(empty, errors=[f"raw_utf8={name}:{exc}"])
    lines = text.splitlines(keepends=True)
    sealed_at = next((i for i in range(len(lines)) if sealed_header_at(lines, i)), len(lines))
    legacy_lines = lines[:sealed_at]
    legacy_raw = "".join(legacy_lines).encode("utf-8")
    legacy_count, legacy_sha, errors = parse_legacy(name, legacy_lines, legacy_raw)
    if not data.endswith(b"\n"):
        errors.append(f"raw_truncated={name}")
    first_number = legacy_count + 1
    first_previous = legacy_sha if legacy_count else "none"
    records, sealed_errors = parse_sealed(name, lines[sealed_at:], first_number, first_previous)
    return {"records": records, "legacy_attempts": legacy_count,
            "legacy_sha256": legacy_sha, "errors": errors + sealed_errors}

def parse_log(name):
    return parse_data(name, read_regular(RUN / name))

def parse_inputs(value):
    if value == "-":
        return ()
    result = []
    for token in value.split(","):
        match = re.fullmatch(r"(raw/[0-9]{2}-[a-z-]+\.txt):([1-9][0-9]*):([0-9a-f]{64})", token)
        if not match:
            raise ValueError(f"malformed input {token!r}")
        name, number, digest = match.groups()
        result.append((name, int(number), digest))
    return tuple(result)

def input_tokens(stage):
    tokens = []
    for dependency in DEPS[stage]:
        name = STAGE_LOGS[dependency]
        parsed = parse_log(name)
        if parsed["errors"] or not parsed["records"]:
            raise RuntimeError(f"dependency_unavailable={name}")
        latest = parsed["records"][-1]
        tokens.append(f"{name}:{latest['attempt']}:{latest['digest']}")
    return ",".join(tokens) if tokens else "-"

def validate_log(name, current=True):
    stage = LOG_STAGES[name]
    parsed = parse_log(name)
    records = parsed["records"]
    errors = list(parsed["errors"])
    for record in records:
        expected_names = tuple(STAGE_LOGS[item] for item in DEPS[stage])
        if tuple(item[0] for item in record["inputs"]) != expected_names:
            errors.append(f"raw_dependency_set={name}:{record['attempt']}")
        for dependency, number, digest in record["inputs"]:
            if dependency not in LOG_STAGES:
                continue
            parent = parse_log(dependency)
            errors.extend(parent["errors"])
            found = [item for item in parent["records"] if item["attempt"] == number]
            if not found or found[0]["digest"] != digest:
                errors.append(f"raw_dependency_hash={name}:{record['attempt']}:{dependency}")
            elif found[0]["status"] != 0:
                errors.append(f"raw_dependency_failed={name}:{record['attempt']}:{dependency}")
            elif record["started_dt"] and found[0]["finished_dt"] and found[0]["finished_dt"] > record["started_dt"]:
                errors.append(f"raw_dependency_time={name}:{record['attempt']}:{dependency}")
    if not current:
        return parsed, sorted(set(errors))
    if not records:
        if parsed["legacy_attempts"]:
            errors.append(f"raw_legacy_unverified_not_current={name}")
        errors.append(f"raw_missing_sealed_attempt={name}")
        return parsed, sorted(set(errors))
    latest = records[-1]
    if latest["status"] != 0:
        errors.append(f"raw_latest_not_zero={name}")
    if latest["status"] == 0:
        execution = latest["execution"]
        if not execution["present"]:
            errors.append(f"raw_body_binding_missing={name}")
        elif execution["format"] != CURRENT_FORMAT:
            errors.append(f"raw_body_format_not_current={name}")
        elif not execution["valid"]:
            errors.append(f"raw_body_binding_invalid={name}:{';'.join(execution['errors'])}")
        else:
            expected_identity, expected_digest = body_definition(stage)
            if execution["identity"] != expected_identity:
                errors.append(f"raw_body_identity_mismatch={name}")
            if execution["digest"] != expected_digest:
                errors.append(f"raw_body_digest_mismatch={name}")
            if execution["status"] != 0:
                errors.append(f"raw_body_exit_mismatch={name}")
    if stage not in ("environment", "archive") and latest["snapshot"] != log_snapshot():
        errors.append(f"raw_snapshot_mismatch={name}")
    try:
        if latest["inputs_text"] != input_tokens(stage):
            errors.append(f"raw_stale_inputs={name}")
    except RuntimeError as exc:
        errors.append(str(exc))
    if stage in ("verify", "review", "precommit") and latest["index"] != log_index_digest():
        errors.append(f"raw_index_mismatch={name}")
    for dependency in DEPS[stage]:
        errors.extend(validate_log(STAGE_LOGS[dependency], True)[1])
    return parsed, sorted(set(errors))
