"""Real post-reap faults, stale-PID canaries, and admission failure controls."""
import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
import test_closeout_supervisor_ownership as ownership


API_DRIVER = r'''
import json, os, signal, sys, time
from pathlib import Path
kind, operation, tools, root_text = sys.argv[1:]
root = Path(root_text)
sys.path.insert(0, tools)
import closeout_process_supervisor as common
import closeout_stage_supervisor as stage
from closeout_runlib import public_environment

api_pid = os.getpid()
owned = {}
bound = {}
counts = {"raw_reaped": 0, "numeric_after_revoke": 0, "pidfd_waits": 0}
real_fork = os.fork
real_waitpid = os.waitpid
real_wait4 = os.wait4
real_kill = os.kill
real_pidfd_open = os.pidfd_open
real_pidfd_wait = common.pidfd_wait.wait_pidfd
real_prebind = common.pidfd_wait.prebind_outer
real_proc_identity = common._proc_identity
real_popen = common.subprocess.Popen
injected = KeyboardInterrupt("real-post-reap-keyboard-interrupt") \
    if operation in ("keyboard", "unsafe") else SystemExit("real-post-reap-system-exit")


def stat(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), int(fields[1]), fields[0].decode()


def record(name, pid):
    value = stat(pid)
    if value is None:
        raise AssertionError(f"cannot record {name}")
    (root / name).write_text(f"{pid} {value[0]}")


def revoked():
    # prebind_outer's returned state is copied at fork.  This marker is written
    # at the ambiguous post-reap point and is therefore shared with the outer.
    shared = (root / "numeric-revoked").exists()
    if os.getpid() == api_pid:
        return shared or ("state" in bound and
                          not bound["state"]["raw_pid_wait_allowed"])
    return shared


def numeric_violation(name):
    if os.getpid() != api_pid and revoked():
        (root / "numeric-inner").write_text(name)
    if os.getpid() == api_pid and revoked():
        counts["numeric_after_revoke"] += 1
        raise AssertionError(f"numeric {name} after raw-wait revocation")


def waitpid(pid, options):
    numeric_violation("waitpid")
    result = real_waitpid(pid, options)
    if (operation in ("keyboard", "exit", "unsafe") and
            counts["raw_reaped"] == 0 and pid == owned.get("outer") and
            result[0] == pid and not os.WIFSTOPPED(result[1])):
        counts["raw_reaped"] += 1
        (root / "raw-reaped").write_text(str(result[1]))
        (root / "numeric-revoked").write_text(str(api_pid))
        # Simulate numeric PID reuse by an unrelated live child.  Correct
        # recovery never consults this value and therefore cannot hit canary.
        bound["state"]["numeric_pid"] = owned["canary"]
        if operation == "unsafe":
            # This probe inherits bound with raw_pid_wait_allowed still true.
            # Only the shared marker can detect its deliberately unsafe wait.
            probe = real_fork()
            if probe == 0:
                try:
                    if not bound["state"]["raw_pid_wait_allowed"]:
                        raise AssertionError("unsafe probe did not inherit stale prebind state")
                    victim = real_fork()
                    if victim == 0:
                        os._exit(0)
                    record("victim", victim)
                    common.os.waitpid(victim, 0)
                    (root / "unsafe-executed").write_text("waitpid")
                except BaseException as exc:
                    (root / "unsafe-error").write_text(repr(exc))
                os._exit(0)
            owned["probe"] = probe
            record("probe", probe)
        raise injected
    return result


def kill(pid, number):
    numeric_violation("kill")
    return real_kill(pid, number)


def wait4(pid, options):
    numeric_violation("wait4")
    return real_wait4(pid, options)


def pidfd_open(pid):
    numeric_violation("pidfd_open")
    return real_pidfd_open(pid)


def wait_pidfd(descriptor, options):
    if os.getpid() == api_pid and "state" in bound:
        if descriptor != bound["state"]["pidfd"]:
            raise AssertionError("recovery changed its pre-bound pidfd")
        counts["pidfd_waits"] += 1
    return real_pidfd_wait(descriptor, options)


def prebind(state, *args, **kwargs):
    result = real_prebind(state, *args, **kwargs)
    bound["state"] = result
    return result


def recording_fork():
    pid = real_fork()
    if pid:
        owned["outer"] = pid
        record("outer", pid)
    else:
        owned["outer"] = os.getpid()
        if operation == "capability":
            common.pidfd_wait.os.waitid = None
    return pid


def recording_popen(arguments, *args, **kwargs):
    process = real_popen(arguments, *args, **kwargs)
    if os.getpid() == owned.get("outer"):
        owned["inner"] = process.pid
        record("inner", process.pid)
    return process


def identity_fault(pid):
    if os.getpid() == api_pid:
        raise OSError("injected-real-identity-reader-failure")
    return real_proc_identity(pid)


def reap_if_needed(pid, kill=False):
    try:
        waited, _status = real_waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        return
    if waited == pid:
        return
    if kill:
        try:
            real_kill(pid, signal.SIGKILL)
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


def old_numeric_stale_pid_cleanup(pid):
    """Direct negative control: the revoked implementation's numeric operations."""
    real_kill(pid, signal.SIGKILL)
    while True:
        try:
            waited, status = real_waitpid(pid, 0)
            break
        except InterruptedError:
            continue
    if waited != pid or not os.WIFSIGNALED(status) or os.WTERMSIG(status) != signal.SIGKILL:
        raise AssertionError("old numeric cleanup did not kill/wait/reap its canary")
    return status


def assert_no_recorded_process_leaks():
    """Before cleanup, reject both live and zombie instances of every identity."""
    for name in ("outer", "inner", "canary", "probe", "victim"):
        path = root / name
        if not path.exists():
            continue
        pid, start = (int(value) for value in path.read_text().split())
        current = stat(pid)
        if current is not None and current[0] == start:
            raise AssertionError(f"{name} leaked as live/zombie pid={pid} state={current[2]}")


canary = real_fork()
if canary == 0:
    try:
        time.sleep(30)
    finally:
        os._exit(0)
owned["canary"] = canary
record("canary", canary)
common.os.fork = recording_fork
common.os.waitpid = waitpid
common.os.wait4 = wait4
common.os.kill = kill
common.pidfd_wait.os.pidfd_open = pidfd_open
common.pidfd_wait.wait_pidfd = wait_pidfd
common.pidfd_wait.prebind_outer = prebind
common.subprocess.Popen = recording_popen
if operation == "identity":
    common._proc_identity = identity_fault

try:
    try:
        if kind == "stage":
            result = stage.run_stage_supervised(
                ("/bin/true",), root, 3, public_environment())
        else:
            with (root / "capture").open("w+b") as captured:
                result = common.run_supervised(
                    ("/bin/true",), root, 3, public_environment(), captured.fileno())
    except BaseException as exc:
        text = "\n".join((repr(exc), *getattr(exc, "__notes__", ())))
        if operation in ("keyboard", "exit", "unsafe"):
            expected = ("stage_supervisor_helper_cleanup_failed" if kind == "stage"
                        else "run_body_helper_cleanup_failed")
            if str(exc) != expected or str(injected) not in text:
                raise AssertionError(f"post-reap failure was hidden: {text}")
        elif operation == "identity":
            if not isinstance(exc, OSError) or "identity-reader" not in str(exc):
                raise AssertionError(f"identity failure was replaced: {exc!r}")
        elif "failed" not in str(exc):
            raise AssertionError(f"child capability failure was hidden: {exc!r}")
    else:
        raise AssertionError(f"injected {operation} unexpectedly succeeded: {result}")

    if "probe" in owned:
        real_waitpid(owned["probe"], 0)
    try:
        real_waitpid(owned["outer"], os.WNOHANG)
    except ChildProcessError:
        pass
    else:
        raise AssertionError("the supervisor did not reap its real outer")
    if real_waitpid(canary, os.WNOHANG) != (0, 0):
        raise AssertionError("canary was waited or consumed by recovery")
    real_kill(canary, 0)
    if counts["numeric_after_revoke"]:
        raise AssertionError(f"numeric operations after revocation: {counts}")
    if operation in ("keyboard", "exit", "unsafe"):
        if counts["raw_reaped"] != 1 or not (root / "raw-reaped").exists():
            raise AssertionError("post-reap control did not really reap the outer")
        if bound["state"]["numeric_pid"] != canary:
            raise AssertionError("stale-PID canary substitution was not exercised")
        if bound["state"]["terminal_status"] is not None:
            raise AssertionError("ECHILD fabricated a terminal status")
    if operation in ("keyboard", "exit", "identity"):
        if revoked() is False or counts["pidfd_waits"] == 0:
            raise AssertionError(f"pidfd-only recovery was not exercised: {counts}")
    if operation == "capability" and (root / "inner").exists():
        raise AssertionError("inner spawned despite child-side capability failure")
    if operation == "unsafe":
        if not (root / "numeric-inner").exists() or not (root / "unsafe-executed").exists():
            raise AssertionError("shared post-revocation unsafe control did not execute")
    elif (root / "numeric-inner").exists():
        raise AssertionError("safe outer used a numeric operation after revocation")
    # This direct control is intentionally unsafe and runs only after all current
    # ownership assertions.  Against old numeric recovery the canary is already
    # killed/reaped, so those assertions fail before this control can pass.
    control_status = old_numeric_stale_pid_cleanup(canary)
    (root / "old-numeric-control").write_text(str(control_status))
    assert_no_recorded_process_leaks()
    (root / "done").write_text(json.dumps(counts))
finally:
    if "probe" in owned:
        reap_if_needed(owned["probe"], True)
    if "outer" in owned:
        reap_if_needed(owned["outer"], True)
    reap_if_needed(canary, True)
'''


