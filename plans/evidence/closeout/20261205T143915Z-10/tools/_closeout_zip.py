#!/usr/bin/env python3
"""Deterministic Python-tool archives and inherited sealed execution context."""
from hashlib import sha256
import io
import os
from pathlib import Path
import re
import stat
import zipfile

ZIP_FORMAT = "closeout-sealed-python-tools-v1"
ZIP_MEMFD_NAME = "closeout-python-tools"
ZIP_FD_VARIABLE = "CLOSEOUT_RUN_STAGE_ZIP_FD"
ZIP_DIGEST_VARIABLE = "CLOSEOUT_RUN_STAGE_ZIP_SHA256"
TOOLS_VARIABLE = "CLOSEOUT_SEALED_TOOLS_DIR"
_ORIGIN_VARIABLE = "CLOSEOUT_RUN_STAGE_ORIGIN"
_RUNNER_FD_VARIABLE = "CLOSEOUT_RUN_STAGE_FD"
_RUNNER_DIGEST_VARIABLE = "CLOSEOUT_RUN_STAGE_SHA256"
_HELPER_FD_VARIABLE = "CLOSEOUT_RUN_STAGE_HELPER_FD"
_HELPER_DIGEST_VARIABLE = "CLOSEOUT_RUN_STAGE_HELPER_SHA256"
_CONTEXT_VARIABLES = (_ORIGIN_VARIABLE, _RUNNER_FD_VARIABLE, _RUNNER_DIGEST_VARIABLE,
    _HELPER_FD_VARIABLE, _HELPER_DIGEST_VARIABLE, ZIP_FD_VARIABLE,
    ZIP_DIGEST_VARIABLE, TOOLS_VARIABLE)
_FD_VARIABLES = (_RUNNER_FD_VARIABLE, _HELPER_FD_VARIABLE, ZIP_FD_VARIABLE)
_MEMBER_FIELDS = frozenset({"name", "sha256", "size"})
_FIXED_TIME = (1980, 1, 1, 0, 0, 0)
_FIXED_MODE = 0o100644 << 16


def _close_preserving(descriptor, primary, operation):
    try:
        os.close(descriptor)
    except BaseException as secondary:
        # Imported lazily because the snapshot module imports this archive helper.
        from closeout_execution_snapshot import attach_secondary_failure
        attach_secondary_failure(primary, secondary, operation)


# This bootstrap uses only the standard library before adding the sealed archive.
# The shell copy in run_stage.sh is the same protocol for its first checker call.
ZIP_PYTHON_RUNNER = r'''import fcntl
from hashlib import sha256
import io
import os
from pathlib import Path
import re
import runpy
import stat
import sys
import zipfile
def _sealed_bootstrap_main():
    archive, expected, tools_text, logical_text = sys.argv[1:5]
    match = re.fullmatch(r"/proc/self/fd/(0|[1-9][0-9]*)", archive)
    if match is None or re.fullmatch(r"[0-9a-f]{64}", expected) is None:
        raise RuntimeError("sealed_python_bootstrap_arguments_invalid")
    number = match.group(1)
    if os.environ.get("CLOSEOUT_RUN_STAGE_ZIP_FD") != number \
            or os.environ.get("CLOSEOUT_RUN_STAGE_ZIP_SHA256") != expected \
            or os.environ.get("CLOSEOUT_SEALED_TOOLS_DIR") != tools_text:
        raise RuntimeError("sealed_python_bootstrap_context_mismatch")
    descriptor = int(number)
    opened = os.open(archive, os.O_RDONLY)
    try:
        before, after = os.fstat(descriptor), os.fstat(opened)
        if not stat.S_ISREG(before.st_mode) \
                or (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino):
            raise RuntimeError("sealed_python_bootstrap_fd_alias")
        if os.readlink(archive) != "/memfd:closeout-python-tools (deleted)":
            raise RuntimeError("sealed_python_bootstrap_memfd_mismatch")
        seals = sum(getattr(fcntl, name) for name in
                    ("F_SEAL_WRITE", "F_SEAL_GROW", "F_SEAL_SHRINK", "F_SEAL_SEAL"))
        if any(fcntl.fcntl(fd, fcntl.F_GET_SEALS) & seals != seals
               for fd in (descriptor, opened)):
            raise RuntimeError("sealed_python_bootstrap_seals_missing")
        chunks = []
        for offset in range(0, before.st_size, 1024 * 1024):
            block = os.pread(descriptor, min(1024 * 1024, before.st_size - offset), offset)
            if not block:
                raise RuntimeError("sealed_python_bootstrap_short_read")
            chunks.append(block)
        data = b"".join(chunks)
        if len(data) != before.st_size or os.pread(descriptor, 1, len(data)) \
                or sha256(data).hexdigest() != expected:
            raise RuntimeError("sealed_python_bootstrap_digest_mismatch")
    finally:
        os.close(opened)
    tools = Path(tools_text)
    logical = Path(logical_text)
    if not tools.is_absolute() or logical != tools / logical.name \
            or re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*\.py", logical.name) is None:
        raise RuntimeError("sealed_python_logical_script_invalid")
    with zipfile.ZipFile(io.BytesIO(data), "r") as source:
        if logical.name not in source.namelist():
            raise RuntimeError("sealed_python_archive_member_missing")
    sys.path.insert(0, archive)
    sys.argv = [str(logical), *sys.argv[5:]]
    runpy.run_module(logical.name[:-3], run_name="__main__")


def _sealed_bootstrap_diagnostic(error):
    try:
        rendered = repr(error)
        if type(rendered) is not str:
            return "<unprintable exception>"
        detail = rendered[:512].encode("unicode_escape", "replace").decode("ascii")
        return detail[:512]
    except BaseException:
        return "<unprintable exception>"


try:
    _sealed_bootstrap_main()
except SystemExit:
    raise
except BaseException as error:
    try:
        sys.stderr.write("fatal=sealed_python_bootstrap_failed=" +
                         _sealed_bootstrap_diagnostic(error) + "\n")
        sys.stderr.write("closeout_result=FAIL\n")
        sys.stderr.flush()
    except BaseException:
        pass
    raise SystemExit(2) from None
'''


