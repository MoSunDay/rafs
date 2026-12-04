"""Dead-owner reconciliation of sealed raw data with an active checkpoint."""
import os
from pathlib import Path
import subprocess
import sys

import pytest

RAW_NAME = "raw/01-environment.txt"
CHILD = r"""
import os
import sys
import closeout_attempts as attempts
attempts.content_snapshot = lambda: '0' * 64
original = attempts._write_state
def fail_sealed_checkpoint(stage, state):
    if state['phase'] == 'sealed':
        raise OSError('injected sealed checkpoint failure')
    return original(stage, state)
attempts._write_state = fail_sealed_checkpoint
attempts.begin('environment')
status = int(sys.argv[1])
attempts.append_attempt('environment', attempts.execution_bytes(
    'environment',
    b'environment_scope=explicit_non_secret_only\nenvironment_result=PASS\n', status))
os.environ[attempts.BODY_STATUS_ENV] = str(status)
try:
    attempts.finish('environment')
except OSError as error:
    if str(error) == 'injected sealed checkpoint failure':
        print('sealed_checkpoint_failure_reached=true')
        raise SystemExit(73)
    raise
raise SystemExit(74)
"""


def _dead_sealed_attempt(attempt_env, tmp_path, status):
    attempts, run = attempt_env
    environment = dict(os.environ, PYTHONPATH=str(run / "tools"),
                       CLOSEOUT_ATTEMPT_OWNER="c" * 64,
                       PYTHONDONTWRITEBYTECODE="1")
    environment.pop("CLOSEOUT_ATTEMPT_OWNER_PID", None)
    environment.pop("CLOSEOUT_ATTEMPT_OWNER_START", None)
    child = subprocess.Popen((sys.executable, "-c", CHILD, str(status)),
                             env=environment, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, text=True)
    output, error = child.communicate(timeout=15)
    assert child.returncode == 73, output + error
    assert "sealed_checkpoint_failure_reached=true" in output
    raw = run / RAW_NAME
    sealed = raw.read_bytes()
    state = attempts._read_state("environment")
    view = attempts._attempt_view("environment")
    assert state["phase"] == "active"
    assert state["owner"] == "c" * 64
    assert view["record"] is not None and view["record"]["status"] == status
    assert attempts.owner_is_dead(state)
    assert sum(line.startswith(b"attempt_sha256=") for line in sealed.splitlines()) == 1
    return attempts, run, sealed


@pytest.mark.parametrize("status", (0, 19))
def test_recover_reconciles_dead_sealed_active_state_without_duplicate_or_upgrade(
        attempt_env, monkeypatch, tmp_path, status):
    attempts, run, sealed = _dead_sealed_attempt(attempt_env, tmp_path, status)
    monkeypatch.setenv(attempts.OWNER_ENV, "d" * 64)

    assert attempts.recover_orphan("environment") is True

    path = run / RAW_NAME
    assert path.read_bytes() == sealed
    state = attempts._read_state("environment")
    assert state["phase"] == "sealed"
    assert state["status"] == status
    assert state["owner"] == "c" * 64
    assert attempts.recover_orphan("environment") is False
    assert path.read_bytes() == sealed
    assert sum(line.startswith(b"attempt_sha256=") for line in sealed.splitlines()) == 1
    assert b"orphan_owner_not_live" not in sealed


def test_begin_opt_in_reconciles_dead_sealed_active_state_then_begins_once(
        attempt_env, monkeypatch, tmp_path):
    attempts, run, sealed = _dead_sealed_attempt(attempt_env, tmp_path, 0)
    monkeypatch.setenv(attempts.OWNER_ENV, "e" * 64)
    monkeypatch.setenv(attempts.RECOVERY_ENV, "1")

    attempts.begin("environment")

    data = (run / RAW_NAME).read_bytes()
    assert data.startswith(sealed)
    lines = data.splitlines()
    assert sum(line.startswith(b"attempt=") for line in lines) == 2
    assert sum(line.startswith(b"attempt_sha256=") for line in lines) == 1
    assert b"orphan_owner_not_live" not in sealed
    state = attempts._read_state("environment")
    assert state["owner"] == "e" * 64
    assert state["attempt"] == 2 and state["phase"] == "active"
    assert not attempts.validate_heads()
    assert Path(attempts._state_path("environment")).is_file()
