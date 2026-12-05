"""Concurrency, ownership, crash-window, reconciliation, and FIFO controls."""
from hashlib import sha256
import errno
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
from unittest import mock

import pytest

RAW_NAME = "raw/01-environment.txt"


def _prefix(run):
    path = run / RAW_NAME
    data = path.read_bytes()
    return len(data), sha256(data).hexdigest(), data


def _receipt(attempts, status=0):
    attempts.append_attempt("environment", attempts.execution_bytes(
        "environment", b"environment_scope=explicit_non_secret_only\nenvironment_result=PASS\n",
        status))


def _fail_next_head_update(monkeypatch, attempts):
    original = attempts.update_heads
    calls = {"count": 0}

    def injected():
        calls["count"] += 1
        if calls["count"] == 1:
            raise OSError("injected execution-heads replacement failure")
        return original()

    monkeypatch.setattr(attempts, "update_heads", injected)
    return calls


def test_finish_reconciles_sealed_head_gap_without_duplicate(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts)
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "0")
    _fail_next_head_update(monkeypatch, attempts)
    with pytest.raises(OSError, match="injected"):
        attempts.finish("environment")
    _sealed_size, _sealed_hash, sealed = _prefix(run)
    state = attempts._read_state("environment")
    assert state["phase"] == "sealed"
    assert state["status"] == 0
    assert attempts.validate_heads()
    assert attempts.finish("environment") == 0
    assert attempts.finish("environment") == 0
    assert (run / RAW_NAME).read_bytes() == sealed
    assert not attempts.validate_heads()


def test_crash_between_footer_and_owner_checkpoint_recovers(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts)
    original = attempts._write_state

    def injected(stage, state):
        if state["phase"] == "sealed":
            raise OSError("injected post-footer state checkpoint failure")
        return original(stage, state)

    monkeypatch.setattr(attempts, "_write_state", injected)
    with pytest.raises(OSError, match="post-footer"):
        attempts.finish("environment")
    sealed = (run / RAW_NAME).read_bytes()
    assert attempts._read_state("environment")["phase"] == "active"
    monkeypatch.setattr(attempts, "_write_state", original)
    assert attempts.finish("environment") == 0
    assert (run / RAW_NAME).read_bytes() == sealed
    assert attempts._read_state("environment")["phase"] == "sealed"
    assert not attempts.validate_heads()


def test_begin_reconciles_sealed_raw_with_active_checkpoint(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts)
    original = attempts._write_state

    def injected(stage, state):
        if state["phase"] == "sealed":
            raise OSError("injected post-footer state checkpoint failure")
        return original(stage, state)

    monkeypatch.setattr(attempts, "_write_state", injected)
    with pytest.raises(OSError, match="post-footer"):
        attempts.finish("environment")
    sealed = (run / RAW_NAME).read_bytes()
    monkeypatch.setattr(attempts, "_write_state", original)
    monkeypatch.setenv(attempts.OWNER_ENV, "b" * 64)
    attempts.begin("environment")
    data = (run / RAW_NAME).read_bytes()
    assert data.startswith(sealed)
    assert data.count(b"attempt=") == 2
    assert sum(line.startswith(b"attempt_sha256=") for line in data.splitlines()) == 1
    assert not attempts.validate_heads()


def test_begin_repairs_sealed_head_gap_then_appends_once(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts)
    assert attempts.finish("environment") == 0
    head_path = run / "execution-heads.json"
    head_path.unlink()
    monkeypatch.setenv(attempts.OWNER_ENV, "b" * 64)
    attempts.begin("environment")
    data = (run / RAW_NAME).read_bytes()
    assert data.count(b"attempt=") == 2
    assert sum(line.startswith(b"attempt_sha256=") for line in data.splitlines()) == 1
    assert not attempts.validate_heads()


