#!/usr/bin/env python3
"""Dedicated Linux reapers: execution is bounded; cleanup waits fail-closed."""
import ctypes
import json
import math
import os
import re
import signal
import subprocess
import sys
import time

from closeout_runlib import python_command
from closeout_execution_snapshot import (
    attach_close_failure, safe_exception_repr, safe_exception_text)
from _closeout_supervisor_protocol import decode_result as _decode_result
from _closeout_supervisor_errors import (
    errors_failure as _errors_failure, failure as _failure,
    nested_cleanup_error as _nested_cleanup_error,
    preserve_original_error as _preserve_original_error)
from _closeout_zip import logical_tool_path, sealed_fds
import _closeout_pidfd_wait as pidfd_wait
import _closeout_pidfd_ownership as pidfd_ownership
import _closeout_supervisor_decisions as decisions

PR_SET_CHILD_SUBREAPER = 36
TERM_GRACE = 1.0
PARENT_GRACE = 5.0
POLL_INTERVAL = 0.01
MAX_RESULT_BYTES = 4096
MAX_CLEANUP_ERRORS = 32


def _proc_identity(pid):
    return pidfd_ownership.proc_identity(pid)


def _set_subreaper():
    """Make only the current dedicated outer or inner a child subreaper."""
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
        number = ctypes.get_errno()
        raise _failure("run_body_subreaper_unavailable",
                       OSError(number, os.strerror(number)))


def _close_record(record):
    return pidfd_ownership.close_record(record)


