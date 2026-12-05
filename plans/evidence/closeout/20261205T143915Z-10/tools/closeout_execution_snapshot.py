#!/usr/bin/env python3
"""Immutable Linux memfd snapshots for controlled run_stage execution."""
import fcntl
from hashlib import sha256
import os
from pathlib import Path
import re
import stat

from _closeout_zip import (ZIP_DIGEST_VARIABLE, ZIP_FD_VARIABLE, ZIP_FORMAT,
    ZIP_MEMFD_NAME, TOOLS_VARIABLE, build_python_archive, inspect_python_archive)

SEALED_EXECUTION_FORMAT = "closeout-sealed-run-stage-execution-v1"
MEMFD_NAME = "closeout-run-stage"
HELPER_MEMFD_NAME = "closeout-run-stage-actions"
HELPER_FILENAME = "_run_stage_actions.sh"
ORIGIN_VARIABLE = "CLOSEOUT_RUN_STAGE_ORIGIN"
FD_VARIABLE = "CLOSEOUT_RUN_STAGE_FD"
DIGEST_VARIABLE = "CLOSEOUT_RUN_STAGE_SHA256"
HELPER_FD_VARIABLE = "CLOSEOUT_RUN_STAGE_HELPER_FD"
HELPER_DIGEST_VARIABLE = "CLOSEOUT_RUN_STAGE_HELPER_SHA256"
SEAL_NAMES = ("F_SEAL_WRITE", "F_SEAL_GROW", "F_SEAL_SHRINK", "F_SEAL_SEAL")
CLOSE_FAILURE_FALLBACK = (
    "close_execution_snapshot failed after primary error: <unprintable close failure>")
UNPRINTABLE_EXCEPTION = "<unprintable exception>"


def safe_exception_text(error, fallback=UNPRINTABLE_EXCEPTION):
    """Render arbitrary exception text without allowing a secondary failure."""
    try:
        return str(error)
    except BaseException:
        return fallback


def safe_exception_repr(error, fallback=UNPRINTABLE_EXCEPTION):
    """Render an exception representation without invoking it more than once."""
    try:
        return repr(error)
    except BaseException:
        return fallback


def attach_close_failure(primary, close_error):
    """Keep the active failure primary while retaining cleanup diagnostics."""
    try:
        rendered = safe_exception_repr(close_error, fallback=None)
        detail = CLOSE_FAILURE_FALLBACK if rendered is None else (
            "close_execution_snapshot failed after primary error: " + rendered)
    except BaseException:
        detail = CLOSE_FAILURE_FALLBACK
    try:
        add_note = getattr(primary, "add_note", None)
    except BaseException:
        add_note = None
    if callable(add_note):
        try:
            add_note(detail)
            return
        except BaseException:
            pass
    try:
        primary.__cause__ = close_error
    except BaseException:
        # Some compatibility exception objects expose neither writable causes
        # nor notes.  Neither limitation may replace the original exception.
        pass


def attach_secondary_failure(primary, secondary, operation):
    """Annotate a primary failure when a secondary operation also fails."""
    if not isinstance(operation, str) or not operation:
        operation = "secondary_operation"
    fallback = f"{operation} failed after primary error: <unprintable secondary failure>"
    try:
        rendered = safe_exception_repr(secondary, fallback=None)
        detail = fallback if rendered is None else f"{operation} failed after primary error: {rendered}"
    except BaseException:
        detail = fallback
    try:
        add_note = getattr(primary, "add_note", None)
    except BaseException:
        add_note = None
    if callable(add_note):
        try:
            add_note(detail)
            return
        except BaseException:
            pass
    try:
        primary.__cause__ = secondary
    except BaseException:
        pass


def _constants():
    names = ("F_ADD_SEALS", "F_GET_SEALS", *SEAL_NAMES)
    missing = [name for name in names if not hasattr(fcntl, name)]
    if not hasattr(os, "memfd_create"):
        missing.append("memfd_create")
    if missing:
        raise RuntimeError("sealed_memfd_unsupported=" + ",".join(missing))
    return {name: getattr(fcntl, name) for name in names}


def _close_preserving_primary(descriptor, primary):
    """Close a local descriptor without superseding the active exception."""
    try:
        os.close(descriptor)
    except BaseException as close_error:
        attach_close_failure(primary, close_error)


def _read_source(script):
    requested = Path(script)
    if not requested.is_absolute():
        raise ValueError("sealed_run_stage_source_must_be_absolute")
    resolved = requested.resolve(strict=True)
    if resolved != requested:
        raise ValueError("sealed_run_stage_source_must_be_canonical")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(resolved, flags)
    try:
        before = os.fstat(descriptor)
        if not stat.S_ISREG(before.st_mode):
            raise RuntimeError("sealed_run_stage_source_not_regular")
        chunks = []
        while True:
            block = os.read(descriptor, 1024 * 1024)
            if not block:
                break
            chunks.append(block)
        after = os.fstat(descriptor)
        stable = ("st_dev", "st_ino", "st_size", "st_mtime_ns", "st_ctime_ns", "st_mode")
        if any(getattr(before, key) != getattr(after, key) for key in stable):
            raise RuntimeError("sealed_run_stage_source_changed_while_reading")
        data = b"".join(chunks)
        if len(data) != before.st_size:
            raise RuntimeError("sealed_run_stage_source_size_mismatch")
        identity = {"requested_path": str(requested), "realpath": str(resolved),
                    "sha256": sha256(data).hexdigest(), "size": len(data),
                    "dev": after.st_dev, "inode": after.st_ino,
                    "mode": stat.S_IMODE(after.st_mode)}
    except BaseException as primary:
        _close_preserving_primary(descriptor, primary)
        raise
    else:
        os.close(descriptor)
    return data, identity


