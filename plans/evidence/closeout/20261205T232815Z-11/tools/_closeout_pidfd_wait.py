"""Fail-closed Linux capability admission and pidfd-owned child recovery."""
import os
import signal
import sys
import time

import _closeout_pidfd_ownership as ownership

MAX_RETAINED_DIAGNOSTICS = 8
RETAINED_SLEEP = 3600.0


def _failure(message, cause=None):
    error = RuntimeError(message)
    if cause is not None:
        error.__cause__ = cause
    return error


def initial_outer_state():
    """Return ownership with neither a raw wait nor a terminal result."""
    return {
        "numeric_pid": None,
        "pidfd": None,
        "diagnostic_identity": None,
        "pidfd_prebound": False,
        "raw_pid_wait_allowed": False,
        "terminal_status": None,
        "prebind_error": None,
    }


def require_linux_capabilities():
    """Reject incomplete pidfd/wait support before any child can be spawned."""
    if not sys.platform.startswith("linux"):
        raise _failure("closeout_pidfd_linux_required")
    functions = (
        (os, "pidfd_open"), (signal, "pidfd_send_signal"),
        (os, "waitid"), (os, "waitpid"), (os, "wait4"),
        (os, "waitstatus_to_exitcode"), (os, "WIFSTOPPED"),
    )
    for namespace, name in functions:
        if not callable(getattr(namespace, name, None)):
            raise _failure(f"closeout_pidfd_capability_unavailable={name}")
    for name in ("P_PIDFD", "P_ALL", "WEXITED", "WNOHANG", "WUNTRACED",
                 "WNOWAIT", "CLD_EXITED", "CLD_KILLED", "CLD_DUMPED",
                 "CLD_STOPPED"):
        if type(getattr(os, name, None)) is not int:
            raise _failure(f"closeout_pidfd_capability_unavailable={name}")


def require_pidfd(state):
    """Require the stable handle used by every post-ambiguity operation."""
    if (not state.get("pidfd_prebound") or
            type(state.get("pidfd")) is not int or state.get("pidfd") < 0):
        raise _failure("closeout_outer_pidfd_unavailable")
    return state["pidfd"]


def require_numeric_wait(state):
    """Guard the only API-parent operation permitted to use a numeric PID."""
    if (state.get("numeric_pid") is None or
            not state.get("raw_pid_wait_allowed")):
        raise _failure("closeout_numeric_pid_wait_forbidden")
    require_pidfd(state)
    return state


def revoke_numeric_wait(state):
    """Permanently revoke raw waits before an ambiguous exception is handled."""
    state["raw_pid_wait_allowed"] = False
    return state


def terminal_status(state):
    return state.get("terminal_status")


def remember_terminal(state, status):
    if type(status) is not int:
        raise _failure("run_body_outer_status_unverifiable")
    previous = state.get("terminal_status")
    if previous is not None and previous != status:
        raise _failure("run_body_outer_status_unverifiable")
    state["terminal_status"] = status
    return status


def _retain_for_external_cleanup(state, cause):
    """Keep the owning API parent alive when no safe child cleanup is available."""
    diagnostics = [cause]
    while True:
        try:
            time.sleep(RETAINED_SLEEP)
        except BaseException as exc:
            # Async exits cannot relinquish an unknown child.
            if len(diagnostics) < MAX_RETAINED_DIAGNOSTICS:
                diagnostics.append(exc)


def _bind_failure(state, numeric_pid, descriptor, error, on_failure):
    failed = dict(state)
    failed.update({
        "numeric_pid": numeric_pid,
        "pidfd": descriptor,
        "diagnostic_identity": None,
        "pidfd_prebound": type(descriptor) is int and descriptor >= 0,
        "raw_pid_wait_allowed": False,
        "terminal_status": None,
        "prebind_error": error,
    })
    if on_failure is not None:
        try:
            on_failure()
        except BaseException as cleanup:
            if len(getattr(error, "__notes__", ())) < MAX_RETAINED_DIAGNOSTICS:
                error.add_note(f"prebind cleanup failure: {cleanup!r}")
    _retain_for_external_cleanup(failed, error)
    raise _failure("closeout_outer_prebind_retention_failed", error) from error


