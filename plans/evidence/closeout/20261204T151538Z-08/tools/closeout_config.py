#!/usr/bin/env python3
"""Shared constants and side-effect-light closeout path helpers."""
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
import json
import os
import re
import stat
import subprocess
import sys

from _closeout_zip import logical_tool_path
from closeout_execution_snapshot import attach_secondary_failure


def _close_preserving(descriptor, primary, operation):
    try:
        os.close(descriptor)
    except BaseException as secondary:
        attach_secondary_failure(primary, secondary, operation)

TOOL_PATH = logical_tool_path(__file__)
if len(TOOL_PATH.parents) > 5 and TOOL_PATH.parents[2].name == "closeout":
    # Installed inside a self-contained run.
    ROOT = TOOL_PATH.parents[5]
    RUN_ID = TOOL_PATH.parents[1].name
else:
    # Editable source checkout; deployment still uses the installed-run branch.
    ROOT = TOOL_PATH.parents[1]
    closeout = ROOT / "plans/evidence/closeout"
    run_ids = sorted(path.name for path in closeout.iterdir()
                     if re.fullmatch(r"[0-9]{8}T[0-9]{6}Z-[0-9]{2}", path.name))
    RUN_ID = run_ids[-1] if run_ids else "unconfigured"
RUN_REL = Path("plans/evidence/closeout") / RUN_ID
RUN = ROOT / RUN_REL
README = Path("plans/evidence/README.md")
FRESH_MANIFEST = {}
_CONFIG_ERRORS = []
_MANIFEST_PATH = RUN / "manifest.json"
try:
    _manifest_mode = _MANIFEST_PATH.lstat().st_mode
except FileNotFoundError:
    _manifest_mode = None
except OSError:
    _manifest_mode = None
    _CONFIG_ERRORS.append("fresh_manifest_unreadable")
if _manifest_mode is not None:
    if not stat.S_ISREG(_manifest_mode):
        _CONFIG_ERRORS.append("fresh_manifest_not_regular")
    else:
        try:
            candidate = json.loads(_MANIFEST_PATH.read_bytes().decode("utf-8"))
        except UnicodeError:
            _CONFIG_ERRORS.append("fresh_manifest_invalid_utf8")
        except (ValueError, json.JSONDecodeError):
            _CONFIG_ERRORS.append("fresh_manifest_invalid_json")
        except RecursionError:
            _CONFIG_ERRORS.append("fresh_manifest_nesting_invalid")
        except OSError:
            _CONFIG_ERRORS.append("fresh_manifest_unreadable")
        else:
            if not isinstance(candidate, dict):
                _CONFIG_ERRORS.append("fresh_manifest_not_object")
            else:
                FRESH_MANIFEST = candidate
                if not candidate and "schema_version" not in candidate:
                    _CONFIG_ERRORS.append("fresh_manifest_schema_missing")
                elif "schema_version" in candidate and not isinstance(
                        candidate["schema_version"], str):
                    _CONFIG_ERRORS.append("fresh_manifest_schema_invalid")
FRESH_RUN = FRESH_MANIFEST.get("schema_version") == "closeout-fresh-run-v2"
if FRESH_RUN:
    for _member in ("replay_base", "starting_inputs", "history_baseline",
                    "integrity", "finish_binding", "staged_receipt"):
        if _member in FRESH_MANIFEST and not isinstance(FRESH_MANIFEST[_member], dict):
            _CONFIG_ERRORS.append(f"fresh_manifest_{_member}_not_object")
TESTED = "fbc8015f8ec1ed7d588a2e70d3704447dbd76927"
ORIGINAL_COMMIT = "0744e726be79239923d279cfbb73f206a0ff241d"
BASE = "5018db914e113416266e19d37b4b0aed4e9bd1e5"
ARCHIVES = {"20261127T122912Z-01": ORIGINAL_COMMIT,
            "20261127T133742Z-02": BASE}