def _fd_bytes(descriptor):
    details = os.fstat(descriptor)
    if not stat.S_ISREG(details.st_mode):
        raise RuntimeError("sealed_execution_fd_not_regular")
    chunks = []
    offset = 0
    while offset < details.st_size:
        block = os.pread(descriptor, min(1024 * 1024, details.st_size - offset), offset)
        if not block:
            raise RuntimeError("sealed_execution_fd_short_read")
        chunks.append(block)
        offset += len(block)
    if os.pread(descriptor, 1, offset):
        raise RuntimeError("sealed_execution_fd_size_changed")
    data = b"".join(chunks)
    if len(data) != details.st_size:
        raise RuntimeError("sealed_execution_fd_size_mismatch")
    return data, details


def _verify_proc_path(snapshot, memfd_name=MEMFD_NAME, prefix="sealed_execution"):
    descriptor = snapshot["fd"]
    proc_path = snapshot["record"]["proc_path"]
    if proc_path != f"/proc/self/fd/{descriptor}" or not re.fullmatch(
            r"/proc/self/fd/(0|[1-9][0-9]*)", proc_path):
        raise RuntimeError(prefix + "_proc_path_invalid")
    link = os.lstat(proc_path)
    if not stat.S_ISLNK(link.st_mode) or os.readlink(proc_path) != f"/memfd:{memfd_name} (deleted)":
        raise RuntimeError(prefix + "_proc_link_mismatch")
    opened = os.open(proc_path, os.O_RDONLY)
    try:
        expected = os.fstat(descriptor)
        actual = os.fstat(opened)
        if (actual.st_dev, actual.st_ino) != (expected.st_dev, expected.st_ino):
            raise RuntimeError(prefix + "_proc_identity_mismatch")
        constants = _constants()
        seals = fcntl.fcntl(opened, constants["F_GET_SEALS"])
        required = sum(constants[name] for name in SEAL_NAMES)
        if seals & required != required:
            raise RuntimeError(prefix + "_proc_seals_missing")
        data, _details = _fd_bytes(opened)
        if sha256(data).hexdigest() != snapshot["record"]["sha256"]:
            raise RuntimeError(prefix + "_proc_digest_mismatch")
    except BaseException as primary:
        _close_preserving_primary(opened, primary)
        raise
    else:
        os.close(opened)


def _verify_component(snapshot, memfd_name, prefix):
    constants = _constants()
    descriptor = snapshot["fd"]
    seals = fcntl.fcntl(descriptor, constants["F_GET_SEALS"])
    required = sum(constants[name] for name in SEAL_NAMES)
    if seals & required != required:
        raise RuntimeError(prefix + "_seals_missing")
    data, details = _fd_bytes(descriptor)
    record = snapshot["record"]
    if len(data) != record["size"] or details.st_size != record["size"] \
            or sha256(data).hexdigest() != record["sha256"] or data != snapshot["data"]:
        raise RuntimeError(prefix + "_object_mismatch")
    _verify_proc_path(snapshot, memfd_name, prefix)


def verify_execution_snapshot(snapshot):
    """Re-read every held object and proc alias; bytes and ZIP metadata must be unchanged."""
    _verify_component(snapshot, MEMFD_NAME, "sealed_execution")
    helper = snapshot.get("helper")
    if not isinstance(helper, dict) or snapshot["record"].get("helper") != helper.get("record"):
        raise RuntimeError("sealed_execution_helper_record_mismatch")
    _verify_component(helper, HELPER_MEMFD_NAME, "sealed_execution_helper")
    archive = snapshot.get("python_zip")
    if not isinstance(archive, dict) \
            or snapshot["record"].get("python_zip") != archive.get("record"):
        raise RuntimeError("sealed_execution_python_zip_record_mismatch")
    _verify_component(archive, ZIP_MEMFD_NAME, "sealed_execution_python_zip")
    if archive["record"].get("format") != ZIP_FORMAT \
            or inspect_python_archive(archive["data"]) != archive["record"].get("members"):
        raise RuntimeError("sealed_execution_python_zip_members_mismatch")
    return snapshot["record"].copy()


