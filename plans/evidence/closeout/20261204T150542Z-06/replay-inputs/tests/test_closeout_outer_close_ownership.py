"""Outer pidfds use the same one-shot close/quarantine protocol as descendants."""
import os
from pathlib import Path
import signal
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as body
import closeout_stage_supervisor as stage
import _closeout_pidfd_ownership as ownership
from closeout_runlib import public_environment


def _run(kind, tmp_path, capture_fd):
    environment = public_environment()
    if kind == "body":
        return body.run_supervised(
            ("/bin/true",), tmp_path, 5.0, environment, capture_fd)
    return stage.run_stage_supervised(("/bin/true",), tmp_path, 5.0, environment)


def _invoke(kind, tmp_path, capture_fd, invocation):
    if invocation == "direct":
        return _run(kind, tmp_path, capture_fd)
    try:
        raise LookupError("unrelated caller failure")
    except LookupError:
        return _run(kind, tmp_path, capture_fd)


def _new_quarantines(before):
    return tuple(record for record in ownership.quarantined_records()
                 if id(record) not in before)


def _external_cleanup(records):
    for record in records:
        try:
            os.close(record["pidfd"])
        except OSError:
            pass
        ownership.release_quarantined(record)


@pytest.mark.parametrize("kind", ("body", "stage"))
@pytest.mark.parametrize("invocation", ("direct", "caller-except"))
@pytest.mark.parametrize("phase", ("pre", "post"))
@pytest.mark.parametrize("fault_kind", (KeyboardInterrupt, SystemExit, OSError))
def test_outer_close_faults_quarantine_without_closing_replacement(
        monkeypatch, tmp_path, kind, invocation, phase, fault_kind):
    before_fds = set(os.listdir("/proc/self/fd"))
    before_quarantines = {id(record) for record in ownership.quarantined_records()}
    real_close = os.close
    real_pidfd_open = os.pidfd_open
    api_pid = os.getpid()
    outer_fds, calls, replacements, faults = [], [], [], []
    capture_fd = os.open(tmp_path / "capture", os.O_CREAT | os.O_RDWR, 0o600)

    def pidfd_open(pid):
        descriptor = real_pidfd_open(pid)
        if os.getpid() == api_pid:
            outer_fds.append(descriptor)
        return descriptor

    def close(descriptor):
        if (os.getpid() != api_pid or not outer_fds or
                descriptor != outer_fds[0] or faults):
            return real_close(descriptor)
        calls.append(descriptor)
        fault = fault_kind(f"{kind}-{phase}-outer-close")
        faults.append(fault)
        if phase == "post":
            real_close(descriptor)
            replacement = os.open(os.devnull, os.O_RDONLY)
            os.dup2(replacement, descriptor)
            if replacement != descriptor:
                real_close(replacement)
            replacements.append(descriptor)
        raise fault

    monkeypatch.setattr(body.os, "pidfd_open", pidfd_open)
    monkeypatch.setattr(body.os, "close", close)
    retained = ()
    try:
        with pytest.raises(RuntimeError, match="supervisor_fd_close_failed") as raised:
            _invoke(kind, tmp_path, capture_fd, invocation)
        assert raised.value.__cause__ is faults[0]
        assert calls == [outer_fds[0]]
        retained = _new_quarantines(before_quarantines)
        assert len(retained) == 1
        assert retained[0]["pidfd_close_quarantined"]
        assert not retained[0]["pidfd_closed"]
        assert retained[0]["pidfd_close_error"] is faults[0]
        if phase == "pre":
            assert os.fstat(outer_fds[0]).st_mode
        else:
            assert len(replacements) == 1
            assert os.read(replacements[0], 0) == b""
    finally:
        monkeypatch.undo()
        retained = _new_quarantines(before_quarantines)
        _external_cleanup(retained)
        os.close(capture_fd)
    assert not _new_quarantines(before_quarantines)
    assert set(os.listdir("/proc/self/fd")) == before_fds


@pytest.mark.parametrize("kind", ("body", "stage"))
@pytest.mark.parametrize("invocation", ("direct", "caller-except"))
def test_outer_success_returns_result_without_caller_exception_leakage(
        tmp_path, kind, invocation):
    before_fds = set(os.listdir("/proc/self/fd"))
    before_quarantines = {id(record) for record in ownership.quarantined_records()}
    capture_fd = os.open(tmp_path / "capture", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        result = _invoke(kind, tmp_path, capture_fd, invocation)
        if kind == "body":
            assert result == (0, False)
        else:
            assert result.returncode == 0
            assert result.stdout == result.stderr == b""
    finally:
        os.close(capture_fd)
    assert not _new_quarantines(before_quarantines)
    assert set(os.listdir("/proc/self/fd")) == before_fds


def test_outer_close_fault_preserves_primary_exception_notes_and_cause(monkeypatch):
    descriptor = os.pidfd_open(os.getpid())
    record = {"pidfd": descriptor, "pidfd_closed": False}
    primary = LookupError("primary supervised operation")
    cause = OSError("primary cause")
    close_fault = OSError("ambiguous outer close")
    real_close = os.close

    def close(fd):
        if fd == descriptor:
            raise close_fault
        return real_close(fd)

    monkeypatch.setattr(ownership.os, "close", close)
    try:
        with pytest.raises(LookupError) as raised:
            try:
                raise primary from cause
            finally:
                body._close_finally((), (record,), primary=primary)
        assert raised.value is primary
        assert raised.value.__cause__ is cause
        notes = "".join(raised.value.__notes__)
        assert "supervisor_fd_close_failed" in notes
        assert record["pidfd_close_error"] is close_fault
        assert record["pidfd_close_quarantined"]
    finally:
        monkeypatch.undo()
        _external_cleanup((record,))


def test_pending_signal_is_delivered_only_after_close_ownership_is_recorded(monkeypatch):
    descriptor = os.pidfd_open(os.getpid())
    record = {"pidfd": descriptor, "pidfd_closed": False}
    real_close = os.close
    old_handler = signal.getsignal(signal.SIGUSR1)

    def interrupted(_number, _frame):
        raise KeyboardInterrupt("deferred-close-signal")

    def close(fd):
        assert fd == descriptor
        os.kill(os.getpid(), signal.SIGUSR1)
        return real_close(fd)

    signal.signal(signal.SIGUSR1, interrupted)
    monkeypatch.setattr(ownership.os, "close", close)
    try:
        with pytest.raises(KeyboardInterrupt, match="deferred-close-signal"):
            ownership.close_record(record)
        assert record["pidfd_closed"] is True
        assert not record.get("pidfd_close_quarantined")
        assert record not in ownership.quarantined_records()
        with pytest.raises(OSError):
            os.fstat(descriptor)
    finally:
        monkeypatch.undo()
        signal.signal(signal.SIGUSR1, old_handler)
        for fd in (descriptor,):
            try:
                os.close(fd)
            except OSError:
                pass