NEW_REL = (
    "SHA256SUMS", "artifact-paths.txt", "attachments.md", "commands.txt",
    "execution-heads.json", "exit-review.md", "known-issues.md", "manifest.json",
    "raw/00-pre-repair-state.txt", "raw/01-environment.txt",
    "raw/02-archive-identity.txt", "raw/03-preflight.txt",
    "raw/04-negative-control.txt", "raw/05-final-verification.txt",
    "raw/06-independent-review-boundary.txt", "raw/07-final-state.txt",
    "report.md", "tools/closeout_attempts.py", "tools/closeout_body.py",
    "tools/closeout_check.py", "tools/closeout_checks.py", "tools/closeout_config.py",
    "tools/closeout_heads.py", "tools/closeout_logs.py", "tools/closeout_manifest.py",
    "tools/closeout_negative.py", "tools/closeout_newrun.py", "tools/closeout_state.py",
    "tools/markdown_check.py", "tools/run_stage.sh",
    "verify-report.md",
)
if FRESH_RUN:
    artifacts = FRESH_MANIFEST.get("artifact_refs")
    if not isinstance(artifacts, list) or not artifacts or any(
            not isinstance(name, str) for name in artifacts):
        _CONFIG_ERRORS.append("fresh_manifest_artifact_refs_invalid")
        artifacts = []
    NEW_REL = tuple(artifacts)
    replay_base = FRESH_MANIFEST.get("replay_base")
    if not isinstance(replay_base, dict):
        replay_base = {}
    BASE = replay_base.get("base_commit", "")
    TESTED = BASE
EXCLUDED_REL = ("SHA256SUMS", "execution-heads.json",
                "raw/05-final-verification.txt",
                "raw/06-independent-review-boundary.txt", "raw/07-final-state.txt")
STAGE_LOGS = {
    "environment": "raw/01-environment.txt", "archive": "raw/02-archive-identity.txt",
    "preflight": "raw/03-preflight.txt", "negative": "raw/04-negative-control.txt",
    "verify": "raw/05-final-verification.txt",
    "review": "raw/06-independent-review-boundary.txt",
    "precommit": "raw/07-final-state.txt",
}
LOG_STAGES = {name: stage for stage, name in STAGE_LOGS.items()}
DEPS = {
    "environment": (), "archive": ("environment",),
    "preflight": ("environment", "archive"), "negative": ("preflight",),
    "verify": ("preflight", "negative"), "review": ("verify",),
    "precommit": ("review",),
}
CONCURRENT_TRACKED = frozenset({
    "plans/003-resilience-and-recovery.md", "plans/005-performance-and-release.md",
    "plans/006-delivery-assurance.md", "plans/README.md", "plans/TODO.md",
    "plans/adr/006-performance-and-release-gates.md",
})
CONCURRENT_UNTRACKED = frozenset({"plans/007-production-equivalence-and-rollout.md"})
# These documents affect markdown PASS and are therefore authenticated inputs,
# even when their edits were produced by concurrent work.
MARKDOWN_PASS_INPUTS = CONCURRENT_TRACKED | CONCURRENT_UNTRACKED
if FRESH_RUN:
    starting_inputs = FRESH_MANIFEST.get("starting_inputs")
    if not isinstance(starting_inputs, dict):
        starting_inputs = {}
    starting = starting_inputs.get("files", [])
    if not isinstance(starting, list):
        _CONFIG_ERRORS.append("fresh_starting_inputs_files_not_list")
        starting = []
    MARKDOWN_PASS_INPUTS = frozenset(
        item["path"] for item in starting if isinstance(item, dict)
        and isinstance(item.get("path"), str)
        and item["path"].startswith("plans/")
        and not item["path"].startswith("plans/evidence/closeout/")
        and item["path"].endswith(".md"))