def _create_component(data, memfd_name, extra=None, owner=None, owner_key=None):
    """Create a sealed component and transfer ownership before returning it."""
    constants = _constants()
    flags = getattr(os, "MFD_CLOEXEC", 0) | getattr(os, "MFD_ALLOW_SEALING", 0)
    if not flags & getattr(os, "MFD_ALLOW_SEALING", 1):
        raise RuntimeError("sealed_memfd_unsupported=MFD_ALLOW_SEALING")
    descriptor = os.memfd_create(memfd_name, flags=flags)
    try:
        view = memoryview(data)
        while view:
            written = os.write(descriptor, view)
            if written <= 0:
                raise RuntimeError("sealed_memfd_write_failed")
            view = view[written:]
        required = sum(constants[name] for name in SEAL_NAMES)
        fcntl.fcntl(descriptor, constants["F_ADD_SEALS"], required)
        record = {"sha256": sha256(data).hexdigest(), "size": len(data),
                  "seals": list(SEAL_NAMES), "seal_mask": seals_value(constants),
                  "proc_path": f"/proc/self/fd/{descriptor}"}
        if extra:
            record.update(extra)
        component = {"fd": descriptor, "data": data, "record": record}
        if owner is not None:
            if owner_key is None:
                owner.update(component)
            else:
                owner[owner_key] = component
        return component
    except BaseException as primary:
        # Attachment and interruption are not atomic.  Inspect the owner's
        # current component instead of relying on a lagging local flag.
        held = None
        if owner is not None:
            held = owner if owner_key is None else owner.get(owner_key)
        if held is None or held.get("fd") != descriptor:
            try:
                os.close(descriptor)
            except BaseException as close_error:
                attach_close_failure(primary, close_error)
        raise


def create_execution_snapshot(script, expected_identity, expected_helper_identity=None,
                              archive=None):
    """Authenticate and seal the runner, helper, and complete Python tool archive.

    ``archive`` is the byte/member tuple returned by receipt authentication.
    Existing callers may omit it; ordinary finish supplies it to prevent an ABA
    rebuild between authentication and memfd creation.
    """
    data, identity = _read_source(script)
    if identity != expected_identity:
        raise RuntimeError("sealed_run_stage_source_identity_mismatch")
    helper_path = Path(script).parent / HELPER_FILENAME
    helper_data, helper_identity = _read_source(helper_path)
    if expected_helper_identity is not None and helper_identity != expected_helper_identity:
        raise RuntimeError("sealed_run_stage_helper_source_identity_mismatch")
    archive_data, archive_members = build_python_archive(Path(script).parent) \
        if archive is None else archive
    snapshot = {}
    try:
        _create_component(data, MEMFD_NAME, {
            "format": SEALED_EXECUTION_FORMAT, "interpreter": "/bin/bash"}, owner=snapshot)
        snapshot["identity"] = identity
        helper = _create_component(helper_data, HELPER_MEMFD_NAME,
                                   owner=snapshot, owner_key="helper")
        helper["identity"] = helper_identity
        snapshot["record"]["helper"] = helper["record"]
        # Attach inside _create_component: there must be no unowned ZIP FD if a
        # BaseException arrives after successful creation but before attachment.
        _create_component(archive_data, ZIP_MEMFD_NAME, {
            "format": ZIP_FORMAT, "members": archive_members},
            owner=snapshot, owner_key="python_zip")
        snapshot["record"]["python_zip"] = snapshot["python_zip"]["record"]
        verify_execution_snapshot(snapshot)
        return snapshot
    except BaseException as primary:
        try:
            close_execution_snapshot(snapshot)
        except BaseException as close_error:
            attach_close_failure(primary, close_error)
        raise


def seals_value(constants):
    return sum(constants[name] for name in SEAL_NAMES)


def launch_command(snapshot, stage="stage"):
    return (snapshot["record"]["interpreter"], snapshot["record"]["proc_path"], stage)


def snapshot_fds(snapshot):
    """Return every descriptor that must survive exec for a controlled launch."""
    return (snapshot["fd"], snapshot["helper"]["fd"], snapshot["python_zip"]["fd"])


def launch_environment(environment, snapshot, origin):
    controlled = dict(environment)
    controlled.update({ORIGIN_VARIABLE: str(origin), FD_VARIABLE: str(snapshot["fd"]),
                       DIGEST_VARIABLE: snapshot["record"]["sha256"],
                       HELPER_FD_VARIABLE: str(snapshot["helper"]["fd"]),
                       HELPER_DIGEST_VARIABLE: snapshot["helper"]["record"]["sha256"],
                       ZIP_FD_VARIABLE: str(snapshot["python_zip"]["fd"]),
                       ZIP_DIGEST_VARIABLE: snapshot["python_zip"]["record"]["sha256"],
                       TOOLS_VARIABLE: str(Path(origin) / "tools")})
    return controlled


def close_execution_snapshot(snapshot):
    errors = []
    for component in (snapshot, snapshot.get("helper") or {},
                      snapshot.get("python_zip") or {}):
        descriptor = component.get("fd")
        if descriptor is not None:
            # Clear ownership before entering the OS: even a close exception
            # makes a second attempt unsafe because the number may be reused.
            component["fd"] = None
            try:
                os.close(descriptor)
            except BaseException as exc:
                errors.append(exc)
    if errors:
        for close_error in errors[1:]:
            attach_close_failure(errors[0], close_error)
        raise errors[0]
