#!/usr/bin/env python3
"""Durable private Git transactions, atomic exchange, and retained crash bytes."""
from hashlib import sha256
import ctypes
import json
import os
from pathlib import Path
import stat

from closeout_execution_snapshot import attach_secondary_failure, safe_exception_repr

ATOMIC_FORMAT = "closeout-private-atomic-v1"
JOURNAL_FORMAT = "closeout-transaction-journal-v1"
RENAME_EXCHANGE = 2
AT_FDCWD = -100


def _close_preserving(descriptor, primary, operation):
    try:
        os.close(descriptor)
    except BaseException as secondary:
        attach_secondary_failure(primary, secondary, operation)


def encoded(value):
    return (json.dumps(value, sort_keys=True, separators=(",", ":"),
                       ensure_ascii=True, allow_nan=False) + "\n").encode("ascii")


def read_file(path):
    path = Path(path)
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError(f"transaction_not_regular={path}")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            data = stream.read()
    except BaseException as primary:
        _close_preserving(descriptor, primary, "transaction_read_close")
        raise
    else:
        os.close(descriptor)
    return data


def fsync_directory(path):
    flags = os.O_RDONLY | os.O_DIRECTORY | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(Path(path), flags)
    try:
        os.fsync(descriptor)
    except BaseException as primary:
        _close_preserving(descriptor, primary, "transaction_fsync_close")
        raise
    else:
        os.close(descriptor)


def real_directory(path, create=False):
    path = Path(path)
    if not os.path.lexists(path):
        if not create:
            raise RuntimeError(f"transaction_directory_missing={path}")
        os.mkdir(path, 0o700)
        fsync_directory(path.parent)
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise RuntimeError(f"transaction_directory_not_real={path}")
    return path


def repository_for(path):
    current = Path(path).absolute()
    if not current.is_dir():
        current = current.parent
    for candidate in (current, *current.parents):
        git = candidate / ".git"
        if os.path.lexists(git) and stat.S_ISDIR(git.lstat().st_mode):
            return candidate
    raise RuntimeError(f"transaction_repository_not_found={path}")


def transaction_area(root, category):
    root = Path(root).resolve(strict=True)
    real_directory(root / ".git")
    base = root / ".git" / "closeout-transactions"
    real_directory(base, True)
    if not category or category not in ("atomic", "finish", "index-checks"):
        raise ValueError("transaction_category_invalid")
    return real_directory(base / category, True)


def durable_create(path, data, mode=0o600, sync_parent=True):
    path = Path(path)
    flags = (os.O_WRONLY | os.O_CREAT | os.O_EXCL |
             getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0))
    descriptor = os.open(path, flags, mode)
    try:
        os.fchmod(descriptor, mode)
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(data)
            stream.flush()
            os.fsync(descriptor)
    except BaseException as primary:
        _close_preserving(descriptor, primary, "transaction_create_close")
        raise
    else:
        os.close(descriptor)
    if sync_parent:
        fsync_directory(path.parent)


def append_journal(path, operation, phase, *, sync_parent=True, **details):
    """Append and fsync events; a killed final partial line is never truncated."""
    path = Path(path)
    existed = os.path.lexists(path)
    event = {"format": JOURNAL_FORMAT, "operation": operation,
             "phase": phase, **details}
    data = encoded(event)
    flags = (os.O_WRONLY | os.O_CREAT | os.O_APPEND |
             getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0))
    descriptor = os.open(path, flags, 0o600)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError("transaction_journal_not_regular")
        if os.path.getsize(path) and read_file(path)[-1:] != b"\n":
            os.write(descriptor, b"\n")
        with os.fdopen(descriptor, "wb", closefd=False) as stream:
            stream.write(data)
            stream.flush()
            os.fsync(descriptor)
    except BaseException as primary:
        _close_preserving(descriptor, primary, "transaction_journal_close")
        raise
    else:
        os.close(descriptor)
    if sync_parent and not existed:
        fsync_directory(path.parent)