CONFIG_ERRORS = tuple(sorted(set(_CONFIG_ERRORS)))
RAW_MARKERS = {
    "raw/01-environment.txt": ("environment_scope=explicit_non_secret_only", "environment_result=PASS"),
    "raw/02-archive-identity.txt": ("archive_identity_result=PASS",),
    "raw/03-preflight.txt": ("markdown_check_result=PASS", "preflight_result=PASS"),
    "raw/04-negative-control.txt": (
        "negative_control_common=PASS", "negative_control_index=PASS",
        "negative_control_final_before_stage=PASS", "negative_control_final_arguments=PASS",
        "negative_control_staging=PASS", "negative_control_rollback=PASS",
        "negative_control_rollback_state=PASS", "negative_control_begin_failure=PASS",
        "negative_control_finish_guard=PASS", "negative_control_formal_body=PASS",
        "negative_control_body_mutations=PASS", "negative_control_body_nonzero=PASS",
        "negative_control_body_invalid_utf8=PASS", "negative_control_legacy_prefix=PASS",
        "negative_control_legacy_transition=PASS", "negative_control_shell_arity=PASS",
        "negative_control_manifest_semantics=PASS",
        "negative_control_raw05_suffix=PASS", "negative_control_raw06_suffix=PASS",
        "negative_control_raw07_suffix=PASS", "negative_control_stale_heads=PASS",
        "negative_control_head_update_failure=PASS", "negative_control_heads_missing=PASS",
        "negative_control_heads_malformed=PASS", "negative_control_heads_nonobject=PASS",
        "negative_control_entry_types=PASS", "negative_control_raw_symlink=PASS", "negative_control_harness_result=PASS",
        "negative_control_expected_failure_observed=true",
        "negative_control_no_stage_or_commit=true", "negative_control_result=PASS",
    ),
    "raw/05-final-verification.txt": ("verification_result=PASS",),
    "raw/06-independent-review-boundary.txt": (
        "external_independent_review_status=pending_outer",
        "self_certification=false", "review_boundary_result=PASS",
    ),
    "raw/07-final-state.txt": ("commit_boundary=PRE-COMMIT", "precommit_result=PASS"),
}
if FRESH_RUN:
    RAW_MARKERS = {
        "raw/01-environment.txt": RAW_MARKERS["raw/01-environment.txt"],
        "raw/02-archive-identity.txt": RAW_MARKERS["raw/02-archive-identity.txt"],
        "raw/03-preflight.txt": RAW_MARKERS["raw/03-preflight.txt"],
        "raw/04-negative-control.txt": (
            "negative_control_harness_result=PASS",
            "negative_control_expected_failure_observed=true",
            "negative_control_no_stage_or_commit=true", "negative_control_result=PASS"),
        "raw/05-final-verification.txt": RAW_MARKERS["raw/05-final-verification.txt"],
        "raw/06-independent-review-boundary.txt": RAW_MARKERS["raw/06-independent-review-boundary.txt"],
        "raw/07-final-state.txt": RAW_MARKERS["raw/07-final-state.txt"],
    }
HEADER_KEYS = ("attempt", "stage", "started_at_utc", "content_snapshot_sha256",
               "previous_attempt_sha256", "inputs", "index_sha256")
BODY_ACTIONS = {stage: "do_" + stage for stage in STAGE_LOGS}
HEAD_FORMAT = "closeout-execution-heads-v1"
HEAD_TRUST_NOTE = "internal tamper evidence only; colluding rewrite requires outer Git or an independent anchor"

def git(*args, cwd=ROOT):
    # This module is also installed without closeout_runlib; keep its tiny Git
    # boundary self-contained and independent of every caller Git/Python variable.
    environment = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8", "LANG": "C.UTF-8",
                   "PYTHONDONTWRITEBYTECODE": "1", "PYTHONNOUSERSITE": "1",
                   "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                   "GIT_CONFIG_SYSTEM": os.devnull, "GIT_TERMINAL_PROMPT": "0"}
    return subprocess.run(("/usr/bin/git",) + args, cwd=cwd, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env=environment, check=False)

