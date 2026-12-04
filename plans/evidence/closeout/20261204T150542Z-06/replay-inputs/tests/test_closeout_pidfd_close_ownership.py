"""Pre/post-close ownership, known stale status, and same-tick ABA controls."""
import os
from pathlib import Path
import subprocess
import sys
import types

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common
import _closeout_pidfd_ownership as ownership


def _spawn(code):
    return subprocess.Popen(
        (sys.executable, "-c", code), stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True)


def _fd_pid(descriptor):
    for line in Path(f"/proc/self/fdinfo/{descriptor}").read_text().splitlines():
        if line.startswith("Pid:"):
            return int(line.split()[1])
    raise AssertionError("not a pidfd")


def _consume_then_interrupt(monkeypatch, process):
    descriptor = os.pidfd_open(process.pid)
    identity = common._proc_identity(process.pid)
    children = {process.pid: {
        "start": identity[0], "pidfd": descriptor, "phase": 0,
        "process": process, "wait_started": True,
    }}
    real_wait = common.pidfd_wait.wait_pidfd
    events = []

    def interrupted(fd, options):
        event = real_wait(fd, options)
        if event is not None:
            events.append(event)
            raise KeyboardInterrupt("consume-then-interrupt-control")
        return event

    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", interrupted)
    with pytest.raises(KeyboardInterrupt, match="consume-then-interrupt-control"):
        common.pidfd_wait.process_event(
            process, children, 0, lambda: pytest.fail("unexpected track"),
            common._close_record)
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", real_wait)
    assert len(events) == 1
    with pytest.raises(ChildProcessError):
        os.waitpid(process.pid, os.WNOHANG)
    return children, events[0]


def _rekey_with_fake_identity(monkeypatch, children, old, replacement, ticks):
    record = children.pop(old.pid)
    children[replacement.pid] = record
    root = os.getpid()
    real_identity = common._proc_identity
    real_listdir = os.listdir

    def identity(pid):
        if pid == replacement.pid:
            return (ticks, root, "S", 0, 0)
        return real_identity(pid)

    monkeypatch.setattr(common, "_proc_identity", identity)
    monkeypatch.setattr(
        common.os, "listdir",
        lambda path: [str(replacement.pid)] if path == "/proc" else real_listdir(path))
    return record


def _close_replacement(monkeypatch, children, process):
    record = children.pop(process.pid, None)
    if record is not None:
        common._close_record(record)
    if process.returncode is None and process._child_created:
        process.kill()
        process.wait()


def _install_one_shot_close(monkeypatch, selected, kind, phase):
    real_close = os.close
    injections, calls, recycled = [], [], []

    def close(descriptor):
        if descriptor == selected() and not injections:
            fault = kind(f"{phase}-close-{kind.__name__}")
            injections.append(fault)
            calls.append((descriptor, phase))
            if phase == "pre":
                raise fault
            real_close(descriptor)
            # Deliberately reuse the just-closed number with an unrelated FD.
            reused = os.open(os.devnull, os.O_RDONLY)
            recycled.append(reused)
            raise fault
        calls.append((descriptor, "real"))
        return real_close(descriptor)

    monkeypatch.setattr(common.os, "close", close)
    return injections, calls, recycled


def _clear_quarantines():
    """External test cleanup after each control has inspected its retained state."""
    for record in ownership.quarantined_records():
        try:
            os.close(record["pidfd"])
        except OSError:
            pass
        ownership.release_quarantined(record)