def _read_source(path):
    """Read one canonical regular file and reject changes during that read."""
    requested = Path(path)
    if not requested.is_absolute() or requested.resolve(strict=True) != requested:
        raise ValueError("sealed_python_source_must_be_canonical")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(requested, flags)
    try:
        before = os.fstat(descriptor)
        if not stat.S_ISREG(before.st_mode):
            raise RuntimeError("sealed_python_source_not_regular")
        chunks = []
        while True:
            block = os.read(descriptor, 1024 * 1024)
            if not block:
                break
            chunks.append(block)
        after = os.fstat(descriptor)
        stable = ("st_dev", "st_ino", "st_size", "st_mtime_ns", "st_ctime_ns", "st_mode")
        if any(getattr(before, key) != getattr(after, key) for key in stable):
            raise RuntimeError("sealed_python_source_changed_while_reading")
        data = b"".join(chunks)
        if len(data) != before.st_size:
            raise RuntimeError("sealed_python_source_size_mismatch")
    except BaseException as primary:
        _close_preserving(descriptor, primary, "sealed_python_source_close")
        raise
    else:
        os.close(descriptor)
    return data


def _encode_archive(sources):
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_STORED,
                         allowZip64=False) as archive:
        archive.comment = b""
        for name, data in sources:
            info = zipfile.ZipInfo(name, _FIXED_TIME)
            info.compress_type = zipfile.ZIP_STORED
            info.create_system = 3
            info.create_version = 20
            info.extract_version = 20
            info.external_attr = _FIXED_MODE
            info.internal_attr = 0
            info.extra = b""
            info.comment = b""
            archive.writestr(info, data)
    return output.getvalue()


def _member(name, data):
    return {"name": name, "sha256": sha256(data).hexdigest(), "size": len(data)}


def build_python_archive(tools):
    """Return deterministic bytes and sorted content identities for every top-level module."""
    directory = Path(tools)
    if not directory.is_absolute() or directory.resolve(strict=True) != directory \
            or not stat.S_ISDIR(directory.lstat().st_mode):
        raise ValueError("sealed_python_tools_must_be_canonical_directory")
    paths = sorted(directory.glob("*.py"), key=lambda path: path.name)
    if not paths or len({path.name for path in paths}) != len(paths):
        raise RuntimeError("sealed_python_tools_members_invalid")
    sources = [(path.name, _read_source(path)) for path in paths]
    return _encode_archive(sources), [_member(name, data) for name, data in sources]


