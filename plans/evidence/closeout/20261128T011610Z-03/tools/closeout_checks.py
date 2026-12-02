#!/usr/bin/env python3
"""Repository, exact-path, index, raw-evidence, and staging gates."""
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

from closeout_config import (ARCHIVES, BASE, CONCURRENT_TRACKED,
                             CONCURRENT_UNTRACKED, EXCLUDED_REL, NEW_REL,
                             ORIGINAL_COMMIT, RAW_MARKERS, README, ROOT, RUN,
                             RUN_ID, RUN_REL, STAGE_LOGS, TESTED, active_head_exclusion,
                             archive_ids, archive_paths,
                             baseline_entries, content_snapshot, digest_file_set, git, git_lines,
                             index_digest, index_paths, new_paths, outer_staging_paths,
                             read_regular, report)
from closeout_heads import HEAD_PATH, atomic_write, validate_heads
from closeout_logs import input_tokens, validate_log

MANIFEST_MODULE_EXCLUSIONS = frozenset({"tools/closeout_check.py", "tools/markdown_check.py"})

def manifest_module_paths():
    return [name for name in NEW_REL if name.startswith("tools/") and name.endswith(".py")
            and name not in MANIFEST_MODULE_EXCLUSIONS]

def manifest_count_expectations():
    archives = archive_paths()
    def archive_count(run_id):
        prefix = f"plans/evidence/closeout/{run_id}/"
        return sum(name.startswith(prefix) for name in archives)
    return {
        "readme_count": int(str(README) in index_paths()),
        "historical_archive_count": len(archives),
        "original_archive_count": archive_count("20261127T122912Z-01"),
        "previous_correction_count": archive_count("20261127T133742Z-02"),
        "captured_archive_count": len(archives) - archive_count("20261127T122912Z-01")
            - archive_count("20261127T133742Z-02"),
        "new_record_file_count": len(NEW_REL),
        "exclusion_count": len(EXCLUDED_REL),
        "covered_new_count": len(NEW_REL) - len(EXCLUDED_REL),
        "expected": len(index_paths()),
        "verified": len(index_paths()),
    }

def check_manifest_semantics(data):
    errors = []
    refs = data.get("artifact_refs")
    if refs != list(NEW_REL):
        errors.append("manifest_artifact_refs_mismatch")
        actual = [name for name in refs if isinstance(name, str)] if isinstance(refs, list) else []
        for name in sorted(set(NEW_REL) - set(actual)):
            errors.append(f"manifest_artifact_refs_missing={name}")
        for name in sorted(set(actual) - set(NEW_REL)):
            errors.append(f"manifest_artifact_refs_unexpected={name}")
    modules = data.get("closeout_modules")
    module_paths = [entry.get("path") for entry in modules
                    if isinstance(entry, dict)] if isinstance(modules, list) else []
    expected_modules = manifest_module_paths()
    if module_paths != expected_modules:
        errors.append("manifest_closeout_modules_mismatch")
        for name in sorted(set(expected_modules) - set(module_paths)):
            errors.append(f"manifest_closeout_modules_missing={name}")
        for name in sorted(set(module_paths) - set(expected_modules)):
            errors.append(f"manifest_closeout_modules_unexpected={name}")
    integrity = data.get("integrity", {})
    if not isinstance(integrity, dict):
        return errors + ["manifest_integrity_not_object"]
    expected_counts = manifest_count_expectations()
    archives = archive_paths()
    expected_archive_counts = {run_id: sum(name.startswith(
        f"plans/evidence/closeout/{run_id}/") for name in archives) for run_id in archive_ids(archives)}
    if integrity.get("archive_counts") != expected_archive_counts:
        errors.append("manifest_integrity_archive_counts_mismatch")
    for key, expected in expected_counts.items():
        if integrity.get(key) != expected:
            errors.append(f"manifest_integrity_{key}={integrity.get(key)!r}_expected_{expected}")
    expected_exclusions = [str(RUN_REL / name) for name in EXCLUDED_REL]
    if integrity.get("exclusions") != expected_exclusions:
        errors.append("manifest_integrity_exclusions_mismatch")
    counts = {key: integrity.get(key) for key in expected_counts}
    if all(type(value) is int for value in counts.values()):
        if counts["readme_count"] + counts["historical_archive_count"] + counts["covered_new_count"] != counts["expected"]:
            errors.append("manifest_integrity_index_equation_mismatch")
        if counts["original_archive_count"] + counts["previous_correction_count"] + counts["captured_archive_count"] != counts["historical_archive_count"]:
            errors.append("manifest_integrity_archive_equation_mismatch")
        if counts["new_record_file_count"] - counts["exclusion_count"] != counts["covered_new_count"]:
            errors.append("manifest_integrity_new_coverage_equation_mismatch")
    checks = data.get("checks", {})
    c04 = checks.get("C04_negative_control_and_index", {}) if isinstance(checks, dict) else {}
    verified = c04.get("verified_index_entries") if isinstance(c04, dict) else None
    if verified != len(index_paths()):
        errors.append(f"manifest_verified_index_entries={verified!r}_expected_{len(index_paths())}")
    return errors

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
                blob = subprocess.run(("git", "show", f"{ARCHIVES[run_id]}:{path}"), cwd=ROOT,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE)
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
    expected_dirs = {RUN, RUN / "raw", RUN / "tools"}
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

