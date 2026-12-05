"""Real post-reap/pre-bookkeeping interruption and finalizer controls."""
import os
from pathlib import Path
import subprocess
import sys
import traceback

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common


def _chain_text(error):
    return "".join(traceback.format_exception(
        type(error), error, error.__traceback__))


def _close_quietly(*descriptors):
    for descriptor in descriptors:
        if descriptor is not None and descriptor >= 0:
            try:
                os.close(descriptor)
            except OSError:
                pass


def _numeric_guard(monkeypatch, consumed):
    """Reject every numeric process operation after real pidfd consumption."""
    real_waitpid = os.waitpid
    real_kill = os.kill
    violations = []

    def guard(name, operation):
        def checked(*args, **kwargs):
            if consumed.get("value"):
                violations.append((name, args))
                raise AssertionError(f"numeric {name} after pidfd consumption")
            return operation(*args, **kwargs)
        return checked

    for name in ("waitpid", "wait4", "kill", "pidfd_open"):
        monkeypatch.setattr(os, name, guard(name, getattr(os, name)))
    return violations, real_waitpid, real_kill


def _force_reap(real_waitpid, real_kill, pid):
    """External test cleanup; a waitable child PID cannot yet be reused."""
    try:
        waited, _status = real_waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        return
    if waited == pid:
        return
    try:
        real_kill(pid, 9)
    except ProcessLookupError:
        pass
    while True:
        try:
            real_waitpid(pid, 0)
            return
        except InterruptedError:
            continue
        except ChildProcessError:
            return


def _assert_reaped(real_waitpid, pid):
    with pytest.raises(ChildProcessError):
        real_waitpid(pid, os.WNOHANG)


@pytest.mark.parametrize("failure", (
    KeyboardInterrupt("inner-post-reap-keyboard"),
    SystemExit("inner-post-reap-system-exit"),
))
@pytest.mark.parametrize("secondary_count", (0, 2))
def test_inner_post_reap_fault_settles_without_popen_numeric_finalizer(
        monkeypatch, failure, secondary_count):
    """Inject after the real inner waitid consumed status, before its return."""
    consumed = {"value": False}
    violations, real_waitpid, real_kill = _numeric_guard(monkeypatch, consumed)
    real_wait_pidfd = common.pidfd_wait.wait_pidfd
    real_popen = common.subprocess.Popen
    real_track = common._track_direct_children
    created, waits, secondary = [], [], []
    before_fds = set(os.listdir("/proc/self/fd"))
    result_read, result_write = os.pipe()
    control_read, control_write = os.pipe()
    stdout_write = os.open(os.devnull, os.O_WRONLY)
    stderr_write = os.open(os.devnull, os.O_WRONLY)

    def recording_popen(*args, **kwargs):
        process = real_popen(*args, **kwargs)
        created.append(process)
        return process

    def interrupted_wait(descriptor, options):
        event = real_wait_pidfd(descriptor, options)
        if event is not None:
            waits.append(event)
            consumed["value"] = True
            raise failure
        return event

    def interrupted_track(root, children):
        if consumed["value"] and len(secondary) < secondary_count:
            number = len(secondary)
            error = (KeyboardInterrupt if number % 2 == 0 else SystemExit)(
                f"repeated-cleanup-interrupt-{number}")
            secondary.append(error)
            raise error
        return real_track(root, children)

    monkeypatch.setattr(common.subprocess, "Popen", recording_popen)
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", interrupted_wait)
    monkeypatch.setattr(common, "_track_direct_children", interrupted_track)
    script = (
        "import os; "
        f"os.write({result_write}, b'{{\"returncode\":0,\"timed_out\":false}}\\n'); "
        "os._exit(0)"
    )
    try:
        with pytest.raises(BaseException) as raised:
            common._outer_run(
                (sys.executable, "-c", script), {}, (result_write,), control_read,
                result_read, result_write, -1, -1, stdout_write, stderr_write,
                False, "injected_inner_failed", "injected_outer_cleanup")
        error = raised.value
        text = _chain_text(error)
        if secondary_count:
            assert str(error) == "injected_outer_cleanup"
            assert str(failure) in text
            assert all(str(item) in text for item in secondary)
        else:
            assert error is failure, text
        assert len(created) == 1
        process = created[0]
        assert waits and waits[0][0] == "exited" and waits[0][2] == 0
        assert len(waits) == 1, "consumed inner was waited again"
        assert len(secondary) == secondary_count
        # The real status was zero, but it was interrupted before observation.
        # Unknown must remain unknown, not a fabricated successful returncode.
        assert process.returncode is None
        assert process._child_created is False
        _assert_reaped(real_waitpid, process.pid)
        process.__del__()
        assert not violations
    finally:
        _close_quietly(control_read, control_write, result_read, result_write,
                       stdout_write, stderr_write)
        for process in created:
            common.pidfd_wait.disable_popen_finalizer(process)
            _force_reap(real_waitpid, real_kill, process.pid)
    assert set(os.listdir("/proc/self/fd")) == before_fds