def inspect_python_archive(data):
    """Validate canonical ZIP metadata/content and prove deterministic re-encoding."""
    try:
        with zipfile.ZipFile(io.BytesIO(data), "r") as archive:
            infos = archive.infolist()
            names = [info.filename for info in infos]
            if not infos or names != sorted(names) or len(set(names)) != len(names):
                raise RuntimeError("sealed_python_archive_members_not_canonical")
            sources = []
            for info in infos:
                if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*\.py", info.filename) \
                        or info.is_dir() or info.date_time != _FIXED_TIME \
                        or info.compress_type != zipfile.ZIP_STORED or info.create_system != 3 \
                        or info.external_attr != _FIXED_MODE or info.internal_attr != 0 \
                        or info.extra != b"" or info.comment != b"" or archive.comment != b"":
                    raise RuntimeError("sealed_python_archive_metadata_mismatch")
                sources.append((info.filename, archive.read(info)))
    except (OSError, ValueError, zipfile.BadZipFile, RuntimeError) as exc:
        raise RuntimeError("sealed_python_archive_invalid") from exc
    if _encode_archive(sources) != data:
        raise RuntimeError("sealed_python_archive_not_deterministic")
    return [_member(name, content) for name, content in sources]


def is_zip_file(value):
    return re.fullmatch(r"/proc/self/fd/(0|[1-9][0-9]*)/[A-Za-z_][A-Za-z0-9_]*\.py",
                        str(value)) is not None


def logical_tool_path(value):
    """Map zip __file__ to its logical data path, never to an import search path."""
    path = Path(value)
    if not is_zip_file(path):
        return path.resolve()
    tools = os.environ.get(TOOLS_VARIABLE, "")
    descriptor = str(path).split("/")[4]
    if not tools or os.environ.get(ZIP_FD_VARIABLE) != descriptor:
        raise RuntimeError("sealed_python_logical_origin_required")
    directory = Path(tools)
    if not directory.is_absolute() or "\n" in tools \
            or directory.resolve(strict=True) != directory:
        raise RuntimeError("sealed_python_logical_origin_not_canonical")
    return directory / path.name


def _bind_sealed_origin(context, root, run):
    if root is None and run is None:
        return
    if root is None or run is None:
        raise RuntimeError("sealed_python_context_origin_target_incomplete")
    root, run = Path(root), Path(run)
    expected_parent = root / "plans/evidence/closeout"
    if not root.is_absolute() or run.parent != expected_parent \
            or re.fullmatch(r"[0-9]{8}T[0-9]{6}Z-[0-9]{2}", run.name) is None:
        raise RuntimeError("sealed_python_context_origin_layout_mismatch")
    if context[_ORIGIN_VARIABLE] != str(run):
        raise RuntimeError("sealed_python_context_origin_mismatch")
    if context[TOOLS_VARIABLE] != str(run / "tools"):
        raise RuntimeError("sealed_python_context_tools_origin_mismatch")


def sealed_context(environment, root=None, run=None):
    """Return the complete controlled context, rejecting partial inheritance."""
    present = [name for name in _CONTEXT_VARIABLES if name in environment]
    if not present:
        return {}
    if len(present) != len(_CONTEXT_VARIABLES):
        raise RuntimeError("sealed_python_context_incomplete=" + ",".join(present))
    context = {name: environment[name] for name in _CONTEXT_VARIABLES}
    descriptors = []
    for name in _FD_VARIABLES:
        if re.fullmatch(r"0|[1-9][0-9]*", context[name]) is None:
            raise RuntimeError("sealed_python_context_fd_invalid=" + name)
        descriptors.append(int(context[name]))
    if len(set(descriptors)) != len(descriptors):
        raise RuntimeError("sealed_python_context_fd_alias")
    for name in (_RUNNER_DIGEST_VARIABLE, _HELPER_DIGEST_VARIABLE, ZIP_DIGEST_VARIABLE):
        if re.fullmatch(r"[0-9a-f]{64}", context[name]) is None:
            raise RuntimeError("sealed_python_context_digest_invalid=" + name)
    if not Path(context[TOOLS_VARIABLE]).is_absolute():
        raise RuntimeError("sealed_python_context_tools_invalid")
    _bind_sealed_origin(context, root, run)
    return context


def sealed_fds(environment, root=None, run=None):
    context = sealed_context(environment, root=root, run=run)
    return tuple(int(context[name]) for name in _FD_VARIABLES) if context else ()


def validate_member_identities(members):
    if type(members) is not list or not members:
        raise ValueError("staged_receipt_sealed_python_members_invalid")
    names = []
    for member in members:
        if type(member) is not dict or set(member) != _MEMBER_FIELDS:
            raise ValueError("staged_receipt_sealed_python_member_fields_invalid")
        if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*\.py", str(member.get("name", ""))) is None \
                or re.fullmatch(r"[0-9a-f]{64}", str(member.get("sha256", ""))) is None \
                or type(member.get("size")) is not int or member["size"] < 0:
            raise ValueError("staged_receipt_sealed_python_member_identity_invalid")
        names.append(member["name"])
    if names != sorted(names) or len(set(names)) != len(names):
        raise ValueError("staged_receipt_sealed_python_members_not_sorted")
    return members
