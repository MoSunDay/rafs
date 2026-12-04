#!/usr/bin/env python3
"""Repository, exact-path, index, raw-evidence, and staging gates."""
from hashlib import sha256
import os
from pathlib import Path
import re
import stat
import subprocess

from closeout_config import (ARCHIVES, BASE, CONCURRENT_TRACKED,
                             CONCURRENT_UNTRACKED, EXCLUDED_REL, FRESH_RUN,
                             MARKDOWN_PASS_INPUTS,
                             NEW_REL, RAW_MARKERS, README, ROOT, RUN, RUN_REL,
                             STAGE_LOGS, archive_ids, archive_paths, baseline_entries,
                             content_snapshot, digest_file_set, git, git_lines,
                             index_digest, index_paths, new_paths, outer_staging_paths,
                             read_regular, report)
from closeout_runlib import git_command, public_environment, python_command
from closeout_heads import HEAD_PATH, atomic_write, validate_heads
from closeout_logs import input_tokens, validate_log
from closeout_manifest import check_manifest, require_current_pass
from closeout_fresh_staging import fresh_staging
from closeout_check_final import final_gate, fresh_final_gate
from _closeout_zip import sealed_fds

def check_raw(names):
    errors = []
    for name in names:
        parsed, current = validate_log(name)
        errors.extend(current)
        records = parsed["records"]
        identity = "none" if not records else (f"attempt={records[-1]['attempt']} "
            f"attempt_sha256={records[-1]['digest']} "
            f"content_snapshot_sha256={records[-1]['snapshot']} "
            f"index_sha256={records[-1]['index']}")
        print(f"raw={name} validation_errors={len(current)} {identity}")
        if parsed["legacy_attempts"]:
            print(f"raw_legacy_unverified={name} legacy_attempts={parsed['legacy_attempts']} "
                  f"legacy_history_sha256={parsed['legacy_sha256']}")
    return errors

def scan_archive(directory, frozen):
    """Enumerate one archive without following links or ignoring special entries."""
    errors = []
    files = set()
    root = ROOT / directory
    current = ROOT
    for part in directory.parts:
        current = current / part
        try:
            mode = current.lstat().st_mode
        except OSError as exc:
            errors.append(f"archive_directory_unavailable={current.relative_to(ROOT)}:{exc}")
            return files, errors
        if not stat.S_ISDIR(mode):
            errors.append(f"archive_not_real_directory={current.relative_to(ROOT)}")
            return files, errors
    expected_dirs = {root}
    for name in frozen:
        parent = (ROOT / name).parent
        while parent != root:
            expected_dirs.add(parent)
            parent = parent.parent
    directories = {root}
    def walk(path):
        with os.scandir(path) as entries:
            for entry in sorted(entries, key=lambda item: item.name):
                child = Path(entry.path)
                relative = str(child.relative_to(ROOT))
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISDIR(mode):
                    if child not in expected_dirs:
                        errors.append(f"archive_unexpected_directory={relative}")
                        continue
                    directories.add(child)
                    walk(child)
                elif stat.S_ISREG(mode):
                    files.add(relative)
                    if relative not in frozen:
                        errors.append(f"archive_unexpected={relative}")
                else:
                    errors.append(f"archive_non_regular_forbidden={relative}")
    walk(root)
    for path in sorted(expected_dirs - directories):
        errors.append(f"archive_missing_directory={path.relative_to(ROOT)}")
    return files, errors

def check_archives():
    if FRESH_RUN:
        from closeout_fresh import history_errors
        errors = history_errors()
        print("historical_pass_is_current_evidence=false")
        return errors
    errors = []
    captured = dict(baseline_entries())
    expected = set(captured) if captured else set(archive_paths())
    baseline_text = read_regular(RUN / "raw/00-pre-repair-state.txt").decode("utf-8")
    for run_id in archive_ids(expected):
        directory = Path("plans/evidence/closeout") / run_id
        frozen = {p for p in expected if p.startswith(str(directory) + "/")}
        live, scan_errors = scan_archive(directory, frozen)
        errors.extend(scan_errors)
        for path in sorted(frozen ^ live):
            errors.append(f"archive_path_mismatch={path}")
        for path in sorted(frozen & live):
            data = read_regular(ROOT / path)
            if captured and sha256(data).hexdigest() != captured[path]:
                errors.append(f"archive_byte_mismatch={path}")
            if run_id in ARCHIVES:
                blob = subprocess.run(git_command("show", f"{ARCHIVES[run_id]}:{path}"),
                                      cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                      env=public_environment())
                if blob.returncode or data != blob.stdout:
                    errors.append(f"archive_byte_mismatch={path}")
        print(f"archive={run_id} commit={ARCHIVES.get(run_id, 'raw00_snapshot')} files={len(frozen)}")
        print(f"archive_current_evidence_valid=false archive={run_id}")
        if captured:
            match = re.search(rf"(?m)^archive_run={re.escape(run_id)} files=([0-9]+) content_sha256=([0-9a-f]{{64}})$",
                              baseline_text)
            if not match or int(match.group(1)) != len(frozen):
                errors.append(f"archive_baseline_run_mismatch={run_id}")
                continue
            before = match.group(2)
            if frozen <= live:
                after = digest_file_set(frozen)
                print(f"archive_preservation_run={run_id} before_sha256={before} after_sha256={after}")
                if before != after:
                    errors.append(f"archive_preservation_hash_mismatch={run_id}")
            else:
                errors.append(f"archive_preservation_after_unavailable={run_id}")
    diff = git("diff", "--exit-code", BASE, "--",
               "plans/evidence/closeout/20261127T122912Z-01",
               "plans/evidence/closeout/20261127T133742Z-02")
    if diff.returncode:
        errors.append(f"archive_diff_exit_status={diff.returncode}")
    if captured:
        print("archive_preservation_comparison=" + ("FAIL" if errors else "PASS"))
    print("historical_pass_is_current_evidence=false")
    print(f"archive_files={len(expected)} archive_errors={len(errors)}")
    return errors

