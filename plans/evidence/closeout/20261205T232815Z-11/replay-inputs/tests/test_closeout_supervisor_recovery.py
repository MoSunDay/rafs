"""Focused regression tests for supervisor recovery and exception-safe closing."""
import os
from pathlib import Path
import signal
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common
import closeout_stage_supervisor as stage


STOPPED = (signal.SIGSTOP << 8) | 0x7f


def _outer_state():
    state = common.pidfd_wait.initial_outer_state()
    state.update({"numeric_pid": 321, "pidfd": 99,
                  "pidfd_prebound": True, "raw_pid_wait_allowed": True})
    return state


def _next_wait(outcomes):
    outcome = next(outcomes)
    if isinstance(outcome, BaseException):
        raise outcome
    return outcome


def test_post_stop_fault_uses_only_pidfd_for_continue_and_wait(monkeypatch):
    state = _outer_state()
    waits, numeric_continues, pidfd_continues = [], [], []

    def waitpid(pid, options):
        waits.append((pid, options))
        return 321, STOPPED

    def kill(pid, number):
        numeric_continues.append((pid, number))
        raise OSError("transient SIGCONT failure")

    monkeypatch.setattr(common, "_waitpid", waitpid)
    monkeypatch.setattr(common.os, "kill", kill)
    monkeypatch.setattr(common.pidfd_wait, "resume_pidfd",
                        lambda fd: pidfd_continues.append(fd))
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd",
                        lambda fd, options: ("exited", 321, 0))
    with pytest.raises(OSError, match="transient SIGCONT"):
        common._poll_outer(state, None)
    assert state["raw_pid_wait_allowed"] is False

    assert common._abort_outer(state, -1, None, "cleanup_failed") == 0
    assert numeric_continues == [(321, signal.SIGCONT)]
    assert pidfd_continues == [99]
    assert waits == [(321, os.WNOHANG | os.WUNTRACED)]


def test_persistent_sigcont_failure_never_reports_success(monkeypatch):
    state = _outer_state()
    numeric_continues, pidfd_continues = [], []

    def kill(pid, number):
        numeric_continues.append((pid, number))
        raise OSError("persistent SIGCONT failure")

    def fail_pidfd(fd):
        pidfd_continues.append(fd)
        raise OSError("persistent pidfd SIGCONT failure")

    monkeypatch.setattr(common, "_waitpid", lambda *_args: (321, STOPPED))
    monkeypatch.setattr(common.os, "kill", kill)
    monkeypatch.setattr(common.pidfd_wait, "resume_pidfd", fail_pidfd)
    monkeypatch.setattr(common, "_backup_reap_outer", lambda _state: None)
    with pytest.raises(OSError, match="persistent SIGCONT"):
        common._poll_outer(state, None)
    with pytest.raises(RuntimeError, match="cleanup_failed") as raised:
        common._abort_outer(state, -1, None, "cleanup_failed")

    assert isinstance(raised.value.__cause__, OSError)
    assert numeric_continues == [(321, signal.SIGCONT)]
    assert pidfd_continues == [99]


def test_async_recovery_faults_retry_same_pidfd_without_raw_wait(monkeypatch):
    state = _outer_state()
    outcomes = iter((KeyboardInterrupt(), SystemExit(9), None))
    pidfd_continues, waits = [], []

    def resume(fd):
        pidfd_continues.append(fd)
        outcome = next(outcomes)
        if outcome is not None:
            raise outcome

    monkeypatch.setattr(common.os, "kill",
                        lambda *_args: pytest.fail("numeric kill after revocation"))
    monkeypatch.setattr(common, "_waitpid",
                        lambda *_args: pytest.fail("numeric wait after revocation"))
    monkeypatch.setattr(common.pidfd_wait, "resume_pidfd", resume)
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd",
                        lambda fd, options: waits.append((fd, options)) or
                        ("exited", 321, 0))
    common.pidfd_wait.revoke_numeric_wait(state)
    with pytest.raises(RuntimeError, match="cleanup_failed") as raised:
        common._abort_outer(state, -1, None, "cleanup_failed")

    assert pidfd_continues == [99, 99, 99]
    assert waits == [(99, os.WUNTRACED | os.WEXITED)]
    assert isinstance(raised.value.__cause__, KeyboardInterrupt)
    assert any("SystemExit" in note for note in raised.value.__notes__)


def _install_stopped_collect(monkeypatch, persistent):
    numeric_continues = []

    def kill(pid, number):
        numeric_continues.append((pid, number))
        raise OSError("injected SIGCONT failure")

    def collect(outer, _result, _stdout, _stderr, _deadline, status=None):
        return b"", b"", b"", common._poll_outer(outer, status)

    monkeypatch.setattr(common, "_waitpid", lambda *_args: (321, STOPPED))
    monkeypatch.setattr(common.os, "kill", kill)
    monkeypatch.setattr(stage, "_collect", collect)
    return numeric_continues


def test_stage_collect_failure_switches_to_pidfd_continue_and_wait(monkeypatch):
    numeric_continues = _install_stopped_collect(monkeypatch, False)
    resumed, waited = [], []
    monkeypatch.setattr(common.pidfd_wait, "resume_pidfd",
                        lambda fd: resumed.append(fd))
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd",
                        lambda fd, options: waited.append(fd) or ("exited", 321, 0))
    with pytest.raises(RuntimeError, match="helper_cleanup_failed"):
        stage._abort_helper(_outer_state(), -1, -1, -1, -1)
    assert numeric_continues == [(321, signal.SIGCONT)]
    assert resumed and set(resumed) == {99}
    assert waited == [99]


