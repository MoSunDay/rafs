#!/usr/bin/env python3
"""Staged capture nested below a dedicated per-call outer reaper."""
import math
import os
from pathlib import Path
import re
import selectors
import signal
import subprocess
import sys
import time

import closeout_process_supervisor as common
from closeout_runlib import python_command
from _closeout_zip import logical_tool_path, sealed_fds
import _closeout_pidfd_wait as pidfd_wait

DEFAULT_TIMEOUT = 300.0
PARENT_GRACE = common.PARENT_GRACE
MAX_RESULT_BYTES = common.MAX_RESULT_BYTES
FAULT_ENV = "CLOSEOUT_STAGE_SUPERVISOR_TEST_FAULT"


def _failure(message, cause=None):
    error = RuntimeError(message)
    if cause is not None:
        error.__cause__ = cause
    return error


def _close_fd(descriptor):
    if descriptor is None or descriptor < 0:
        return
    try:
        os.close(descriptor)
    except OSError:
        # Used only by the post-fork exec child, whose exit closes every FD.
        pass


def _spawn_stage(command, cwd, result_fd, cancel_fd):
    """Exec only the stage in a new session; internal IPC never leaks to it."""
    pid = os.fork()
    if pid == 0:
        try:
            _close_fd(result_fd)
            _close_fd(cancel_fd)
            os.setsid()
            os.chdir(cwd)
            signal.signal(signal.SIGPIPE, signal.SIG_DFL)
            os.execvpe(command[0], list(command), os.environ)
        except BaseException:
            os._exit(127)
    return pid


def _emergency_reap(root, children):
    """Kill/reap every generation and propagate observation or wait failures."""
    common._kill_descendants(root, children, "stage_supervisor_descendant_cleanup_failed")


def _drain_descendants(root, children, leader_pid, leader_status):
    """TERM, then KILL, newly adopted generations until waitpid says ECHILD."""
    phase, number = 1, signal.SIGTERM
    escalate_at = time.monotonic() + common.TERM_GRACE
    while True:
        leader_status, empty = common._reap(children, leader_pid, leader_status)
        if empty:
            if leader_status is None:
                raise _failure("stage_supervisor_leader_status_unverifiable")
            return leader_status
        common._track_direct_children(root, children)
        common._signal_children(children, number, phase)
        leader_status, empty = common._reap(children, leader_pid, leader_status)
        if empty:
            if leader_status is None:
                raise _failure("stage_supervisor_leader_status_unverifiable")
            return leader_status
        if phase == 1 and time.monotonic() >= escalate_at:
            phase, number = 2, signal.SIGKILL
        time.sleep(common.POLL_INTERVAL)


def _supervise(command, cwd, timeout, result_fd, cancel_fd):
    """Original stage inner protocol; spawn is inside the emergency ownership scope."""
    if not math.isfinite(timeout) or timeout <= 0:
        raise _failure("stage_supervisor_timeout_invalid")
    pidfd_wait.require_linux_capabilities()
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    os.set_blocking(cancel_fd, False)
    common._set_subreaper()
    root, children, leader_pid = os.getpid(), {}, None
    try:
        leader_pid = _spawn_stage(command, cwd, result_fd, cancel_fd)
        common._track_direct_children(root, children)
        if leader_pid not in children:
            raise _failure("stage_supervisor_leader_identity_unverifiable")
        if os.environ.get(FAULT_ENV) == "interrupt":
            raise KeyboardInterrupt()
        deadline = time.monotonic() + timeout
        leader_status, timed_out, cancelled = None, False, False
        while leader_status is None:
            leader_status, _empty = common._reap(children, leader_pid, leader_status)
            if leader_status is not None:
                break
            if common._cancel_requested(cancel_fd):
                cancelled = True
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break
            time.sleep(min(common.POLL_INTERVAL, remaining))
        leader_status = _drain_descendants(root, children, leader_pid, leader_status)
        if cancelled:
            raise _failure("stage_supervisor_interrupted")
        return {"returncode": leader_status, "timed_out": timed_out}
    except BaseException as exc:
        try:
            _emergency_reap(root, children)
        except BaseException as cleanup_exc:
            error = common._nested_cleanup_error(
                "stage_supervisor_descendant_cleanup_failed", exc, cleanup_exc)
            raise error from cleanup_exc
        raise


def _decode_result(data):
    """Reuse the strict wire decoder, but expose a stage-specific error boundary."""
    try:
        return common._decode_result(data)
    except RuntimeError as exc:
        if str(exc) == "run_body_supervisor_result_invalid":
            raise _failure("stage_supervisor_result_invalid", exc) from exc
        raise