@pytest.mark.parametrize("kind", (KeyboardInterrupt, SystemExit, OSError))
@pytest.mark.parametrize("phase", ("pre", "post"))
def test_stale_close_fault_preserves_ownership_and_binds_new_pidfd(
        monkeypatch, kind, phase):
    before_fds = set(os.listdir("/proc/self/fd"))
    old = _spawn("raise SystemExit(23)")
    replacement = _spawn("import time; time.sleep(30)")
    old_duplicate = None
    children = {}
    try:
        children, event = _consume_then_interrupt(monkeypatch, old)
        assert event[2] == 23
        record = _rekey_with_fake_identity(
            monkeypatch, children, old, replacement, next(iter(children.values()))["start"])
        old_duplicate = os.dup(record["pidfd"])
        selected = record["pidfd"]
        injections, calls, recycled = _install_one_shot_close(
            monkeypatch, lambda: selected, kind, phase)
        probes = []
        real_wait = common.pidfd_wait.wait_pidfd

        def probe(fd, options):
            if fd == selected:
                probes.append(options)
            return real_wait(fd, options)

        monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", probe)
        with pytest.raises(RuntimeError) as raised:
            common._track_direct_children(os.getpid(), children)
        assert str(raised.value) == "run_body_descendant_pid_identity_changed"
        assert len(injections) == 1
        assert str(injections[0]) in "".join(raised.value.__notes__)
        assert probes and all(options & os.WNOWAIT for options in probes)
        assert sum(call[0] == selected for call in calls) == 1
        assert record["pidfd_close_quarantined"]
        assert record in ownership.quarantined_records()
        assert old.returncode is None and old._child_created is False
        replacement_record = children[replacement.pid]
        assert replacement_record is not record
        assert _fd_pid(replacement_record["pidfd"]) == replacement.pid
        assert replacement_record["pidfd"] != old_duplicate
        if phase == "pre":
            # The synthetic fault happened before close: the original stays
            # explicitly quarantined, not silently leaked or numerically retried.
            assert not record["pidfd_closed"]
            assert _fd_pid(selected) == -1
        else:
            assert len(recycled) == 1
            assert os.read(recycled[0], 0) == b"", "reused unrelated fd was closed"
        assert _fd_pid(old_duplicate) == -1
    finally:
        monkeypatch.undo()
        _clear_quarantines()
        if old_duplicate is not None:
            try:
                os.close(old_duplicate)
            except OSError:
                pass
        for descriptor in locals().get("recycled", ()):
            try:
                os.close(descriptor)
            except OSError:
                pass
        common.pidfd_wait.disable_popen_finalizer(old)
        _close_replacement(monkeypatch, children, replacement)
    assert set(os.listdir("/proc/self/fd")) == before_fds


@pytest.mark.parametrize("kind", (KeyboardInterrupt, SystemExit, OSError))
@pytest.mark.parametrize("phase", ("pre", "post"))
def test_new_candidate_close_fault_never_leaks_or_closes_reused_fd(
        monkeypatch, kind, phase):
    before_fds = set(os.listdir("/proc/self/fd"))
    replacement = _spawn("import time; time.sleep(30)")
    children, opened = {}, []
    real_open = os.pidfd_open
    real_identity = common._proc_identity
    real_listdir = os.listdir
    identities = []

    def open_pidfd(pid):
        descriptor = real_open(pid)
        opened.append(descriptor)
        return descriptor

    def identity(pid):
        identities.append(pid)
        before = real_identity(pid)
        return before if len(identities) == 1 else None

    monkeypatch.setattr(common.os, "pidfd_open", open_pidfd)
    monkeypatch.setattr(common, "_proc_identity", identity)
    monkeypatch.setattr(
        common.os, "listdir",
        lambda path: [str(replacement.pid)] if path == "/proc" else real_listdir(path))
    try:
        # The candidate number is selected immediately after the real open.
        injections, calls, recycled = _install_one_shot_close(
            monkeypatch, lambda: opened[-1], kind, phase)
        with pytest.raises(kind) as raised:
            common._track_direct_children(os.getpid(), children)
        assert raised.value is injections[0]
        assert len(injections) == 1 and len(opened) == 1
        assert sum(call[0] == opened[0] for call in calls) == 1
        assert children == {}
        retained = tuple(record for record in ownership.quarantined_records()
                         if record["pidfd"] == opened[0])
        assert len(retained) == 1 and retained[0]["pidfd_close_quarantined"]
        if phase == "pre":
            assert not retained[0]["pidfd_closed"]
            assert _fd_pid(opened[0]) == replacement.pid
        else:
            assert len(recycled) == 1
            assert os.read(recycled[0], 0) == b"", "reused unrelated fd was closed"
    finally:
        monkeypatch.undo()
        _clear_quarantines()
        for descriptor in locals().get("recycled", ()):
            try:
                os.close(descriptor)
            except OSError:
                pass
        _close_replacement(monkeypatch, children, replacement)
    assert set(os.listdir("/proc/self/fd")) == before_fds


