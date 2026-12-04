#!/usr/bin/env python3
"""Fail-closed liveness, timeout, environment, and durability helpers for attempts."""
import fcntl
import math
import os
from pathlib import Path
import re
import tempfile
import time

from closeout_process_supervisor import run_supervised
from _closeout_zip import sealed_context

LOCK_TIMEOUT_ENV = "CLOSEOUT_ATTEMPT_LOCK_TIMEOUT"
BODY_TIMEOUT_ENV = "CLOSEOUT_RUN_BODY_TIMEOUT"
OWNER_PID_ENV = "CLOSEOUT_ATTEMPT_OWNER_PID"
OWNER_START_ENV = "CLOSEOUT_ATTEMPT_OWNER_START"
DEFAULT_LOCK_TIMEOUT = 30.0
DEFAULT_BODY_TIMEOUT = 300.0
MAX_TECHNICAL_TIMEOUT = 86400.0
BODY_TIMEOUT_STATUS = 124
SAFE_PATH = "/usr/local/bin:/usr/bin:/bin"


def technical_timeout(name, default):
    """Parse a finite resource-guard timeout; never derive it from evidence limits."""
    text = os.environ.get(name)
    if text is None:
        return default
    if not re.fullmatch(r"(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)", text):
        raise RuntimeError(f"invalid_technical_timeout={name}")
    value = float(text)
    if not math.isfinite(value) or not 0 < value <= MAX_TECHNICAL_TIMEOUT:
        raise RuntimeError(f"invalid_technical_timeout={name}")
    return value


def flock_exclusive(descriptor, timeout):
    """Wait without an unbounded flock critical section or an indefinite wait."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return
        except InterruptedError:
            continue
        except BlockingIOError as exc:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError("attempt_lock_technical_timeout") from exc
            time.sleep(min(0.05, remaining))


def process_identity(pid):
    """Return Linux process start time and state, rejecting malformed proc data."""
    if type(pid) is not int or pid < 1:
        raise RuntimeError("attempt_owner_pid_invalid")
    try:
        data = Path(f"/proc/{pid}/stat").read_bytes()
        _left, separator, rest = data.rpartition(b") ")
        if not separator:
            raise ValueError("missing proc command boundary")
        fields = rest.split()
        if len(fields) <= 19 or not re.fullmatch(rb"[0-9]+", fields[19]):
            raise ValueError("missing proc start time")
        return int(fields[19]), fields[0].decode("ascii")
    except FileNotFoundError:
        return None
    except ProcessLookupError:
        return None
    except (ValueError, UnicodeError, OSError) as exc:
        raise RuntimeError("attempt_owner_liveness_unverifiable") from exc


def declared_owner_identity():
    """Bind an attempt to its runner PID and immutable proc start identity."""
    pid_text = os.environ.get(OWNER_PID_ENV)
    if pid_text is None:
        pid = os.getpid()
    elif re.fullmatch(r"[1-9][0-9]*", pid_text):
        pid = int(pid_text)
    else:
        raise RuntimeError("attempt_owner_pid_invalid")
    identity = process_identity(pid)
    if identity is None:
        raise RuntimeError("attempt_owner_pid_not_live")
    start, state = identity
    if state == "Z":
        raise RuntimeError("attempt_owner_pid_not_live")
    start_text = os.environ.get(OWNER_START_ENV)
    if start_text is not None and start_text != str(start):
        raise RuntimeError("attempt_owner_start_mismatch")
    return pid, start


def owner_is_dead(state):
    """False means alive; unknown legacy identity fails closed instead of recovering."""
    if "owner_pid" not in state or "owner_start" not in state:
        return False
    identity = process_identity(state["owner_pid"])
    if identity is None:
        return True
    start, process_state = identity
    return process_state == "Z" or start != state["owner_start"]


def fsync_directory(path):
    descriptor = os.open(Path(path), os.O_RDONLY | os.O_DIRECTORY |
                         getattr(os, "O_NOFOLLOW", 0))
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def fsync_ancestors(path):
    """Persist a directory entry and each existing ancestor through filesystem root."""
    current = Path(path).resolve(strict=True)
    while True:
        fsync_directory(current)
        if current.parent == current:
            return
        current = current.parent


def safe_body_environment():
    """Only non-secret deterministic body inputs and the sealed execution context."""
    environment = {"PATH": SAFE_PATH, "LC_ALL": "C.UTF-8", "LANG": "C.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1", "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0"}
    environment.update(sealed_context(os.environ))
    return environment


def execute_body(script, stage, cwd, timeout):
    """Capture only after a dedicated subreaper has reaped every descendant."""
    context = sealed_context(os.environ)
    execution = f"/proc/self/fd/{context['CLOSEOUT_RUN_STAGE_FD']}" \
        if context else str(script)
    with tempfile.TemporaryFile(prefix="closeout-attempt-") as captured:
        returncode, timed_out = run_supervised(
            ("/bin/bash", execution, "--body", stage), cwd, timeout,
            safe_body_environment(), captured.fileno())
        captured.seek(0)
        output = captured.read()
    status = BODY_TIMEOUT_STATUS if timed_out else (
        returncode if returncode >= 0 else 128 - returncode)
    return status, output, timed_out
