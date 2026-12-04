"""Outer ownership, fault injection, and real body-descendant cleanup."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as supervisor
import closeout_runlib as runlib


GOOD_RESULT = b'{"returncode": 0, "timed_out": false}\n'


def _outer_state(pid=321):
    state = supervisor.pidfd_wait.initial_outer_state()
    state.update({"numeric_pid": pid, "pidfd": 99,
                  "pidfd_prebound": True, "raw_pid_wait_allowed": True})
    return state


def test_public_body_result_and_capture_remain_compatible(tmp_path):
    with tempfile.TemporaryFile() as captured:
        result = supervisor.run_supervised(
            ("/bin/sh", "-c", "printf body-output; exit 7"), tmp_path, 2,
            runlib.public_environment(), captured.fileno())
        captured.seek(0)
        assert result == (7, False)
        assert captured.read() == b"body-output"


def test_abort_outer_uses_cancel_eof_and_specific_reap(monkeypatch):
    read_fd, write_fd = os.pipe()
    waited = []
    monkeypatch.setattr(supervisor, "_reap_outer",
                        lambda state: waited.append(state["numeric_pid"]) or 0)
    assert supervisor._abort_outer(_outer_state(321), write_fd, None, "cleanup_failed") == 0
    assert waited == [321]
    assert os.read(read_fd, 1) == b""
    os.close(read_fd)


def test_abort_outer_wait_fault_is_not_swallowed(monkeypatch):
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr(supervisor, "_reap_outer",
                        lambda _pid: (_ for _ in ()).throw(OSError("wait failed")))
    monkeypatch.setattr(supervisor, "_backup_reap_outer", lambda _pid: None)
    with pytest.raises(RuntimeError, match="cleanup_failed") as raised:
        supervisor._abort_outer(_outer_state(321), write_fd, None, "cleanup_failed")
    assert isinstance(raised.value.__cause__, OSError)
    os.close(read_fd)


@pytest.mark.parametrize("failure", [KeyboardInterrupt(), SystemExit(9)])
def test_abort_outer_secondary_exit_is_retried_and_reported(monkeypatch, failure):
    read_fd, write_fd = os.pipe()
    calls = iter((failure, failure, 0))
    monkeypatch.setattr(supervisor, "_reap_outer", lambda _pid: _raise_or_return(calls))
    with pytest.raises(RuntimeError, match="cleanup_failed"):
        supervisor._abort_outer(_outer_state(321), write_fd, None, "cleanup_failed")
    assert os.read(read_fd, 1) == b""
    os.close(read_fd)


def _raise_or_return(values):
    value = next(values)
    if isinstance(value, BaseException):
        raise value
    return value


def test_outer_poll_consumes_stop_and_sends_sigcont(monkeypatch):
    stopped = (signal.SIGSTOP << 8) | 0x7f
    statuses = iter(((321, stopped), (321, 7 << 8)))
    continued = []

    def waitpid(pid, options):
        assert pid == 321
        assert options == os.WNOHANG | os.WUNTRACED
        return next(statuses)

    monkeypatch.setattr(supervisor, "_waitpid", waitpid)
    monkeypatch.setattr(supervisor.os, "kill",
                        lambda pid, number: continued.append((pid, number)))
    state = _outer_state(321)
    assert supervisor._poll_outer(state, None) is None
    assert continued == [(321, signal.SIGCONT)]
    assert supervisor._poll_outer(state, None) == 7


def test_body_cleanup_failure_keeps_cleanup_cause_and_original_note(
        tmp_path, monkeypatch):
    original = RuntimeError("injected body failure")
    cleanup = OSError("injected body cleanup failure")
    monkeypatch.setattr(supervisor, "_set_subreaper", lambda: None)
    monkeypatch.setattr(supervisor.signal, "signal", lambda *_args: None)
    monkeypatch.setattr(supervisor, "_spawn_body",
                        lambda *_args: (_ for _ in ()).throw(original))
    monkeypatch.setattr(supervisor, "_cleanup_descendants",
                        lambda *_args: (_ for _ in ()).throw(cleanup))
    with pytest.raises(RuntimeError, match="descendant_cleanup_failed") as raised:
        supervisor._supervise(("/bin/true",), tmp_path, 1, -1, -1)
    assert raised.value.__cause__ is cleanup
    assert any(repr(original) in note for note in raised.value.__notes__)


def test_outer_cleanup_failure_keeps_cleanup_cause_and_original_note(monkeypatch):
    original = RuntimeError("injected outer failure")
    cleanup = OSError("injected outer cleanup failure")
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr(supervisor.subprocess, "Popen",
                        lambda *_args, **_kwargs: (_ for _ in ()).throw(original))
    monkeypatch.setattr(supervisor, "_kill_descendants",
                        lambda *_args: (_ for _ in ()).throw(cleanup))
    try:
        with pytest.raises(RuntimeError, match="outer_cleanup_failed") as raised:
            supervisor._outer_run(
                (), {}, (), read_fd, -1, -1, -1, -1, -1, -1, True,
                "inner_failed", "outer_cleanup_failed")
        assert raised.value.__cause__ is cleanup
        assert any(repr(original) in note for note in raised.value.__notes__)
    finally:
        os.close(read_fd)
        os.close(write_fd)


def test_pipe_and_fork_failures_close_every_parent_fd(tmp_path, monkeypatch):
    before = set(os.listdir("/proc/self/fd"))
    monkeypatch.setattr(supervisor.os, "fork",
                        lambda: (_ for _ in ()).throw(OSError("fork failed")))
    with pytest.raises(OSError, match="fork failed"):
        supervisor.run_supervised(("/bin/true",), tmp_path, 1,
                                  runlib.public_environment(), 102)
    assert set(os.listdir("/proc/self/fd")) == before


DESCENDANT_SOURCE = r'''
import os
from pathlib import Path
import signal
import sys
import time
ready, marker = map(Path, sys.argv[1:])
signal.signal(signal.SIGTERM, signal.SIG_IGN)
data = Path("/proc/self/stat").read_bytes()
start = data.rpartition(b") ")[2].split()[19].decode("ascii")
ready.write_text(f"{os.getpid()} {start}", encoding="ascii")
time.sleep(1.5)
marker.write_text("descendant survived cleanup\n", encoding="utf-8")
time.sleep(30)
'''

BODY_SOURCE = r'''
from pathlib import Path
import subprocess
import sys
import time
descendant, ready, marker = sys.argv[1:]
process = subprocess.Popen(
    [sys.executable, descendant, ready, marker], start_new_session=True)
while not Path(ready).exists():
    time.sleep(0.005)
print(f"leader_child_pid={process.pid}", flush=True)
'''

FAULT_DRIVER = r'''
import os
from pathlib import Path
import signal
import sys
import time
sys.path.insert(0, sys.argv[1])
import closeout_process_supervisor as supervisor
root = Path(sys.argv[2])
ready = root / "ready"
original_reap = supervisor._reap
original_signal = supervisor._signal_children
fired = False
interrupted = False

def fail_after_ready(*arguments):
    global fired
    if not fired:
        deadline = time.monotonic() + 5
        while not ready.exists() and time.monotonic() < deadline:
            time.sleep(0.005)
        if not ready.exists():
            raise RuntimeError("descendant_ready_timeout")
        fired = True
        raise RuntimeError("injected_supervisor_failure")
    return original_reap(*arguments)

def interrupt_first_term(*arguments):
    global interrupted
    if not interrupted and arguments[1] == signal.SIGTERM:
        interrupted = True
        raise KeyboardInterrupt()
    return original_signal(*arguments)

supervisor._reap = fail_after_ready
supervisor._signal_children = interrupt_first_term
capture = os.open(root / "capture", os.O_WRONLY | os.O_CREAT, 0o600)
result = os.open(root / "result", os.O_WRONLY | os.O_CREAT, 0o600)
try:
    supervisor._supervise(
        (sys.executable, str(root / "body.py"), str(root / "descendant.py"),
         str(ready), str(root / "marker")), str(root), 5, capture, result)
except RuntimeError as exc:
    if "descendant_cleanup_failed" not in str(exc):
        raise
else:
    raise AssertionError("injected failure was silently successful")
finally:
    os.close(result)
'''


def _identity(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), fields[0].decode("ascii")


def _wait_gone(pid, start):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        identity = _identity(pid)
        if identity is None or identity[0] != start:
            return
        time.sleep(0.01)
    raise AssertionError(f"descendant remains after owned cleanup: {pid}")


def test_direct_fault_and_second_interrupt_reap_real_escaped_descendant(tmp_path):
    (tmp_path / "descendant.py").write_text(DESCENDANT_SOURCE, encoding="utf-8")
    (tmp_path / "body.py").write_text(BODY_SOURCE, encoding="utf-8")
    driver = tmp_path / "driver.py"
    driver.write_text(FAULT_DRIVER, encoding="utf-8")
    completed = subprocess.run(
        [sys.executable, str(driver), str(PROJECT / "tools"), str(tmp_path)],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=False)
    assert completed.returncode == 0, completed.stderr.decode("utf-8", "replace")
    pid, start = (int(field) for field in
                  (tmp_path / "ready").read_text(encoding="ascii").split())
    try:
        _wait_gone(pid, start)
        time.sleep(1.6)
        assert not (tmp_path / "marker").exists()
        assert b"leader_child_pid=" in (tmp_path / "capture").read_bytes()
    finally:
        identity = _identity(pid)
        if identity is not None and identity[0] == start and identity[1] != "Z":
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


def test_parent_wait_fault_reaps_real_outer_and_descendant(tmp_path, monkeypatch):
    (tmp_path / "descendant.py").write_text(DESCENDANT_SOURCE, encoding="utf-8")
    (tmp_path / "body.py").write_text(BODY_SOURCE, encoding="utf-8")
    ready = tmp_path / "ready"
    owned = {}
    real_fork = supervisor.os.fork

    def recording_fork():
        pid = real_fork()
        if pid:
            owned["outer"] = pid
        return pid

    def inject_parent_timeout(_outer, _deadline):
        deadline = time.monotonic() + 5
        while not ready.exists() and time.monotonic() < deadline:
            time.sleep(0.005)
        if not ready.exists():
            raise AssertionError("descendant was not ready")
        raise supervisor._failure("run_body_descendant_cleanup_timeout")

    monkeypatch.setattr(supervisor.os, "fork", recording_fork)
    monkeypatch.setattr(supervisor, "_wait_outer_until", inject_parent_timeout)
    try:
        with tempfile.TemporaryFile(prefix="supervisor-parent-fault-") as captured:
            with pytest.raises(RuntimeError, match="descendant_cleanup_timeout"):
                supervisor.run_supervised(
                    (sys.executable, str(tmp_path / "body.py"),
                     str(tmp_path / "descendant.py"), str(ready),
                     str(tmp_path / "marker")), tmp_path, 5,
                    runlib.public_environment(), captured.fileno())
            captured.seek(0)
            assert b"leader_child_pid=" in captured.read()
        pid, start = (int(field) for field in
                      ready.read_text(encoding="ascii").split())
        _wait_gone(pid, start)
        time.sleep(1.6)
        assert not (tmp_path / "marker").exists()
        with pytest.raises(ChildProcessError):
            os.waitpid(owned["outer"], os.WNOHANG)
    finally:
        if ready.exists():
            pid, start = (int(field) for field in
                          ready.read_text(encoding="ascii").split())
            identity = _identity(pid)
            if identity is not None and identity[0] == start and identity[1] != "Z":
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