def test_recover_begin_is_owned_and_idempotent_after_head_failure(
        attempt_env, monkeypatch):
    attempts, run = attempt_env
    size, digest, empty = _prefix(run)
    attempts.begin("environment")
    active = (run / RAW_NAME).read_bytes()
    monkeypatch.setenv(attempts.OWNER_ENV, "b" * 64)
    with pytest.raises(RuntimeError, match="owner_mismatch"):
        attempts.recover_begin("environment", str(size), digest)
    assert (run / RAW_NAME).read_bytes() == active
    monkeypatch.setenv(attempts.OWNER_ENV, "a" * 64)
    _fail_next_head_update(monkeypatch, attempts)
    with pytest.raises(OSError, match="injected"):
        attempts.recover_begin("environment", str(size), digest)
    sealed = (run / RAW_NAME).read_bytes()
    assert b"exit_status=2\n" in sealed
    assert attempts._read_state("environment")["phase"] == "sealed"
    assert attempts.recover_begin("environment", str(size), digest) == 0
    assert attempts.recover_begin("environment", str(size), digest) == 0
    assert (run / RAW_NAME).read_bytes() == sealed
    assert sealed[:size] == empty
    assert not attempts.validate_heads()


@pytest.mark.parametrize("seal_before_failure", (False, True))
def test_orphan_begin_failure_recovers_and_transfers_ownership(
        attempt_env, monkeypatch, seal_before_failure):
    attempts, run = attempt_env
    attempts.begin("environment")
    size, digest, active = _prefix(run)
    original_recovery = attempts._recover_orphan_locked
    monkeypatch.setattr(attempts, "owner_is_dead", lambda _state: True)
    monkeypatch.setenv(attempts.OWNER_ENV, "b" * 64)
    monkeypatch.setenv(attempts.RECOVERY_ENV, "1")
    if seal_before_failure:
        monkeypatch.setattr(attempts, "begin_fields",
                            lambda *_args: (_ for _ in ()).throw(
                                OSError("injected begin failure after orphan seal")))
    else:
        calls = {"count": 0}

        def fail_begin_recovery_once(*args):
            calls["count"] += 1
            if calls["count"] == 1:
                raise OSError("injected begin failure before orphan seal")
            return original_recovery(*args)

        monkeypatch.setattr(attempts, "_recover_orphan_locked", fail_begin_recovery_once)
    with pytest.raises(OSError, match="injected begin failure"):
        attempts.begin("environment")
    monkeypatch.delenv(attempts.RECOVERY_ENV)
    assert attempts.recover_begin("environment", str(size), digest) == 0
    sealed = (run / RAW_NAME).read_bytes()
    state = attempts._read_state("environment")
    assert sealed.startswith(active)
    assert b"orphan_owner_not_live\n" in sealed
    assert b"exit_status=2\n" in sealed
    assert state["owner"] == "b" * 64
    assert state["phase"] == "sealed"
    assert attempts.recover_begin("environment", str(size), digest) == 0
    assert (run / RAW_NAME).read_bytes() == sealed
    assert not attempts.validate_heads()


def test_run_body_failure_status_cannot_seal_success(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts, status=0)
    active = (run / RAW_NAME).read_bytes()
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "23")
    with pytest.raises(RuntimeError, match="run_body_status_receipt_mismatch"):
        attempts.finish("environment")
    assert (run / RAW_NAME).read_bytes() == active
    assert not any(line.startswith(b"exit_status=") for line in active.splitlines())


def test_nonzero_receipt_is_sealed_as_failure(attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts, status=19)
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "19")
    assert attempts.finish("environment") == 19
    data = (run / RAW_NAME).read_bytes()
    assert b"formal_body_exit_status=19\n" in data
    assert b"\nexit_status=19\n" in data
    assert b"\nexit_status=0\n" not in data


def test_partial_footer_is_preserved_without_a_second_append(attempt_env):
    attempts, run = attempt_env
    attempts.begin("environment")
    attempts.append_attempt("environment", b"finished_at_utc=")
    partial = (run / RAW_NAME).read_bytes()
    with pytest.raises(RuntimeError, match="partial_or_unknown_footer"):
        attempts.finish("environment")
    assert (run / RAW_NAME).read_bytes() == partial


def test_fifo_lock_file_fails_closed(attempt_env):
    attempts, _run = attempt_env
    lock = attempts._control_dir() / "lock"
    os.mkfifo(lock)
    with pytest.raises(RuntimeError, match="lock_not_regular"):
        attempts.begin("environment")