def prebind_outer(state, numeric_pid, identity_reader, on_failure=None):
    """Bind before waiting; an identity fault defers to pidfd-only cleanup."""
    if (state.get("numeric_pid") is not None or state.get("pidfd") is not None or
            state.get("pidfd_prebound") or state.get("raw_pid_wait_allowed") or
            state.get("terminal_status") is not None or
            state.get("prebind_error") is not None or
            type(numeric_pid) is not int or numeric_pid <= 0):
        raise _failure("closeout_outer_prebind_state_invalid")
    try:
        descriptor = os.pidfd_open(numeric_pid)
        if type(descriptor) is not int or descriptor < 0:
            raise _failure("closeout_outer_pidfd_prebind_failed")
    except BaseException as exc:
        return _bind_failure(state, numeric_pid, locals().get("descriptor"),
                             exc, on_failure)
    bound = dict(state)
    bound.update({
        "numeric_pid": numeric_pid,
        "pidfd": descriptor,
        "diagnostic_identity": None,
        "pidfd_prebound": True,
        "raw_pid_wait_allowed": False,
        "terminal_status": None,
        "prebind_error": None,
    })
    try:
        bound["diagnostic_identity"] = identity_reader(numeric_pid)
    except BaseException as exc:
        # The descriptor is sufficient for safe cleanup; never retain merely
        # because optional /proc diagnostics failed, and never permit raw wait.
        bound["prebind_error"] = exc
        return bound
    bound["raw_pid_wait_allowed"] = True
    return bound


def owned_pidfd(state):
    """Expose the retained descriptor only for final descriptor cleanup."""
    descriptor = state.get("pidfd")
    return descriptor if type(descriptor) is int and descriptor >= 0 else None


def decode_waitid(result):
    """Decode waitid without conflating no event, stop, exit, and signal."""
    if result is None or getattr(result, "si_pid", 0) == 0:
        return None
    pid = getattr(result, "si_pid", None)
    code = getattr(result, "si_code", None)
    status = getattr(result, "si_status", None)
    if type(pid) is not int or pid <= 0 or type(status) is not int:
        raise _failure("run_body_outer_status_unverifiable")
    if code == os.CLD_EXITED:
        if not 0 <= status <= 255:
            raise _failure("run_body_outer_status_unverifiable")
        return "exited", pid, status
    if code in (os.CLD_KILLED, os.CLD_DUMPED):
        if status <= 0:
            raise _failure("run_body_outer_status_unverifiable")
        return "signaled", pid, -status
    if code == os.CLD_STOPPED:
        return "stopped", pid, status
    raise _failure("run_body_outer_status_unverifiable")


def waitid_event(id_type, identity, options):
    """One strict waitid wrapper shared by outer and descendant reapers."""
    return decode_waitid(os.waitid(id_type, identity, options))


def wait_pidfd(descriptor, options):
    if type(descriptor) is not int or descriptor < 0:
        raise _failure("closeout_outer_pidfd_unavailable")
    return waitid_event(os.P_PIDFD, descriptor, options)


def resume_pidfd(descriptor):
    """SIGCONT exactly the process represented by descriptor."""
    signal.pidfd_send_signal(descriptor, signal.SIGCONT)


def outer_pidfd_status(state, options):
    """Poll/reap through the pre-bound descriptor and resume consumed stops."""
    descriptor = require_pidfd(state)
    while True:
        event = wait_pidfd(descriptor, options)
        if event is None:
            return None
        kind, _pid, status = event
        if kind == "stopped":
            try:
                resume_pidfd(descriptor)
            except ProcessLookupError:
                pass
            if options & os.WNOHANG:
                return None
            continue
        return remember_terminal(state, status)


def disable_popen_finalizer(process):
    return ownership.disable_popen_finalizer(process)


def retire_stale_record(children, pid, close_record=None):
    """Transfer a stale key only after its owned pidfd is safely closed."""
    return ownership.retire_stale_record(children, pid, close_record)


def process_event(process, children, options, track, close_record):
    """Poll/wait a Popen spawn wrapper without its numeric wait methods."""
    if process.returncode is not None:
        return process.returncode
    record = children.get(process.pid)
    if record is None:
        track()
        record = children.get(process.pid)
    if record is None:
        raise _failure("run_body_inner_identity_unverifiable")
    # This marker survives every post-wait/pre-bookkeeping interruption.  A later
    # P_ALL/ECHILD observation can retire the record, but never infer status 0.
    record["wait_started"] = True
    record["process"] = process
    try:
        event = wait_pidfd(record["pidfd"], os.WEXITED | options)
    except ChildProcessError as exc:
        raise _failure("run_body_inner_status_unverifiable", exc) from exc
    if event is None:
        record["wait_started"] = False
        return None
    if event[0] not in ("exited", "signaled") or event[1] != process.pid:
        raise _failure("run_body_inner_status_unverifiable")
    # Store the status in the ownership record before any other bookkeeping.
    # If an async fault follows, descendant recovery can preserve this real rc.
    record["terminal_status"] = event[2]
    process.returncode = event[2]
    retire_stale_record(children, process.pid, close_record)
    return process.returncode