HARNESS = r'''
import ctypes, json, os, signal, subprocess, sys, time
from pathlib import Path
kind, operation, tools, root_text = sys.argv[1:]
root = Path(root_text)
libc = ctypes.CDLL(None, use_errno=True)
if libc.prctl(36, 1, 0, 0, 0) != 0:
    raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")


def stat(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), fields[0].decode()


def recorded():
    for name in ("api", "outer", "inner", "canary", "probe", "victim"):
        path = root / name
        if path.exists():
            pid, start = (int(value) for value in path.read_text().split())
            yield pid, start


def kill_recorded():
    for pid, start in recorded():
        value = stat(pid)
        if value is not None and value[0] == start and value[1] != "Z":
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


def reap_all():
    killed = False
    deadline = time.monotonic() + 3
    while True:
        try:
            pid, _status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid:
            continue
        if time.monotonic() >= deadline:
            if killed:
                raise AssertionError("subreaper harness could not reap its tree")
            kill_recorded()
            killed = True
            deadline = time.monotonic() + 3
        time.sleep(0.01)


api = subprocess.Popen(
    [sys.executable, str(root / "api_driver.py"), kind, operation, tools, str(root)],
    stdin=subprocess.DEVNULL)
(root / "api").write_text(f"{api.pid} {stat(api.pid)[0]}")
try:
    try:
        api.wait(timeout=12)
    except subprocess.TimeoutExpired:
        raise AssertionError("ambiguous-wait API driver timed out")
    if api.returncode != 0:
        raise AssertionError(f"API driver failed with {api.returncode}")
    if not (root / "done").exists():
        raise AssertionError("API driver returned without negative-control proof")
finally:
    if api.poll() is None:
        api.kill()
    try:
        api.wait(timeout=3)
    except subprocess.TimeoutExpired:
        pass
    kill_recorded()
    reap_all()
'''


