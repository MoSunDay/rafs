"""Real outer-reaper negative controls for crashed, stopped, and orphaned calls."""
import json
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
def ready(name):
    stat = Path("/proc/self/stat").read_bytes().rpartition(b") ")[2].split()
    (root / name).write_text(f"{os.getpid()} {stat[19].decode()}")
def live(name):
    ready(name)
    time.sleep(2)
    (root / (name + ".survived")).write_text("bad")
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
import ctypes, json, os, signal, sys, time
from pathlib import Path
kind, action, tools, root_text = sys.argv[1:]
root = Path(root_text)
sys.path.insert(0, tools)
import closeout_process_supervisor as common
from closeout_runlib import public_environment
if kind == "stage":
    import closeout_stage_supervisor as supervisor
else:
    supervisor = common
common.PARENT_GRACE = 0.15
if kind == "stage":
    supervisor.PARENT_GRACE = 0.15
api_pid = os.getpid()
libc = ctypes.CDLL(None, use_errno=True)

def identity(pid):
    fields = Path(f"/proc/{pid}/stat").read_bytes().rpartition(b") ")[2].split()
    return int(fields[19])

def record(name, pid):
    (root / name).write_text(f"{pid} {identity(pid)}")

def subreaper():
    value = ctypes.c_int()
    if libc.prctl(37, ctypes.byref(value), 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "PR_GET_CHILD_SUBREAPER")
    return value.value

if subreaper() != 0:
    raise AssertionError("test API parent unexpectedly started as subreaper")
real_fork = common.os.fork
real_waitpid = common.os.waitpid
real_kill = common.os.kill
real_popen = common.subprocess.Popen

def checked_fork():
    pid = real_fork()
    if pid:
        record("outer", pid)
    return pid

def checked_waitpid(pid, options=0):
    if os.getpid() == api_pid and pid == -1:
        raise AssertionError("API parent called waitpid(-1)")
    return real_waitpid(pid, options)

def checked_popen(*args, **kwargs):
    if subreaper() != 1:
        raise AssertionError("inner spawned before outer became subreaper")
    process = real_popen(*args, **kwargs)
    record("inner", process.pid)
    return process

def checked_kill(pid, number):
    if os.getpid() == api_pid and (root / "outer").exists():
        outer = int((root / "outer").read_text().split()[0])
        if pid == outer:
            if number == signal.SIGKILL:
                raise AssertionError("API parent killed its outer")
            if number == signal.SIGCONT:
                (root / "outer-continued").write_text("continued")
    return real_kill(pid, number)

def process_state(pid):
    fields = Path(f"/proc/{pid}/stat").read_bytes().rpartition(b") ")[2].split()
    return fields[0].decode("ascii")

def await_state(pid, expected):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            state = process_state(pid)
        except FileNotFoundError:
            raise AssertionError(f"process {pid} exited before state {expected}")
        if state in expected:
            return
        time.sleep(0.005)
    raise AssertionError(f"process {pid} never reached state {expected}")

common.os.fork = checked_fork
common.os.waitpid = checked_waitpid
common.os.kill = checked_kill
common.subprocess.Popen = checked_popen

def await_tree():
    deadline = time.monotonic() + 5
    names = ("inner", "leader", "parent", "child")
    while not all((root / name).exists() for name in names):
        if time.monotonic() >= deadline:
            raise RuntimeError("test_tree_ready_timeout")
        time.sleep(0.005)
    return int((root / "inner").read_text().split()[0])

intervened = False

def intervene(*args, **kwargs):
    global intervened
    if intervened:
        if kind == "stage":
            return original_collect(*args, **kwargs)
        return original_wait(*args, **kwargs)
    intervened = True
    inner = await_tree()
    if action == "stop":
        os.kill(inner, signal.SIGSTOP)
        await_state(inner, {"T", "t"})
        args = list(args)
        # Let the real public technical-deadline path request cancellation.
        args[4 if kind == "stage" else 1] = time.monotonic() + 0.05
        if kind == "stage":
            return original_collect(*args, **kwargs)
        return original_wait(*args, **kwargs)
    if action == "outer-stop":
        outer = int((root / "outer").read_text().split()[0])
        os.kill(outer, signal.SIGSTOP)
        await_state(outer, {"T", "t"})
        # A crashed inner plus escaped descendants forces post-CONT tree cleanup.
        os.kill(inner, signal.SIGKILL)
        if kind == "stage":
            return original_collect(*args, **kwargs)
        return original_wait(*args, **kwargs)
    if action == "orphan":
        os._exit(0)  # Kernel closes the only parent cancellation writer.
    os.kill(inner, signal.SIGKILL)
    if kind == "stage":
        return original_collect(*args, **kwargs)
    return original_wait(*args, **kwargs)

if kind == "stage":
    original_collect = supervisor._collect
    supervisor._collect = intervene
else:
    original_wait = common._wait_outer_until
    common._wait_outer_until = intervene