def _read_ready(descriptor, sink, limit=None):
    try:
        chunk = os.read(descriptor, 65536)
    except (BlockingIOError, InterruptedError):
        return True
    if not chunk:
        return False
    sink.extend(chunk)
    if limit is not None and len(sink) > limit:
        raise _failure("stage_supervisor_result_invalid")
    return True


def _collect(outer, result_fd, stdout_fd, stderr_fd, deadline, outer_status=None):
    """Drain public pipes concurrently while waiting only for the specific outer."""
    streams = {stdout_fd: bytearray(), stderr_fd: bytearray(), result_fd: bytearray()}
    for descriptor in streams:
        os.set_blocking(descriptor, False)
    with selectors.DefaultSelector() as selector:
        for descriptor in streams:
            selector.register(descriptor, selectors.EVENT_READ)
        active = set(streams)
        while True:
            if outer_status is None:
                outer_status = pidfd_wait.terminal_status(outer)
            if outer_status is None:
                outer_status = common._poll_outer(outer, None)
            capture_active = bool(active - {result_fd})
            if (outer_status is not None and result_fd not in active and
                    (outer_status != 0 or not capture_active)):
                break
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                raise _failure("stage_supervisor_cleanup_timeout")
            timeout = common.POLL_INTERVAL if remaining is None else \
                min(common.POLL_INTERVAL, max(0.0, remaining))
            events = selector.select(timeout) if active else []
            for key, _mask in events:
                descriptor = key.fd
                limit = MAX_RESULT_BYTES if descriptor == result_fd else None
                if not _read_ready(descriptor, streams[descriptor], limit):
                    selector.unregister(descriptor)
                    active.remove(descriptor)
            if not events and not active:
                time.sleep(timeout)
        # A failed outer needs no EOF from an unverified capture writer.
        if outer_status != 0:
            for descriptor in (stdout_fd, stderr_fd):
                while descriptor in active:
                    try:
                        chunk = os.read(descriptor, 65536)
                    except (BlockingIOError, InterruptedError):
                        break
                    if not chunk:
                        break
                    streams[descriptor].extend(chunk)
    return (bytes(streams[stdout_fd]), bytes(streams[stderr_fd]),
            bytes(streams[result_fd]), outer_status)


def _reap_outer_after_collect_failure(outer, status, errors):
    """Use cached terminal status or the same owning-parent pidfd reaper."""
    if status is None:
        status = pidfd_wait.terminal_status(outer)
    if status is None:
        status = common._reap_outer_owned(outer, errors)
    return status


def _abort_helper(outer, cancel_fd, result_fd, stdout_fd, stderr_fd, outer_status=None,
                  recover=False):
    """Cancel, drain/reap despite exits, and never abandon an unreaped outer."""
    status = outer_status
    if status is None:
        status = pidfd_wait.terminal_status(outer)
    elif pidfd_wait.terminal_status(outer) is None:
        pidfd_wait.remember_terminal(outer, status)
    requested = status is None
    errors = []
    collection_interrupts = 0
    try:
        if cancel_fd is not None and cancel_fd >= 0:
            os.close(cancel_fd)
    except BaseException as exc:
        common._record_cleanup_error(errors, exc)
    if recover and status is None:
        # A stopped outer can leave a no-deadline collector blocked on its pipes.
        # Settle direct-child ownership first; ECHILD/absence remains an error.
        status = common._reap_outer_owned(outer, errors)
    while not (recover and status is None):
        try:
            _out, _err, _data, status = _collect(
                outer, result_fd, stdout_fd, stderr_fd, None, status)
            if status is None:
                status = _reap_outer_after_collect_failure(outer, status, errors)
            break
        except (KeyboardInterrupt, SystemExit) as exc:
            # A terminal status cached inside _collect survives later read faults.
            status = pidfd_wait.terminal_status(outer)
            common._record_cleanup_error(errors, exc)
            collection_interrupts += 1
            if status is not None:
                break
            if collection_interrupts >= common.MAX_CLEANUP_ERRORS:
                status = _reap_outer_after_collect_failure(outer, status, errors)
                break
        except BaseException as exc:
            # A broken collector must not strand the direct child it failed to observe.
            common._record_cleanup_error(errors, exc)
            status = _reap_outer_after_collect_failure(outer, status, errors)
            break
    if requested and (status is None or status != 0):
        common._record_cleanup_error(
            errors, _failure("stage_supervisor_helper_cleanup_failed"))
    if errors:
        raise common._errors_failure(
            "stage_supervisor_helper_cleanup_failed", errors) from errors[0]
    return status


