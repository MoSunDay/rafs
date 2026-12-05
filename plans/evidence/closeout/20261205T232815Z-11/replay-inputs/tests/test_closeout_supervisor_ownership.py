"""Real-process ownership controls for independent outer recovery."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

import pytest

PROJECT = Path(__file__).resolve().parents[1]

TREE_SOURCE = r'''
import os, signal, sys, time
from pathlib import Path
root = Path(sys.argv[1])
signal.signal(signal.SIGTERM, signal.SIG_IGN)
def identity():
    fields = Path("/proc/self/stat").read_bytes().rpartition(b") ")[2].split()
    return f"{os.getpid()} {fields[19].decode()}"
def ready(name):
    (root / name).write_text(identity())
def live(name):
    ready(name)
    time.sleep(30)
ready("leader")
if os.fork() > 0:
    while not (root / "parent").exists() or not (root / "child").exists():
        time.sleep(0.005)
    live("leader")
os.setsid()
if os.fork() > 0:
    os._exit(0)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
if os.fork() == 0:
    live("child")
live("parent")
'''

DRIVER = r'''
import json, os, signal, sys, time
from pathlib import Path
kind, fault, mode, tools, root_text = sys.argv[1:]
root = Path(root_text)
sys.path.insert(0, tools)
import closeout_process_supervisor as common
from closeout_runlib import public_environment
import closeout_stage_supervisor as stage
api_pid = os.getpid()
owned = {}
counts = {"primary": 0, "backup": 0}
real_waitpid = os.waitpid
real_kill = os.kill
real_fork = common.os.fork
real_popen = common.subprocess.Popen
real_backup = common._backup_reap_outer
real_primary_reap = common._reap_outer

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

def recording_fork():
    pid = real_fork()
    if pid:
        owned["outer"] = pid
        record("outer", pid)
    else:
        owned["outer"] = os.getpid()
    return pid

def recording_popen(arguments, *args, **kwargs):
    process = real_popen(arguments, *args, **kwargs)
    if os.getpid() == owned.get("outer"):
        record("inner", process.pid)
    return process

def await_tree():
    deadline = time.monotonic() + 5
    names = ("inner", "leader", "parent", "child")
    while not all((root / name).exists() for name in names):
        if time.monotonic() >= deadline:
            raise AssertionError("tree readiness timeout")
        time.sleep(0.005)

def await_state(pid, expected):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        value = stat(pid)
        if value is not None and value[2] in expected:
            return
        time.sleep(0.005)
    raise AssertionError(f"state timeout: {pid} {stat(pid)}")

prepared = False
def prepare(function, *args, **kwargs):
    global prepared
    if not prepared:
        await_tree()
        if fault == "sigcont":
            real_kill(owned["outer"], signal.SIGSTOP)
            await_state(owned["outer"], {"T", "t"})
        prepared = True
    return function(*args, **kwargs)

def faulty_waitpid(pid, options):
    if pid == owned.get("outer"):
        counts["primary"] += 1
        raise OSError("injected_primary_wait_failure")
    return real_waitpid(pid, options)

def faulty_kill(pid, number):
    if pid == owned.get("outer") and number == signal.SIGCONT:
        counts["primary"] += 1
        raise OSError("injected_primary_sigcont_failure")
    return real_kill(pid, number)

backup_faults = (KeyboardInterrupt(), SystemExit(9),
                 OSError("injected_transient_backup_failure"))
def checked_backup(state):
    counts["backup"] += 1
    pid = state["numeric_pid"]
    value = stat(pid)
    if (pid != owned.get("outer") or os.getpid() != api_pid or value is None or
            value[1] != api_pid or not state["pidfd_prebound"] or
            state["raw_pid_wait_allowed"]):
        raise AssertionError(f"backup ownership lost: {pid} {value}")
    if mode == "permanent":
        if counts["backup"] == 1:
            (root / "backup-entered").write_text(
                json.dumps({"api": api_pid, "outer": pid}))
        raise OSError("injected_permanent_backup_failure")
    if counts["backup"] <= len(backup_faults):
        raise backup_faults[counts["backup"] - 1]
    return real_backup(state)

recovery_faulted = False
def checked_primary(state):
    global recovery_faulted
    if not state["raw_pid_wait_allowed"] and not recovery_faulted:
        recovery_faulted = True
        raise OSError(f"injected_primary_{fault}_failure")
    return real_primary_reap(state)

def wait_gone(pid):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        value = stat(pid)
        if value is None:
            return
        if value[2] == "Z":
            raise AssertionError(f"zombie remains: {pid}")
        time.sleep(0.01)
    raise AssertionError(f"process remains: {pid} {stat(pid)}")

def exception_text(error):
    values = []
    seen = set()
    while error is not None and id(error) not in seen:
        seen.add(id(error))
        values.extend((repr(error), *getattr(error, "__notes__", ())))
        error = error.__cause__ or error.__context__
    return "\n".join(values)

common.os.fork = recording_fork
common.subprocess.Popen = recording_popen
common._backup_reap_outer = checked_backup
common._reap_outer = checked_primary
if fault == "wait":
    common._waitpid = faulty_waitpid
else:
    common.os.kill = faulty_kill
if kind == "stage":
    original = stage._collect
    stage._collect = lambda *args, **kwargs: prepare(original, *args, **kwargs)
    supervisor = stage
else:
    original = common._wait_outer_until
    common._wait_outer_until = lambda *args, **kwargs: prepare(original, *args, **kwargs)
    supervisor = common
command = (sys.executable, "-c", (root / "tree.py").read_text(), str(root))
try:
    if kind == "stage":
        result = supervisor.run_stage_supervised(command, root, 5, public_environment())
    else:
        with (root / "capture").open("w+b") as captured:
            result = supervisor.run_supervised(
                command, root, 5, public_environment(), captured.fileno())
except BaseException as exc:
    expected = ("stage_supervisor_helper_cleanup_failed" if kind == "stage" else
                "run_body_helper_cleanup_failed")
    if str(exc) != expected:
        raise AssertionError(f"unexpected operation error: {exc!r}")
    text = exception_text(exc)
    if f"injected_primary_{fault}_failure" not in text:
        raise AssertionError(f"primary failure was hidden: {text}")
else:
    raise AssertionError(f"injected operation unexpectedly succeeded: {result!r}")
if counts["primary"] == 0 or counts["backup"] < 4:
    raise AssertionError(f"faults did not fire: {counts}")
try:
    real_waitpid(owned["outer"], os.WNOHANG)
except ChildProcessError:
    pass
else:
    raise AssertionError("outer was not reaped by the API parent")
for name in ("inner", "leader", "parent", "child"):
    wait_gone(int((root / name).read_text().split()[0]))
wait_gone(owned["outer"])
(root / "done").write_text(json.dumps(counts))
'''
PERMANENT_HARNESS = r'''
import ctypes, json, os, signal, subprocess, sys, time
from pathlib import Path
kind, tools, root_text = sys.argv[1:]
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
    return int(fields[19]), int(fields[1]), fields[0].decode()
def kill_recorded():
    for name in ("outer", "inner", "leader", "parent", "child"):
        path = root / name
        if not path.exists():
            continue
        pid, start = (int(value) for value in path.read_text().split())
        value = stat(pid)
        if value is not None and value[0] == start and value[2] != "Z":
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
def reap_all():
    deadline = time.monotonic() + 5
    killed = False
    while True:
        try:
            pid, _status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid:
            continue
        if not killed and time.monotonic() >= deadline:
            kill_recorded()
            killed = True
            deadline = time.monotonic() + 5
        elif killed and time.monotonic() >= deadline:
            raise AssertionError("permanent harness could not reap its children")
        time.sleep(0.01)
api = subprocess.Popen(
    [sys.executable, str(root / "api_driver.py"), kind, "wait", "permanent",
     tools, str(root)], stdin=subprocess.DEVNULL)
(root / "api").write_text(f"{api.pid} {stat(api.pid)[0]}")
try:
    entered = root / "backup-entered"
    deadline = time.monotonic() + 8
    while not entered.exists() and api.poll() is None and time.monotonic() < deadline:
        time.sleep(0.01)
    if not entered.exists():
        raise AssertionError("permanent backup was not entered")
    value = json.loads(entered.read_text())
    time.sleep(0.15)
    outer = stat(value["outer"])
    if api.poll() is not None or value["api"] != api.pid:
        raise AssertionError("API returned after permanent backup failure")
    if outer is None or outer[1] != api.pid:
        raise AssertionError(f"outer ownership was relinquished: {outer}")
    (root / "permanent-verified").write_text("retained")
finally:
    if api.poll() is None:
        api.kill()
    api.wait()
    reap_all()
'''

def read_identity(path):
    pid, start = (int(value) for value in path.read_text().split())
    return pid, start


def identity(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), int(fields[1]), fields[0].decode()


def wait_gone(pid, start):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        current = identity(pid)
        if current is None or current[0] != start:
            return
        time.sleep(0.01)
    raise AssertionError(f"process remains after test cleanup: {pid} {identity(pid)}")


def reap_if_owned(pid):
    current = identity(pid)
    if current is not None and current[1] == os.getpid():
        try:
            os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            pass


def kill_if_needed(pid, start):
    current = identity(pid)
    if current is not None and current[0] == start and current[2] != "Z":
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    reap_if_owned(pid)


def launch(tmp_path, kind, fault, mode):
    (tmp_path / "tree.py").write_text(TREE_SOURCE)
    arguments = [sys.executable, "-c", DRIVER, kind, fault, mode,
                 str(PROJECT / "tools"), str(tmp_path)]
    if mode == "permanent":
        (tmp_path / "api_driver.py").write_text(DRIVER)
        arguments = [sys.executable, "-c", PERMANENT_HARNESS, kind,
                     str(PROJECT / "tools"), str(tmp_path)]
    return subprocess.Popen(
        arguments,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        start_new_session=True)


def cleanup(process, tmp_path):
    pending = None
    try:
        if process.poll() is None and (tmp_path / "api").exists():
            # Let the permanent harness reap its nested API and adopted outer.
            kill_if_needed(*read_identity(tmp_path / "api"))
            try:
                process.communicate(timeout=12)
            except subprocess.TimeoutExpired:
                pass
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                process.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate(timeout=5)
    except BaseException as exc:
        pending = exc
    finally:
        for stream in (process.stdout, process.stderr):
            if stream is not None:
                stream.close()
    names = ("api", "outer", "inner", "leader", "parent", "child", "canary")
    owned = []
    for name in names:
        path = tmp_path / name
        if path.exists():
            owned.append(read_identity(path))
    for pid, start in owned:
        kill_if_needed(pid, start)
    deadline = time.monotonic() + 5
    while owned:
        remaining = []
        for pid, start in owned:
            reap_if_owned(pid)
            current = identity(pid)
            if current is not None and current[0] == start:
                remaining.append((pid, start))
        owned = remaining
        if not owned:
            break
        if time.monotonic() >= deadline:
            raise AssertionError(f"test cleanup could not remove {owned}")
        time.sleep(0.01)
    if pending is not None:
        raise pending


@pytest.mark.parametrize("kind", ("body", "stage"))
def test_permanent_backup_failure_retains_ownership(tmp_path, kind):
    process = launch(tmp_path, kind, "wait", "permanent")
    try:
        _stdout, stderr = process.communicate(timeout=15)
        assert process.returncode == 0, stderr.decode("utf-8", "replace")
        assert (tmp_path / "permanent-verified").read_text() == "retained"
    finally:
        cleanup(process, tmp_path)
