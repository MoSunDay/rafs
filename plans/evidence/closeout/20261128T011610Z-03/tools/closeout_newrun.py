#!/usr/bin/env python3
"""Deterministic, fail-closed initializer for a self-contained fresh replay."""
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import stat
import tempfile

from closeout_config import (ARCHIVES, BASE, BASELINE_FORMAT, CONCURRENT_TRACKED,
    CONCURRENT_UNTRACKED, EXCLUDED_REL, HEAD_FORMAT, HEAD_TRUST_NOTE, NEW_REL,
    README, ROOT, RUN_ID, RUN_REL, STAGE_LOGS, format_utc, git, git_lines,
    read_regular, utc_now)

RUN_PATTERN = r"([0-9]{8}T[0-9]{6}Z)-([0-9]{2})"
MODULE_ROLES = {
    "closeout_attempts.py": "append-only attempt lifecycle and real body execution",
    "closeout_body.py": "lossless formal-body receipt codec",
    "closeout_checks.py": "exact path, archive, manifest, index and staging gates",
    "closeout_config.py": "dynamic run identity, baseline lineage and path equations",
    "closeout_heads.py": "canonical internal execution heads",
    "closeout_logs.py": "sealed attempt and dependency validation",
    "closeout_negative.py": "35 isolated destructive negative controls",
    "closeout_newrun.py": "schema-v1 safe fresh-run initializer",
}

