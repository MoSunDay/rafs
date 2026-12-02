#!/usr/bin/env python3
"""Exact fresh-run staging, including receipt-authenticated user entries."""
from hashlib import sha256

from closeout_config import (BASE, ROOT, RUN_ID, RUN_REL, git, git_lines,
                             head_tree_paths, outer_staging_paths, read_regular)


def _paths_by_name(entries):
    result = {}
    for entry in entries:
        result.setdefault(entry["path"], []).append(entry)
    return result


def _receipt_exceptions(receipt_name, digest_name, allowed):
    """Return only staged paths bound by an authenticated execution receipt."""
    if not receipt_name or not digest_name:
        return set(), []
    try:
        from closeout_finish import blob_oid, receipt_index_entries, receipt_path
        from closeout_receipt import load_receipt, post_stage_state
        external = receipt_path(receipt_name)
        payload = load_receipt(external, digest_name)
        if payload.get("stage_protocol") != "receipt-pending-v1" \
                or payload.get("run_id") != RUN_ID or payload.get("run_path") != str(RUN_REL):
            raise RuntimeError("staged_receipt_protocol_or_run_identity_mismatch")
        before = payload.get("pre_stage_state")
        recorded = payload.get("post_stage_state")
        before_entries = receipt_index_entries(before, "pre_stage")
        post_entries = receipt_index_entries(recorded, "post_stage")
        before_staged = before.get("staged_paths")
        post_staged = recorded.get("staged_paths")
        if not isinstance(before_staged, list) or not isinstance(post_staged, list):
            raise ValueError("staged_receipt_staged_paths_missing")
        actual = post_stage_state(ROOT)
        actual_entries = _paths_by_name(actual["index_entries"])
        actual_staged = set(actual["staged_paths"])
        previous_entries = _paths_by_name(before_entries)
        previous_staged = set(before_staged)
        exceptions = set()
        errors = []
        try:
            receipt_relative = external.relative_to(ROOT).as_posix()
        except ValueError:
            receipt_relative = None
        for entry in post_entries:
            path = entry["path"]
            if path in allowed or path not in post_staged or path == receipt_relative:
                continue
            # An authenticated post-stage entry is a user exception only when
            # the same entry was already staged before the controlled command.
            if path not in previous_staged or previous_entries.get(path) != [entry]:
                continue
            exceptions.add(path)
            if path not in actual_staged or actual_entries.get(path) != [entry]:
                errors.append(f"fresh_staged_receipt_entry_mismatch={path}")
        if receipt_relative and not receipt_relative.startswith(".git/"):
            # A repository-local receipt is never admitted merely by name or
            # digest: its one stage-0 blob and executable bit must be exact.
            if receipt_relative not in allowed:
                exceptions.add(receipt_relative)
            data = read_regular(external)
            expected = {
                "path": receipt_relative,
                "mode": "100755" if external.lstat().st_mode & 0o111 else "100644",
                "stage": 0,
                "oid": blob_oid(data, receipt_relative),
            }
            if sha256(data).hexdigest() != digest_name \
                    or receipt_relative not in actual_staged \
                    or actual_entries.get(receipt_relative) != [expected]:
                errors.append(
                    f"fresh_staged_receipt_staged_blob_mismatch={receipt_relative}")
        return exceptions, errors
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return set(), [f"fresh_staged_receipt_exception_invalid={exc}"]


def fresh_staging(mode, receipt_name=None, digest_name=None):
    errors = []
    if git_lines("rev-parse", "HEAD") != [BASE]:
        errors.append("fresh_head_not_declared_replay_base")

    def names(*args):
        result = git(*args)
        if result.returncode:
            raise RuntimeError(result.stderr.strip())
        return set(filter(None, result.stdout.split("\0")))

    staged = names("diff", "--cached", "--name-only", "-z", "--no-renames")
    unstaged = names("diff", "--name-only", "-z", "--no-renames")
    untracked = names("ls-files", "--others", "--exclude-standard", "-z")
    tracked = names("diff", "--name-only", "-z", "--no-renames", BASE)
    allowed = set(outer_staging_paths())
    exceptions = set()
    if mode == "staged":
        exceptions, receipt_errors = _receipt_exceptions(
            receipt_name, digest_name, allowed)
        errors.extend(receipt_errors)
        allowed.update(exceptions)
    head_paths = set(head_tree_paths())
    added = allowed - head_paths
    expected = ((set(), tracked, added) if mode == "before"
                else (tracked | added | exceptions, set(), set()))
    for label, actual, wanted in zip(("staged", "unstaged", "untracked"),
                                     (staged, unstaged, untracked), expected):
        for path in sorted(actual ^ wanted):
            errors.append(f"fresh_{mode}_{label}_path_mismatch={path}")
        for path in sorted(actual - allowed):
            errors.append(f"fresh_{mode}_{label}_undeclared={path}")
        print(f"fresh_{mode}_{label}_count={len(actual)} expected={len(wanted)}")
    if mode == "staged":
        whitespace = git("diff", "--cached", "--check")
        if whitespace.returncode:
            errors.append(f"fresh_staged_whitespace_exit={whitespace.returncode}")
        if receipt_name:
            print(f"fresh_staged_receipt_exceptions={len(exceptions)}")
    print(f"fresh_staging_mode={mode} staging_errors={len(errors)}")
    return errors