def scan_exact_paths():
    """Use lstat/scandir so every non-regular entry is visible and rejected."""
    errors = []
    expected = new_paths()
    expected_dirs = {RUN}
    for name in NEW_REL:
        parent = (RUN / name).parent
        while parent != RUN:
            if RUN not in parent.parents:
                raise RuntimeError(f"new_artifact_escapes_run={name}")
            expected_dirs.add(parent)
            parent = parent.parent
    files = set()
    directories = set()
    if not stat.S_ISDIR(RUN.lstat().st_mode):
        return files, [f"new_run_not_real_directory={RUN_REL}"]
    directories.add(RUN)
    def walk(directory):
        with os.scandir(directory) as entries:
            for entry in entries:
                path = Path(entry.path)
                relative = str(path.relative_to(ROOT))
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISDIR(mode):
                    if path not in expected_dirs:
                        errors.append(f"new_unexpected_directory={relative}")
                        continue
                    directories.add(path)
                    walk(path)
                elif stat.S_ISREG(mode):
                    files.add(relative)
                    if relative not in expected:
                        errors.append(f"new_unexpected={relative}")
                else:
                    errors.append(f"new_non_regular_forbidden={relative}")
    walk(RUN)
    for directory in sorted(expected_dirs - directories):
        errors.append(f"new_missing_directory={directory.relative_to(ROOT)}")
    for path in sorted(expected - files):
        errors.append(f"new_missing={path}")
    return files, errors

def check_paths():
    files, errors = scan_exact_paths()
    declared = read_regular(RUN / "artifact-paths.txt").decode("utf-8").splitlines()
    if declared != sorted(NEW_REL):
        errors.append("artifact_paths_not_exact_sorted_frozen_set")
    print(f"new_files={len(files)} expected_new={len(NEW_REL)} exclusions={len(EXCLUDED_REL)}")
    print(f"frozen_index_paths={len(index_paths())} path_errors={len(errors)}")
    return errors

def check_text():
    errors = []
    paths = sorted(new_paths() | {str(README)})
    for name in paths:
        try:
            data = read_regular(ROOT / name)
        except (OSError, RuntimeError) as exc:
            errors.append(f"text_unreadable={name}:{exc}")
            continue
        try:
            data.decode("utf-8")
        except UnicodeDecodeError as exc:
            errors.append(f"utf8={name}:{exc}")
        if data and not data.endswith(b"\n"):
            errors.append(f"final_newline={name}")
        for number, line in enumerate(data.splitlines(), 1):
            if line.rstrip(b" \t\r") != line:
                errors.append(f"trailing_whitespace={name}:{number}")
    print(f"text_files={len(paths)} whitespace_errors={len(errors)}")
    return errors

def check_index():
    errors = []
    lines = read_regular(RUN / "SHA256SUMS").decode("utf-8").splitlines()
    entries = {}
    for line in lines:
        match = re.fullmatch(r"([0-9a-f]{64})  ([^\n]+)", line)
        if not match:
            errors.append(f"index_malformed={line!r}")
            continue
        digest, name = match.groups()
        if name in entries:
            errors.append(f"index_duplicate={name}")
        entries[name] = digest
    expected = index_paths()
    for name in sorted(set(entries) ^ expected):
        errors.append(f"index_path_mismatch={name}")
    for name in sorted(set(entries) & expected):
        actual = sha256(read_regular(ROOT / name)).hexdigest()
        if entries[name] != actual:
            errors.append(f"index_hash_mismatch={name}")
    print(f"index_entries={len(entries)} expected={len(expected)} index_errors={len(errors)}")
    return errors

