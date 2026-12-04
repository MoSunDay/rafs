#!/usr/bin/env python3
"""Authenticated raw views, orphan recovery, and head reconciliation.

The private _api argument is the compatibility facade, not mutable state.
It preserves existing monkeypatch and import behavior across module boundaries.
"""
from contextlib import nullcontext
from hashlib import sha256
import hmac
import os
import re
import stat


def _attempt_view(stage, *, _api):
    """Return the last header as either active or already sealed, never both."""
    name = _api.STAGE_LOGS[stage]
    data = _api.read_regular(_api.raw_path(stage))
    header_pattern = rb"(?m)^attempt=[1-9][0-9]*\n" + b"".join(
        key.encode("ascii") + rb"=[^\n]*\n" for key in _api.HEADER_KEYS[1:])
    starts = list(re.finditer(header_pattern, data))
    if not starts:
        parsed = _api.parse_data(name, data)
        if parsed["errors"]:
            raise RuntimeError(f"invalid_existing_log={name}:{';'.join(parsed['errors'])}")
        return {"name": name, "data": data, "prior": parsed, "prior_data": data,
                "active": None, "record": None}
    start = starts[-1].start()
    prior_data, active = data[:start], data[start:]
    prior = _api.parse_data(name, prior_data)
    if prior["errors"]:
        raise RuntimeError(f"invalid_prior_history={name}:{';'.join(prior['errors'])}")
    complete = _api.parse_data(name, data)
    added = len(complete["records"]) - len(prior["records"])
    if added:
        if complete["errors"] or added != 1:
            raise RuntimeError(f"invalid_sealed_attempt={name}:{';'.join(complete['errors'])}")
        record = complete["records"][-1]
    else:
        record = None
    return {"name": name, "data": data, "prior": prior, "prior_data": prior_data,
            "active": active, "record": record}


def _state_view(state, view, *, _api):
    if view["active"] is None:
        raise RuntimeError("attempt_owner_state_has_no_raw_header")
    if (len(view["prior_data"]) != state["prefix_size"] or
            sha256(view["prior_data"]).hexdigest() != state["prefix_sha256"]):
        raise RuntimeError("attempt_owner_prefix_mismatch")
    active = view["active"]
    header = active[:state["header_size"]]
    if sha256(header).hexdigest() != state["header_sha256"]:
        raise RuntimeError("attempt_owner_header_mismatch")
    number = int(header.split(b"\n", 1)[0].split(b"=", 1)[1])
    if number != state["attempt"]:
        raise RuntimeError("attempt_owner_attempt_mismatch")
    record = view["record"]
    if state["phase"] == "sealed":
        if (record is None or record["attempt"] != state["attempt"] or
                record["digest"] != state["record_sha256"] or
                record["status"] != state["status"] or
                sha256(view["data"]).hexdigest() != state["raw_sha256"]):
            raise RuntimeError("sealed_attempt_owner_state_mismatch")
    return header, record


def _sealed_state(state, view, record, *, _api):
    if record is None or record["attempt"] != state["attempt"]:
        raise RuntimeError("sealed_attempt_record_missing")
    return dict(state, phase="sealed", record_sha256=record["digest"],
                raw_sha256=sha256(view["data"]).hexdigest(), status=record["status"])


def _reconcile_heads(*, _api):
    if not _api.validate_heads():
        return
    try:
        _api.update_heads()
    except (OSError, RuntimeError, ValueError) as exc:
        print(f"execution_heads_reconcile_failed={exc}")
        raise
    remaining = _api.validate_heads()
    if remaining:
        raise RuntimeError("execution_heads_reconcile_invalid=" + ";".join(remaining))
    print("execution_heads_reconciled=true")


def _reconcile_for_begin(*, _api):
    if _api.heads_exist():
        _api._reconcile_heads()
        return
    sealed_history = False
    for name in _api.STAGE_LOGS.values():
        path = _api.RUN / name
        if os.path.lexists(path):
            parsed = _api.parse_log(name)
            if parsed["errors"]:
                raise RuntimeError(f"invalid_existing_log={name}:{';'.join(parsed['errors'])}")
            sealed_history = sealed_history or bool(parsed["records"])
    if sealed_history:
        _api._reconcile_heads()


