#!/usr/bin/env python3
"""Shared constants and side-effect-light closeout path helpers."""
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
import os
import re
import stat
import subprocess

ROOT = Path(__file__).resolve().parents[5]
RUN_ID = Path(__file__).resolve().parents[1].name
RUN_REL = Path("plans/evidence/closeout") / RUN_ID
RUN = ROOT / RUN_REL
README = Path("plans/evidence/README.md")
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
    "tools/closeout_heads.py", "tools/closeout_logs.py",
    "tools/closeout_negative.py", "tools/closeout_newrun.py", "tools/markdown_check.py", "tools/run_stage.sh",
    "verify-report.md",
)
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
HEADER_KEYS = ("attempt", "stage", "started_at_utc", "content_snapshot_sha256",
               "previous_attempt_sha256", "inputs", "index_sha256")
BODY_ACTIONS = {stage: "do_" + stage for stage in STAGE_LOGS}
HEAD_FORMAT = "closeout-execution-heads-v1"
HEAD_TRUST_NOTE = "internal tamper evidence only; colluding rewrite requires outer Git or an independent anchor"

def git(*args, cwd=ROOT):
    return subprocess.run(("git",) + args, cwd=cwd, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE)

def git_lines(*args):
    result = git(*args)
    if result.returncode:
        raise RuntimeError(f"git {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout.splitlines()

def new_paths():
    return frozenset(str(RUN_REL / name) for name in NEW_REL)

BASELINE_FORMAT = "closeout-fresh-run-baseline-v1"

def baseline_entries(root=ROOT):
    """Read the initializer's immutable path/hash snapshot, if this is a fresh run."""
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
    """Only the README, this run, and captured archives absent/changed at BASE."""
    head = head_tree_paths()
    changed = set(git_lines("diff", "--name-only", BASE, "--", "plans/evidence/closeout"))
    historical = {name for name in archive_paths() if name not in head or name in changed}
    return frozenset({str(README)}) | new_paths() | historical

def declared_stage_paths():
    declared = read_regular(RUN / "artifact-paths.txt").decode("utf-8").splitlines()
    if declared != sorted(NEW_REL):
        raise RuntimeError("artifact_paths_not_exact_sorted_frozen_set")
    return sorted(outer_staging_paths())

def active_head_exclusion():
    stage = os.environ.get("CLOSEOUT_ACTIVE_STAGE")
    if stage is not None and stage not in STAGE_LOGS:
        raise RuntimeError("invalid_active_stage_context")
    return stage

def index_paths():
    covered = new_paths() - {str(RUN_REL / name) for name in EXCLUDED_REL}
    return frozenset({str(README)}) | archive_paths() | covered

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
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError(f"not_a_regular_file={path}")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            return stream.read()
    finally:
        os.close(descriptor)

def report(errors, label):
    for error in errors:
        print(f"error={error}")
    print(f"{label}=" + ("FAIL" if errors else "PASS"))
    return 1 if errors else 0