def _child_entry(installed, operation, owner):
    code = """
import sys
import closeout_attempts as attempts
attempts.content_snapshot = lambda: '0' * 64
try:
    if sys.argv[1] == 'begin':
        attempts.begin('environment')
    else:
        attempts.finish('environment')
except (OSError, RuntimeError, ValueError) as exc:
    print(type(exc).__name__ + ':' + str(exc), file=sys.stderr)
    raise SystemExit(2)
"""
    env = dict(os.environ, PYTHONPATH=str(installed), CLOSEOUT_ATTEMPT_OWNER=owner,
               PYTHONDONTWRITEBYTECODE="1")
    return subprocess.Popen((sys.executable, "-c", code, operation), env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def test_cross_process_begin_and_finish_owner_exclusion(attempt_env):
    attempts, run = attempt_env
    children = [_child_entry(run / "tools", "begin", token)
                for token in ("c" * 64, "d" * 64)]
    results = [child.communicate(timeout=15) + (child.wait(),) for child in children]
    assert sorted(result[2] for result in results) == [0, 2]
    path = run / RAW_NAME
    active = path.read_bytes()
    assert active.count(b"attempt=") == 1
    state = attempts._read_state("environment")
    winner = state["owner"]
    loser = "c" * 64 if winner != "c" * 64 else "d" * 64
    denied = _child_entry(run / "tools", "finish", loser)
    denied.communicate(timeout=15)
    assert denied.returncode == 2
    assert path.read_bytes() == active


def test_finish_lock_serializes_a_concurrent_begin(attempt_env, tmp_path):
    attempts, run = attempt_env
    attempts.begin("environment")
    _receipt(attempts)
    entered = tmp_path / "head-update-entered"
    release = tmp_path / "head-update-release"
    code = """
import os
from pathlib import Path
import sys
import time
import closeout_attempts as attempts
attempts.content_snapshot = lambda: '0' * 64
original = attempts.update_heads
def injected():
    Path(os.environ['HEAD_ENTERED']).write_text('entered')
    while not Path(os.environ['HEAD_RELEASE']).exists():
        time.sleep(0.01)
    return original()
attempts.update_heads = injected
try:
    raise SystemExit(attempts.finish('environment'))
except (OSError, RuntimeError, ValueError) as exc:
    print(str(exc), file=sys.stderr)
    raise SystemExit(2)
"""
    env = dict(os.environ, PYTHONPATH=str(run / "tools"),
               CLOSEOUT_ATTEMPT_OWNER="a" * 64, HEAD_ENTERED=str(entered),
               HEAD_RELEASE=str(release), PYTHONDONTWRITEBYTECODE="1")
    finishing = subprocess.Popen((sys.executable, "-c", code), env=env,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    deadline = time.monotonic() + 10
    while not entered.exists():
        if finishing.poll() is not None:
            out, err = finishing.communicate()
            raise AssertionError(f"finish exited early: {finishing.returncode} {out} {err}")
        if time.monotonic() > deadline:
            finishing.kill()
            raise AssertionError("finish did not reach injected head update")
        time.sleep(0.01)
    blocked = _child_entry(run / "tools", "begin", "e" * 64)
    time.sleep(0.15)
    assert blocked.poll() is None, "begin crossed the finish critical section"
    release.write_text("release")
    finish_out, finish_err = finishing.communicate(timeout=15)
    begin_out, begin_err = blocked.communicate(timeout=15)
    assert finishing.returncode == 0, finish_out + finish_err
    assert blocked.returncode == 0, begin_out + begin_err
    data = (run / RAW_NAME).read_bytes()
    assert data.count(b"attempt=") == 2
    assert sum(line.startswith(b"attempt_sha256=") for line in data.splitlines()) == 1


def test_fifo_and_symlink_open_races_fail_without_blocking(attempt_env, monkeypatch):
    attempts, run = attempt_env
    target = run / RAW_NAME
    regular = run / "regular"
    regular.write_bytes(b"")
    fifo = run / "fifo"
    os.mkfifo(fifo)
    with pytest.raises(RuntimeError, match="not_regular"):
        attempts.open_append(fifo)

    def expired(_signum, _frame):
        raise TimeoutError("FIFO open blocked")

    previous = signal.signal(signal.SIGALRM, expired)
    signal.setitimer(signal.ITIMER_REAL, 2)
    try:
        with mock.patch.object(Path, "lstat", return_value=regular.stat()):
            with pytest.raises(OSError) as caught:
                attempts.open_append(fifo)
        assert caught.value.errno == errno.ENXIO
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    symlink = run / "linked"
    symlink.symlink_to(regular)
    with mock.patch.object(Path, "lstat", return_value=regular.stat()):
        with pytest.raises(OSError) as caught:
            attempts.open_append(symlink)
    assert caught.value.errno == errno.ELOOP
    assert target.read_bytes() == b""
