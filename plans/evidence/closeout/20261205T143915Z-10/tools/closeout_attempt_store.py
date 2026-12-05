#!/usr/bin/env python3
"""Raw files, durable owner checkpoints, and serialized attempt locking.

The private _api argument is the compatibility facade, not mutable state.
It preserves existing monkeypatch and import behavior across module boundaries.
"""
from contextlib import contextmanager
from hashlib import sha256
import hmac
import json
import os
from pathlib import Path
import re
import stat

from closeout_execution_snapshot import attach_secondary_failure


def _close_preserving(descriptor, primary, operation):
    try:
        os.close(descriptor)
    except BaseException as secondary:
        attach_secondary_failure(primary, secondary, operation)


def _is_hash(value, *, _api):
    return isinstance(value, str) and re.fullmatch(_api.HASH, value) is not None


def raw_path(stage, *, _api):
    if stage not in _api.STAGE_LOGS:
        raise ValueError("unknown stage")
    return _api.RUN / _api.STAGE_LOGS[stage]


def owner_token(*, _api):
    """The runner, not a later unrelated CLI caller, must prove ownership."""
    token = os.environ.get(_api.OWNER_ENV, "")
    if not re.fullmatch(_api.HASH, token):
        raise RuntimeError(
            f"attempt_owner_required=set_{_api.OWNER_ENV}_to_the_begin_runner_token")
    return token


def prepare(stage, *, _api):
    """Create only real directories/files; never follow a raw-log symlink."""
    _api.require_real_directory(_api.RUN)
    raw = _api.RUN / "raw"
    if not os.path.lexists(raw):
        os.mkdir(raw, 0o755)
        _api.fsync_ancestors(raw)
    _api.require_real_directory(raw)
    path = _api.raw_path(stage)
    if os.path.lexists(path):
        if not stat.S_ISREG(path.lstat().st_mode):
            raise RuntimeError(f"raw_log_not_regular={path}")
        return
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_NONBLOCK
    descriptor = os.open(path, flags, 0o600)
    try:
        os.fsync(descriptor)
    except BaseException as primary:
        _close_preserving(descriptor, primary, "raw_log_creation_close")
        raise
    else:
        os.close(descriptor)
    _api.fsync_ancestors(raw)


def open_append(path, *, _api):
    """Reject FIFOs and symlink/rename races without a blocking open window."""
    before = path.lstat()
    if not stat.S_ISREG(before.st_mode):
        raise RuntimeError(f"raw_log_not_regular={path}")
    flags = os.O_WRONLY | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK
    descriptor = os.open(path, flags)
    try:
        opened = os.fstat(descriptor)
        if (not stat.S_ISREG(opened.st_mode) or
                (opened.st_dev, opened.st_ino) != (before.st_dev, before.st_ino)):
            raise RuntimeError(f"raw_log_changed_or_not_regular={path}")
        return descriptor
    except BaseException as primary:
        _close_preserving(descriptor, primary, "raw_log_open_close")
        raise


def _real_directory(path, create=False, *, _api):
    if not os.path.lexists(path):
        if not create:
            raise RuntimeError(f"missing_attempt_control_directory={path}")
        try:
            os.mkdir(path, 0o700)
        except FileExistsError:
            pass
        else:
            _api.fsync_ancestors(path)
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise RuntimeError(f"attempt_control_not_real_directory={path}")


def _control_dir(*, _api):
    _api._real_directory(_api.ROOT / ".git")
    base = _api.ROOT / ".git" / "closeout-attempts"
    _api._real_directory(base, True)
    run_key = sha256(str(_api.RUN).encode("utf-8")).hexdigest()
    control = base / run_key
    _api._real_directory(control, True)
    return control


def _state_path(stage, *, _api):
    if stage not in _api.STAGE_LOGS:
        raise ValueError("unknown stage")
    return _api._control_dir() / f"{stage}.json"


@contextmanager
def attempt_lock(*, _api):
    """One bounded, fail-closed inter-process lock for every attempt mutation."""
    timeout = _api.technical_timeout(_api.LOCK_TIMEOUT_ENV, _api.DEFAULT_LOCK_TIMEOUT)
    path = _api._control_dir() / "lock"
    flags = (os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK |
             getattr(os, "O_CLOEXEC", 0))
    descriptor = os.open(path, flags, 0o600)
    try:
        opened = os.fstat(descriptor)
        if not stat.S_ISREG(opened.st_mode) or opened.st_nlink != 1:
            raise RuntimeError("attempt_lock_not_regular_or_has_extra_links")
        # O_CREAT also needs a durable parent entry, including creator races.
        os.fsync(descriptor)
        _api.fsync_ancestors(path.parent)
        _api.flock_exclusive(descriptor, timeout)
        current = path.lstat()
        if (not stat.S_ISREG(current.st_mode) or
                (current.st_dev, current.st_ino) != (opened.st_dev, opened.st_ino)):
            raise RuntimeError("attempt_lock_replaced_while_waiting")
        yield
    except BaseException as primary:
        _close_preserving(descriptor, primary, "attempt_lock_close")
        raise
    else:
        os.close(descriptor)