def _retire_gone(children, leader_pid, leader_status, observed, close_record):
    """Retire records after P_ALL/ECHILD proves there are no direct children.

    This is deliberately separate from outer recovery: outer ECHILD is ambiguous
    and remains unknown.  Here P_ALL/ECHILD proves that no owned direct child is
    still live; an absent record status remains an unknown failure, never zero.
    """
    for pid, record in tuple(children.items()):
        record = retire_stale_record(children, pid, close_record)
        status = record.get("terminal_status")
        if pid == leader_pid and type(status) is int:
            leader_status = status
        if observed is not None:
            observed.append(pid)
    return leader_status, True


def descendant_reap(children, leader_pid, leader_status, track, close_record,
                    observed=None):
    """Consume direct children by pidfd and settle interrupted stale records."""
    while True:
        track()
        try:
            # WNOWAIT leaves the PID waitable and stable while its pidfd is bound.
            event = waitid_event(
                os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError as exc:
            if not children:
                return leader_status, True
            # Unlike a specific outer wait, P_ALL/ECHILD proves that this reaper
            # has no direct children.  All remaining records are therefore stale
            # (including a waitid consumption interrupted before Python resumed).
            return _retire_gone(
                children, leader_pid, leader_status, observed, close_record)
        if event is None:
            return leader_status, not children
        kind, pid, _status = event
        if kind not in ("exited", "signaled"):
            raise _failure("run_body_descendant_status_unverifiable")
        record = children.get(pid)
        if record is None:
            # A child may exit between the discovery scan and WNOWAIT.  The
            # non-consuming event pins its identity for one mandatory second scan.
            track()
            record = children.get(pid)
        if record is None:
            error = _failure("run_body_descendant_identity_unverifiable")
            error.add_note(
                "local identity diagnostic: unmatched non-consuming P_ALL event "
                f"for pid={pid}; tracked numeric keys={sorted(children)!r}")
            raise error
        record["wait_started"] = True
        try:
            consumed = wait_pidfd(
                record["pidfd"], os.WEXITED | os.WNOHANG)
        except ChildProcessError as exc:
            raise _failure("run_body_descendant_status_unverifiable", exc)
        if (consumed is None or consumed[0] not in ("exited", "signaled") or
                consumed[1] != pid):
            raise _failure("run_body_descendant_status_unverifiable")
        record["terminal_status"] = consumed[2]
        owner = record.get("process")
        if owner is not None:
            owner.returncode = consumed[2]
        if pid == leader_pid:
            leader_status = consumed[2]
        retire_stale_record(children, pid, close_record)
        if observed is not None:
            observed.append(pid)


def backup_reap_outer(state):
    """Recover with only the existing pidfd; ECHILD remains unknown failure."""
    if terminal_status(state) is not None:
        return terminal_status(state)
    descriptor = require_pidfd(state)
    while True:
        try:
            # A prior raw WUNTRACED wait may have consumed the only STOP notice.
            resume_pidfd(descriptor)
        except ProcessLookupError:
            pass
        try:
            event = wait_pidfd(descriptor, os.WEXITED | os.WUNTRACED)
        except ChildProcessError:
            return None
        if event is None:
            raise _failure("run_body_outer_status_unverifiable")
        kind, _pid, status = event
        if kind != "stopped":
            return remember_terminal(state, status)


def recover_owned(state, primary, backup, record_error, sleep):
    """Retry async faults on the same state/descriptor, never reopen a PID."""
    if terminal_status(state) is not None:
        return terminal_status(state)
    while True:
        try:
            status = primary()
            if status is not None:
                return status
            break
        except (KeyboardInterrupt, SystemExit) as exc:
            record_error(exc)
        except BaseException as exc:
            record_error(exc)
            break
    while True:
        try:
            return backup()
        except BaseException as exc:
            record_error(exc)
        try:
            sleep()
        except BaseException as exc:
            record_error(exc)
