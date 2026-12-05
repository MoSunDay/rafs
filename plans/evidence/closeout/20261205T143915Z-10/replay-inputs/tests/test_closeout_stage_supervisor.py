"""Staged-receipt capture, descendant cleanup, and fail-closed fault controls."""
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import time

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_receipt as receipts
import closeout_stage_supervisor as supervisor
from closeout_runlib import public_environment

from test_closeout_execution_environment import git, stage_repo


ESCAPED = r'''
import os, signal, sys, time
ready, marker, ignore = sys.argv[1:]
if os.fork() > 0:
    os._exit(0)
os.setsid()
if os.fork() > 0:
    os._exit(0)
if ignore == "yes":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(ready, "w") as stream:
    stream.write(str(os.getpid()))
time.sleep(2.0)
with open(marker, "w") as stream:
    stream.write("survived")
time.sleep(30)
'''


def run(command, tmp_path, timeout=5, environment=None, pass_fds=()):
    return supervisor.run_stage_supervised(
        command, tmp_path, timeout, environment or public_environment(), pass_fds)


def _outer_state(pid=123):
    state = supervisor.common.pidfd_wait.initial_outer_state()
    state.update({"numeric_pid": pid, "pidfd": 99,
                  "pidfd_prebound": True, "raw_pid_wait_allowed": True})
    return state


def identity(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), fields[0].decode("ascii")


def cleanup_pid(pid):
    if not pid:
        return
    original = identity(pid)
    if original is None:
        return
    try:
        descriptor = os.pidfd_open(pid)
        signal.pidfd_send_signal(descriptor, signal.SIGKILL)
        os.close(descriptor)
    except (ProcessLookupError, OSError):
        pass
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline and identity(pid) == original:
        time.sleep(0.01)


def escaped_command(ready, marker, ignore="no"):
    source = ESCAPED + "\n"
    return (sys.executable, "-c", source, str(ready), str(marker), ignore)


def test_double_fork_setsid_is_reaped_after_leader_returns(tmp_path):
    ready, marker = tmp_path / "ready", tmp_path / "survived"
    pid = 0
    try:
        completed = run(escaped_command(ready, marker), tmp_path)
        pid = int(ready.read_text())
        assert completed.returncode == 0
        assert identity(pid) is None
        time.sleep(0.4)
        assert not marker.exists()
    finally:
        cleanup_pid(pid)


def test_timeout_kills_escaped_term_ignorer_before_returning_124(tmp_path):
    ready, marker = tmp_path / "ready", tmp_path / "survived"
    child = escaped_command(ready, marker, "yes")
    quoted = shlex.join(child)
    command = ("/bin/bash", "-c", f"{quoted} & while [ ! -s {shlex.quote(str(ready))} ]; "
               "do sleep 0.01; done; sleep 30")
    pid = 0
    try:
        started = time.monotonic()
        completed = run(command, tmp_path, timeout=0.15)
        elapsed = time.monotonic() - started
        pid = int(ready.read_text())
        assert completed.returncode == 124
        assert 0.9 <= elapsed < 7
        assert identity(pid) is None
        assert not marker.exists()
    finally:
        cleanup_pid(pid)


def test_large_stdout_and_stderr_are_drained_concurrently(tmp_path):
    source = ("import sys,threading\n"
              "def emit(stream, byte):\n"
              " for _ in range(256): stream.write(byte * 8192)\n"
              " stream.flush()\n"
              "a=threading.Thread(target=emit,args=(sys.stdout.buffer,b'o'))\n"
              "b=threading.Thread(target=emit,args=(sys.stderr.buffer,b'e'))\n"
              "a.start();b.start();a.join();b.join()\n")
    completed = run((sys.executable, "-c", source), tmp_path, timeout=10)
    assert completed.returncode == 0
    assert completed.stdout == b"o" * (2 * 1024 * 1024)
    assert completed.stderr == b"e" * 2 * 1024 * 1024