def rename_exchange(first, second):
    """Linux RENAME_EXCHANGE; never emulate with two non-atomic renames."""
    first, second = Path(first), Path(second)
    first_stat, second_stat = first.lstat(), second.lstat()
    if stat.S_ISLNK(first_stat.st_mode) or stat.S_ISLNK(second_stat.st_mode):
        raise RuntimeError("transaction_exchange_symlink_forbidden")
    if first_stat.st_dev != second_stat.st_dev:
        raise RuntimeError("transaction_exchange_cross_device")
    if os.uname().sysname != "Linux":
        raise RuntimeError("transaction_exchange_requires_linux")
    libc = ctypes.CDLL(None, use_errno=True)
    function = libc.renameat2
    function.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int,
                         ctypes.c_char_p, ctypes.c_uint]
    function.restype = ctypes.c_int
    result = function(AT_FDCWD, os.fsencode(first), AT_FDCWD,
                      os.fsencode(second), RENAME_EXCHANGE)
    if result:
        error = ctypes.get_errno()
        raise OSError(error, f"transaction_rename_exchange={os.strerror(error)}")
    fsync_directory(first.parent)
    if second.parent != first.parent:
        fsync_directory(second.parent)


def _request(root, target, data, mode):
    relative = Path(target).absolute().relative_to(root).as_posix()
    before = None
    if os.path.lexists(target):
        if not stat.S_ISREG(Path(target).lstat().st_mode):
            raise RuntimeError(f"replace_target_not_regular={target}")
        before = sha256(read_file(target)).hexdigest()
    return {"format": ATOMIC_FORMAT, "target": relative,
            "before_sha256": before, "payload_sha256": sha256(data).hexdigest(),
            "payload_size": len(data), "mode": mode}


def _validated_request(root, directory):
    request = json.loads(read_file(Path(directory) / "request.json").decode("ascii"))
    if not isinstance(request, dict) or request.get("format") != ATOMIC_FORMAT \
            or set(request) != {"format", "target", "before_sha256", "payload_sha256",
                                "payload_size", "mode"}:
        raise RuntimeError("transaction_atomic_request_invalid")
    target = Path(root) / request["target"]
    target.absolute().relative_to(Path(root).absolute())
    if not isinstance(request["payload_sha256"], str) \
            or len(request["payload_sha256"]) != 64 \
            or type(request["payload_size"]) is not int \
            or type(request["mode"]) is not int:
        raise RuntimeError("transaction_atomic_request_fields_invalid")
    return request, target


def atomic_replace(root, path, data, mode=0o644, sync_target=True):
    """Publish from a private Git transaction; retain every incomplete payload."""
    root = Path(root).resolve(strict=True)
    path = Path(path).absolute()
    path.relative_to(root)
    real_directory(path.parent)
    request = _request(root, path, data, mode)
    directory = transaction_area(root, "atomic") / (
        f"{os.getpid()}-{os.urandom(8).hex()}")
    os.mkdir(directory, 0o700)
    fsync_directory(directory.parent)
    journal = directory / "journal.jsonl"
    payload = directory / "payload"
    try:
        durable_create(directory / "request.json", encoded(request), sync_parent=False)
        durable_create(payload, data, mode, sync_parent=False)
        # One directory sync authenticates both the request and retained payload.
        fsync_directory(directory)
        os.replace(payload, path)
        if sync_target:
            fsync_directory(path.parent)
        append_journal(journal, "atomic", "published",
                       target=request["target"], payload_sha256=request["payload_sha256"])
    except BaseException as error:
        try:
            append_journal(journal, "atomic", "failure", error=safe_exception_repr(error))
        except BaseException as journal_error:
            attach_secondary_failure(error, journal_error, "transaction_failure_journal")
        raise


def recover_atomic(root, directory):
    """Authenticate and finish one retained write; conflicts retain all bytes."""
    root = Path(root).resolve(strict=True)
    directory = Path(directory).resolve(strict=True)
    directory.relative_to(transaction_area(root, "atomic"))
    request, target = _validated_request(root, directory)
    payload = directory / "payload"
    target_hash = sha256(read_file(target)).hexdigest() if os.path.lexists(target) else None
    if target_hash == request["payload_sha256"]:
        status = "already-published"
    elif os.path.lexists(payload) and target_hash == request["before_sha256"]:
        data = read_file(payload)
        if sha256(data).hexdigest() != request["payload_sha256"] \
                or len(data) != request["payload_size"]:
            raise RuntimeError("transaction_atomic_payload_authentication_failed")
        os.replace(payload, target)
        fsync_directory(target.parent)
        status = "recovered-published"
    else:
        status = "retained-conflict" if os.path.lexists(payload) else "retained-incomplete"
    append_journal(directory / "journal.jsonl", "atomic-recovery", status,
                   target=request["target"], payload_sha256=request["payload_sha256"])
    return status
