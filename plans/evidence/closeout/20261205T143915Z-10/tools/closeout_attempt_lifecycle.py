#!/usr/bin/env python3
"""Begin, body execution, sealing, and idempotent finish orchestration.

The private _api argument is the compatibility facade, not mutable state.
It preserves existing monkeypatch and import behavior across module boundaries.
"""
from hashlib import sha256
import hmac
import os
import re
import sys


def begin_fields(stage, *, _api):
    parsed = _api.parse_log(_api.STAGE_LOGS[stage])
    if parsed["errors"]:
        raise RuntimeError(f"invalid_existing_log={_api.STAGE_LOGS[stage]}:{';'.join(parsed['errors'])}")
    head_errors = _api.require_heads_for_history()
    if head_errors:
        raise RuntimeError(";".join(head_errors))
    for dependency in _api.DEPS[stage]:
        _, errors = _api.validate_log(_api.STAGE_LOGS[dependency], True)
        if errors:
            raise RuntimeError(f"dependency_gate={_api.STAGE_LOGS[dependency]}:{';'.join(errors)}")
    head_errors = _api.validate_heads(allow_missing=True)
    if head_errors:
        raise RuntimeError(";".join(head_errors))
    records = parsed["records"]
    attempt = parsed["legacy_attempts"] + len(records) + 1
    previous = records[-1]["digest"] if records else parsed["legacy_sha256"] or "none"
    index = _api.index_digest() if stage in ("verify", "review", "precommit") else "none"
    values = (str(attempt), stage, _api.format_utc(_api.utc_now()), _api.content_snapshot(), previous,
              _api.input_tokens(stage), index)
    return dict(zip(_api.HEADER_KEYS, values))


def header_text(fields, *, _api):
    return "".join(f"{key}={fields[key]}\n" for key in _api.HEADER_KEYS)


def begin(stage, *, _api):
    """Serialize _api.begin and reuse only the exact header owned by this runner."""
    if _api.fresh_current_pass():
        raise RuntimeError("fresh_run_already_finished_no_new_attempts")
    token = _api.owner_token()
    with _api.attempt_lock():
        if _api.fresh_current_pass():
            raise RuntimeError("fresh_run_already_finished_no_new_attempts")
        _api.prepare(stage)
        state = _api._read_state(stage)
        view = _api._attempt_view(stage)
        if os.environ.get(_api.RECOVERY_ENV) == "1":
            state, view = _api._recover_orphan_locked(stage, token, state, view)
        if state is not None:
            if _api._header_absent(state, view):
                if state["phase"] == "sealed":
                    raise RuntimeError("sealed_attempt_owner_state_without_record")
                # No raw attempt exists, but a live foreign owner is still forbidden.
                _api._require_owner(state, token)
                print("attempt_begin_orphan_without_header_recovered=true")
            elif view["active"] is None:
                raise RuntimeError("attempt_owner_state_without_header_mismatch")
            else:
                header, record = _api._state_view(state, view)
                if record is not None:
                    _api._reconcile_heads()
                    print(f"attempt_begin_reconciled_sealed={stage}:{record['attempt']}")
                else:
                    _api._require_owner(state, token)
                    if len(view["active"]) != len(header):
                        raise RuntimeError("attempt_begin_body_already_started")
                    print(f"attempt_begin_reused={stage}:{state['attempt']}")
                    return
        elif view["active"] is not None:
            if view["record"] is None:
                raise RuntimeError("active_attempt_owner_state_missing")
            _api._reconcile_heads()
            print(f"attempt_begin_reconciled_unowned_sealed={stage}:{view['record']['attempt']}")
        _api._reconcile_for_begin()
        fields = _api.begin_fields(stage)
        header = _api.header_text(fields).encode("utf-8")
        prefix = _api.read_regular(_api.raw_path(stage))
        state = _api._fresh_state(stage, token, fields, prefix, header)
        _api._write_state(stage, state)
        _api.append_attempt(stage, header)
        print(f"attempt_begin={stage}:{fields['attempt']}")


def run_body(stage, *, _api):
    """Run only the registered body while excluding _api.finish and other owners."""
    token = _api.owner_token()
    with _api.attempt_lock():
        state = _api._read_state(stage)
        _api._require_owner(state, token)
        view = _api._attempt_view(stage)
        header, record = _api._state_view(state, view)
        if record is not None:
            raise RuntimeError("cannot_run_body_for_sealed_attempt")
        active = view["active"]
        lines = active.decode("utf-8").splitlines(keepends=True)
        if len(lines) != len(_api.HEADER_KEYS) or active != header:
            raise RuntimeError(f"active_attempt_not_fresh={view['name']}")
        script = _api.RUN / "tools/run_stage.sh"
        timeout = _api.technical_timeout(_api.BODY_TIMEOUT_ENV, _api.DEFAULT_BODY_TIMEOUT)
        status, output, timed_out = _api.execute_body(script, stage, _api.ROOT, timeout)
        if timed_out:
            print(f"run_body_technical_timeout=true status={_api.BODY_TIMEOUT_STATUS}",
                  file=sys.stderr)
        _api.append_attempt(stage, _api.execution_bytes(stage, output, status))
        return status