def test_closed_capture_pipes_do_not_hide_a_live_graceful_descendant(tmp_path):
    ready = tmp_path / "ready"
    source = r'''
import os, signal, sys, time
ready = sys.argv[1]
def terminate(_number, _frame):
    time.sleep(0.25)
    with open(ready + ".finished", "w") as stream:
        stream.write("graceful TERM completed")
    os._exit(0)
signal.signal(signal.SIGTERM, terminate)
os.close(1); os.close(2)
with open(ready, "w") as stream:
    stream.write(str(os.getpid()))
while True:
    time.sleep(1)
'''
    command = ("/bin/bash", "-c",
               f"{shlex.join((sys.executable, '-c', source, str(ready)))} & "
               f"while [ ! -s {shlex.quote(str(ready))} ]; do sleep 0.01; done")
    pid = 0
    try:
        started = time.monotonic()
        completed = run(command, tmp_path)
        elapsed = time.monotonic() - started
        pid = int(ready.read_text())
        assert completed.returncode == 0
        assert elapsed >= 0.20
        assert Path(str(ready) + ".finished").exists()
        assert identity(pid) is None
    finally:
        cleanup_pid(pid)


def test_snapshot_style_pass_fds_reach_the_stage_without_parent_ownership_change(tmp_path):
    read_fd, write_fd = os.pipe()
    try:
        os.write(write_fd, b"sealed-input")
        os.close(write_fd)
        write_fd = -1
        source = "import os,sys;sys.stdout.buffer.write(os.read(int(sys.argv[1]),100))"
        completed = run((sys.executable, "-c", source, str(read_fd)), tmp_path,
                        pass_fds=(read_fd,))
        assert completed.stdout == b"sealed-input"
        assert os.fstat(read_fd).st_mode
    finally:
        if write_fd >= 0:
            os.close(write_fd)
        os.close(read_fd)


@pytest.mark.parametrize("fault, match", (
    ("interrupt", "interrupted"),
    ("result-corrupt", "result_invalid"),
    ("result-fd", "helper_failed"),
))
def test_helper_faults_are_never_successful(tmp_path, fault, match):
    environment = public_environment()
    environment[supervisor.FAULT_ENV] = fault
    with pytest.raises(RuntimeError, match=match):
        run(("/bin/bash", "-c", "printf attempted"), tmp_path, environment=environment)


def test_parent_interrupt_cleans_outer_and_internal_fds(tmp_path, monkeypatch):
    real_collect = supervisor._collect
    real_fork = supervisor.os.fork
    launched = []
    interrupted_once = [False]

    def recording_fork():
        pid = real_fork()
        if pid:
            launched.append(pid)
        return pid

    def interrupted(*args, **kwargs):
        if not interrupted_once[0]:
            interrupted_once[0] = True
            raise KeyboardInterrupt()
        return real_collect(*args, **kwargs)

    before = set(os.listdir("/proc/self/fd"))
    monkeypatch.setattr(supervisor.os, "fork", recording_fork)
    monkeypatch.setattr(supervisor, "_collect", interrupted)
    with pytest.raises(KeyboardInterrupt):
        run(("/bin/bash", "-c", "sleep 30"), tmp_path)
    with pytest.raises(ChildProcessError):
        os.waitpid(launched[0], os.WNOHANG)
    assert set(os.listdir("/proc/self/fd")) == before


def test_spawn_fd_failure_closes_internal_pipes(tmp_path, monkeypatch):
    before = set(os.listdir("/proc/self/fd"))

    def fail_spawn(*_args, **_kwargs):
        raise OSError("injected helper spawn failure")

    monkeypatch.setattr(supervisor.common.subprocess, "Popen", fail_spawn)
    with pytest.raises(RuntimeError, match="stage_supervisor_helper_failed"):
        run(("/bin/true",), tmp_path)
    assert set(os.listdir("/proc/self/fd")) == before