def git_lines(*args):
    result = git(*args)
    if result.returncode:
        raise RuntimeError(f"git {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout.splitlines()

def configuration_errors():
    """Return stable import-boundary failures without dereferencing bad data."""
    return list(CONFIG_ERRORS)


def new_paths():
    return frozenset(str(RUN_REL / name) for name in NEW_REL)

BASELINE_FORMAT = "closeout-fresh-run-baseline-v1"

def baseline_entries(root=ROOT):
    """Read the initializer's immutable path/hash snapshot, if this is a fresh run."""
    if FRESH_RUN:
        history = FRESH_MANIFEST.get("history_baseline", {})
        if not isinstance(history, dict):
            raise ValueError("invalid_history_baseline_not_object")
        runs = history.get("runs", [])
        if not isinstance(runs, list):
            raise ValueError("invalid_history_baseline_runs_not_list")
        entries = []
        for run in runs:
            if not isinstance(run, dict):
                raise ValueError("invalid_history_baseline_run_not_object")
            run_id = run.get("run_id")
            if not isinstance(run_id, str) or not re.fullmatch(
                    r"[0-9]{8}T[0-9]{6}Z-[0-9]{2}", run_id):
                raise RuntimeError("invalid_history_baseline_run_id")
            run_entries = run.get("entries", [])
            if not isinstance(run_entries, list):
                raise ValueError("invalid_history_baseline_entries_not_list")
            for item in run_entries:
                if not isinstance(item, dict):
                    raise ValueError("invalid_history_baseline_entry_not_object")
                if item.get("type") != "file":
                    continue
                item_path = item.get("path", "")
                item_digest = item.get("sha256", "")
                if not isinstance(item_path, str) or not isinstance(item_digest, str):
                    raise ValueError("invalid_baseline_entry_field_type")
                name = f"plans/evidence/closeout/{run_id}/{item_path}"
                relative = Path(name)
                if ".." in relative.parts or not re.fullmatch(
                        r"[0-9a-f]{64}", item_digest):
                    raise RuntimeError(f"invalid_baseline_path={name}")
                entries.append((name, item_digest))
        return tuple(entries)
    path = root / RUN_REL / "raw/00-pre-repair-state.txt"
    if not os.path.lexists(path):
        return ()
    text = read_regular(path).decode("utf-8")
    entries = []
    seen = set()
    for line in text.splitlines():
        match = re.fullmatch(r"archive_file=([0-9a-f]{64})  (.+)", line)
        if not match:
            continue
        digest, name = match.groups()
        relative = Path(name)
        if (relative.is_absolute() or ".." in relative.parts or len(relative.parts) < 5
                or relative.parts[:3] != ("plans", "evidence", "closeout")
                or relative.parts[3] == RUN_ID):
            raise RuntimeError(f"invalid_baseline_path={name}")
        if name in seen:
            raise RuntimeError(f"duplicate_baseline_path={name}")
        seen.add(name)
        entries.append((name, digest))
    return tuple(entries)

def archive_ids(paths=None):
    paths = archive_paths() if paths is None else paths
    return tuple(sorted({Path(name).parts[3] for name in paths}))

def archive_paths():
    captured = baseline_entries()
    if captured:
        return frozenset(name for name, _digest in captured)
    # The source -03 record predates the fresh-run baseline format.
    result = set()
    for run_id, commit in ARCHIVES.items():
        directory = f"plans/evidence/closeout/{run_id}"
        result.update(git_lines("ls-tree", "-r", "--name-only", commit, "--", directory))
    return frozenset(result)

def head_tree_paths():
    return frozenset(git_lines("ls-tree", "-r", "--name-only", BASE))

def outer_staging_paths():
    """Bind every authenticated input, this run, and all referenced history."""
    if FRESH_RUN:
        starting = {item["path"] for item in FRESH_MANIFEST.get(
            "starting_inputs", {}).get("files", []) if isinstance(item, dict)
            and isinstance(item.get("path"), str)}
        return frozenset(starting | set(new_paths()) | set(archive_paths()))
    head = head_tree_paths()
    changed = set(git_lines("diff", "--name-only", BASE, "--", "plans/evidence/closeout"))
    historical = {name for name in archive_paths() if name not in head or name in changed}
    return (frozenset({str(README)}) | MARKDOWN_PASS_INPUTS | new_paths()
            | historical)

def declared_stage_paths():
    declared = read_regular(RUN / "artifact-paths.txt").decode("utf-8").splitlines()
    if declared != sorted(NEW_REL):
        raise RuntimeError("artifact_paths_not_exact_sorted_frozen_set")
    return sorted(outer_staging_paths())

def index_paths():
    covered = new_paths() - {str(RUN_REL / name) for name in EXCLUDED_REL}
    return (frozenset({str(README)}) | MARKDOWN_PASS_INPUTS | archive_paths()
            | covered)

def snapshot_paths():
    mutable = {str(RUN_REL / name) for name in STAGE_LOGS.values()}
    return frozenset(index_paths()) - mutable

def digest_file_set(paths, root=ROOT):
    digest = sha256(b"closeout-content-snapshot-v1\0")
    for name in sorted(paths):
        data = read_regular(root / name)
        encoded = name.encode("utf-8")
        digest.update(len(encoded).to_bytes(4, "big") + encoded)
        digest.update(len(data).to_bytes(8, "big") + data)
    return digest.hexdigest()

def content_snapshot():
    return digest_file_set(snapshot_paths())


def _current_pass_manifest():
    if CONFIG_ERRORS or not FRESH_RUN:
        return None
    try:
        data = json.loads(read_regular(RUN / "manifest.json").decode("utf-8"))
    except (OSError, RuntimeError, ValueError, UnicodeError, RecursionError):
        return None
    if not isinstance(data, dict):
        return None
    passed = (data.get("state") == "executed" and data.get("result") == "pass"
              and data.get("run_valid") is True
              and data.get("current_evidence_valid") is True and data.get("stale") is False)
    return data if passed else None


def fresh_current_pass():
    return _current_pass_manifest() is not None


def log_snapshot():
    """A sealed PASS authenticates the exact pre-finish snapshot transition."""
    data = _current_pass_manifest()
    if data is not None:
        binding = data.get("finish_binding", {})
        if isinstance(binding, dict):
            digest = binding.get("content_snapshot_sha256")
            if isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest):
                return digest
    return content_snapshot()