def active_parts(stage, *, _api):
    view = _api._attempt_view(stage)
    if view["active"] is None:
        raise RuntimeError(f"missing_active_attempt={view['name']}")
    if view["record"] is not None:
        raise RuntimeError(f"current_attempt_already_sealed={view['name']}")
    return view["name"], view["active"], view["prior"]


def missing_heads_bootstrap_safe(stage, prior, *, _api):
    if prior["records"]:
        return False
    for other, name in _api.STAGE_LOGS.items():
        if other == stage:
            continue
        parsed = _api.parse_log(name)
        if parsed["errors"] or parsed["records"]:
            return False
    return True


def _expected_body_status(execution, errors, *, _api):
    text = os.environ.get(_api.BODY_STATUS_ENV)
    if text is None:
        return None
    if not re.fullmatch(r"[0-9]+", text) or not 0 <= int(text) <= 255:
        errors.append("invalid_run_body_status_receipt")
        return 2
    expected = int(text)
    if execution["valid"] and execution["status"] != expected:
        # A footer inconsistent with the receipt would be malformed and cannot
        # be repaired append-only. Refuse before writing any footer or PASS.
        raise RuntimeError("run_body_status_receipt_mismatch")
    if not execution["valid"] and expected != 0:
        errors.append("run_body_execution_missing_or_invalid")
    return expected


def _seal_active(stage, view, orphan=False, *, _api):
    """Append exactly one footer; orphan recovery cannot turn an old attempt into PASS."""
    name, active, prior = view["name"], view["active"], view["prior"]
    if re.search(rb"(?m)^(attempt_sha256|finished_at_utc|exit_status)=", active):
        raise RuntimeError("partial_or_unknown_footer_preserved_refusing_second_footer")
    lines = active.decode("utf-8").splitlines(keepends=True)
    if len(lines) < len(_api.HEADER_KEYS):
        raise RuntimeError(f"truncated_active_attempt={name}")
    fields = {}
    for line, key in zip(lines, _api.HEADER_KEYS):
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
    if fields["content_snapshot_sha256"] != _api.content_snapshot():
        errors.append("content_snapshot_changed_during_attempt")
    try:
        if fields["inputs"] != _api.input_tokens(stage):
            errors.append("dependencies_changed_during_attempt")
    except RuntimeError as exc:
        errors.append(str(exc))
    if stage in ("verify", "review", "precommit") and fields["index_sha256"] != _api.index_digest():
        errors.append("index_changed_during_attempt")
    if _api.heads_exist():
        other_heads = _api.validate_heads()
    else:
        other_heads = [] if _api.missing_heads_bootstrap_safe(stage, prior) else ["execution_heads_missing"]
    if other_heads:
        raise RuntimeError("refusing_finish_with_stale_other_heads=" + ";".join(other_heads))
    execution = _api.decode_execution(lines[len(_api.HEADER_KEYS):])
    if not execution["present"]:
        errors.append("missing_formal_body_execution")
    else:
        if execution["format"] != _api.CURRENT_FORMAT:
            errors.append("formal_body_format_not_current")
        errors.extend(execution["errors"])
        if execution["valid"]:
            if not execution["utf8_valid"]:
                errors.append("formal_body_output_not_utf8")
            expected_identity, expected_digest = _api.body_definition(stage)
            if execution["identity"] != expected_identity:
                errors.append("formal_body_identity_mismatch")
            if execution["digest"] != expected_digest:
                errors.append("formal_body_digest_mismatch")
    expected_status = None if orphan else _api._expected_body_status(execution, errors)
    if orphan:
        errors.append("orphan_owner_not_live")
    rc = execution["status"] if execution["valid"] else 2
    if expected_status is not None and expected_status != 0:
        rc = expected_status
    if rc == 0 and execution["output_text"] is not None:
        body = execution["output_text"].splitlines()
        for marker in _api.RAW_MARKERS[name]:
            if marker not in body:
                errors.append("missing_pass_marker=" + marker)
    if errors:
        rc = rc or 2
    finished = _api.utc_now()
    try:
        if _api.parse_utc(fields["started_at_utc"]) > finished:
            errors.append("clock_moved_backwards")
            rc = rc or 2
    except ValueError:
        errors.append("invalid_active_started_at_utc")
        rc = rc or 2
    suffix = "".join(f"finish_error={error}\n" for error in sorted(set(errors)))
    suffix += f"finished_at_utc={_api.format_utc(finished)}\n"
    exit_line = f"exit_status={rc}\n"
    seal = sha256(active + (suffix + exit_line).encode("utf-8")).hexdigest()
    descriptor = _api.open_append(_api.raw_path(stage))
    try:
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(suffix.encode("utf-8"))
            stream.write(f"attempt_sha256={seal}\n".encode("ascii"))
            stream.write(exit_line.encode("ascii"))
            stream.flush()
            os.fsync(stream.fileno())
    finally:
        os.close(descriptor)
    _, sealed_errors = _api.validate_log(name, False)
    if sealed_errors:
        raise RuntimeError("finish_validation_errors=" + ";".join(sealed_errors))
    return rc