@pytest.mark.parametrize("kind", ("body", "stage"))
@pytest.mark.parametrize("operation", ("keyboard", "exit", "identity", "capability", "unsafe"))
def test_real_wait_faults_never_return_to_numeric_pid(tmp_path, kind, operation):
    (tmp_path / "api_driver.py").write_text(API_DRIVER)
    process = subprocess.Popen(
        [sys.executable, "-c", HARNESS, kind, operation,
         str(PROJECT / "tools"), str(tmp_path)],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        start_new_session=True)
    try:
        _stdout, stderr = process.communicate(timeout=18)
        assert process.returncode == 0, stderr.decode("utf-8", "replace")
        counts = json.loads((tmp_path / "done").read_text())
        assert (tmp_path / "old-numeric-control").exists()
        assert counts["numeric_after_revoke"] == 0
        if operation == "unsafe":
            assert (tmp_path / "numeric-inner").read_text() == "waitpid"
            assert (tmp_path / "unsafe-executed").exists()
        else:
            assert not (tmp_path / "numeric-inner").exists()
        if operation in ("keyboard", "exit", "unsafe"):
            assert counts["raw_reaped"] == 1
            assert (tmp_path / "raw-reaped").exists()
        if operation in ("keyboard", "exit", "identity"):
            assert counts["pidfd_waits"] > 0
    finally:
        ownership.cleanup(process, tmp_path)
