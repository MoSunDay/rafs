"""Synthetic PID-reuse collisions with real pidfds and real child cleanup."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import traceback

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common


def _spawn(arguments):
    return subprocess.Popen(
        arguments, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, close_fds=True)


def _pidfd_pid(descriptor):
    """Read the kernel-owned identity of a pidfd, never a numeric child wait."""
    for line in Path(f"/proc/self/fdinfo/{descriptor}").read_text().splitlines():
        if line.startswith("Pid:"):
            return int(line.split()[1])
    raise AssertionError(f"fd {descriptor} is not a pidfd")


def _external_reap(real_waitpid, real_kill, process):
    """Last-resort harness cleanup, explicitly outside the guarded implementation."""
    try:
        real_kill(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    while True:
        try:
            real_waitpid(process.pid, 0)
            return
        except InterruptedError:
            continue
        except ChildProcessError:
            return


def _assert_reaped(real_waitpid, process):
    with pytest.raises(ChildProcessError):
        real_waitpid(process.pid, os.WNOHANG)


@pytest.mark.parametrize("collision_count", (1, 2))
@pytest.mark.parametrize("close_kind", (None, OSError, KeyboardInterrupt))
def test_reused_numeric_key_retires_stale_and_makes_cleanup_progress(
        monkeypatch, collision_count, close_kind):
    """Rekey consumed A records onto real C PIDs to model reuse deterministically.

    B remains live after A's consume-then-interrupt fault, proving that P_ALL
    does not supply the usual ECHILD stale-record escape.  C is then discovered,
    validated, signaled, and reaped exclusively through its own real pidfd.
    """
    before_fds = set(os.listdir("/proc/self/fd"))
    real_waitpid = os.waitpid
    real_wait4 = os.wait4
    real_waitid = os.waitid
    real_kill = os.kill
    real_killpg = os.killpg
    real_pidfd_open = os.pidfd_open
    real_pidfd_signal = signal.pidfd_send_signal
    real_wait_pidfd = common.pidfd_wait.wait_pidfd
    real_close_record = common._close_record
    root = os.getpid()
    guard = {"active": False}
    injecting = {"value": True}
    retiring = {"value": False}
    numeric_calls = []
    numeric_waits = []
    discoveries = []
    signals = []
    consumed = []
    closed = []
    close_faults = []
    processes = []
    children = {}
    stale = []
    replacements = []
    old_fds = set()

    def reject_numeric(name, operation):
        def checked(*args, **kwargs):
            if guard["active"]:
                numeric_calls.append((name, args))
                raise AssertionError(f"numeric process operation: {name}")
            return operation(*args, **kwargs)
        return checked

    def checked_waitid(kind, identity, options):
        if guard["active"]:
            numeric_waits.append((kind, identity))
            if kind not in (os.P_ALL, os.P_PIDFD):
                raise AssertionError("numeric P_PID wait after identity reuse")
        return real_waitid(kind, identity, options)

    def checked_pidfd_open(pid):
        if guard["active"]:
            discoveries.append(pid)
        return real_pidfd_open(pid)

    def checked_pidfd_signal(descriptor, number, *args, **kwargs):
        if guard["active"]:
            signals.append((descriptor, _pidfd_pid(descriptor), number))
        return real_pidfd_signal(descriptor, number, *args, **kwargs)

    def interrupted_wait(descriptor, options):
        event = real_wait_pidfd(descriptor, options)
        if injecting["value"] and descriptor in old_fds and event is not None:
            consumed.append((descriptor, event))
            raise KeyboardInterrupt(f"consume-then-interrupt-{len(consumed)}")
        return event

    def checked_close(record):
        descriptor = record["pidfd"]
        stale_close = retiring["value"] and descriptor in old_fds
        real_close_record(record)
        if stale_close:
            closed.append(descriptor)
            if close_kind is not None:
                fault = close_kind(f"stale-close-{len(closed)}")
                close_faults.append(fault)
                raise fault

    monkeypatch.setattr(os, "waitpid", reject_numeric("waitpid", real_waitpid))
    monkeypatch.setattr(os, "wait4", reject_numeric("wait4", real_wait4))
    monkeypatch.setattr(os, "kill", reject_numeric("kill", real_kill))
    monkeypatch.setattr(os, "killpg", reject_numeric("killpg", real_killpg))
    monkeypatch.setattr(os, "waitid", checked_waitid)
    monkeypatch.setattr(os, "pidfd_open", checked_pidfd_open)
    monkeypatch.setattr(signal, "pidfd_send_signal", checked_pidfd_signal)
    monkeypatch.setattr(common.pidfd_wait, "wait_pidfd", interrupted_wait)
    monkeypatch.setattr(common, "_close_record", checked_close)

    try:
        sibling = _spawn((sys.executable, "-c", "import time; time.sleep(30)"))
        processes.append(sibling)
        for index in range(collision_count):
            process = _spawn((sys.executable, "-c", f"raise SystemExit({index})"))
            processes.append(process)
            stale.append(process)
        common._track_direct_children(root, children)
        children[sibling.pid]["process"] = sibling
        old_fds = {children[process.pid]["pidfd"] for process in stale}

        for process in stale:
            with pytest.raises(KeyboardInterrupt, match="consume-then-interrupt"):
                common._inner_event(process, children, 0)
            assert process.returncode is None
        assert len(consumed) == collision_count
        # A has really been consumed, but live B prevents global ECHILD.
        assert common.pidfd_wait.waitid_event(
            os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None

        for _index in range(collision_count):
            process = _spawn((sys.executable, "-c", "import time; time.sleep(30)"))
            processes.append(process)
            replacements.append(process)
        assert not ({process.pid for process in replacements} & set(children))
        for old, new in zip(stale, replacements):
            children[new.pid] = children.pop(old.pid)

        injecting["value"] = False
        retiring["value"] = True
        guard["active"] = True
        with pytest.raises(RuntimeError) as raised:
            common._track_direct_children(root, children)
        retiring["value"] = False
        assert str(raised.value) == "run_body_descendant_pid_identity_changed"
        assert len(closed) == collision_count
        assert len(close_faults) == (collision_count if close_kind else 0)
        rendered = "".join(traceback.format_exception(raised.value))
        for fault in close_faults:
            assert str(fault) in rendered
        assert rendered.count("additional descendant identity change") == collision_count - 1

        replacement_starts = {}
        for process in replacements:
            record = children[process.pid]
            replacement_starts[process.pid] = common._proc_identity(process.pid)[0]
            assert record["start"] == replacement_starts[process.pid]
            assert _pidfd_pid(record["pidfd"]) == process.pid
            record["process"] = process
        assert set(discoveries) == {process.pid for process in replacements}
        for process in stale:
            assert process.returncode is None
            assert process._child_created is False

        # This is the formerly live-locked second pass.  It must terminate after
        # killing/reaping B and every C, without another identity-change error.
        common._cleanup_children(root, children, "synthetic_reuse_cleanup", False)
        assert children == {}
        assert {entry[1:] for entry in signals} == {
            (process.pid, signal.SIGKILL)
            for process in (sibling, *replacements)
        }
        assert not numeric_calls
        assert all(kind in (os.P_ALL, os.P_PIDFD) for kind, _fd in numeric_waits)
        for process in (sibling, *replacements):
            assert process.returncode == -signal.SIGKILL
            _assert_reaped(real_waitpid, process)
        for process in stale:
            assert process.returncode is None
            _assert_reaped(real_waitpid, process)
            process.__del__()  # Revoked old finalizers cannot issue numeric waits.
        assert not numeric_calls
        assert common._reap(children, stale[0].pid, None) == (None, True)
    finally:
        guard["active"] = False
        injecting["value"] = False
        retiring["value"] = False
        for record in tuple(children.values()):
            real_close_record(record)
        children.clear()
        for process in processes:
            common.pidfd_wait.disable_popen_finalizer(process)
            _external_reap(real_waitpid, real_kill, process)
    assert set(os.listdir("/proc/self/fd")) == before_fds
