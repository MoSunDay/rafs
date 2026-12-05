"""Negative controls for complete descendant cleanup and capture ordering."""
import os
from pathlib import Path
import shlex
import signal
import time

import pytest


def test_attempt_fixture_seals_pidfd_ownership_with_its_importers(attempt_env):
    _attempts, run = attempt_env
    import _closeout_pidfd_ownership as ownership
    import _closeout_pidfd_wait as wait
    import closeout_process_supervisor as supervisor

    installed = run / "tools/_closeout_pidfd_ownership.py"
    assert Path(ownership.__file__).resolve() == installed.resolve()
    assert wait.ownership is ownership
    assert supervisor.pidfd_ownership is ownership


ESCAPED_SOURCE = r'''
import os
import signal
import sys
import time
marker, ready, mode, delay = sys.argv[1:]
if os.fork() > 0:
    os._exit(0)
os.setsid()
if os.fork() > 0:
    os._exit(0)
if mode == "ignore":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
data = open("/proc/self/stat", "rb").read()
start = data.rpartition(b") ")[2].split()[19].decode("ascii")
with open(ready, "w") as stream:
    stream.write(f"{os.getpid()} {start} {os.getpgrp()} {os.getsid(0)}")
time.sleep(float(delay))
with open(marker, "w") as stream:
    stream.write("escaped descendant survived\n")
time.sleep(30)
'''

GROUP_SOURCE = r'''
import os
import signal
import sys
import time
marker, ready = sys.argv[1:]
def finish_on_term(_number, _frame):
    time.sleep(0.20)
    print("group_child_finished=true", flush=True)
    with open(marker, "w") as stream:
        stream.write("TERM handler completed\n")
    os._exit(0)
signal.signal(signal.SIGTERM, finish_on_term)
data = open("/proc/self/stat", "rb").read()
start = data.rpartition(b") ")[2].split()[19].decode("ascii")
with open(ready, "w") as stream:
    stream.write(f"{os.getpid()} {start} {os.getpgrp()} {os.getsid(0)}")
while True:
    time.sleep(1)
'''


def _process_identity(pid):
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
    except FileNotFoundError:
        return None
    _left, separator, rest = data.rpartition(b") ")
    assert separator
    fields = rest.split()
    return int(fields[19]), fields[0].decode("ascii")


def _wait_until_reaped(pid, start=None):
    if start is None:
        identity = _process_identity(pid)
        if identity is None:
            return
        start = identity[0]
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        identity = _process_identity(pid)
        if identity is None or identity[0] != start:
            return
        time.sleep(0.01)
    raise AssertionError(f"original descendant was not reaped: {pid}")


def _kill_original(pid, start):
    before = _process_identity(pid)
    if before is None or before[0] != start or before[1] == "Z":
        return
    try:
        descriptor = os.pidfd_open(pid)
    except ProcessLookupError:
        return
    try:
        after = _process_identity(pid)
        if after is not None and after[0] == start and after[1] != "Z":
            signal.pidfd_send_signal(descriptor, signal.SIGKILL)
    except ProcessLookupError:
        pass
    finally:
        os.close(descriptor)


def _ready(ready):
    pid, start, pgid, sid = (int(field) for field in
                             ready.read_text(encoding="ascii").split())
    return pid, start, pgid, sid


def _leader_pid(output):
    line = next(line for line in output.splitlines()
                if line.startswith(b"leader_pid="))
    return int(line.split(b"=", 1)[1])


def _escaped_script(script, marker, ready, mode, delay, timeout=False):
    command = (f"python3 -c {shlex.quote(ESCAPED_SOURCE)} "
               f"{shlex.quote(str(marker))} {shlex.quote(str(ready))} "
               f"{mode} {delay} &\n")
    ending = ("trap '' TERM\nwhile :; do sleep 1; done\n" if timeout else
              "printf 'leader_output=preserved\\n'\nexit 23\n")
    script.write_text("#!/bin/bash\n" + command +
                      f"while [ ! -s {shlex.quote(str(ready))} ]; do sleep 0.01; done\n"
                      "printf 'leader_pid=%s\\n' \"$$\"\n" + ending,
                      encoding="utf-8")


def test_normal_leader_exit_kills_background_group_and_preserves_result(
        attempt_env, tmp_path):
    _attempts, _run = attempt_env
    from closeout_attempt_runtime import execute_body
    marker = tmp_path / "background-survived"
    script = tmp_path / "body.sh"
    script.write_text(
        "#!/bin/bash\n"
        "(\n"
        "  sleep 0.35\n"
        f"  printf 'leaked\\n' > {shlex.quote(str(marker))}\n"
        ") &\n"
        "child=$!\n"
        "printf 'background_pid=%s\\nleader_output=preserved\\n' \"$child\"\n"
        "exit 23\n", encoding="utf-8")

    status, output, timed_out = execute_body(script, "environment", tmp_path, 5)

    assert status == 23
    assert timed_out is False
    assert b"leader_output=preserved\n" in output
    pid_line = next(line for line in output.splitlines()
                    if line.startswith(b"background_pid="))
    pid = int(pid_line.split(b"=", 1)[1])
    _wait_until_reaped(pid)
    time.sleep(0.45)
    assert not marker.exists(), "background child wrote after the leader returned"
    assert os.getpgid(os.getpid()) != pid