def run_stage_supervised(command, cwd, timeout, environment, pass_fds=()):
    """Return CompletedProcess only after the outer proves complete cleanup."""
    if (not command or not math.isfinite(timeout) or timeout <= 0 or
            not isinstance(environment, dict)):
        raise _failure("stage_supervisor_arguments_invalid")
    pidfd_wait.require_linux_capabilities()
    outer_state = pidfd_wait.initial_outer_state()
    pairs = common._open_pipes(6)
    (result_read, result_write), (control_read, control_write), \
        (inner_read, inner_write), (cancel_read, cancel_write), \
        (stdout_read, stdout_write), (stderr_read, stderr_write) = pairs
    all_fds = tuple(fd for pair in pairs for fd in pair)
    try:
        helper = str(logical_tool_path(__file__))
        arguments = list(python_command(helper, str(inner_write), str(cancel_read),
                                        repr(timeout), os.fspath(cwd), "--", *command,
                                        environment=environment))
        inherited = (inner_write, cancel_read, *tuple(pass_fds), *sealed_fds(environment))
        inherited = tuple(dict.fromkeys(inherited))
        outer = os.fork()
    except BaseException as exc:
        common._close_finally(all_fds, primary=exc)
        raise
    if outer == 0:
        try:
            common._close_many((result_read, control_write, stdout_read, stderr_read))
            code = common._outer_entry(
                result_write, arguments, environment, inherited, control_read,
                inner_read, inner_write, cancel_read, cancel_write,
                stdout_write, stderr_write, False,
                "stage_supervisor_helper_failed", "stage_supervisor_outer_cleanup_failed",
                "stage_supervisor_helper_failed")
        except BaseException:
            code = 1
        os._exit(code)
    outer_state = pidfd_wait.prebind_outer(
        outer_state, outer, common._proc_identity,
        on_failure=lambda: common._close_finally(all_fds))
    child_fds = (result_write, control_read, inner_read, inner_write,
                 cancel_read, cancel_write, stdout_write, stderr_write)
    outer_status = None
    primary = None
    try:
        try:
            try:
                common._close_finally(child_fds)
            finally:
                child_fds = ()
            pidfd_wait.require_pidfd(outer_state)
            if outer_state.get("prebind_error") is not None:
                raise outer_state["prebind_error"]
            stdout, stderr, data, outer_status = _collect(
                outer_state, result_read, stdout_read, stderr_read,
                time.monotonic() + timeout + common.TERM_GRACE + PARENT_GRACE)
            if outer_status != 0:
                if data:
                    _decode_result(data)
                raise _failure("stage_supervisor_helper_failed")
            returncode, timed_out = _decode_result(data)
        except BaseException as exc:
            try:
                common._close_finally(child_fds, primary=exc)
            finally:
                child_fds = ()
                abort_control = control_write
                control_write = -1
                try:
                    pidfd_wait.require_pidfd(outer_state)
                    _abort_helper(outer_state, abort_control, result_read,
                                  stdout_read, stderr_read, outer_status, True)
                except BaseException as cleanup_exc:
                    common._preserve_original_error(cleanup_exc, exc)
                    raise
            raise
        if timed_out:
            returncode = 124
        return subprocess.CompletedProcess(command, returncode, stdout, stderr)
    except BaseException as exc:
        primary = exc
        raise
    finally:
        common._close_finally((*child_fds, result_read, control_write,
                               stdout_read, stderr_read), (outer_state,),
                              primary=primary)


def run_supervised(command, cwd, timeout, environment, pass_fds=()):
    """Compatibility spelling for callers shared with the body supervisor."""
    return run_stage_supervised(command, cwd, timeout, environment, pass_fds)


def _main(argv):
    if len(argv) < 7 or argv[5] != "--":
        return 2
    result_fd, cancel_fd = int(argv[1]), int(argv[2])
    try:
        result = _supervise(argv[6:], argv[4], float(argv[3]), result_fd, cancel_fd)
    except BaseException as exc:
        name = str(exc) if re.fullmatch(r"[a-z0-9_]+", str(exc)) else \
            "stage_supervisor_interrupted"
        result = {"error": name}
    if os.environ.get(FAULT_ENV) == "result-corrupt":
        result = {"returncode": 0, "timed_out": False, "untrusted": True}
    if os.environ.get(FAULT_ENV) == "result-fd":
        _close_fd(result_fd)
    try:
        common._write_result(result_fd, result)
    except OSError:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(_main(sys.argv))