def _spawn_exited_children(count):
    children, descriptors = {}, []
    for _index in range(count):
        pid = os.fork()
        if pid == 0:
            os._exit(0)
        descriptor = os.pidfd_open(pid)
        identity = common._proc_identity(pid)
        assert identity is not None
        children[pid] = {"start": identity[0], "pidfd": descriptor, "phase": 0}
        descriptors.append(descriptor)
    return children


def test_descendant_consumed_unknown_leader_never_becomes_zero(monkeypatch):
    """The second direct _reap settles the stale leader without inventing rc=0."""
    before_fds = set(os.listdir("/proc/self/fd"))
    children = _spawn_exited_children(1)
    pid = next(iter(children))
    consumed = {"value": False}
    violations, real_waitpid, real_kill = _numeric_guard(monkeypatch, consumed)
    real_wait_pidfd = common.pidfd_wait.wait_pidfd
    failure = KeyboardInterrupt("leader-post-reap-unknown")
    waits = []

    def interrupted_wait(descriptor, options):
        event = real_wait_pidfd(descriptor, options)
        if event is not None:
            waits.append(event)
            consumed["value"] = True
            raise failure
        return event

    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", interrupted_wait)
    try:
        with pytest.raises(KeyboardInterrupt) as raised:
            common._reap(children, pid, None)
        assert raised.value is failure
        assert waits and waits[0][2] == 0
        assert common._reap(children, pid, None) == (None, True)
        assert len(waits) == 1
        assert children == {}
        assert not violations
        _assert_reaped(real_waitpid, pid)
    finally:
        for child, record in tuple(children.items()):
            children.pop(child, None)
            common._close_record(record)
        _force_reap(real_waitpid, real_kill, pid)
    assert set(os.listdir("/proc/self/fd")) == before_fds


@pytest.mark.parametrize("failure_kind", (KeyboardInterrupt, SystemExit))
@pytest.mark.parametrize("child_count", (1, 3))
def test_descendant_post_reap_faults_retire_all_stale_records(
        monkeypatch, failure_kind, child_count):
    """One or repeated real consume-then-raise faults must bounded-clean all."""
    before_fds = set(os.listdir("/proc/self/fd"))
    children = _spawn_exited_children(child_count)
    pids = tuple(children)
    consumed = {"value": False}
    violations, real_waitpid, real_kill = _numeric_guard(monkeypatch, consumed)
    real_wait_pidfd = common.pidfd_wait.wait_pidfd
    failures, waits = [], []

    def interrupted_wait(descriptor, options):
        event = real_wait_pidfd(descriptor, options)
        if event is not None:
            number = len(waits)
            failure = failure_kind(f"descendant-post-reap-{number}")
            waits.append(event)
            failures.append(failure)
            consumed["value"] = True
            raise failure
        return event

    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", interrupted_wait)
    try:
        with pytest.raises(RuntimeError, match="injected_descendant_cleanup") as raised:
            common._cleanup_children(
                os.getpid(), children, "injected_descendant_cleanup", False)
        assert len(waits) == child_count
        assert len(failures) == child_count
        assert raised.value.__cause__ is failures[0]
        text = _chain_text(raised.value)
        assert all(str(failure) in text for failure in failures)
        assert children == {}
        assert not violations
        for event in waits:
            assert event[0] == "exited" and event[2] == 0
        for pid in pids:
            _assert_reaped(real_waitpid, pid)
        # No record acquired a fabricated leader rc=0 during ECHILD retirement.
        assert common._reap(children, pids[0], None) == (None, True)
    finally:
        for pid, record in tuple(children.items()):
            children.pop(pid, None)
            common._close_record(record)
        for pid in pids:
            _force_reap(real_waitpid, real_kill, pid)
    assert set(os.listdir("/proc/self/fd")) == before_fds