def check_manifest():
    errors = []
    for run_id in archive_ids():
        path = RUN_REL.parent / run_id / "manifest.json"
        try:
            json.loads(read_regular(ROOT / path).decode("utf-8"))
        except (ValueError, UnicodeError) as exc:
            errors.append(f"historical_json={path}:{exc}")
    try:
        data = json.loads(read_regular(RUN / "manifest.json").decode("utf-8"))
    except (ValueError, UnicodeError) as exc:
        return [f"repair_json={exc}"]
    if not isinstance(data, dict):
        return ["repair_json_top_level_not_object"]
    errors.extend(check_manifest_semantics(data))
    if data.get("artifact_refs_file") != "artifact-paths.txt":
        errors.append("manifest_artifact_refs_file_mismatch")
    expected = {"run_id": RUN_ID, "tested_snapshot": TESTED,
                "original_archive_commit": ORIGINAL_COMMIT, "previous_correction_commit": BASE,
                "repair_base": BASE, "repair_commit": None,
                "repair_commit_status": "pending_outer_commit", "repair_tree": None,
                "repair_tree_status": "pending_outer_commit", "external_trust_anchor": None,
                "external_trust_anchor_status": "pending_outer", "formal_evidence": False,
                "run_valid": True, "current_evidence_valid": True, "stale": False,
                "historical_current_evidence": False, "g0_status": "blocked", "release_ready": False}
    for key, value in expected.items():
        if data.get(key) != value:
            errors.append(f"manifest_{key}={data.get(key)!r}")
    if data.get("historical_raw05", {}).get("fully_recoverable") is not False:
        errors.append("manifest_historical_raw05_recovery_not_false")
    independence = data.get("independence", {})
    concurrent = data.get("concurrent_preservation", {})
    if concurrent.get("tracked_unstaged") != sorted(CONCURRENT_TRACKED):
        errors.append("manifest_concurrent_tracked_mismatch")
    if concurrent.get("untracked") != sorted(CONCURRENT_UNTRACKED):
        errors.append("manifest_concurrent_untracked_mismatch")
    if independence.get("external_independent_review_performed") is not False:
        errors.append("manifest_external_review_not_false")
    if independence.get("external_independent_review_status") != "pending_outer":
        errors.append("manifest_external_review_status_not_pending")
    if independence.get("self_certification") is not False:
        errors.append("manifest_self_certification_not_false")
    history = data.get("historical_archives", [])
    if not isinstance(history, list) or {item.get("run_id") for item in history if isinstance(item, dict)} != set(archive_ids()):
        errors.append("manifest_historical_archive_set_mismatch")
    for item in history if isinstance(history, list) else []:
        if not isinstance(item, dict) or item.get("current_evidence_valid") is not False \
                or item.get("old_pass_is_current_evidence") is not False or item.get("stale") is not True:
            errors.append("manifest_historical_pass_current_evidence_forbidden")
    source = data.get("correction_of")
    source_items = [item for item in history if isinstance(item, dict) and item.get("run_id") == source]
    if len(source_items) != 1 or source_items[0].get("status") != "stale_invalid_historical_source":
        errors.append("manifest_source_stale_status_mismatch")
    outer = data.get("outer_review_scope", {})
    if outer.get("staging_paths") != sorted(outer_staging_paths()) \
            or outer.get("staging_path_count") != len(outer_staging_paths()):
        errors.append("manifest_outer_staging_scope_mismatch")
    if outer.get("evidence_readme") != str(README) \
            or outer.get("excluded_main_plan_documents") != sorted(CONCURRENT_TRACKED | CONCURRENT_UNTRACKED):
        errors.append("manifest_outer_review_scope_mismatch")
    product = data.get("product_verification", {})
    for key in ("build_executed", "tests_executed", "m0_evidence"):
        if product.get(key) is not False:
            errors.append(f"manifest_product_{key}_not_false")
    for key in ("build_passed", "tests_passed"):
        if product.get(key) is not None:
            errors.append(f"manifest_product_{key}_not_null")
    print(f"json_manifests={len(archive_ids()) + 1} manifest_errors={len(errors)}")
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
    result = subprocess.run((sys.executable, str(RUN / "tools/markdown_check.py")), cwd=ROOT)
    return [] if result.returncode == 0 else [f"markdown_exit_status={result.returncode}"]

