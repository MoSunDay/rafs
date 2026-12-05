#!/usr/bin/env python3
"""Side-effect-explicit primitives shared by fresh closeout runs."""
from contextlib import contextmanager
from hashlib import sha256
import fcntl
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import time

from closeout_execution import (PYTHON_RUNNER, TRUSTED_BASH, TRUSTED_PATH,
                                TRUSTED_PYTHON)
import closeout_execution as execution
from _closeout_zip import logical_tool_path

RUN_PATTERN = re.compile(r"([0-9]{8}T[0-9]{6}Z)-([0-9]{2})")
HISTORY_FORMAT = "closeout-history-identity-v1"
CLOSEOUT_LOCK_TIMEOUT_SECONDS = 5.0
CLOSEOUT_LOCK_POLL_SECONDS = 0.05
CLOSEOUT_LOCK_NAME = "closeout-new-run.lock"

# Re-exports retain the original import surface.  The wrappers below deliberately
# resolve their collaborators through this module so existing monkeypatches work.
def trusted_executable(name):
    return execution.trusted_executable(name, search_path=TRUSTED_PATH)


def public_environment():
    return execution.public_environment(trusted_path=TRUSTED_PATH)


executable_identity = execution.executable_identity


def git_command(*arguments):
    return execution.git_command(*arguments, resolver=trusted_executable)


def python_command(script, *arguments, environment=None):
    return execution.python_command(script, *arguments, resolver=trusted_executable,
                                    runner=PYTHON_RUNNER, environment=environment)


def git_environment(index_file=None):
    return execution.git_environment(index_file, environment_builder=public_environment)


def stage_execution_identities(script):
    def launch_identity(path):
        return executable_identity(path, include_generation=True)
    return execution.stage_execution_identities(
        script, identity=executable_identity, resolver=trusted_executable,
        bash_path=TRUSTED_BASH, program_identity=launch_identity)


def repository_root():
    """Locate a source checkout or installed run without importing a logical path."""
    here = logical_tool_path(__file__)
    candidate = here.parents[1]
    if RUN_PATTERN.fullmatch(candidate.name) and candidate.parent.name == "closeout":
        return here.parents[5]
    return candidate


def canonical_json(value):
    return (json.dumps(value, sort_keys=True, indent=2, ensure_ascii=False,
                       allow_nan=False) + "\n").encode("utf-8")


def read_regular(path):
    path = Path(path)
    if not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError(f"not_a_regular_file={path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError(f"not_a_regular_file={path}")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            return stream.read()
    finally:
        os.close(descriptor)


def safe_relative(value):
    path = PurePosixPath(value)
    if not value or path.is_absolute() or ".." in path.parts or "." in path.parts:
        raise ValueError(f"unsafe_relative_path={value!r}")
    if "\\" in value or "\x00" in value or any(ord(char) < 32 or ord(char) == 127 for char in value):
        raise ValueError(f"unsafe_relative_path={value!r}")
    if path.as_posix() != value:
        raise ValueError(f"noncanonical_relative_path={value!r}")
    return path


def write_new(path, data, mode=0o644):
    path = Path(path)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags, mode)
    try:
        os.fchmod(descriptor, mode)
    except Exception:
        os.close(descriptor)
        raise
    with os.fdopen(descriptor, "wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())


def fsync_directory(path):
    descriptor = os.open(Path(path), os.O_RDONLY | os.O_DIRECTORY | getattr(os, "O_NOFOLLOW", 0))
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def fsync_parents(path, stop=None):
    """Persist a directory entry and every ancestor through the filesystem root."""
    current = Path(path).resolve(strict=True)
    boundary = Path(stop).resolve(strict=True) if stop is not None else None
    while True:
        fsync_directory(current)
        if current.parent == current or (boundary is not None and current == boundary):
            return
        if boundary is not None and boundary not in current.parents:
            raise ValueError("fsync_boundary_not_an_ancestor")
        current = current.parent


def fsync_tree(directory):
    directory = Path(directory)
    for current, directories, files in os.walk(directory, topdown=False, followlinks=False):
        for name in files:
            path = Path(current) / name
            descriptor = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) |
                                 getattr(os, "O_NONBLOCK", 0))
            try:
                if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                    raise RuntimeError(f"not_a_regular_file={path}")
                os.fsync(descriptor)
            finally:
                os.close(descriptor)
        for name in directories:
            fsync_directory(Path(current) / name)
    fsync_directory(directory)