def _unique_pairs(pairs, *, _api):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate_attempt_state_key={key}")
        result[key] = value
    return result


def _read_state(stage, *, _api):
    path = _api._state_path(stage)
    if not os.path.lexists(path):
        return None
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError("attempt_owner_state_not_regular")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            data = stream.read()
    except BaseException as primary:
        _close_preserving(descriptor, primary, "attempt_state_close")
        raise
    else:
        os.close(descriptor)
    state = json.loads(data.decode("ascii"), object_pairs_hook=_api._unique_pairs)
    if not isinstance(state, dict):
        raise RuntimeError("attempt_owner_state_keys_invalid")
    state_format = state.get("format")
    expected_keys = (_api.LEGACY_STATE_KEYS if state_format == _api.LEGACY_STATE_FORMAT
                     else _api.STATE_KEYS if state_format == _api.STATE_FORMAT else None)
    if expected_keys is None or set(state) != expected_keys:
        raise RuntimeError("attempt_owner_state_keys_invalid")
    if (state["stage"] != stage or state["phase"] not in ("active", "sealed") or
            not _api._is_hash(state["owner"])):
        raise RuntimeError("attempt_owner_state_metadata_invalid")
    if state_format == _api.STATE_FORMAT and (
            type(state["owner_pid"]) is not int or state["owner_pid"] < 1 or
            type(state["owner_start"]) is not int or state["owner_start"] < 0):
        raise RuntimeError("attempt_owner_liveness_fields_invalid")
    for key in ("prefix_sha256", "header_sha256"):
        if not _api._is_hash(state[key]):
            raise RuntimeError(f"attempt_owner_state_{key}_invalid")
    if (type(state["attempt"]) is not int or state["attempt"] < 1 or
            type(state["prefix_size"]) is not int or state["prefix_size"] < 0 or
            type(state["header_size"]) is not int or state["header_size"] < 1):
        raise RuntimeError("attempt_owner_state_numbers_invalid")
    try:
        header = bytes.fromhex(state["header_hex"])
    except (ValueError, TypeError) as exc:
        raise RuntimeError("attempt_owner_state_header_invalid") from exc
    if len(header) != state["header_size"] or sha256(header).hexdigest() != state["header_sha256"]:
        raise RuntimeError("attempt_owner_state_header_mismatch")
    sealed = state["phase"] == "sealed"
    if sealed:
        if (not _api._is_hash(state["record_sha256"]) or
                not _api._is_hash(state["raw_sha256"]) or
                type(state["status"]) is not int or not 0 <= state["status"] <= 255):
            raise RuntimeError("attempt_owner_state_sealed_fields_invalid")
    elif any(state[key] is not None for key in ("record_sha256", "raw_sha256", "status")):
        raise RuntimeError("attempt_owner_state_active_fields_invalid")
    return state


def _write_state(stage, state, *, _api):
    from closeout_transaction import atomic_replace
    path = _api._state_path(stage)
    data = (json.dumps(state, sort_keys=True, indent=2, ensure_ascii=True,
                       allow_nan=False) + "\n").encode("ascii")
    if os.path.lexists(path) and not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError("attempt_owner_state_write_target_not_regular")
    mode = stat.S_IMODE(path.lstat().st_mode) if os.path.lexists(path) else 0o600
    atomic_replace(_api.ROOT, path, data, mode, sync_target=False)
    _api.fsync_ancestors(path.parent)


def _remove_state(stage, *, _api):
    path = _api._state_path(stage)
    if os.path.lexists(path):
        if not stat.S_ISREG(path.lstat().st_mode):
            raise RuntimeError("attempt_owner_state_remove_target_not_regular")
        path.unlink()
        _api.fsync_ancestors(path.parent)


def _require_owner(state, token, *, _api):
    if state is None:
        raise RuntimeError("attempt_owner_state_missing")
    if not hmac.compare_digest(state["owner"], token):
        raise RuntimeError("attempt_owner_mismatch_refusing_attempt_mutation")


def append_attempt(stage, data, *, _api):
    descriptor = _api.open_append(_api.raw_path(stage))
    try:
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
    except BaseException as primary:
        _close_preserving(descriptor, primary, "raw_log_append_close")
        raise
    else:
        os.close(descriptor)


def _fresh_state(stage, token, fields, prefix, header, *, _api):
    owner_pid, owner_start = _api.declared_owner_identity()
    return {"format": _api.STATE_FORMAT, "stage": stage, "owner": token,
            "owner_pid": owner_pid, "owner_start": owner_start,
            "attempt": int(fields["attempt"]), "prefix_size": len(prefix),
            "prefix_sha256": sha256(prefix).hexdigest(), "header_size": len(header),
            "header_sha256": sha256(header).hexdigest(), "header_hex": header.hex(),
            "phase": "active", "record_sha256": None, "raw_sha256": None, "status": None}