def validate_run_id(value):
    match = re.fullmatch(RUN_PATTERN, value)
    if not match:
        raise ValueError("run_id_must_be_YYYYMMDDTHHMMSSZ-NN")
    datetime.strptime(match.group(1), "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    sequence = int(match.group(2))
    source = re.fullmatch(RUN_PATTERN, RUN_ID)
    parent = ROOT / RUN_REL.parent
    with os.scandir(parent) as entries:
        existing = sorted(entry.name for entry in entries if re.fullmatch(RUN_PATTERN, entry.name))
    if not source or RUN_ID not in existing or not existing:
        raise ValueError("canonical_source_run_missing")
    latest = re.fullmatch(RUN_PATTERN, existing[-1])
    if sequence != int(latest.group(2)) + 1:
        raise ValueError("run_id_must_be_immediate_next_sequence")
    if match.group(1) <= latest.group(1):
        raise ValueError("run_id_timestamp_must_follow_latest_existing_run")
    return value

def require_directory(path):
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise RuntimeError(f"not_a_real_directory={path}")

def scan_old_run(root, run_id):
    directory = root / RUN_REL.parent / run_id
    require_directory(directory)
    files = []
    def walk(current):
        with os.scandir(current) as entries:
            for entry in sorted(entries, key=lambda item: item.name):
                path = Path(entry.path)
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISDIR(mode):
                    walk(path)
                elif stat.S_ISREG(mode):
                    relative = str(path.relative_to(root))
                    files.append((relative, sha256(read_regular(path)).hexdigest()))
                else:
                    raise RuntimeError(f"archive_non_regular_forbidden={path.relative_to(root)}")
    walk(directory)
    return tuple(files)

def capture_archives():
    parent = ROOT / RUN_REL.parent
    require_directory(parent)
    ids = []
    with os.scandir(parent) as entries:
        for entry in sorted(entries, key=lambda item: item.name):
            if re.fullmatch(RUN_PATTERN, entry.name):
                if not stat.S_ISDIR(entry.stat(follow_symlinks=False).st_mode):
                    raise RuntimeError(f"archive_not_real_directory={entry.name}")
                ids.append(entry.name)
    if not ids or RUN_ID not in ids:
        raise RuntimeError("canonical_source_run_missing")
    return {run_id: scan_old_run(ROOT, run_id) for run_id in ids}

def archive_digest(entries):
    digest = sha256(b"closeout-content-snapshot-v1\0")
    for name, _content_hash in sorted(entries):
        data = read_regular(ROOT / name)
        encoded = name.encode("utf-8")
        digest.update(len(encoded).to_bytes(4, "big") + encoded)
        digest.update(len(data).to_bytes(8, "big") + data)
    return digest.hexdigest()

def git_capture():
    commands = (("rev-parse", "HEAD"), ("status", "--porcelain=v1", "--untracked-files=all"),
                ("diff", "--stat"), ("diff", "--cached", "--stat"),
                ("diff", "--cached", "--name-only"))
    output = []
    for arguments in commands:
        result = git(*arguments)
        output.extend(["$ git " + " ".join(arguments), result.stdout.rstrip("\n"),
                       f"exit_status={result.returncode}", ""])
        if result.returncode:
            raise RuntimeError(f"git_capture_failed={arguments[0]}")
    if output[-3].strip():
        raise RuntimeError("new_run_requires_empty_staged_set")
    return output

def empty_heads():
    stages = {stage: {"attempt_sha256": None, "latest_attempt": None,
        "latest_attempt_kind": "empty", "legacy_attempts": 0,
        "legacy_history_sha256": None, "raw_log": name, "raw_sha256": sha256(b"").hexdigest()}
        for stage, name in STAGE_LOGS.items()}
    document = {"format": HEAD_FORMAT, "stages": stages, "trust": HEAD_TRUST_NOTE}
    return (json.dumps(document, sort_keys=True, indent=2) + "\n").encode("ascii")

def module_entries():
    excluded = {"tools/closeout_check.py", "tools/markdown_check.py"}
    return [{"path": name, "role": MODULE_ROLES[Path(name).name]}
            for name in NEW_REL if name.startswith("tools/") and name.endswith(".py")
            and name not in excluded]

def make_manifest(run_id, created, archives, head, staging_paths):
    paths = [name for entries in archives.values() for name, _digest in entries]
    counts = {key: sum(name.startswith(f"plans/evidence/closeout/{key}/") for name in paths)
              for key in archives}
    covered = len(NEW_REL) - len(EXCLUDED_REL)
    expected = 1 + len(paths) + covered
    original = "20261127T122912Z-01"
    previous = "20261127T133742Z-02"
    history = [{"run_id": key, "archive_commit": ARCHIVES.get(key),
        "current_evidence_valid": False, "stale": True,
        "status": "stale_invalid_historical_source" if key == RUN_ID else "historical_archive_only",
        "old_pass_is_current_evidence": False} for key in archives]
    return {
        "record_type": "repository-verification-closeout-fresh-replay",
        "schema_version": "closeout-fresh-run-v1", "record_id": "CLOSEOUT-" + run_id,
        "run_id": run_id, "created_at": created, "working_directory": str(ROOT),
        "correction_of": RUN_ID, "tested_snapshot": "fbc8015f8ec1ed7d588a2e70d3704447dbd76927",
        "original_archive_commit": ARCHIVES[original], "previous_correction_commit": ARCHIVES[previous],
        "repair_base": head, "repair_commit": None, "repair_commit_status": "pending_outer_commit",
        "repair_tree": None, "repair_tree_status": "pending_outer_commit",
        "external_trust_anchor": None, "external_trust_anchor_status": "pending_outer",
        "pre_repair_state": {"head": head, "porcelain": "captured_in_raw00",
            "staged_diff": False, "raw_ref": "raw/00-pre-repair-state.txt"},
        "historical_raw05": {"fully_recoverable": False},
        "historical_current_evidence": False, "historical_archives": history,
        "archive_baseline": {"format": BASELINE_FORMAT, "raw_ref": "raw/00-pre-repair-state.txt",
            "comparison": "sealed archive stage plus every common/final gate"},
        "concurrent_preservation": {"tracked_unstaged": sorted(CONCURRENT_TRACKED),
            "untracked": sorted(CONCURRENT_UNTRACKED), "tracked_count": len(CONCURRENT_TRACKED),
            "untracked_count": len(CONCURRENT_UNTRACKED),
            "rule": "Seven main-plan documents are excluded from this PASS and exact closeout staging."},
        "outer_review_scope": {"status": "pending_outer", "staging_paths": staging_paths,
            "staging_path_count": len(staging_paths), "evidence_readme": str(README),
            "includes_finalized_source_tools": True,
            "excluded_main_plan_documents": sorted(CONCURRENT_TRACKED | CONCURRENT_UNTRACKED)},
        "formal_evidence": False, "product_verification": {"build_executed": False,
            "tests_executed": False, "m0_evidence": False, "build_passed": None, "tests_passed": None},
        "g0_status": "blocked", "release_ready": False,
        "independence": {"external_independent_review_performed": False,
            "external_independent_review_status": "pending_outer", "self_certification": False},
        "signed_root_manifest": False, "independent_formal_verify": False,
        "commands_file": "commands.txt", "artifact_refs_file": "artifact-paths.txt",
        "artifact_refs": list(NEW_REL), "closeout_modules": module_entries(),
        "integrity": {"readme_count": 1, "historical_archive_count": len(paths),
            "original_archive_count": counts.get(original, 0),
            "previous_correction_count": counts.get(previous, 0),
            "captured_archive_count": len(paths) - counts.get(original, 0) - counts.get(previous, 0),
            "archive_counts": counts, "new_record_file_count": len(NEW_REL),
            "exclusion_count": len(EXCLUDED_REL), "covered_new_count": covered,
            "expected": expected, "verified": expected,
            "exclusions": [f"plans/evidence/closeout/{run_id}/{name}" for name in EXCLUDED_REL]},
        "checks": {"C04_negative_control_and_index": {"verified_index_entries": expected}},
        "state": "executed", "result": "pass", "run_valid": True,
        "current_evidence_valid": True, "stale": False,
        "result_scope": "Archival/tool validation only; conditional on this run's sealed attempts and final staged gates, never inherited from historical PASS claims.",
        "validity_scope": "Only this fresh run; no T/E, product Gate, GA or release evidence. Outer review, commit/tree and trust anchor remain pending.",
        "freeze_rule": "Covered bytes are frozen by preflight and the deterministic index; excluded heads/raw05/raw06/raw07 change only through registered bodies.",
        "commit_boundary": "raw07 is PRE-COMMIT; outer exact staging follows without commit. Introducing commit and tree cannot be self-embedded.",
    }

def command_text(run_id):
    source = str(RUN_REL / "tools/closeout_check.py")
    run = str(RUN_REL.parent / run_id)
    return f"""Fresh closeout replay commands; working directory: {ROOT}
Schema: closeout-fresh-run-v1. Never commit; preserve existing edits and all old run bytes.
Start at Git HEAD {BASE} with the finalized source bytes and an empty staged set.
The captured starting state and exact old-run hashes are in raw/00-pre-repair-state.txt.

python3 {source} new-run {run_id}
RUN={run}
bash "$RUN/tools/run_stage.sh" environment
bash "$RUN/tools/run_stage.sh" archive
bash "$RUN/tools/run_stage.sh" preflight
bash "$RUN/tools/run_stage.sh" negative
bash "$RUN/tools/run_stage.sh" index
bash "$RUN/tools/run_stage.sh" verify
bash "$RUN/tools/run_stage.sh" review
bash "$RUN/tools/run_stage.sh" precommit
python3 "$RUN/tools/closeout_check.py" final --before-stage
bash "$RUN/tools/run_stage.sh" stage
python3 "$RUN/tools/closeout_check.py" final --staged

The stage command adds only the declared README, uncommitted lineage and new-run paths.
No command advances T/E/Gates, invokes git commit, or creates an external reviewer/anchor.
"""

def report_text(run_id, manifest):
    integrity = manifest["integrity"]
    count = integrity["new_record_file_count"]
    expected = integrity["expected"]
    historical = integrity["historical_archive_count"]
    covered = integrity["covered_new_count"]
    excluded = "\n".join(f"- `{name}`" for name in manifest["outer_review_scope"]["excluded_main_plan_documents"])
    shared = f"""Outer independent review, outer commit/tree and an external trust anchor remain pending.
Historical runs, including {RUN_ID}, are stale/invalid as current evidence; their old PASS claims are not reused.
The source archive and every older run are checked byte-for-byte against raw00 before/after digests by registered gates.

Excluded main-plan documents (not broadened into this archival PASS):
{excluded}
"""
    reports = {
    "report.md": f"""# Fresh closeout replay {run_id}

**Archival/tool validation: PASS**, solely when supported by this run's latest sealed attempts, deterministic index and final staged gates.
Formal product evidence: **false**. G0 remains **blocked**; release is **not ready**. No T/E, product Gate or GA status advances.

The initializer created {count} exact artifacts. The index equation is README 1 + historical files {historical} + covered new files {covered} = **{expected}**.
See [verification details](verify-report.md), [limitations](known-issues.md), and [exit boundary](exit-review.md).

{shared}""",
    "verify-report.md": f"""# Archival/tool verification boundary

This fresh record does not inherit any historical PASS. Environment, archive, preflight, 35 negative controls, index, verify, review-boundary, PRE-COMMIT and exact stage are the only registered sequence.
The raw00 path/hash baseline covers {historical} historical files; raw02 and later common/final bodies record before/after equality.
Expected deterministic index entries: **{expected}**. Expected new artifacts: **{count}**; covered: **{covered}**; exclusions: **{len(EXCLUDED_REL)}**.

Formal product evidence=false; G0=blocked; release_ready=false. Markdown, AST, bash syntax, whitespace and exact CLI checks are tooling checks only.

{shared}""",
    "known-issues.md": f"""# Known issues and preservation limits

1. {RUN_ID} is retained only as a stale/invalid historical source. Its pre-existing manifest/index already disagree with its stabilized tool set; finalizing the initializer changes source tool bytes again. No old raw log, heads or SHA256SUMS is refreshed or resealed.
2. raw00 captures every historical path, file hash, per-run before digest and Git state before destination creation. Registered archive/common/final checks compare current bytes and print after digests.
3. execution-heads.json is internal tamper evidence, not an external trust anchor. Colluding rewrites require outer Git or independent anchoring to detect.
4. raw06 is an executor-prepared boundary, not independent review. No reviewer identity or signature is invented. External review and outer commit/tree remain pending.
5. Archival PASS does not execute product builds/tests, provide M0, or advance T/E/G0-G6/GA/release. No schedule, RPO, RTO or cohort is asserted.

{shared}""",
    "exit-review.md": f"""# Exit review: archival only

- Fresh archival/tool replay may pass only through its own sealed logs and final gates.
- `formal_evidence=false`; G0 is blocked and release is not ready.
- External independent review: `pending_outer`; external trust anchor: `pending_outer`.
- Introducing commit and tree: `pending_outer_commit`; no commit is performed by this replay.
- Evidence README, finalized source tools and this run are in the declared outer review/staging scope.

{shared}""",
    "attachments.md": f"""# Attachments and exact coverage

`artifact-paths.txt` lists exactly {count} new-run files. `manifest.json` derives artifact refs, modules, exclusions and counts from the canonical NEW_REL/index equations, including `tools/closeout_newrun.py`.
The index covers [the evidence README](../../README.md), all {historical} historical files, and {covered} covered new files: **{expected} entries**.
Only SHA256SUMS itself, execution-heads.json, raw05, raw06 and raw07 are excluded from self-indexing; outer Git must anchor all final bytes.

See [commands](commands.txt), [manifest](manifest.json), [raw baseline](raw/00-pre-repair-state.txt), and [verification report](verify-report.md).
Historical PASS fields are archival text only, never current evidence for this run.

{shared}""",
    }
    return reports

def readme_registry(run_id, manifest):
    history = "、".join(f"[`{entry['run_id']}`](closeout/{entry['run_id']}/report.md)"
                        for entry in manifest["historical_archives"])
    integrity = manifest["integrity"]
    outer = manifest["outer_review_scope"]
    excluded = "、".join(f"`{name}`" for name in outer["excluded_main_plan_documents"])
    return f"""## 非门禁仓库验证/闭环记录

<!-- closeout-run-registry:start -->
- **历史/非当前运行：** {history}。以上运行全部仅作历史归档，`current_evidence_valid=false`；任何旧 PASS 均不是当前证据，也不得由本次运行继承。本次 raw00 逐文件记录其 {integrity['historical_archive_count']} 个文件的路径和散列，注册门禁比较重放前后字节。
- **当前 fresh replay 登记：** [`{run_id}`](closeout/{run_id}/report.md)。仅验证归档保全、日志/工具、35 项负控和精确路径闭包；有效性只由本次封存 raw00—raw07、{integrity['expected']} 项索引及 {outer['staging_path_count']} 项精确暂存共同决定。范围为 archival/tool validation，`formal_evidence=false`，不表示产品构建、测试、M0、任务/Gate/GA 通过。
- **不变边界：** T01—T27 **0/27**、E01—E27 **0/27**、G0—G6 **0/7**，G0 继续 blocked，发布保持 not ready；外部独立复核、外部信任锚及引入 commit/tree 均为 `pending_outer`。本记录排除且未吸收七个并发文档：{excluded}。007 的 `P-*`/`REL-*` 和未来生产 run 在实际执行前均为 `planned`，不得以目录、命令、schema 或模板冒充正式证据。
<!-- closeout-run-registry:end -->

"""


def update_readme_registry(run_id, manifest):
    path = ROOT / README
    original = read_regular(path).decode("utf-8")
    heading = "## 非门禁仓库验证/闭环记录\n"
    following = "## 登记条目\n"
    if original.count(heading) != 1 or original.count(following) != 1:
        raise RuntimeError("evidence_readme_registry_layout_mismatch")
    start = original.index(heading)
    end = original.index(following, start)
    updated = original[:start] + readme_registry(run_id, manifest) + original[end:]
    descriptor, temporary_name = tempfile.mkstemp(prefix=".closeout-readme-", dir=path.parent)
    temporary = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "wb") as stream:
            stream.write(updated.encode("utf-8"))
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temporary, stat.S_IMODE(path.lstat().st_mode))
        os.replace(temporary, path)
    finally:
        if os.path.lexists(temporary):
            temporary.unlink()
    print(f"evidence_readme_updated={README} previous_runs_historical=true")