def atomic_replace(path, data, mode=0o644):
    """Publish from .git; killed writers never leave payloads beside the target."""
    from closeout_transaction import atomic_replace as private_atomic_replace
    from closeout_transaction import repository_for
    path = Path(path)
    private_atomic_replace(repository_for(path), path, data, mode)


def rename_noreplace(source, destination):
    """Atomically rename without replacing a destination created by a racer."""
    import ctypes
    import errno

    if not sys_platform_linux():
        raise RuntimeError("no_replace_rename_requires_linux")
    libc = ctypes.CDLL(None, use_errno=True)
    function = libc.renameat2
    function.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int,
                         ctypes.c_char_p, ctypes.c_uint)
    function.restype = ctypes.c_int
    at_fdcwd = -100
    result = function(at_fdcwd, os.fsencode(Path(source)), at_fdcwd,
                      os.fsencode(Path(destination)), 1)  # RENAME_NOREPLACE
    if result:
        error = ctypes.get_errno()
        if error in (errno.ENOSYS, errno.EINVAL):
            raise RuntimeError("no_replace_rename_unavailable")
        raise OSError(error, os.strerror(error), str(destination))


def sys_platform_linux():
    import sys
    return sys.platform.startswith("linux")


def publish_directory(temporary, destination):
    """Rename a fully written new directory with no-replace and durable ancestry."""
    temporary, destination = Path(temporary), Path(destination)
    if os.path.lexists(destination):
        raise RuntimeError("new_run_destination_already_exists")
    fsync_tree(temporary)
    rename_noreplace(temporary, destination)
    fsync_parents(destination)


def _flock_bounded(descriptor, deadline, label):
    """Never wait indefinitely: contention always ends in a clear failure."""
    while True:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return
        except (BlockingIOError, InterruptedError):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(
                    f"closeout_lock_timeout_after_{CLOSEOUT_LOCK_TIMEOUT_SECONDS:g}_seconds="
                    f"{label}; new-run/reconcile-new-run is already active or stale; "
                    "no publication or reconciliation was performed")
            time.sleep(min(CLOSEOUT_LOCK_POLL_SECONDS, remaining))


def _lock_file(root):
    git_directory = Path(root) / ".git"
    if not stat.S_ISDIR(git_directory.lstat().st_mode):
        raise RuntimeError("closeout_lock_requires_real_git_directory")
    path = git_directory / CLOSEOUT_LOCK_NAME
    flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0) | os.O_NONBLOCK
    descriptor = os.open(path, flags, 0o600)
    if not stat.S_ISREG(os.fstat(descriptor).st_mode):
        os.close(descriptor)
        raise RuntimeError("closeout_lock_not_regular_file")
    return descriptor, path


@contextmanager
def closeout_lock(closeout):
    """Serialize on .git, with bounded legacy directory-lock compatibility."""
    closeout = Path(closeout)
    if closeout.name != "closeout" or closeout.parent.name != "evidence" \
            or closeout.parent.parent.name != "plans" or len(closeout.parents) < 3:
        raise ValueError("closeout_lock_path_mismatch")
    root = closeout.parents[2]
    primary, lock_path = _lock_file(root)
    legacy = None
    deadline = time.monotonic() + CLOSEOUT_LOCK_TIMEOUT_SECONDS
    try:
        _flock_bounded(primary, deadline, str(lock_path))
        legacy = os.open(closeout, os.O_RDONLY | os.O_DIRECTORY |
                         getattr(os, "O_NOFOLLOW", 0))
        _flock_bounded(legacy, deadline, str(closeout))
        fsync_directory(closeout)
        yield
    finally:
        if legacy is not None:
            fcntl.flock(legacy, fcntl.LOCK_UN)
            os.close(legacy)
        fcntl.flock(primary, fcntl.LOCK_UN)
        os.close(primary)


def tree_entries(directory, relative_to=None):
    """Hash all file bytes, paths, types and modes; reject links and special files."""
    directory = Path(directory)
    base = Path(relative_to) if relative_to is not None else directory
    entries = []
    def walk(path):
        mode = path.lstat().st_mode
        if not stat.S_ISDIR(mode):
            raise RuntimeError(f"history_not_real_directory={path}")
        relative = "." if path == base else path.relative_to(base).as_posix()
        entries.append({"path": relative, "type": "directory",
                        "mode": stat.S_IMODE(mode)})
        with os.scandir(path) as children:
            for child in sorted(children, key=lambda item: item.name):
                child_path = Path(child.path)
                child_mode = child.stat(follow_symlinks=False).st_mode
                if stat.S_ISDIR(child_mode):
                    walk(child_path)
                elif stat.S_ISREG(child_mode):
                    data = read_regular(child_path)
                    entries.append({"path": child_path.relative_to(base).as_posix(),
                        "type": "file", "mode": stat.S_IMODE(child_mode),
                        "size": len(data), "sha256": sha256(data).hexdigest()})
                else:
                    raise RuntimeError(f"history_non_regular_forbidden={child_path}")
    walk(directory)
    return entries