def common():
    errors = []
    for check in (check_paths, check_archives, check_manifest, check_text):
        errors.extend(check())
    errors.extend(validate_heads(exclude_stage=active_head_exclusion()))
    errors.extend(markdown())
    print(f"common_errors={len(errors)}")
    return errors

def staging(mode):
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
    historical = outer_staging_paths() - new_paths() - {str(README)}
    head_paths = set(git_lines("ls-tree", "-r", "--name-only", BASE))
    tracked_history = historical & head_paths
    untracked_history = historical - head_paths
    expected = ((set(), {str(README)} | CONCURRENT_TRACKED | tracked_history,
                 new_paths() | CONCURRENT_UNTRACKED | untracked_history)
                if mode == "before" else (outer_staging_paths(), CONCURRENT_TRACKED,
                                          CONCURRENT_UNTRACKED))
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

def make_index():
    errors = check_raw(("raw/03-preflight.txt", "raw/04-negative-control.txt")) + common()
    if report(errors, "index_generation_precheck"):
        return 1
    lines = [f"{sha256(read_regular(ROOT / name)).hexdigest()}  {name}\n"
             for name in sorted(index_paths())]
    print(f"index_content_snapshot_sha256={content_snapshot()}")
    print(f"index_inputs={input_tokens('verify')}")
    atomic_write(RUN / "SHA256SUMS", "".join(lines).encode("utf-8"))
    print(f"index_generated=true entries={len(lines)} index_sha256={index_digest()}")
    return report(check_index(), "index_generation_result")

def unified(mode):
    errors = common()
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

def final_gate(arguments):
    if len(arguments) != 1 or arguments[0] not in ("--before-stage", "--staged"):
        print("error=final_requires_exactly_one_of_--before-stage_or_--staged")
        print("final_argument_result=FAIL")
        return 2
    errors = common() + check_raw(list(RAW_MARKERS)[2:]) + check_index()
    stage_mode = "before" if arguments[0] == "--before-stage" else "staged"
    errors += staging(stage_mode)
    label = "final_staged_result" if stage_mode == "staged" else "final_pre_stage_result"
    return report(errors, label)