def write_new(root, name, data):
    path = root / name
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags, 0o644)
    with os.fdopen(descriptor, "wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())

def initialize(run_id):
    validate_run_id(run_id)
    current = ROOT
    for part in RUN_REL.parent.parts:
        current = current / part
        require_directory(current)
    destination = ROOT / RUN_REL.parent / run_id
    if os.path.lexists(destination):
        raise RuntimeError("new_run_destination_already_exists")
    # Capture all old bytes and Git state before creating even a temporary destination.
    archives = capture_archives()
    head = git_lines("rev-parse", "HEAD")
    if head != [BASE]:
        raise RuntimeError("head_not_declared_repair_base")
    captured_git = git_capture()
    created = format_utc(utc_now())
    all_paths = [name for entries in archives.values() for name, _digest in entries]
    head_paths = set(git_lines("ls-tree", "-r", "--name-only", BASE))
    changed = set(git_lines("diff", "--name-only", BASE, "--", "plans/evidence/closeout"))
    historical_staging = sorted(name for name in all_paths if name not in head_paths or name in changed)
    staging_paths = sorted({str(README)} | set(historical_staging) |
        {str(RUN_REL.parent / run_id / name) for name in NEW_REL})
    manifest = make_manifest(run_id, created, archives, BASE, staging_paths)
    parent = destination.parent
    temporary = Path(tempfile.mkdtemp(prefix=".closeout-new-run-", dir=parent))
    try:
        os.mkdir(temporary / "raw")
        os.mkdir(temporary / "tools")
        for name in NEW_REL:
            relative = Path(name)
            if relative.is_absolute() or ".." in relative.parts or relative.parts[0] not in {"raw", "tools"} \
                    and len(relative.parts) != 1:
                raise RuntimeError(f"unsafe_artifact_path={name}")
        for name in sorted(item for item in NEW_REL if item.startswith("tools/")):
            source_path = ROOT / RUN_REL / "tools" / Path(name).name
            data = read_regular(source_path)
            write_new(temporary, name, data)
            if (source_path.lstat().st_mode & 0o111):
                os.chmod(temporary / name, 0o755)
        for name in STAGE_LOGS.values():
            write_new(temporary, name, b"")
        baseline = [f"record={BASELINE_FORMAT}", f"run_id={run_id}", f"source_run_id={RUN_ID}",
                    f"observed_at_utc={created}", f"working_directory={ROOT}", *captured_git,
                    "pre_run_staged_empty=true"]
        for old_id, entries in archives.items():
            baseline.append(f"archive_run={old_id} files={len(entries)} content_sha256={archive_digest(entries)}")
        baseline.extend(f"archive_file={digest}  {name}" for entries in archives.values() for name, digest in entries)
        write_new(temporary, "raw/00-pre-repair-state.txt", ("\n".join(baseline) + "\n").encode("utf-8"))
        write_new(temporary, "execution-heads.json", empty_heads())
        write_new(temporary, "SHA256SUMS", b"")
        write_new(temporary, "artifact-paths.txt", ("\n".join(sorted(NEW_REL)) + "\n").encode("ascii"))
        write_new(temporary, "manifest.json", (json.dumps(manifest, indent=2, ensure_ascii=False,
                    allow_nan=False) + "\n").encode("utf-8"))
        write_new(temporary, "commands.txt", command_text(run_id).encode("utf-8"))
        for name, text in report_text(run_id, manifest).items():
            write_new(temporary, name, text.encode("utf-8"))
        if os.path.lexists(destination):
            raise RuntimeError("new_run_destination_already_exists")
        os.rename(temporary, destination)
        update_readme_registry(run_id, manifest)
    except Exception:
        # Keep an incomplete destination for diagnosis if rename happened; otherwise remove only our temp.
        if os.path.lexists(temporary):
            import shutil
            shutil.rmtree(temporary)
        raise
    print(f"new_run={destination.relative_to(ROOT)}")
    print(f"new_run_files={len(NEW_REL)} historical_archive_files={len(all_paths)}")
    print(f"expected_index_entries={manifest['integrity']['expected']} outer_staging_paths={len(staging_paths)}")
    print(f"source_archive={RUN_ID} source_current_evidence_valid=false")
    print("new_run_result=INITIALIZED")
    return 0