def identity_digest(entries):
    return sha256(canonical_json(entries)).hexdigest()


def history_baseline(closeout, run_ids=None):
    closeout = Path(closeout)
    ids = sorted(run_ids) if run_ids is not None else sorted(
        entry.name for entry in os.scandir(closeout)
        if RUN_PATTERN.fullmatch(entry.name))
    if not ids:
        raise RuntimeError("no_historical_runs")
    runs = []
    for run_id in ids:
        if not RUN_PATTERN.fullmatch(run_id):
            raise ValueError(f"invalid_history_run_id={run_id}")
        entries = tree_entries(closeout / run_id)
        runs.append({"run_id": run_id, "entries": entries,
                     "identity_sha256": identity_digest(entries)})
    return {"format": HISTORY_FORMAT, "runs": runs}


def reconcile_history(baseline, closeout):
    """Return every mismatch; callers must treat a non-empty result as fatal."""
    if not isinstance(baseline, dict) or baseline.get("format") != HISTORY_FORMAT:
        raise ValueError("invalid_history_baseline_format")
    recorded = baseline.get("runs")
    if not isinstance(recorded, list):
        raise ValueError("invalid_history_baseline_runs")
    if not recorded:
        return []
    errors = []
    seen = set()
    for item in recorded:
        if not isinstance(item, dict) or not RUN_PATTERN.fullmatch(str(item.get("run_id", ""))):
            raise ValueError("invalid_history_baseline_entry")
        run_id = item["run_id"]
        if run_id in seen:
            raise ValueError("duplicate_history_baseline_entry")
        seen.add(run_id)
        expected_entries = item.get("entries")
        expected_identity = item.get("identity_sha256")
        if not isinstance(expected_entries, list) or identity_digest(expected_entries) != expected_identity:
            errors.append(f"history_baseline_identity_invalid={run_id}")
            continue
        try:
            actual_entries = tree_entries(Path(closeout) / run_id)
        except (OSError, RuntimeError, ValueError) as exc:
            errors.append(f"history_unreadable={run_id}:{exc}")
            continue
        if actual_entries != expected_entries:
            errors.append(f"history_entries_changed={run_id}")
        actual_identity = identity_digest(actual_entries)
        if actual_identity != expected_identity:
            errors.append(f"history_identity_changed={run_id}:{expected_identity}:{actual_identity}")
    return errors


def discover_run_sequence(closeout):
    """Authenticate continuous numbering without trusting historical PASS claims."""
    closeout = Path(closeout)
    found = []
    with os.scandir(closeout) as children:
        for child in children:
            match = RUN_PATTERN.fullmatch(child.name)
            if match:
                if not child.is_dir(follow_symlinks=False):
                    raise RuntimeError(f"run_not_real_directory={child.name}")
                found.append((int(match.group(2)), match.group(1), child.name))
    found.sort()
    for expected, item in enumerate(found, 1):
        if item[0] != expected:
            raise ValueError(f"run_sequence_gap_or_duplicate={item[2]}:expected_{expected}")
    for previous, current in zip(found, found[1:]):
        if current[1] <= previous[1]:
            raise ValueError(f"run_timestamp_not_increasing={current[2]}")
    return found


def validate_run_id(value, closeout):
    from datetime import datetime
    match = RUN_PATTERN.fullmatch(value)
    if not match:
        raise ValueError("run_id_must_be_YYYYMMDDTHHMMSSZ-NN")
    datetime.strptime(match.group(1), "%Y%m%dT%H%M%SZ")
    found = discover_run_sequence(closeout)
    expected = len(found) + 1
    if int(match.group(2)) != expected:
        raise ValueError(f"run_id_must_be_immediate_next_sequence={expected}")
    if found and match.group(1) <= found[-1][1]:
        raise ValueError("run_id_timestamp_must_follow_latest_existing_run")
    return value
