"""Orphan recovery, bounded waits, environment isolation, and directory failures."""
import fcntl
import os
from pathlib import Path
import subprocess
import sys
import time

import pytest

RAW_NAME = "raw/01-environment.txt"
CHILD = r"""
import os
from pathlib import Path
import sys
import time
import closeout_attempts as attempts
attempts.content_snapshot = lambda: '0' * 64
attempts.begin('environment')
if sys.argv[1] == 'live':
    Path(os.environ['OWNER_ENTERED']).write_text('entered', encoding='utf-8')
    while not Path(os.environ['OWNER_RELEASE']).exists():
        time.sleep(0.01)
if sys.argv[1] in ('live', 'receipt'):
    attempts.append_attempt('environment', attempts.execution_bytes(
        'environment',
        b'environment_scope=explicit_non_secret_only\nenvironment_result=PASS\n', 0))
if sys.argv[1] == 'live':
    os.environ[attempts.BODY_STATUS_ENV] = '0'
    raise SystemExit(attempts.finish('environment'))
"""


def _child(attempt_env, mode, owner, monkeypatch, tmp_path):
    _attempts, run = attempt_env
    entered = tmp_path / (mode + "-entered")
    release = tmp_path / (mode + "-release")
    env = dict(os.environ, PYTHONPATH=str(run / "tools"),
               CLOSEOUT_ATTEMPT_OWNER=owner, OWNER_ENTERED=str(entered),
               OWNER_RELEASE=str(release), PYTHONDONTWRITEBYTECODE="1")
    env.pop("CLOSEOUT_ATTEMPT_OWNER_PID", None)
    env.pop("CLOSEOUT_ATTEMPT_OWNER_START", None)
    process = subprocess.Popen((sys.executable, "-c", CHILD, mode), env=env,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    return process, entered, release


def _finish_child(process):
    output, error = process.communicate(timeout=15)
    assert process.returncode == 0, output + error


def test_dead_owner_recovers_without_secret_and_new_owner_begins(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    old, _entered, _release = _child(attempt_env, "receipt", "c" * 64,
                                     monkeypatch, tmp_path)
    _finish_child(old)
    original = (run / RAW_NAME).read_bytes()
    monkeypatch.setenv(attempts.OWNER_ENV, "d" * 64)
    assert attempts.recover_orphan("environment") is True
    recovered = (run / RAW_NAME).read_bytes()
    assert recovered.startswith(original)
    assert b"finish_error=orphan_owner_not_live\n" in recovered
    assert sum(line.startswith(b"attempt_sha256=")
               for line in recovered.splitlines()) == 1
    assert attempts._read_state("environment")["status"] != 0
    attempts.begin("environment")
    assert attempts._read_state("environment")["owner"] == "d" * 64
    assert recovered in (run / RAW_NAME).read_bytes()
    assert (run / RAW_NAME).read_bytes().count(b"attempt=") == 2


def test_live_owner_is_never_recovered_by_concurrent_runner(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    live, entered, release = _child(attempt_env, "live", "e" * 64,
                                    monkeypatch, tmp_path)
    deadline = time.monotonic() + 10
    while not entered.exists():
        if live.poll() is not None:
            _finish_child(live)
        assert time.monotonic() < deadline
        time.sleep(0.01)
    active = (run / RAW_NAME).read_bytes()
    monkeypatch.setenv(attempts.OWNER_ENV, "f" * 64)
    with pytest.raises(RuntimeError, match="owner_mismatch"):
        attempts.recover_orphan("environment")
    assert (run / RAW_NAME).read_bytes() == active
    release.write_text("release", encoding="utf-8")
    _finish_child(live)
    assert attempts._read_state("environment")["status"] == 0


def test_lock_wait_timeout_fails_closed_without_raw_mutation(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    path = attempts._control_dir() / "lock"
    descriptor = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    fcntl.flock(descriptor, fcntl.LOCK_EX)
    monkeypatch.setenv("CLOSEOUT_ATTEMPT_LOCK_TIMEOUT", "0.10")
    waiting, _entered, _release = _child(attempt_env, "begin", "1" * 64,
                                         monkeypatch, tmp_path)
    try:
        started = time.monotonic()
        output, error = waiting.communicate(timeout=5)
        assert time.monotonic() - started < 4
        assert waiting.returncode != 0
        assert "attempt_lock_technical_timeout" in error, output + error
        assert (run / RAW_NAME).read_bytes() == b""
    finally:
        fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)
        if waiting.poll() is None:
            waiting.kill()
            waiting.wait()


def test_body_timeout_seals_real_124_status_and_releases_lock(
        attempt_env, monkeypatch, capsys):
    attempts, run = attempt_env
    script = run / "tools/run_stage.sh"
    script.write_text("#!/bin/bash\nprintf 'body_started=true\\n'\n"
                      "trap '' TERM\nwhile :; do sleep 1; done\n", encoding="utf-8")
    attempts.begin("environment")
    monkeypatch.setenv("CLOSEOUT_RUN_BODY_TIMEOUT", "0.10")
    started = time.monotonic()
    assert attempts.run_body("environment") == 124
    assert time.monotonic() - started < 8
    assert "run_body_technical_timeout=true status=124" in capsys.readouterr().err
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "124")
    assert attempts.finish("environment") == 124
    assert attempts.finish("environment") == 124
    assert b"exit_status=124\n" in (run / RAW_NAME).read_bytes()
    assert attempts._read_state("environment")["status"] == 124


def test_dead_owner_header_and_prefix_tampering_cannot_be_recovered(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    old, _entered, _release = _child(attempt_env, "begin", "2" * 64,
                                     monkeypatch, tmp_path)
    _finish_child(old)
    monkeypatch.setenv(attempts.OWNER_ENV, "3" * 64)
    path = run / RAW_NAME
    original = path.read_bytes()
    path.write_bytes(original.replace(b"stage=environment\n", b"stage=Environment\n"))
    tampered = path.read_bytes()
    state = attempts._state_path("environment").read_bytes()
    with pytest.raises(RuntimeError, match="header_mismatch"):
        attempts.recover_orphan("environment")
    assert path.read_bytes() == tampered
    assert attempts._state_path("environment").read_bytes() == state


def test_nonempty_prefix_tampering_fails_before_orphan_mutation(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    attempts.begin("environment")
    attempts.append_attempt("environment", attempts.execution_bytes(
        "environment", b"environment_scope=explicit_non_secret_only\nenvironment_result=PASS\n", 0))
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "0")
    assert attempts.finish("environment") == 0
    old, _entered, _release = _child(attempt_env, "begin", "4" * 64,
                                     monkeypatch, tmp_path)
    _finish_child(old)
    monkeypatch.delenv(attempts.BODY_STATUS_ENV, raising=False)
    monkeypatch.setenv(attempts.OWNER_ENV, "5" * 64)
    path = run / RAW_NAME
    changed = path.read_bytes().replace(b"formal_body_output_utf8=valid",
                                        b"formal_body_output_utf8=Valid", 1)
    path.write_bytes(changed)
    with pytest.raises(RuntimeError, match="invalid_prior_history|prefix_mismatch"):
        attempts.recover_orphan("environment")
    assert path.read_bytes() == changed


def test_control_raw_and_state_directory_fsync_failures_are_not_hidden(
        attempt_env, monkeypatch):
    attempts, run = attempt_env
    with monkeypatch.context() as injected:
        injected.setattr(attempts, "fsync_ancestors",
                         lambda _path: (_ for _ in ()).throw(OSError("control fsync failure")))
        with pytest.raises(OSError, match="control fsync failure"):
            attempts._control_dir()
    assert (run / RAW_NAME).read_bytes() == b""
    raw = run / "raw"
    target = run / RAW_NAME
    target.unlink()
    def fail_raw(path):
        if Path(path) == raw:
            raise OSError("raw parent fsync failure")
    monkeypatch.setattr(attempts, "fsync_ancestors", fail_raw)
    with pytest.raises(OSError, match="raw parent fsync failure"):
        attempts.prepare("environment")
    assert target.read_bytes() == b""


def test_safe_body_environment_excludes_inherited_control_secrets(
        attempt_env, tmp_path, monkeypatch):
    from closeout_attempt_runtime import execute_body, safe_body_environment
    script = tmp_path / "body.sh"
    script.write_text("#!/bin/bash\nprintf 'run=%s owner=%s git=%s path=%s\\n' "
                      "\"${CLOSEOUT_RUN-unset}\" \"${CLOSEOUT_ATTEMPT_OWNER-unset}\" "
                      "\"${GIT_CONFIG_COUNT-unset}\" \"$PATH\"\n", encoding="utf-8")
    monkeypatch.setenv("CLOSEOUT_RUN", "/wrong/run")
    monkeypatch.setenv("CLOSEOUT_ATTEMPT_OWNER", "a" * 64)
    monkeypatch.setenv("GIT_CONFIG_COUNT", "1")
    status, output, timed_out = execute_body(script, "environment", tmp_path, 5)
    assert (status, timed_out) == (0, False)
    assert output.decode() == (
        "run=unset owner=unset git=unset path=/usr/local/bin:/usr/bin:/bin\n")
    assert set(safe_body_environment()).isdisjoint(
        {"CLOSEOUT_RUN", "CLOSEOUT_ATTEMPT_OWNER", "GIT_CONFIG_COUNT"})


def test_live_foreign_owner_cannot_replace_headerless_checkpoint(
        attempt_env, monkeypatch):
    attempts, run = attempt_env
    def fail_append(_stage, _data):
        raise OSError("injected raw header append failure")
    monkeypatch.setattr(attempts, "append_attempt", fail_append)
    with pytest.raises(OSError, match="injected raw header"):
        attempts.begin("environment")
    state_path = attempts._state_path("environment")
    checkpoint = state_path.read_bytes()
    monkeypatch.setenv(attempts.OWNER_ENV, "6" * 64)
    with pytest.raises(RuntimeError, match="owner_mismatch"):
        attempts.begin("environment")
    with pytest.raises(RuntimeError, match="owner_mismatch"):
        attempts.recover_orphan("environment")
    assert state_path.read_bytes() == checkpoint
    assert (run / RAW_NAME).read_bytes() == b""


def test_state_replace_and_delete_propagate_parent_fsync_failures(
        attempt_env, monkeypatch):
    attempts, run = attempt_env
    attempts.begin("environment")
    path = attempts._state_path("environment")
    state = attempts._read_state("environment")
    original_inode = path.stat().st_ino
    raw = (run / RAW_NAME).read_bytes()
    def fail_control_parent(directory):
        if Path(directory) == path.parent:
            raise OSError("state parent fsync failure")
    monkeypatch.setattr(attempts, "fsync_ancestors", fail_control_parent)
    with pytest.raises(OSError, match="state parent fsync failure"):
        attempts._write_state("environment", state)
    assert path.stat().st_ino != original_inode
    assert attempts._read_state("environment") == state
    with pytest.raises(OSError, match="state parent fsync failure"):
        attempts._remove_state("environment")
    assert not path.exists()
    assert (run / RAW_NAME).read_bytes() == raw


def test_begin_opt_in_seals_dead_attempt_then_continues_with_new_owner(
        attempt_env, monkeypatch, tmp_path):
    attempts, run = attempt_env
    old, _entered, _release = _child(attempt_env, "begin", "7" * 64,
                                     monkeypatch, tmp_path)
    _finish_child(old)
    monkeypatch.setenv(attempts.OWNER_ENV, "8" * 64)
    monkeypatch.setenv(attempts.RECOVERY_ENV, "1")
    attempts.begin("environment")
    lines = (run / RAW_NAME).read_bytes().splitlines()
    assert sum(line.startswith(b"attempt=") for line in lines) == 2
    assert sum(line.startswith(b"attempt_sha256=") for line in lines) == 1
    assert b"finish_error=orphan_owner_not_live" in lines
    state = attempts._read_state("environment")
    assert state["owner"] == "8" * 64 and state["attempt"] == 2
    assert state["phase"] == "active"