def markdown():
    required = [f"--require={name}" for name in sorted(MARKDOWN_PASS_INPUTS)]
    environment = public_environment()
    result = subprocess.run(python_command(RUN / "tools/markdown_check.py", *required,
                                          environment=environment),
                            cwd=ROOT, env=environment, pass_fds=sealed_fds(environment))
    return [] if result.returncode == 0 else [f"markdown_exit_status={result.returncode}"]

def common(allow_unexecuted=False):
    errors = []
    for check in (check_paths, check_archives, check_manifest, check_text):
        errors.extend(check())
    if FRESH_RUN:
        from closeout_fresh import check_starting_inputs, pass_claim, unexecuted_errors
        errors.extend(check_starting_inputs())
        errors.extend(unexecuted_errors(allow_unexecuted))
        if pass_claim() is not None:
            # Preserve complete-binding diagnostics even when authoritative
            # current_pass() rejects the static public PASS claim.
            from closeout_finish import bound_receipt_errors
            errors.extend(bound_receipt_errors())
    errors.extend(validate_heads())
    errors.extend(markdown())
    print(f"common_errors={len(errors)} current_run_pass_required={not allow_unexecuted}")
    return errors

def staging(mode, receipt_name=None, digest_name=None):
    if FRESH_RUN:
        return fresh_staging(mode, receipt_name, digest_name)
    errors = []
    head = git_lines("rev-parse", "HEAD")
    if head != [BASE]:
        errors.append(f"head_not_repair_base={head}")
    def names(*args):
        result = git(*args)
        if result.returncode:
            raise RuntimeError(result.stderr.strip())
        return set(filter(None, result.stdout.split("\0")))
    staged = names("diff", "--cached", "--name-only", "-z", "--no-renames")
    unstaged = names("diff", "--name-only", "-z", "--no-renames")
    untracked = names("ls-files", "--others", "--exclude-standard", "-z")
    historical = (outer_staging_paths() - new_paths() - {str(README)}
                  - MARKDOWN_PASS_INPUTS)
    head_paths = set(git_lines("ls-tree", "-r", "--name-only", BASE))
    tracked_history = historical & head_paths
    untracked_history = historical - head_paths
    expected = ((set(), {str(README)} | CONCURRENT_TRACKED | tracked_history,
                 new_paths() | CONCURRENT_UNTRACKED | untracked_history)
                if mode == "before" else (outer_staging_paths(), set(), set()))
    for label, actual, wanted in zip(("staged", "unstaged", "untracked"),
                                     (staged, unstaged, untracked), expected):
        for path in sorted(actual ^ wanted):
            errors.append(f"{mode}_{label}_path_mismatch={path}")
        print(f"{mode}_{label}_count={len(actual)}")
    if mode == "staged":
        whitespace = git("diff", "--cached", "--check")
        if whitespace.returncode:
            errors.append(f"staged_whitespace_exit={whitespace.returncode}")
    print(f"staging_mode={mode} staging_errors={len(errors)}")
    return errors

def make_index(allow_unexecuted=False):
    errors = check_raw(("raw/03-preflight.txt", "raw/04-negative-control.txt")) + common(allow_unexecuted)
    if report(errors, "index_generation_precheck"):
        return 1
    lines = [f"{sha256(read_regular(ROOT / name)).hexdigest()}  {name}\n"
             for name in sorted(index_paths())]
    print(f"index_content_snapshot_sha256={content_snapshot()}")
    print(f"index_inputs={input_tokens('verify')}")
    atomic_write(RUN / "SHA256SUMS", "".join(lines).encode("utf-8"))
    print(f"index_generated=true entries={len(lines)} index_sha256={index_digest()}")
    return report(check_index(), "index_generation_result")

def unified(mode, allow_unexecuted=False):
    errors = common(allow_unexecuted)
    names = ["raw/03-preflight.txt", "raw/04-negative-control.txt"]
    if mode in ("review", "precommit", "final"):
        names.append("raw/05-final-verification.txt")
    if mode in ("precommit", "final"):
        names.append("raw/06-independent-review-boundary.txt")
    if mode == "final":
        names.append("raw/07-final-state.txt")
    errors += check_raw(names) + check_index()
    if mode == "review":
        print("review_record_kind=executor_prepared_boundary_only")
        print("external_independent_review_performed=false")
        print("external_independent_review_status=pending_outer")
        print("self_certification=false")
        print("external_review_note=an outer reviewer must supply a separately anchored record")
        return report(errors, "review_boundary_result")
    if mode == "precommit":
        errors += staging("before")
        print("commit_boundary=PRE-COMMIT")
        return report(errors, "precommit_result")
    if mode == "verify":
        return report(errors, "verification_result")
    return report(errors, "final_raw_and_closure_result")
