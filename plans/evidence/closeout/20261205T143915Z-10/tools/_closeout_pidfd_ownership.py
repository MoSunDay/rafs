"""Owned pidfd closing, stale-record transfer, and local /proc diagnostics."""
import errno
import os
from pathlib import Path
import re
import signal


_QUARANTINED = {}


def _failure(message, cause=None):
    error = RuntimeError(message)
    if cause is not None:
        error.__cause__ = cause
    return error


def proc_identity(pid):
    """Return start/parent/state/group/session, with private diagnostic detail."""
    path = Path(f"/proc/{pid}/stat")
    try:
        data = path.read_bytes()
    except (FileNotFoundError, ProcessLookupError):
        return None
    except OSError as exc:
        error = _failure("run_body_descendant_identity_unverifiable", exc)
        error.add_note(f"local identity diagnostic: /proc stat read failed for pid={pid}: {exc!r}")
        raise error from exc
    _left, separator, rest = data.rpartition(b") ")
    fields = rest.split()
    try:
        if (not separator or len(fields) <= 19 or
                not re.fullmatch(rb"[0-9]+", fields[1]) or
                not re.fullmatch(rb"[0-9]+", fields[2]) or
                not re.fullmatch(rb"[0-9]+", fields[3]) or
                not re.fullmatch(rb"[0-9]+", fields[19])):
            raise ValueError("malformed proc stat")
        return (int(fields[19]), int(fields[1]), fields[0].decode("ascii"),
                int(fields[2]), int(fields[3]))
    except (ValueError, UnicodeError) as exc:
        error = _failure("run_body_descendant_identity_unverifiable", exc)
        error.add_note(
            f"local identity diagnostic: /proc stat parse failed for pid={pid}: {exc!r}")
        raise error from exc


def disable_popen_finalizer(process):
    """Prevent Popen.__del__ from issuing a numeric wait after pidfd reaping."""
    if process is not None and process.returncode is None:
        # _outer_run still owns cleanup.  Unknown status deliberately stays None.
        process._child_created = False


def _missing_descriptor(exc):
    return isinstance(exc, OSError) and exc.errno in (
        errno.EBADF, errno.ENOENT, errno.ESRCH)


def quarantined_records():
    """Return strong, inspectable ownership records for ambiguous closes."""
    return tuple(_QUARANTINED.values())


def _quarantine(record, cause):
    # A close exception does not say whether a synthetic hook ran close(2), nor
    # whether it reused the number.  Retain the record without touching it again.
    record["pidfd_close_quarantined"] = True
    record["pidfd_close_ambiguous"] = record.get("pidfd_close_started", False)
    record["pidfd_close_error"] = cause
    _QUARANTINED[id(record)] = record


def release_quarantined(record):
    """Forget a quarantine only after external cleanup made its number absent."""
    if not record.get("pidfd_close_quarantined"):
        return record
    descriptor = record.get("pidfd")
    try:
        os.fstat(descriptor)
    except OSError as exc:
        if not _missing_descriptor(exc):
            raise
    else:
        raise _failure("owned_pidfd_quarantine_still_open")
    record["pidfd_closed"] = True
    record["pidfd_close_external_cleanup"] = True
    _QUARANTINED.pop(id(record), None)
    return record


def close_record(record):
    """Close once with signal handlers deferred until ownership is recorded.

    Any exception from the numeric close is ambiguous: even an identical
    fstat/fdinfo fingerprint could be a dup2 replacement for the same open
    description.  Such a number is quarantined and is never retried.  Synthetic
    pre-close faults can therefore leave an owned descriptor open until external
    cleanup or process exit; the strong quarantine makes that limitation visible.
    """
    if record is None or record.get("pidfd_closed") or record.get(
            "pidfd_close_quarantined"):
        return record
    record["pidfd_closed"] = False
    descriptor = record.get("pidfd")
    if type(descriptor) is not int or descriptor < 0:
        record["pidfd_closed"] = True
        return record
    try:
        blocked = signal.valid_signals() - {signal.SIGKILL, signal.SIGSTOP}
        previous = signal.pthread_sigmask(signal.SIG_BLOCK, blocked)
    except BaseException as exc:
        _quarantine(record, exc)
        raise
    try:
        record["pidfd_close_started"] = True
        try:
            os.close(descriptor)
        except BaseException as exc:
            _quarantine(record, exc)
            raise
        # This write must precede unmasking: a pending Python signal handler may
        # raise as soon as the old mask is restored, but cannot then repeat close.
        record["pidfd_closed"] = True
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, previous)
    return record


def retire_stale_record(children, pid, close_record=None):
    """Finalize Popen state and close before detaching a stale numeric key."""
    record = children[pid]
    owner = record.get("process")
    if owner is not None:
        disable_popen_finalizer(owner)
        status = record.get("terminal_status")
        if type(status) is int:
            owner.returncode = status
    if close_record is None:
        return children.pop(pid)
    try:
        close_record(record)
    except BaseException:
        # Known-closed records can be detached directly.  An ambiguous record is
        # detached only because the module quarantine now holds strong ownership;
        # its numeric descriptor must never be retried by a later cleanup pass.
        if record.get("pidfd_closed") or record.get("pidfd_close_quarantined"):
            children.pop(pid, None)
        raise
    children.pop(pid, None)
    return record