def test_double_fork_setsid_descendant_cannot_escape_or_hold_capture_open(
        attempt_env, tmp_path):
    _attempts, _run = attempt_env
    from closeout_attempt_runtime import execute_body
    marker, ready = tmp_path / "escaped-survived", tmp_path / "escaped-ready"
    script = tmp_path / "escaped-body.sh"
    _escaped_script(script, marker, ready, "default", "0.35")
    pid, start, pgid, sid = (0, 0, 0, 0)
    try:
        status, output, timed_out = execute_body(script, "environment", tmp_path, 5)
        pid, start, pgid, sid = _ready(ready)
        assert (status, timed_out) == (23, False)
        assert b"leader_output=preserved\n" in output
        assert pgid != _leader_pid(output) and sid != _leader_pid(output), \
            "descendant retained the leader process group/session"
        _wait_until_reaped(pid, start)
        time.sleep(0.45)
        assert not marker.exists(), "setsid/double-fork descendant survived TERM"
    finally:
        if pid:
            _kill_original(pid, start)


def test_group_member_late_term_exit_finishes_before_capture_close(
        attempt_env, tmp_path):
    _attempts, _run = attempt_env
    from closeout_attempt_runtime import execute_body
    marker, ready = tmp_path / "group-term-done", tmp_path / "group-ready"
    script = tmp_path / "group-body.sh"
    command = (f"python3 -c {shlex.quote(GROUP_SOURCE)} "
               f"{shlex.quote(str(marker))} {shlex.quote(str(ready))} &\n")
    script.write_text("#!/bin/bash\n" + command +
                      f"while [ ! -s {shlex.quote(str(ready))} ]; do sleep 0.01; done\n"
                      "printf 'leader_pid=%s\\nleader_output=preserved\\n' \"$$\"\n"
                      "exit 29\n", encoding="utf-8")
    pid, start, pgid, _sid = (0, 0, 0, 0)
    try:
        status, output, timed_out = execute_body(script, "environment", tmp_path, 5)
        pid, start, pgid, _sid = _ready(ready)
        assert (status, timed_out) == (29, False)
        assert pgid == _leader_pid(output)
        assert b"leader_output=preserved\n" in output
        assert b"group_child_finished=true\n" in output
        assert marker.exists(), "KILL raced the group member's delayed TERM exit"
        _wait_until_reaped(pid, start)
    finally:
        if pid:
            _kill_original(pid, start)


def test_timeout_is_real_124_after_killing_escaped_term_ignorer(
        attempt_env, tmp_path):
    _attempts, _run = attempt_env
    from closeout_attempt_runtime import execute_body
    marker, ready = tmp_path / "timeout-survived", tmp_path / "timeout-ready"
    script = tmp_path / "timeout-body.sh"
    _escaped_script(script, marker, ready, "ignore", "2.0", timeout=True)
    pid, start = 0, 0
    try:
        started = time.monotonic()
        status, output, timed_out = execute_body(script, "environment", tmp_path, 0.15)
        assert time.monotonic() - started < 8
        pid, start, _pgid, _sid = _ready(ready)
        assert (status, timed_out) == (124, True)
        assert b"leader_pid=" in output
        _wait_until_reaped(pid, start)
        assert not marker.exists()
    finally:
        if pid:
            _kill_original(pid, start)


def test_unverifiable_supervision_cannot_append_or_seal_success(
        attempt_env, monkeypatch):
    attempts, run = attempt_env
    import closeout_attempt_runtime as runtime
    attempts.begin("environment")
    before = (run / "raw/01-environment.txt").read_bytes()

    def uncertain(*_arguments):
        raise RuntimeError("run_body_descendant_cleanup_timeout")

    monkeypatch.setattr(runtime, "run_supervised", uncertain)
    with pytest.raises(RuntimeError, match="descendant_cleanup_timeout"):
        attempts.run_body("environment")
    assert (run / "raw/01-environment.txt").read_bytes() == before
    monkeypatch.setenv(attempts.BODY_STATUS_ENV, "0")
    assert attempts.finish("environment") != 0
    sealed = (run / "raw/01-environment.txt").read_bytes()
    assert b"exit_status=0\n" not in sealed
    assert b"formal_body_output_hex_begin\n" not in sealed