command = (sys.executable, "-c", (root / "tree.py").read_text(), str(root))
try:
    if kind == "stage":
        result = supervisor.run_stage_supervised(command, root, 5, public_environment())
    else:
        with (root / "capture").open("w+b") as captured:
            result = common.run_supervised(command, root, 5, public_environment(),
                                           captured.fileno())
except RuntimeError as exc:
    expected = {
        "stop": "stage_supervisor_cleanup_timeout" if kind == "stage" else
                "run_body_descendant_cleanup_timeout",
        "crash": "stage_supervisor_helper_failed" if kind == "stage" else
                 "run_body_supervisor_failed",
        "outer-stop": "stage_supervisor_helper_failed" if kind == "stage" else
                      "run_body_supervisor_failed",
    }
    if action == "orphan" or str(exc) != expected[action]:
        raise AssertionError(f"unexpected {kind}/{action} error: {exc!r}")
else:
    if action != "orphan":
        raise AssertionError(f"inner {action} unexpectedly returned {result!r}")
if action != "orphan":
    outer = int((root / "outer").read_text().split()[0])
    try:
        real_waitpid(outer, os.WNOHANG)
    except ChildProcessError:
        pass
    else:
        raise AssertionError("API returned before reaping its outer")
    if action == "outer-stop" and not (root / "outer-continued").exists():
        raise AssertionError("API did not resume its stopped outer")
if subreaper() != 0:
    raise AssertionError("API parent became a subreaper")
(root / "driver-done").write_text(json.dumps({"kind": kind, "action": action}))
'''


SPAWN_DRIVER = r'''
import os, signal, sys, time
from pathlib import Path
root = Path(sys.argv[2])
sys.path.insert(0, sys.argv[1])
import closeout_process_supervisor as common
import closeout_stage_supervisor as stage
result_read, result_write = os.pipe()
cancel_read, cancel_write = os.pipe()
def broken_spawn(*_args):
    pid = os.fork()
    if pid == 0:
        os.setsid()
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        time.sleep(30)
        os._exit(0)
    stat = Path(f"/proc/{pid}/stat").read_bytes().rpartition(b") ")[2].split()
    (root / "spawn-child").write_text(f"{pid} {stat[19].decode()}")
    raise RuntimeError("injected_spawn_return_gap")
stage._spawn_stage = broken_spawn
try:
    try:
        stage._supervise(("/bin/true",), root, 5, result_write, cancel_read)
    except RuntimeError as exc:
        if str(exc) != "injected_spawn_return_gap":
            raise
    else:
        raise AssertionError("spawn fault was lost")
    try:
        common.os.waitpid(-1, os.WNOHANG)
    except ChildProcessError:
        pass
    else:
        raise AssertionError("emergency reap left a child")
finally:
    for descriptor in (result_read, result_write, cancel_read, cancel_write):
        os.close(descriptor)
'''


def identity(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    fields = data.rpartition(b") ")[2].split()
    return int(fields[19]), fields[0].decode("ascii")


def read_identity(path):
    pid, start = (int(value) for value in path.read_text().split())
    return pid, start


def wait_gone(pid, start, allow_zombie=False):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        current = identity(pid)
        if current is None or current[0] != start or (allow_zombie and current[1] == "Z"):
            return
        time.sleep(0.01)
    raise AssertionError(f"process remains after outer cleanup: {pid} {identity(pid)}")


def kill_if_needed(pid, start):
    current = identity(pid)
    if current is not None and current[0] == start and current[1] != "Z":
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


@pytest.mark.parametrize("kind", ("body", "stage"))
@pytest.mark.parametrize("action", ("stop", "crash", "outer-stop", "orphan"))
def test_outer_cleans_multigeneration_tree_for_inner_failure_or_parent_death(
        tmp_path, kind, action):
    (tmp_path / "tree.py").write_text(TREE_SOURCE, encoding="utf-8")
    completed = subprocess.run(
        [sys.executable, "-c", DRIVER, kind, action, str(PROJECT / "tools"), str(tmp_path)],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=False)
    assert completed.returncode == 0, completed.stderr.decode("utf-8", "replace")
    names = ("outer", "inner", "leader", "parent", "child")
    processes = {name: read_identity(tmp_path / name) for name in names}
    try:
        for name, (pid, start) in processes.items():
            wait_gone(pid, start, allow_zombie=action == "orphan" and name == "outer")
        assert not list(tmp_path.glob("*.survived"))
        if action == "orphan":
            assert not (tmp_path / "driver-done").exists()
        else:
            assert json.loads((tmp_path / "driver-done").read_text())["action"] == action
    finally:
        for pid, start in processes.values():
            kill_if_needed(pid, start)


def test_stage_spawn_return_gap_is_covered_by_emergency_reap(tmp_path):
    completed = subprocess.run(
        [sys.executable, "-c", SPAWN_DRIVER, str(PROJECT / "tools"), str(tmp_path)],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=10, check=False)
    assert completed.returncode == 0, completed.stderr.decode("utf-8", "replace")
    pid, start = read_identity(tmp_path / "spawn-child")
    try:
        wait_gone(pid, start)
    finally:
        kill_if_needed(pid, start)