def _old_pidfd_gone(record):
    """ECHILD on the owned old pidfd proves consumption despite equal ticks."""
    try:
        pidfd_wait.wait_pidfd(
            record["pidfd"], os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return True
    return False


def _track_direct_children(root, children):
    """Open stable pidfds only for direct children of the dedicated root."""
    collisions = []
    try:
        names = os.listdir("/proc")
    except OSError as exc:
        raise _failure("run_body_descendant_scan_unverifiable", exc)
    for name in names:
        if not re.fullmatch(r"[1-9][0-9]*", name):
            continue
        pid = int(name)
        before = _proc_identity(pid)
        if before is None or before[1] != root:
            continue
        previous = children.get(pid)
        if previous is not None:
            equal_ticks = before[0] == previous["start"]
            if equal_ticks and not previous.get("wait_started"):
                continue
            if equal_ticks and not _old_pidfd_gone(previous):
                continue
            # Different ticks prove replacement.  Equal ticks are sufficient only
            # after the already-owned old pidfd reports ECHILD via WNOWAIT.
            collision = _failure("run_body_descendant_pid_identity_changed")
            if equal_ticks:
                collision.add_note(
                    "local identity diagnostic: old owned pidfd reported ECHILD; "
                    "equal /proc start-time ticks were not treated as identity")
            try:
                pidfd_wait.retire_stale_record(children, pid, _close_record)
            except BaseException as exc:
                collision.add_note(
                    f"stale pidfd close failure: {safe_exception_repr(exc)}")
            collisions.append(collision)
            if pid in children:
                # A close fault either retains the old owner or transfers it to
                # the explicit quarantine.  Never overwrite an attached owner.
                continue
        try:
            descriptor = os.pidfd_open(pid)
        except ProcessLookupError:
            continue
        except (AttributeError, OSError) as exc:
            raise _failure("run_body_pidfd_unavailable", exc)
        candidate = {"pidfd": descriptor, "pidfd_closed": False}
        try:
            after = _proc_identity(pid)
        except BaseException as exc:
            try:
                _close_record(candidate)
            except BaseException as close_exc:
                exc.add_note(f"new pidfd close failure: {safe_exception_repr(close_exc)}")
            raise
        if after is None or after[0] != before[0] or after[1] != root:
            _close_record(candidate)
            continue
        candidate.update({"start": after[0], "phase": 0})
        children[pid] = candidate
    if collisions:
        primary = collisions[0]
        for secondary in collisions[1:]:
            primary.add_note(
                f"additional descendant identity change: {safe_exception_repr(secondary)}")
            for note in getattr(secondary, "__notes__", ()):
                primary.add_note(f"additional identity cleanup detail: {note}")
        # Discovery and stale retirement are complete before this one-shot
        # failure.  The next cleanup pass can therefore make fresh progress.
        raise primary


def _reap(children, leader_pid, leader_status, observed=None, root=None):
    """Discover and reap through the shared interruption-safe pidfd machine."""
    root = os.getpid() if root is None else root
    return pidfd_wait.descendant_reap(
        children, leader_pid, leader_status,
        lambda: _track_direct_children(root, children), _close_record, observed)


def _signal_children(children, number, phase):
    """Signal exact tracked processes; pidfds cannot hit reused PIDs/PGIDs."""
    for record in children.values():
        if record["phase"] >= phase:
            continue
        try:
            signal.pidfd_send_signal(record["pidfd"], number)
        except ProcessLookupError:
            pass
        except InterruptedError:
            continue
        except (AttributeError, OSError) as exc:
            raise _failure("run_body_descendant_signal_failed", exc)
        record["phase"] = phase


def _close_many(descriptors, pidfd_records=()):
    """Close each owned descriptor once, including ambiguous-close quarantine."""
    errors = []
    for descriptor in dict.fromkeys(fd for fd in descriptors if fd is not None and fd >= 0):
        try:
            os.close(descriptor)
        except BaseException as exc:
            errors.append(exc)
    for record in pidfd_records:
        try:
            _close_record(record)
        except BaseException as exc:
            errors.append(exc)
    if errors:
        error = _failure("supervisor_fd_close_failed", errors[0])
        for secondary in errors[1:]:
            error.add_note(
                f"additional owned fd close failure: {safe_exception_repr(secondary)}")
        raise error from errors[0]


def _close_finally(descriptors, pidfd_records=(), primary=None):
    """Close owned FDs, retaining only this invocation's primary exception."""
    try:
        if pidfd_records:
            _close_many(descriptors, pidfd_records)
        else:
            _close_many(descriptors)
    except BaseException as close_exc:
        if primary is None:
            raise
        attach_close_failure(primary, close_exc)


def _open_pipes(count):
    descriptors = []
    try:
        for _index in range(count):
            descriptors.extend(os.pipe())
    except BaseException as exc:
        try:
            _close_many(descriptors)
        except BaseException as close_exc:
            error = _nested_cleanup_error(
                "supervisor_pipe_cleanup_failed", exc, close_exc)
            raise error from close_exc
        raise
    return tuple(zip(descriptors[::2], descriptors[1::2]))


def _spawn_body(command, cwd, capture_fd, result_fd):
    """Fork from the single-threaded inner and give the leader a new session."""
    pid = os.fork()
    if pid == 0:
        try:
            os.close(result_fd)
            os.setsid()
            os.chdir(cwd)
            os.dup2(capture_fd, 1)
            os.dup2(capture_fd, 2)
            if capture_fd > 2:
                os.close(capture_fd)
            os.execvpe(command[0], list(command), os.environ)
        except BaseException:
            os._exit(127)
    return pid


def _drain_descendants(root, children, leader_pid, leader_status):
    """TERM, then KILL, every adopted generation until controlled reap is empty."""
    phase, number, escalate_at = decisions.initial_cleanup(
        True, time.monotonic(), TERM_GRACE)
    while True:
        leader_status, empty = _reap(children, leader_pid, leader_status)
        if empty:
            if leader_status is None:
                raise _failure("run_body_leader_status_unverifiable")
            return leader_status
        _track_direct_children(root, children)
        _signal_children(children, number, phase)
        leader_status, empty = _reap(children, leader_pid, leader_status)
        if empty:
            if leader_status is None:
                raise _failure("run_body_leader_status_unverifiable")
            return leader_status
        phase, number = decisions.escalate_cleanup(
            phase, number, escalate_at, time.monotonic())
        time.sleep(POLL_INTERVAL)


def _cleanup_children(root, children, message, terminate):
    """Finish owned cleanup despite secondary exits, then report bounded faults."""
    phase, number, escalate_at = decisions.initial_cleanup(
        terminate, time.monotonic(), TERM_GRACE)
    errors = []
    while True:
        empty = False
        try:
            _status, empty = _reap(children, -1, None)
        except BaseException as exc:
            _record_cleanup_error(errors, exc)
        if not empty:
            try:
                _track_direct_children(root, children)
            except BaseException as exc:
                _record_cleanup_error(errors, exc)
            try:
                _signal_children(children, number, phase)
            except BaseException as exc:
                _record_cleanup_error(errors, exc)
            try:
                _status, empty = _reap(children, -1, None)
            except BaseException as exc:
                _record_cleanup_error(errors, exc)
        if decisions.cleanup_finished(empty):
            if errors:
                raise _errors_failure(message, errors) from errors[0]
            return
        phase, number = decisions.escalate_cleanup(
            phase, number, escalate_at, time.monotonic())
        try:
            time.sleep(POLL_INTERVAL)
        except BaseException as exc:
            _record_cleanup_error(errors, exc)


def _cleanup_descendants(root, children):
    _cleanup_children(root, children, "run_body_descendant_cleanup_failed", True)


def _kill_descendants(root, children, message):
    _cleanup_children(root, children, message, False)


def _termination_requested(_number, _frame):
    raise _failure("run_body_supervisor_terminated")


def _supervise(command, cwd, timeout, capture_fd, result_fd):
    """Original body inner protocol, now nested below a dedicated outer."""
    if not math.isfinite(timeout) or timeout <= 0:
        raise _failure("run_body_supervisor_timeout_invalid")
    pidfd_wait.require_linux_capabilities()
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    signal.signal(signal.SIGTERM, _termination_requested)
    _set_subreaper()
    root, children = os.getpid(), {}
    try:
        leader_pid = _spawn_body(command, cwd, capture_fd, result_fd)
        os.close(capture_fd)
        _track_direct_children(root, children)
        if leader_pid not in children:
            raise _failure("run_body_leader_identity_unverifiable")
        deadline = time.monotonic() + timeout
        leader_status, timed_out = None, False
        while leader_status is None:
            leader_status, _empty = _reap(children, leader_pid, leader_status)
            if leader_status is not None:
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break
            time.sleep(decisions.poll_delay(remaining, POLL_INTERVAL))
        leader_status = _drain_descendants(root, children, leader_pid, leader_status)
        return {"returncode": leader_status, "timed_out": timed_out}
    except BaseException as exc:
        try:
            _cleanup_descendants(root, children)
        except BaseException as cleanup_exc:
            error = _nested_cleanup_error(
                "run_body_descendant_cleanup_failed", exc, cleanup_exc)
            raise error from cleanup_exc
        raise


def _read_result(descriptor):
    chunks, size = [], 0
    while True:
        try:
            chunk = os.read(descriptor, MAX_RESULT_BYTES + 1 - size)
        except InterruptedError:
            continue
        if not chunk:
            break
        chunks.append(chunk)
        size += len(chunk)
        if size > MAX_RESULT_BYTES:
            raise _failure("run_body_supervisor_result_invalid")
    return b"".join(chunks)


def _write_bytes(descriptor, data):
    view = memoryview(data)
    while view:
        try:
            written = os.write(descriptor, view)
        except InterruptedError:
            continue
        if written <= 0:
            raise OSError("short supervisor result write")
        view = view[written:]


def _write_result(descriptor, result):
    data = json.dumps(result, sort_keys=True, separators=(",", ":")).encode("ascii") + b"\n"
    if len(data) > MAX_RESULT_BYTES:
        raise _failure("run_body_supervisor_result_invalid")
    _write_bytes(descriptor, data)


def _waitpid(pid, options=0):
    """One raw wait attempt; its caller revokes before handling any fault."""
    return os.waitpid(pid, options)


def _continue_outer(state):
    """Resume through pidfd forever after raw-wait revocation."""
    if decisions.recovery_wait_mode(state) == decisions.PIDFD_MODE:
        try:
            pidfd_wait.resume_pidfd(pidfd_wait.require_pidfd(state))
        except ProcessLookupError:
            pass
        return
    pid = state["numeric_pid"]
    try:
        while True:
            try:
                os.kill(pid, signal.SIGCONT)
                return
            except InterruptedError:
                continue
            except ProcessLookupError:
                return  # The following specific wait observes a racing exit.
    except BaseException:
        pidfd_wait.revoke_numeric_wait(state)
        raise


def _pidfd_outer_wait_status(state, options):
    try:
        return pidfd_wait.outer_pidfd_status(state, options | os.WEXITED)
    except ChildProcessError as exc:
        raise _failure("run_body_outer_status_unverifiable", exc) from exc


def _outer_wait_status(state, options):
    if decisions.recovery_wait_mode(state) == decisions.PIDFD_MODE:
        return _pidfd_outer_wait_status(state, options)
    try:
        pidfd_wait.require_numeric_wait(state)
        waited, raw_status = _waitpid(state["numeric_pid"], options)
        if waited == 0:
            return None
        if waited != state["numeric_pid"]:
            raise _failure("run_body_outer_status_unverifiable")
        if os.WIFSTOPPED(raw_status):
            _continue_outer(state)
            return None
        status = os.waitstatus_to_exitcode(raw_status)
        return pidfd_wait.remember_terminal(state, status)
    except BaseException:
        # waitpid may have reaped the child before a Python signal handler ran.
        # Revoke before recording, wrapping, or otherwise handling that fault.
        pidfd_wait.revoke_numeric_wait(state)
        raise


def _poll_outer(state, status):
    cached = pidfd_wait.terminal_status(state)
    if status is not None:
        return pidfd_wait.remember_terminal(state, status)
    if cached is not None:
        return cached
    return _outer_wait_status(state, os.WNOHANG | os.WUNTRACED)


def _wait_outer_until(state, deadline):
    """Bound execution observation only; the abort path still waits for reaping."""
    while True:
        status = _poll_outer(state, None)
        if status is not None:
            return status
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return None
        time.sleep(decisions.poll_delay(remaining, POLL_INTERVAL))


def _reap_outer(state):
    """Wait only for this outer, switching permanently to pidfd on faults."""
    if pidfd_wait.terminal_status(state) is not None:
        return pidfd_wait.terminal_status(state)
    while True:
        # A prior WUNTRACED wait may already have consumed the only STOP notice.
        _continue_outer(state)
        status = _outer_wait_status(state, os.WUNTRACED)
        if status is not None:
            return status


def _record_cleanup_error(errors, error):
    """Keep diagnostics bounded while an unobservable child remains owned."""
    if len(errors) < MAX_CLEANUP_ERRORS:
        errors.append(error)


def _backup_reap_outer(state):
    """Compatibility boundary for the shared same-pidfd backup recovery."""
    return pidfd_wait.backup_reap_outer(state)


def _reap_outer_owned(state, errors):
    """Never relinquish a possibly live/unreaped outer after wait failures."""
    return pidfd_wait.recover_owned(
        state, lambda: _reap_outer(state), lambda: _backup_reap_outer(state),
        lambda exc: _record_cleanup_error(errors, exc),
        lambda: time.sleep(POLL_INTERVAL))


def _abort_outer(state, control_fd, status, message):
    """EOF asks the outer to clean; never kill the outer to conceal a timeout."""
    if status is None:
        status = pidfd_wait.terminal_status(state)
    elif pidfd_wait.terminal_status(state) is None:
        pidfd_wait.remember_terminal(state, status)
    requested = decisions.recovery_requested(status)
    errors = []
    try:
        if control_fd is not None and control_fd >= 0:
            os.close(control_fd)
    except BaseException as exc:
        _record_cleanup_error(errors, exc)
    if status is None:
        status = _reap_outer_owned(state, errors)
    if requested and (status is None or status != 0):
        _record_cleanup_error(errors, _failure(message))
    if errors:
        raise _errors_failure(message, errors) from errors[0]
    return status


def _cancel_requested(descriptor):
    try:
        os.read(descriptor, 1)
    except (BlockingIOError, InterruptedError):
        return False
    return True  # Parent EOF (or an explicit byte) always requests cleanup.


def _inner_event(process, children, options):
    return pidfd_wait.process_event(
        process, children, options,
        lambda: _track_direct_children(os.getpid(), children), _close_record)


def _poll_inner(process, children):
    return _inner_event(process, children, os.WNOHANG)


def _wait_inner(process, children):
    return _inner_event(process, children, 0)


def _signal_inner(process, children, number):
    if process.returncode is not None:
        return
    root = os.getpid()
    if process.pid not in children:
        _track_direct_children(root, children)
    record = children.get(process.pid)
    if record is None:
        if _poll_inner(process, children) is None:
            raise _failure("run_body_inner_identity_unverifiable")
        return
    try:
        signal.pidfd_send_signal(record["pidfd"], number)
    except ProcessLookupError:
        pass


def _outer_leftovers(root, children, cleanup_failure):
    """Reap adopted generations; any observed survivor/zombie is a breach."""
    observed = []
    _status, empty = _reap(children, -1, None, observed)
    if empty:
        return bool(observed)
    _kill_descendants(root, children, cleanup_failure)
    return True


def _outer_run(arguments, environment, inherited, parent_control_fd,
               inner_result_read, inner_result_write, cancel_read, cancel_write,
               stdout_write, stderr_write, body, inner_failure, cleanup_failure):
    """Outer owns the inner pidfd and every descendant adopted after inner exit."""
    root, children = os.getpid(), {}
    process = None
    primary = None
    try:
        os.set_blocking(parent_control_fd, False)
        process = subprocess.Popen(
            arguments, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL if body else stdout_write,
            stderr=subprocess.DEVNULL if body else stderr_write,
            env=environment, close_fds=True, pass_fds=inherited,
            start_new_session=True, bufsize=0)
        # Revoke numeric Popen waits before any cancellation or observation can
        # be interrupted.  A second fault must never expose __del__ numeric reap.
        pidfd_wait.disable_popen_finalizer(process)
        inherited_extras = tuple(fd for fd in inherited
                                 if fd not in (inner_result_write, cancel_read))
        # These are inner/write ends, never outer-held copies after spawn.
        os.close(inner_result_write)
        inner_result_write = -1
        if cancel_read is not None and cancel_read >= 0:
            os.close(cancel_read)
            cancel_read = -1
        if stdout_write is not None and stdout_write >= 0:
            os.close(stdout_write)
            stdout_write = -1
        if stderr_write is not None and stderr_write >= 0:
            os.close(stderr_write)
            stderr_write = -1
        # The outer's fork-owned copies of capture/pass/sealed FDs end at spawn.
        _close_many(inherited_extras)
        _track_direct_children(root, children)
        if process.pid not in children and _poll_inner(process, children) is None:
            raise _failure("run_body_inner_identity_unverifiable")
        cancelled = False
        while _poll_inner(process, children) is None:
            if _cancel_requested(parent_control_fd):
                cancelled = True
                break
            time.sleep(POLL_INTERVAL)
        if cancelled:
            action = decisions.cancellation_action(body)
            if action == "pidfd-term":
                _signal_inner(process, children, signal.SIGTERM)
            else:
                os.close(cancel_write)
                cancel_write = -1
            grace = time.monotonic() + PARENT_GRACE
            while process.returncode is None:
                remaining = grace - time.monotonic()
                if remaining <= 0:
                    _signal_inner(process, children, signal.SIGKILL)
                    _wait_inner(process, children)
                    break
                if _poll_inner(process, children) is not None:
                    break
                time.sleep(decisions.poll_delay(remaining, POLL_INTERVAL))
        if process.returncode is None:
            _wait_inner(process, children)
        leftovers = _outer_leftovers(root, children, cleanup_failure)
        data = _read_result(inner_result_read)
        if cancelled:
            return None
        if process.returncode != 0:
            raise _failure(inner_failure)
        if leftovers:
            raise _failure(cleanup_failure)
        return data
    except BaseException as exc:
        primary = exc
        try:
            # This also covers Popen/close/observation gaps before tracking.
            _kill_descendants(root, children, cleanup_failure)
        except BaseException as cleanup_exc:
            error = _nested_cleanup_error(cleanup_failure, exc, cleanup_exc)
            primary = error
            raise error from cleanup_exc
        raise
    finally:
        # Cleanup above either settled every owned child or deliberately retained
        # ownership.  Early revocation protects this path from a second fault.
        try:
            pidfd_wait.disable_popen_finalizer(process)
        finally:
            _close_finally((inner_result_read, inner_result_write,
                            cancel_read, cancel_write, stdout_write, stderr_write),
                           primary=primary)


def _outer_entry(*arguments):
    """Translate outer failures to the existing strict inner result wire."""
    parent_result_fd, failure = arguments[0], arguments[-1]
    try:
        pidfd_wait.require_linux_capabilities()
        signal.signal(signal.SIGCHLD, signal.SIG_DFL)
        _set_subreaper()
        data = _outer_run(*arguments[1:-1])
        if data is not None:
            _write_bytes(parent_result_fd, data)
        return 0
    except BaseException as exc:
        text = safe_exception_text(exc, "")
        name = text if re.fullmatch(r"[a-z0-9_]+", text) else failure
        try:
            _write_result(parent_result_fd, {"error": name})
        except BaseException:
            # Exit status remains authoritative when the parent has disappeared.
            pass
        return 1


def run_supervised(command, cwd, timeout, environment, capture_fd):
    """Fork a per-call outer; return only after its ECHILD cleanup proof."""
    if not command or not math.isfinite(timeout) or timeout <= 0:
        raise _failure("run_body_supervisor_arguments_invalid")
    pidfd_wait.require_linux_capabilities()
    outer_state = pidfd_wait.initial_outer_state()
    (result_read, result_write), (control_read, control_write), \
        (inner_read, inner_write) = _open_pipes(3)
    all_fds = (result_read, result_write, control_read, control_write,
               inner_read, inner_write)
    try:
        helper = str(logical_tool_path(__file__))
        arguments = list(python_command(helper, str(inner_write), str(capture_fd),
                                        repr(timeout), os.fspath(cwd), "--", *command,
                                        environment=environment))
        inherited = tuple(dict.fromkeys((capture_fd, inner_write,
                                         *sealed_fds(environment))))
        outer = os.fork()
    except BaseException as exc:
        _close_finally(all_fds, primary=exc)
        raise
    if outer == 0:
        try:
            _close_many((result_read, control_write))
            code = _outer_entry(
                result_write, arguments, environment, inherited, control_read,
                inner_read, inner_write, -1, -1, -1, -1, True,
                "run_body_supervisor_failed", "run_body_outer_cleanup_failed",
                "run_body_supervisor_failed")
        except BaseException:
            code = 1
        os._exit(code)
    outer_state = pidfd_wait.prebind_outer(
        outer_state, outer, _proc_identity,
        on_failure=lambda: _close_finally(all_fds))
    child_fds = (result_write, control_read, inner_read, inner_write)
    outer_status = None
    primary = None
    try:
        try:
            try:
                _close_finally(child_fds)
            finally:
                child_fds = ()
            pidfd_wait.require_pidfd(outer_state)
            if outer_state.get("prebind_error") is not None:
                raise outer_state["prebind_error"]
            outer_status = _wait_outer_until(
                outer_state, time.monotonic() + timeout + TERM_GRACE + PARENT_GRACE)
            if outer_status is None:
                raise _failure("run_body_descendant_cleanup_timeout")
            data = _read_result(result_read)
            if outer_status != 0:
                if data:
                    try:
                        _decode_result(data)
                    except RuntimeError as exc:
                        if safe_exception_text(exc, "") != "run_body_supervisor_result_invalid":
                            raise
                raise _failure("run_body_supervisor_failed")
            return _decode_result(data)
        except BaseException as exc:
            try:
                _close_finally(child_fds, primary=exc)
            finally:
                child_fds = ()
                abort_control = control_write
                control_write = -1
                try:
                    pidfd_wait.require_pidfd(outer_state)
                    _abort_outer(outer_state, abort_control, outer_status,
                                 "run_body_helper_cleanup_failed")
                except BaseException as cleanup_exc:
                    _preserve_original_error(cleanup_exc, exc)
                    raise
            control_write = -1
            raise
    except BaseException as exc:
        primary = exc
        raise
    finally:
        _close_finally((*child_fds, result_read, control_write),
                       (outer_state,), primary=primary)


def _main(argv):
    if len(argv) < 7 or argv[5] != "--":
        return 2
    result_fd = int(argv[1])
    try:
        result = _supervise(argv[6:], argv[4], float(argv[3]),
                            int(argv[2]), result_fd)
    except Exception as exc:
        text = safe_exception_text(exc, "")
        name = text if re.fullmatch(r"[a-z0-9_]+", text) else \
            "run_body_supervisor_failed"
        result = {"error": name}
    try:
        _write_result(result_fd, result)
    except OSError:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(_main(sys.argv))