def _header_absent(state, view, *, _api):
    data = view["data"]
    return (len(data) == state["prefix_size"] and
            sha256(data).hexdigest() == state["prefix_sha256"] and
            (view["record"] is None or view["record"]["attempt"] != state["attempt"]))


def _require_dead_owner(state, *, _api):
    """The acquired flock excludes active critical sections; proc identity excludes reuse."""
    if not _api.owner_is_dead(state):
        raise RuntimeError("attempt_owner_mismatch_refusing_attempt_mutation")


def _recover_orphan_locked(stage, token, state, view, *, _api):
    """Authenticate, seal, and checkpoint an orphan without knowing its owner secret."""
    if state is None or state["phase"] == "sealed" or hmac.compare_digest(state["owner"], token):
        return state, view
    if _api._header_absent(state, view):
        _api._require_dead_owner(state)
        _api._remove_state(stage)
        print("attempt_orphan_without_header_recovered=true")
        return None, _api._attempt_view(stage)
    if view["active"] is None:
        raise RuntimeError("attempt_owner_state_without_header_mismatch")
    # Authenticate the original prefix and exact raw header before any mutation.
    _api._state_view(state, view)
    _api._require_dead_owner(state)
    _header, record = _api._state_view(state, view)
    newly_sealed = record is None
    if newly_sealed:
        _api._seal_active(stage, view, orphan=True)
        view = _api._attempt_view(stage)
        record = view["record"]
        if record is None or record["status"] == 0:
            raise RuntimeError("orphan_recovery_did_not_seal_failure")
    sealed = _api._sealed_state(state, view, record)
    if sealed != state:
        _api._write_state(stage, sealed)
    _api._reconcile_heads()
    print(f"attempt_orphan_sealed_failed={stage}:{record['attempt']}"
          if newly_sealed else f"attempt_orphan_checkpoint_recovered={stage}:{record['attempt']}")
    return sealed, view


def recover_orphan(stage, *, _api):
    """Explicit orphan-only entry point; live/legacy owner mismatches remain forbidden."""
    token = _api.owner_token()
    with _api.attempt_lock():
        _api.prepare(stage)
        state = _api._read_state(stage)
        if state is None:
            return False
        view = _api._attempt_view(stage)
        recovered, _view = _api._recover_orphan_locked(stage, token, state, view)
        return recovered is not state


def checkpoint_errors(locked=True, *, _api):
    """Read-only verification under the same lock used by begin and finish."""
    errors = []
    try:
        with _api.attempt_lock() if locked else nullcontext():
            control = _api._control_dir()
            allowed = {"lock"} | {stage + ".json" for stage in _api.STAGE_LOGS}
            with os.scandir(control) as entries:
                for entry in entries:
                    if entry.name not in allowed:
                        errors.append(f"attempt_control_unexpected={entry.name}")
                    elif not stat.S_ISREG(entry.stat(follow_symlinks=False).st_mode):
                        errors.append(f"attempt_control_non_regular={entry.name}")
            for stage, name in _api.STAGE_LOGS.items():
                try:
                    state = _api._read_state(stage)
                    if state is None or state["phase"] != "sealed":
                        errors.append(f"attempt_checkpoint_not_sealed={stage}")
                        continue
                    view = _api._attempt_view(stage)
                    _header, record = _api._state_view(state, view)
                    if record is None or record["status"] != 0:
                        errors.append(f"attempt_checkpoint_not_successful={stage}")
                    execution = None if record is None else record["execution"]
                    if execution is None or not execution["valid"] or execution["status"] != 0:
                        errors.append(f"attempt_checkpoint_body_not_zero={stage}")
                except (OSError, RuntimeError, ValueError) as exc:
                    errors.append(f"attempt_checkpoint_invalid={stage}:{exc}")
            errors.extend(_api.validate_heads())
    except (OSError, RuntimeError, ValueError) as exc:
        errors.append(f"attempt_checkpoint_lock_failed={exc}")
    return sorted(set(errors))