def _finish_locked(stage, token, *, _api):
    state = _api._read_state(stage)
    _api._require_owner(state, token)
    view = _api._attempt_view(stage)
    _header, record = _api._state_view(state, view)
    if record is None:
        _api._seal_active(stage, view)
        view = _api._attempt_view(stage)
        record = view["record"]
        if record is None:
            raise RuntimeError("finish_did_not_produce_sealed_record")
    sealed = _api._sealed_state(state, view, record)
    if sealed != state:
        _api._write_state(stage, sealed)
    # The sealed state is durable before this fallible atomic head replacement.
    _api._reconcile_heads()
    return record["status"]


def finish(stage, *, _api):
    token = _api.owner_token()
    with _api.attempt_lock():
        return _api._finish_locked(stage, token)


def _orphan_begin_shape(state, view, size, *, _api):
    """Distinguish the previous orphan from a header created by this begin."""
    if state is None:
        return False
    if view["active"] is not None:
        return state["prefix_size"] + state["header_size"] == size
    return state["prefix_size"] == size and _api._header_absent(state, view)


def _recover_begin_orphan(stage, token, state, view, *, _api):
    """Finish the previous dead owner's recovery, then adopt its checkpoint."""
    owned = hmac.compare_digest(state["owner"], token)
    if not owned:
        _api._require_dead_owner(state)
    if view["active"] is None:
        if state["phase"] == "sealed":
            raise RuntimeError("sealed_attempt_owner_state_without_record")
        _api._remove_state(stage)
        print("begin_recovery=not_needed_no_header" if owned else
              "begin_recovery=orphan_without_header_recovered")
        return 0
    _api._state_view(state, view)
    already_sealed = state["phase"] == "sealed"
    if not owned or not already_sealed:
        state, view = _api._recover_orphan_locked(stage, token, state, view)
    elif already_sealed:
        _api._reconcile_heads()
    if state is None or state["phase"] != "sealed":
        raise RuntimeError("begin_recovery_orphan_not_sealed")
    _header, record = _api._state_view(state, view)
    if record is None:
        raise RuntimeError("begin_recovery_orphan_record_missing")
    if not owned:
        owner_pid, owner_start = _api.declared_owner_identity()
        state = dict(state, owner=token, owner_pid=owner_pid,
                     owner_start=owner_start)
        _api._write_state(stage, state)
    print(f"begin_recovery=orphan_adopted stage={stage} attempt={record['attempt']} "
          f"attempt_sha256={record['digest']} original_finish_status={record['status']}")
    return 0


def recover_begin(stage, size_text, expected_sha256, *, _api):
    """Seal only this runner's exact _api.begin; retry sealed/head gaps idempotently."""
    if not re.fullmatch(r"[0-9]+", size_text) or not re.fullmatch(_api.HASH, expected_sha256):
        raise ValueError("invalid_begin_recovery_state")
    token = _api.owner_token()
    size = int(size_text)
    with _api.attempt_lock():
        data = _api.read_regular(_api.raw_path(stage))
        if len(data) < size or sha256(data[:size]).hexdigest() != expected_sha256:
            raise RuntimeError("begin_recovery_prefix_mismatch")
        state = _api._read_state(stage)
        view = _api._attempt_view(stage)
        if _orphan_begin_shape(state, view, size, _api=_api):
            return _recover_begin_orphan(stage, token, state, view, _api=_api)
        if len(data) == size:
            if state is not None:
                _api._require_owner(state, token)
                if (state["prefix_size"] != size or
                        state["prefix_sha256"] != expected_sha256):
                    raise RuntimeError("begin_recovery_owner_prefix_mismatch")
                _api._remove_state(stage)
            print("begin_recovery=not_needed_no_header")
            return 0
        _api._require_owner(state, token)
        if state["prefix_size"] != size or state["prefix_sha256"] != expected_sha256:
            raise RuntimeError("begin_recovery_owner_prefix_mismatch")
        view = _api._attempt_view(stage)
        _api._state_view(state, view)
        # _finish_locked also owns the already-sealed retry path and never appends twice.
        finish_status = _api._finish_locked(stage, token)
        if finish_status == 0:
            raise RuntimeError("begin_recovery_did_not_seal_failure")
        view = _api._attempt_view(stage)
        latest = view["record"]
        if latest is None or latest["status"] == 0:
            raise RuntimeError("begin_recovery_did_not_seal_failure")
        print(f"begin_recovery=sealed_failed stage={stage} attempt={latest['attempt']} "
              f"attempt_sha256={latest['digest']} original_finish_status={latest['status']}")
        return 0