@pytest.mark.parametrize("failure", [KeyboardInterrupt(), SystemExit(9)])
def test_abort_helper_retries_secondary_exits_then_fails_closed(monkeypatch, failure):
    read_fd, write_fd = os.pipe()
    calls = iter((failure, failure, (b"", b"", b"", 0)))

    def interrupted_collect(*_args, **_kwargs):
        value = next(calls)
        if isinstance(value, BaseException):
            raise value
        return value

    monkeypatch.setattr(supervisor, "_collect", interrupted_collect)
    with pytest.raises(RuntimeError, match="helper_cleanup_failed") as raised:
        supervisor._abort_helper(_outer_state(123), write_fd, read_fd, read_fd, read_fd)
    assert raised.value.__cause__ is failure
    assert next(calls, None) is None
    os.close(read_fd)


def test_abort_helper_propagates_wait_collection_failures(monkeypatch):
    read_fd, write_fd = os.pipe()
    failure = OSError("injected outer wait failure")
    reaped = []

    def failed_wait(*_args, **_kwargs):
        raise failure

    monkeypatch.setattr(supervisor, "_collect", failed_wait)
    monkeypatch.setattr(supervisor.common, "_reap_outer",
                        lambda state: reaped.append(state["numeric_pid"]) or 0)
    with pytest.raises(RuntimeError, match="helper_cleanup_failed") as raised:
        supervisor._abort_helper(_outer_state(123), write_fd, read_fd, read_fd, read_fd)
    assert raised.value.__cause__ is failure
    assert reaped == [123]
    os.close(read_fd)


def test_stage_cleanup_failure_keeps_cleanup_cause_and_original_note(
        tmp_path, monkeypatch):
    original = RuntimeError("injected stage failure")
    cleanup = OSError("injected stage cleanup failure")
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr(supervisor.common, "_set_subreaper", lambda: None)
    monkeypatch.setattr(supervisor.signal, "signal", lambda *_args: None)
    monkeypatch.setattr(supervisor, "_spawn_stage",
                        lambda *_args: (_ for _ in ()).throw(original))
    monkeypatch.setattr(supervisor, "_emergency_reap",
                        lambda *_args: (_ for _ in ()).throw(cleanup))
    try:
        with pytest.raises(RuntimeError, match="descendant_cleanup_failed") as raised:
            supervisor._supervise(("/bin/true",), tmp_path, 1, -1, read_fd)
        assert raised.value.__cause__ is cleanup
        assert any(repr(original) in note for note in raised.value.__notes__)
    finally:
        os.close(read_fd)
        os.close(write_fd)


def test_emergency_reap_does_not_swallow_cleanup_failures(monkeypatch):
    def failed_cleanup(*_args):
        raise OSError("injected emergency reap failure")

    monkeypatch.setattr(supervisor.common, "_kill_descendants", failed_cleanup)
    with pytest.raises(OSError, match="emergency reap failure"):
        supervisor._emergency_reap(os.getpid(), {})


def test_timeout_receipt_is_fail_124_only_after_cleanup(tmp_path):
    root, run_path, script = stage_repo(tmp_path)
    script.write_text("#!/bin/bash\ntrap '' TERM\nwhile true; do sleep 1; done\n",
                      encoding="utf-8")
    output = tmp_path / "timeout.json"
    receipt, _digest = receipts.execute_staged_receipt(
        root, run_path, output, ["/bin/bash", str(script), "stage"], timeout=0.15)
    payload = receipt["payload"]
    assert output.exists()
    assert payload["exit_code"] == 124
    assert payload["post_stage_status"] == "FAIL"
    assert "stage_command_exit=124" in payload["post_stage_errors"]


def test_receipt_supervision_interruption_writes_no_receipt(tmp_path, monkeypatch):
    root, run_path, script = stage_repo(tmp_path)
    output = tmp_path / "interrupted.json"

    def interrupted(*_args, **_kwargs):
        raise RuntimeError("stage_supervisor_interrupted")

    monkeypatch.setattr(receipts, "run_stage_supervised", interrupted)
    with pytest.raises(RuntimeError, match="interrupted"):
        receipts.execute_staged_receipt(
            root, run_path, output, ["/bin/bash", str(script), "stage"])
    assert not output.exists()
    assert git(root, "diff", "--cached", "--name-only") == ""