def log_index_digest():
    data = _current_pass_manifest()
    if data is not None:
        binding = data.get("finish_binding", {})
        if isinstance(binding, dict):
            digest = binding.get("index_sha256")
            if isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest):
                return digest
    return index_digest()


def body_definition(stage):
    """Return the only registered executable body and its current identity."""
    if stage not in BODY_ACTIONS:
        raise ValueError("unknown stage")
    relative = RUN_REL / "tools/run_stage.sh"
    identity = f"{relative}::{BODY_ACTIONS[stage]}"
    return identity, sha256(read_regular(ROOT / relative)).hexdigest()

def index_digest(root=ROOT):
    return sha256(read_regular(root / RUN_REL / "SHA256SUMS")).hexdigest()

def utc_now():
    return datetime.now(timezone.utc).replace(microsecond=0)

def format_utc(value):
    return value.strftime("%Y-%m-%dT%H:%M:%SZ")

def read_regular(path):
    mode = path.lstat().st_mode
    if not stat.S_ISREG(mode):
        raise RuntimeError(f"not_a_regular_file={path}")
    flags = (os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
             | getattr(os, "O_NONBLOCK", 0))
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError(f"not_a_regular_file={path}")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            data = stream.read()
    except BaseException as primary:
        _close_preserving(descriptor, primary, "config_read_close")
        raise
    else:
        os.close(descriptor)
    return data

def report(errors, label):
    if type(label) is not str or re.fullmatch(r"[a-z][a-z0-9_]*", label) is None:
        label = "closeout_result"
        errors = ["invalid_diagnostic_label"]
    elif not isinstance(errors, (list, tuple, set, frozenset)) or any(
            not isinstance(error, str) for error in errors):
        errors = ["invalid_diagnostic_sequence"]
    for error in errors:
        stable = error.encode("unicode_escape", "replace").decode("ascii")
        print(f"error={stable}")
    print(f"{label}=" + ("FAIL" if errors else "PASS"))
    return 1 if errors else 0


def canonical_stage_paths(script_dir, script_path, controlled):
    """Derive logical data paths; the ZIP runner never adds them to sys.path."""
    if not isinstance(script_dir, (str, Path)) or not isinstance(script_path, (str, Path)) \
            or type(controlled) is not bool:
        raise ValueError("canonical_stage_path_arguments_invalid")
    script_dir, script_path = Path(script_dir), Path(script_path)
    config_path = script_dir / "closeout_config.py"
    if not stat.S_ISREG(config_path.lstat().st_mode):
        raise RuntimeError("controlled_config_not_regular")
    if TOOL_PATH != config_path:
        raise RuntimeError("controlled_config_origin_mismatch")
    root = ROOT.resolve(strict=True)
    run = RUN.resolve(strict=True)
    check = script_dir / "closeout_check.py"
    expected_script = run / "tools/run_stage.sh"
    if run != root / RUN_REL or root != ROOT:
        raise RuntimeError("canonical_run_root_mismatch")
    if not stat.S_ISREG(check.lstat().st_mode):
        raise RuntimeError("canonical_check_not_regular")
    if controlled:
        if script_dir != run / "tools" or script_path != expected_script:
            raise RuntimeError("controlled_sealed_runner_origin_mismatch")
    elif not stat.S_ISREG(expected_script.lstat().st_mode) \
            or expected_script.resolve() != script_path:
        raise RuntimeError("canonical_runner_origin_mismatch")
    if any("\n" in str(path) for path in (root, run, check)):
        raise RuntimeError("noncanonical_path_encoding")
    return root, run, check


def main(argv):
    if type(argv) not in (list, tuple) or any(type(item) is not str for item in argv):
        return report(["configuration_arguments_invalid"], "configuration_result")
    argv = list(argv)
    if argv == ["fresh-run"]:
        if CONFIG_ERRORS:
            return report(list(CONFIG_ERRORS), "fresh_run_result")
        return 0 if FRESH_RUN else 1
    if len(argv) == 4 and argv[0] == "canonical-paths" and argv[3] in ("0", "1"):
        for path in canonical_stage_paths(argv[1], argv[2], argv[3] == "1"):
            print(path)
        return 0
    return report(["configuration_arguments_invalid"], "configuration_result")


def cli(argv):
    try:
        return main(argv)
    except BaseException as error:
        try:
            detail = str(error).encode("unicode_escape", "replace").decode("ascii")
        except BaseException:
            detail = "unprintable_exception"
        return report([f"configuration_failed={detail}"], "configuration_result")


if __name__ == "__main__":
    raise SystemExit(cli(sys.argv[1:]))