def test_same_tick_stale_collision_preserves_known_terminal_status(monkeypatch):
    before_fds = set(os.listdir("/proc/self/fd"))
    old = _spawn("raise SystemExit(37)")
    replacement = _spawn("import time; time.sleep(30)")
    children = {}
    try:
        children, event = _consume_then_interrupt(monkeypatch, old)
        record = next(iter(children.values()))
        record["terminal_status"] = event[2]
        _rekey_with_fake_identity(
            monkeypatch, children, old, replacement, record["start"] + 1)
        real_waitpid = os.waitpid

        def no_old_numeric_wait(pid, *args):
            if pid == old.pid:
                raise AssertionError("old Popen finalizer issued numeric wait")
            return real_waitpid(pid, *args)

        monkeypatch.setattr(common.os, "waitpid", no_old_numeric_wait)
        with pytest.raises(RuntimeError) as raised:
            common._track_direct_children(os.getpid(), children)
        assert str(raised.value) == "run_body_descendant_pid_identity_changed"
        assert old.returncode == 37 and old.returncode != 0
        assert old._child_created is False
        old.__del__()
        assert _fd_pid(children[replacement.pid]["pidfd"]) == replacement.pid
    finally:
        monkeypatch.undo()
        common.pidfd_wait.disable_popen_finalizer(old)
        _close_replacement(monkeypatch, children, replacement)
    assert set(os.listdir("/proc/self/fd")) == before_fds


@pytest.mark.parametrize("kind", (KeyboardInterrupt, SystemExit, OSError))
def test_same_open_description_dup2_replacement_is_never_retried(monkeypatch, kind):
    process = _spawn("import time; time.sleep(30)")
    descriptor = os.pidfd_open(process.pid)
    duplicate = os.dup(descriptor)
    record = {"pidfd": descriptor, "pidfd_closed": False}
    real_close = os.close
    calls, faults = [], []

    def close(fd):
        if fd != descriptor:
            return real_close(fd)
        calls.append(fd)
        real_close(fd)
        os.dup2(duplicate, fd)  # Same fingerprint, but no longer our descriptor.
        fault = kind("same-open-description-reuse")
        faults.append(fault)
        raise fault

    monkeypatch.setattr(ownership.os, "close", close)
    try:
        with pytest.raises(kind) as raised:
            ownership.close_record(record)
        assert raised.value is faults[0]
        assert calls == [descriptor]
        assert record["pidfd_close_quarantined"]
        assert record["pidfd_close_error"] is faults[0]
        assert _fd_pid(descriptor) == process.pid
        ownership.close_record(record)  # Quarantine is idempotent, not a retry.
        assert calls == [descriptor]
        assert _fd_pid(descriptor) == process.pid
    finally:
        monkeypatch.undo()
        for fd in (descriptor, duplicate):
            try:
                os.close(fd)
            except OSError:
                pass
        ownership.release_quarantined(record)
        process.kill()
        process.wait()


@pytest.mark.parametrize("mode", ("read", "parse"))
def test_identity_failure_has_private_read_or_parse_diagnostic(monkeypatch, mode):
    def read_bytes():
        if mode == "read":
            raise OSError("private-read-detail")
        return b"not-a-proc-stat"

    monkeypatch.setattr(ownership, "Path",
                        lambda _value: types.SimpleNamespace(read_bytes=read_bytes))
    with pytest.raises(RuntimeError) as raised:
        ownership.proc_identity(321)
    assert str(raised.value) == "run_body_descendant_identity_unverifiable"
    assert f"/proc stat {mode} failed" in raised.value.__notes__[0]


def test_unmatched_p_all_has_distinct_private_diagnostic(monkeypatch):
    monkeypatch.setattr(common.pidfd_wait, "waitid_event",
                        lambda *_args: ("exited", 654, 0))
    with pytest.raises(RuntimeError) as raised:
        common.pidfd_wait.descendant_reap(
            {}, -1, None, lambda: None, lambda _record: None)
    assert str(raised.value) == "run_body_descendant_identity_unverifiable"
    assert "unmatched non-consuming P_ALL event" in raised.value.__notes__[0]
