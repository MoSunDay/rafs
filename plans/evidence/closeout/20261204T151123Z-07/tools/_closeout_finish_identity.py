#!/usr/bin/env python3
"""Pure execution-identity and sealed-snapshot receipt validation helpers."""
from pathlib import Path
from hashlib import sha256
import re

from closeout_execution_snapshot import SEALED_EXECUTION_FORMAT, SEAL_NAMES
from _closeout_zip import ZIP_FORMAT, validate_member_identities

EXECUTION_IDENTITIES_FORMAT = "closeout-execution-identities-v2"
EXECUTION_IDENTITY_NAMES = (
    "python", "bash", "run_stage", "run_stage_helper", "git", "sha256sum")
EXECUTION_IDENTITY_FIELDS = frozenset({
    "requested_path", "realpath", "sha256", "size", "dev", "inode", "mode",
    "mtime_ns", "ctime_ns"})
SEALED_SOURCE_IDENTITY_FIELDS = EXECUTION_IDENTITY_FIELDS - {"mtime_ns", "ctime_ns"}
SEALED_SOURCE_NAMES = frozenset({"run_stage", "run_stage_helper"})
SEALED_HELPER_FIELDS = frozenset({"sha256", "size", "seals", "seal_mask", "proc_path"})
SEALED_EXECUTION_FIELDS = frozenset({
    "format", "sha256", "size", "seals", "seal_mask", "interpreter", "proc_path",
    "helper", "python_zip"})
SEALED_PYTHON_ZIP_FIELDS = frozenset({
    "format", "sha256", "size", "seals", "seal_mask", "proc_path", "members"})


def validate_execution_identity_schema(recorded):
    """Require the exact authenticated identity schema, with no unknown fields."""
    expected_keys = {"format", *EXECUTION_IDENTITY_NAMES}
    if type(recorded) is not dict or set(recorded) != expected_keys:
        raise ValueError("staged_receipt_execution_identities_keys_invalid")
    if recorded.get("format") != EXECUTION_IDENTITIES_FORMAT:
        raise ValueError("staged_receipt_execution_identities_format_invalid")
    for name in EXECUTION_IDENTITY_NAMES:
        identity = recorded[name]
        fields = SEALED_SOURCE_IDENTITY_FIELDS if name in SEALED_SOURCE_NAMES \
            else EXECUTION_IDENTITY_FIELDS
        if type(identity) is not dict or set(identity) != fields:
            raise ValueError(f"staged_receipt_execution_identity_fields_invalid={name}")
        for key in ("requested_path", "realpath"):
            value = identity[key]
            if type(value) is not str or not value or "\x00" in value \
                    or not Path(value).is_absolute():
                raise ValueError(f"staged_receipt_execution_identity_path_invalid={name}:{key}")
        if type(identity["sha256"]) is not str or not re.fullmatch(
                r"[0-9a-f]{64}", identity["sha256"]):
            raise ValueError(f"staged_receipt_execution_identity_digest_invalid={name}")
        for key in fields & {"size", "dev", "inode", "mode", "mtime_ns", "ctime_ns"}:
            if type(identity[key]) is not int or identity[key] < 0:
                raise ValueError(f"staged_receipt_execution_identity_number_invalid={name}:{key}")
        if identity["mode"] > 0o7777:
            raise ValueError(f"staged_receipt_execution_identity_mode_invalid={name}")
    return recorded


def _validate_sealed_component(recorded, source_identity, label):
    if not re.fullmatch(r"[0-9a-f]{64}", str(recorded.get("sha256", ""))) \
            or type(recorded.get("size")) is not int or recorded["size"] < 0:
        raise ValueError(f"staged_receipt_sealed_{label}_identity_invalid")
    if recorded["sha256"] != source_identity["sha256"] \
            or recorded["size"] != source_identity["size"]:
        raise RuntimeError(f"staged_receipt_sealed_{label}_source_mismatch")
    if recorded.get("seals") != list(SEAL_NAMES) \
            or type(recorded.get("seal_mask")) is not int or recorded["seal_mask"] != 15:
        raise ValueError(f"staged_receipt_sealed_{label}_seals_invalid")
    if not re.fullmatch(r"/proc/self/fd/(0|[1-9][0-9]*)",
                        str(recorded.get("proc_path", ""))):
        raise ValueError(f"staged_receipt_sealed_{label}_command_mismatch")


def validate_sealed_execution(recorded, source_identity, command, helper_identity=None):
    """Bind both immutable executed objects to their authenticated identities."""
    if type(recorded) is not dict or set(recorded) != SEALED_EXECUTION_FIELDS:
        raise ValueError("staged_receipt_sealed_execution_fields_invalid")
    if recorded.get("format") != SEALED_EXECUTION_FORMAT:
        raise ValueError("staged_receipt_sealed_execution_format_invalid")
    _validate_sealed_component(recorded, source_identity, "execution")
    if recorded.get("interpreter") != command[0]:
        raise ValueError("staged_receipt_sealed_execution_command_mismatch")
    helper = recorded.get("helper")
    if type(helper) is not dict or set(helper) != SEALED_HELPER_FIELDS:
        raise ValueError("staged_receipt_sealed_helper_fields_invalid")
    if helper_identity is None:
        raise ValueError("staged_receipt_sealed_helper_identity_required")
    _validate_sealed_component(helper, helper_identity, "helper")
    if helper["proc_path"] == recorded["proc_path"]:
        raise ValueError("staged_receipt_sealed_helper_command_mismatch")
    return recorded


def validate_sealed_python_archive(recorded, rebuilt):
    """Authenticate the archive against bytes rebuilt independently from current source."""
    if type(recorded) is not dict or set(recorded) != SEALED_PYTHON_ZIP_FIELDS:
        raise ValueError("staged_receipt_sealed_python_zip_fields_invalid")
    if recorded.get("format") != ZIP_FORMAT:
        raise ValueError("staged_receipt_sealed_python_zip_format_invalid")
    data, members = rebuilt
    source_identity = {"sha256": sha256(data).hexdigest(), "size": len(data)}
    _validate_sealed_component(recorded, source_identity, "python_zip")
    validate_member_identities(recorded.get("members"))
    if recorded["members"] != members:
        raise RuntimeError("staged_receipt_sealed_python_zip_members_mismatch")
    return recorded
