"""Consecutive cancellation faults may not re-enable numeric Popen cleanup."""
import os
from pathlib import Path
import signal
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common
import _closeout_supervisor_decisions as decisions


def _close_all(descriptors):
    for descriptor in descriptors:
        if descriptor is not None and descriptor >= 0:
            try:
                os.close(descriptor)
            except OSError:
                pass


def _assert_reaped(waitpid, pid):
    with pytest.raises(ChildProcessError):
        waitpid(pid, os.WNOHANG)


def test_pure_cancellation_and_recovery_decisions():
    assert decisions.initial_cleanup(True, 10.0, 2.0) == (
        decisions.TERMINATE_PHASE, signal.SIGTERM, 12.0)
    assert decisions.initial_cleanup(False, 10.0, 2.0) == (
        decisions.KILL_PHASE, signal.SIGKILL, 12.0)
    assert decisions.escalate_cleanup(1, signal.SIGTERM, 12.0, 11.9) == (
        1, signal.SIGTERM)
    assert decisions.escalate_cleanup(1, signal.SIGTERM, 12.0, 12.0) == (
        2, signal.SIGKILL)
    assert decisions.escalate_cleanup(2, signal.SIGKILL, 12.0, 99.0) == (
        2, signal.SIGKILL)
    assert decisions.cancellation_action(True) == "pidfd-term"
    assert decisions.cancellation_action(False) == "close-control"
    assert decisions.poll_delay(-1.0, 0.01) == 0.0
    assert decisions.poll_delay(0.001, 0.01) == 0.001
    assert decisions.recovery_wait_mode({"raw_pid_wait_allowed": True}) == (
        decisions.NUMERIC_MODE)
    assert decisions.recovery_wait_mode({"raw_pid_wait_allowed": False}) == (
        decisions.PIDFD_MODE)
    assert decisions.recovery_requested(None)
    assert not decisions.recovery_requested(0)
    assert decisions.cleanup_finished(1)
    assert not decisions.cleanup_finished(0)


@pytest.mark.parametrize("body", (True, False), ids=("body", "stage"))
@pytest.mark.parametrize("second_location", ("recovery", "final-revocation"))
def test_second_cancellation_fault_cannot_restore_numeric_popen_reap(
        monkeypatch, body, second_location):
    """The old final-only revocation fails here; early pidfd ownership passes."""
    before_fds = set(os.listdir("/proc/self/fd"))
    result_read, result_write = os.pipe()
    control_read, control_write = os.pipe()
    cancel_read, cancel_write = os.pipe() if not body else (-1, -1)
    stdout_write = os.open(os.devnull, os.O_WRONLY)
    stderr_write = os.open(os.devnull, os.O_WRONLY)
    descriptors = [result_read, result_write, control_read, control_write,
                   cancel_read, cancel_write, stdout_write, stderr_write]
    os.close(control_write)
    control_write = -1
    real_close = os.close
    real_waitpid = os.waitpid
    real_wait4 = os.wait4
    real_kill = os.kill
    real_signal_inner = common._signal_inner
    real_reap = common._reap
    real_disable = common.pidfd_wait.disable_popen_finalizer
    real_popen = common.subprocess.Popen
    ambiguous = {"value": False}
    second_fired = {"value": False}
    violations = []
    created = []

    def numeric_guard(name, operation):
        def checked(*args, **kwargs):
            if ambiguous["value"]:
                violations.append((name, args))
                raise AssertionError(f"numeric {name} after cancellation ambiguity")
            return operation(*args, **kwargs)
        return checked

    def recording_popen(*args, **kwargs):
        process = real_popen(*args, **kwargs)
        created.append(process)
        return process

    def ambiguous_term(process, children, number):
        real_signal_inner(process, children, number)
        ambiguous["value"] = True
        raise KeyboardInterrupt("ambiguous body cancellation")

    def ambiguous_close(descriptor):
        if descriptor == cancel_write and not ambiguous["value"]:
            real_close(descriptor)
            ambiguous["value"] = True
            raise KeyboardInterrupt("ambiguous stage cancellation")
        return real_close(descriptor)

    def second_fault_during_recovery(*args):
        if (second_location == "recovery" and ambiguous["value"] and
                not second_fired["value"]):
            second_fired["value"] = True
            real_reap(*args)  # Consume through owned pidfds before the fault.
            raise SystemExit("second cancellation recovery fault")
        return real_reap(*args)

    def second_fault_at_old_revocation(process):
        if second_location == "final-revocation" and ambiguous["value"]:
            second_fired["value"] = True
            raise SystemExit("second cancellation-window fault")
        return real_disable(process)

    monkeypatch.setattr(common.subprocess, "Popen", recording_popen)
    monkeypatch.setattr(common, "_signal_inner", ambiguous_term)
    monkeypatch.setattr(common, "_reap", second_fault_during_recovery)
    monkeypatch.setattr(common.pidfd_wait, "disable_popen_finalizer",
                        second_fault_at_old_revocation)
    for name, operation in (("waitpid", real_waitpid), ("wait4", real_wait4),
                            ("kill", real_kill)):
        monkeypatch.setattr(os, name, numeric_guard(name, operation))
    if not body:
        monkeypatch.setattr(common.os, "close", ambiguous_close)
    inherited = (result_write,) if body else (result_write, cancel_read)
    expected = SystemExit if second_location == "final-revocation" else RuntimeError
    try:
        with pytest.raises(expected, match="second|cleanup_failed"):
            common._outer_run(
                (sys.executable, "-c", "import time; time.sleep(30)"), {}, inherited,
                control_read, result_read, result_write, cancel_read, cancel_write,
                stdout_write, stderr_write, body, "inner_failed", "cleanup_failed")
        assert ambiguous["value"] and second_fired["value"]
        assert len(created) == 1
        process = created[0]
        assert process._child_created is False
        _assert_reaped(real_waitpid, process.pid)
        process.__del__()
        assert violations == []
    finally:
        _close_all(descriptors)
    assert set(os.listdir("/proc/self/fd")) == before_fds