def test_stage_persistent_continue_failure_does_not_complete(monkeypatch):
    numeric_continues = _install_stopped_collect(monkeypatch, True)
    monkeypatch.setattr(common.pidfd_wait, "resume_pidfd",
                        lambda _fd: (_ for _ in ()).throw(OSError("pidfd stop")))
    monkeypatch.setattr(common, "_backup_reap_outer", lambda _state: None)
    with pytest.raises(RuntimeError, match="helper_cleanup_failed"):
        stage._abort_helper(_outer_state(), -1, -1, -1, -1)
    assert numeric_continues == [(321, signal.SIGCONT)]


def _install_leftover_events(monkeypatch, outcomes):
    monkeypatch.setattr(common, "_track_direct_children", lambda *_args: None)
    monkeypatch.setattr(common, "_close_record", lambda _record: None)
    monkeypatch.setattr(common.pidfd_wait, "waitid_event",
                        lambda *_args: _next_wait(outcomes))
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd",
                        lambda _fd, _options: ("exited", 41, 0))


def test_outer_leftovers_marks_zombie_only_reaping_as_breach(monkeypatch):
    outcomes = iter((("exited", 41, 0), ChildProcessError()))
    children = {41: {"pidfd": 91}}
    _install_leftover_events(monkeypatch, outcomes)
    monkeypatch.setattr(common, "_kill_descendants",
                        lambda *_args: pytest.fail("zombie-only cleanup need not signal"))
    assert common._outer_leftovers(123, children, "cleanup_failed") is True
    assert children == {}


def test_outer_leftovers_empty_echild_is_not_a_breach(monkeypatch):
    _install_leftover_events(monkeypatch, iter((ChildProcessError(),)))
    assert common._outer_leftovers(123, {}, "cleanup_failed") is False


def test_outer_leftovers_zombie_and_live_require_final_kill_cleanup(monkeypatch):
    outcomes = iter((("exited", 41, 0), None))
    children = {41: {"pidfd": 91}, 42: {"pidfd": 92}}
    killed = []
    _install_leftover_events(monkeypatch, outcomes)

    def kill(_root, tracked, _message):
        killed.append(tuple(tracked))
        tracked.clear()

    monkeypatch.setattr(common, "_kill_descendants", kill)
    assert common._outer_leftovers(123, children, "cleanup_failed") is True
    assert killed == [(42,)]
    assert children == {}


def test_close_finally_preserves_primary_exception_and_cause(monkeypatch):
    primary = LookupError("primary collector failure")
    cause = OSError("primary cause")
    close = RuntimeError("final close failure")
    monkeypatch.setattr(common, "_close_many",
                        lambda _fds: (_ for _ in ()).throw(close))
    with pytest.raises(LookupError) as raised:
        try:
            raise primary from cause
        finally:
            common._close_finally((3,), primary=primary)
    assert raised.value is primary
    assert raised.value.__cause__ is cause
    assert any(repr(close) in note for note in raised.value.__notes__)


def test_close_finally_raises_close_failure_without_primary(monkeypatch):
    close = RuntimeError("standalone close failure")
    monkeypatch.setattr(common, "_close_many",
                        lambda _fds: (_ for _ in ()).throw(close))
    with pytest.raises(RuntimeError) as raised:
        common._close_finally((3,))
    assert raised.value is close


def test_stage_abort_and_final_close_preserve_abort_and_close_note(monkeypatch,
                                                                    tmp_path):
    collector = RuntimeError("collector failure")
    abort = RuntimeError("abort failure")
    final_close = RuntimeError("final close failure")
    opened = []
    real_open_pipes = common._open_pipes
    real_close_many = common._close_many

    def open_pipes(count):
        pairs = real_open_pipes(count)
        opened.extend(fd for pair in pairs for fd in pair)
        return pairs

    def close_many(descriptors, pidfd_records=()):
        descriptors = tuple(descriptors)
        if opened and opened[0] in descriptors:
            raise final_close
        return real_close_many(descriptors, pidfd_records)

    def failed_abort(_outer, cancel_fd, *_args):
        if cancel_fd >= 0:
            os.close(cancel_fd)
        raise abort

    monkeypatch.setattr(common, "_open_pipes", open_pipes)
    monkeypatch.setattr(common, "_close_many", close_many)
    def fake_prebind(state, pid, *_args, **_kwargs):
        descriptor = os.open(os.devnull, os.O_RDONLY)
        opened.append(descriptor)
        return {**state, "numeric_pid": pid, "pidfd": descriptor,
                "diagnostic_identity": ("fake", pid), "pidfd_prebound": True,
                "raw_pid_wait_allowed": True}

    monkeypatch.setattr(common.pidfd_wait, "prebind_outer", fake_prebind)
    monkeypatch.setattr(stage.os, "fork", lambda: 321)
    monkeypatch.setattr(stage, "_collect",
                        lambda *_args: (_ for _ in ()).throw(collector))
    monkeypatch.setattr(stage, "_abort_helper", failed_abort)
    try:
        with pytest.raises(RuntimeError) as raised:
            stage.run_stage_supervised(("/bin/true",), tmp_path, 1, {})
        assert raised.value is abort
        assert raised.value.__cause__ is None
        assert raised.value.__context__ is collector
        assert any(repr(final_close) in note for note in raised.value.__notes__)
    finally:
        for descriptor in opened:
            try:
                os.close(descriptor)
            except OSError:
                pass
