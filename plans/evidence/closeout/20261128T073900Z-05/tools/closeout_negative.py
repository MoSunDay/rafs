#!/usr/bin/env python3
"""Destructive negative controls, always confined to a disposable repository."""
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile

from closeout_body import CURRENT_FORMAT, LEGACY_FORMAT
from closeout_config import (ARCHIVES, BASE, CONCURRENT_TRACKED, CONCURRENT_UNTRACKED,
                             EXCLUDED_REL, NEW_REL, RAW_MARKERS, README, ROOT, RUN_ID, RUN_REL,
                             STAGE_LOGS, body_definition, index_paths, new_paths, archive_paths)
from closeout_logs import legacy_digest, parse_data

LABELS = ("common", "index", "final_before_stage", "final_arguments", "staging", "rollback",
          "rollback_state", "begin_failure", "begin_interruption", "finish_guard", "formal_body", "body_mutations",
          "body_nonzero", "body_invalid_utf8", "legacy_prefix", "legacy_transition",
          "shell_arity", "manifest_semantics", "raw05_suffix", "raw06_suffix", "raw07_suffix",
          "stale_heads", "head_update_failure", "heads_missing", "heads_malformed",
          "heads_nonobject", "entry_types", "raw_symlink", "archive_broken_symlink", "archive_fifo",
          "archive_directory_symlink", "archive_root_symlink", "markdown_fifo",
          "markdown_symlink", "markdown_fragment_nonregular")
def timed_command(arguments, root, env=None):
    try:
        return subprocess.run(arguments, cwd=root, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, env=env, timeout=30)
    except subprocess.TimeoutExpired as exc:
        output = exc.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", "replace")
        return subprocess.CompletedProcess(arguments, 124, stdout=output + "\ncommand_timeout=true\n")
def scratch_command(root, *args, env=None):
    checker = root / RUN_REL / "tools/closeout_check.py"
    return timed_command((sys.executable, str(checker)) + args, root, env)
def markdown_command(root):
    return timed_command((sys.executable, str(root / RUN_REL / "tools/markdown_check.py")), root)
def scratch_fixture(root, stage):
    """Build a disposable formally shaped record, never a real evidence claim."""
    result = scratch_command(root, "begin", stage)
    if result.returncode:
        raise RuntimeError(f"fixture begin {stage}: {result.stdout}")
    name = STAGE_LOGS[stage]
    output = "".join(marker + "\n" for marker in RAW_MARKERS[name]).encode("utf-8")
    with (root / RUN_REL / name).open("ab") as stream:
        stream.write(execution_bytes_for(root, stage, output, 0))
    sealed = scratch_command(root, "finish", stage)
    if sealed.returncode:
        raise RuntimeError(f"fixture finish {stage}: {sealed.stdout}")
def execution_bytes_for(root, stage, output, status):
    tools = str(root / RUN_REL / "tools")
    program = ("import sys; sys.dont_write_bytecode = True; sys.path.insert(0, " + repr(tools) + "); "
               "from closeout_body import execution_bytes; "
               "sys.stdout.buffer.write(execution_bytes(sys.argv[1], "
               "sys.stdin.buffer.read(), int(sys.argv[2])))")
    result = subprocess.run((sys.executable, "-c", program, stage, str(status)),
                            input=output, stdout=subprocess.PIPE, check=True)
    return result.stdout
def scratch_index(root):
    lines = [f"{sha256((root / name).read_bytes()).hexdigest()}  {name}\n"
             for name in sorted(index_paths())]
    (root / RUN_REL / "SHA256SUMS").write_text("".join(lines), encoding="utf-8")
def index_state(root):
    result = subprocess.run(("git", "ls-files", "--stage", "-z"), cwd=root,
                            stdout=subprocess.PIPE, check=True)
    return sha256(result.stdout).hexdigest()
def replay(root):
    for stage in ("environment", "archive", "preflight", "negative"):
        scratch_fixture(root, stage)
    generated = scratch_command(root, "index")
    if generated.returncode:
        raise RuntimeError("scratch index setup failed: " + generated.stdout[-3000:])
    for stage in ("verify", "review", "precommit"):
        scratch_fixture(root, stage)
def normalize_scratch_manifest(root):
    """Give only the disposable fixture a semantically current starting manifest."""
    path = root / RUN_REL / "manifest.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    data["artifact_refs"] = list(NEW_REL)
    excluded_modules = {"tools/closeout_check.py", "tools/markdown_check.py"}
    expected_modules = [name for name in NEW_REL if name.startswith("tools/")
                        and name.endswith(".py") and name not in excluded_modules]
    roles = {entry["path"]: entry["role"] for entry in data["closeout_modules"]}
    data["closeout_modules"] = [{"path": name, "role": roles.get(name, "lossless formal-body receipt codec")}
                                for name in expected_modules]
    archives = archive_paths()
    def archive_count(run_id):
        prefix = f"plans/evidence/closeout/{run_id}/"
        return sum(name.startswith(prefix) for name in archives)
    covered = len(NEW_REL) - len(EXCLUDED_REL)
    data["integrity"].update(readme_count=1, historical_archive_count=len(archives),
        original_archive_count=archive_count("20261127T122912Z-01"),
        previous_correction_count=archive_count("20261127T133742Z-02"),
        captured_archive_count=len(archives) - archive_count("20261127T122912Z-01")
            - archive_count("20261127T133742Z-02"),
        archive_counts={run_id: archive_count(run_id) for run_id in sorted(
            Path(name).parts[3] for name in archives)},
        new_record_file_count=len(NEW_REL), exclusion_count=len(EXCLUDED_REL),
        covered_new_count=covered, expected=len(index_paths()), verified=len(index_paths()),
        exclusions=[str(RUN_REL / name) for name in EXCLUDED_REL])
    data["checks"]["C04_negative_control_and_index"]["verified_index_entries"] = len(index_paths())
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

def prepare_copy(temporary):
    base = Path(temporary) / "repo"
    shutil.copytree(ROOT, base, ignore=shutil.ignore_patterns(".closeout-*", "__pycache__"))
    subprocess.run(("git", "reset", "--quiet", BASE), cwd=base, check=True)
    allowed = new_paths() | archive_paths() | {str(README)} | CONCURRENT_TRACKED | CONCURRENT_UNTRACKED
    changed = subprocess.run(("git", "diff", "--name-only", "-z", "--no-renames", BASE),
                             cwd=base, stdout=subprocess.PIPE, check=True).stdout.decode().split("\0")
    for name in filter(None, changed):
        if name not in allowed:
            subprocess.run(("git", "checkout", BASE, "--", name), cwd=base, check=True)
    untracked = subprocess.run(("git", "ls-files", "--others", "--exclude-standard", "-z"),
                               cwd=base, stdout=subprocess.PIPE, check=True).stdout.decode().split("\0")
    for name in filter(None, untracked):
        if name not in allowed:
            (base / name).unlink()
    normalize_scratch_manifest(base)
    return base
def legacy_prefix_control(base):
    run = base / RUN_REL
    head = run / "execution-heads.json"
    if head.exists():
        head.unlink()
    original = {name: (run / name).read_bytes() for name in STAGE_LOGS.values()}
    for stage, name in STAGE_LOGS.items():
        parsed = parse_data(name, original[name])
        if parsed["records"] or parsed["errors"] or not parsed["legacy_attempts"]:
            original[name] = (f"attempt=1\nstage={stage}\n"
                "started_at_utc=2026-11-28T01:24:00Z\n"
                "legacy_unverified_scratch=true\n"
                "finished_at_utc=2026-11-28T01:24:00Z\nexit_status=1\n").encode("ascii")
            (run / name).write_bytes(original[name])
    failed = (b"attempt=2\nstage=environment\nstarted_at_utc=2026-11-28T01:25:00Z\n"
              b"legacy_failed_history_visible=true\nfinished_at_utc=2026-11-28T01:25:00Z\n"
              b"exit_status=1\n")
    environment = run / STAGE_LOGS["environment"]
    environment.write_bytes(original[STAGE_LOGS["environment"]] + failed)
    original[STAGE_LOGS["environment"]] += failed
    rejected = scratch_command(base, "gate", "raw/01-environment.txt")
    replay(base)
    checks = [rejected.returncode != 0,
              "raw_legacy_unverified_not_current" in rejected.stdout,
              "execution_heads_missing" in rejected.stdout]
    for stage, name in STAGE_LOGS.items():
        data = (run / name).read_bytes()
        parsed = parse_data(name, data)
        expected_attempt = parsed["legacy_attempts"] + 1
        checks.extend([data.startswith(original[name]), not parsed["errors"],
                       parsed["legacy_attempts"] >= 1, bool(parsed["records"]),
                       parsed["records"][0]["attempt"] == expected_attempt])
        if parsed["legacy_attempts"]:
            expected_previous = legacy_digest(original[name])
            checks.append(f"previous_attempt_sha256={expected_previous}\n".encode() in data)
    checks.append(scratch_command(base, "gate", "raw/07-final-state.txt").returncode == 0)
    checks.append(b"legacy_failed_history_visible=true\n" in environment.read_bytes())
    for name in STAGE_LOGS.values():
        (run / name).write_bytes(b"")
    head.unlink()
    replay(base)
    return all(checks)
def scratch_python(root, source):
    tools = str(root / RUN_REL / "tools")
    prefix = f"import sys; sys.dont_write_bytecode=True; sys.path.insert(0, {tools!r})\n"
    return timed_command((sys.executable, "-B", "-c", prefix + source), root)

def legacy_transition_control(base):
    run = base / RUN_REL
    path = run / STAGE_LOGS["environment"]
    head = run / "execution-heads.json"
    saved_raw, saved_head = path.read_bytes(), head.read_bytes()
    prefix = (b"attempt=1\nstage=environment\nstarted_at_utc=2026-11-28T01:24:00Z\n"
              b"legacy_transition_prefix=true\nfinished_at_utc=2026-11-28T01:24:00Z\nexit_status=1\n")
    snapshot = scratch_command(base, "snapshot").stdout.strip().split("=", 1)[1]
    header = (f"attempt=2\nstage=environment\nstarted_at_utc=2026-11-28T01:25:00Z\n"
              f"content_snapshot_sha256={snapshot}\nprevious_attempt_sha256={legacy_digest(prefix)}\n"
              "inputs=-\nindex_sha256=none\n").encode("ascii")
    output = b"historical_old_format_pass_without_current_markers=true\n"
    old_body = (b"formal_body=historical/run_stage.sh::do_environment\n"
                b"formal_body_sha256=" + sha256(b"historical body").hexdigest().encode() + b"\n" +
                output + b"formal_body_output_sha256=" + sha256(output).hexdigest().encode() +
                b"\nformal_body_exit_status=0\n")
    unsigned = header + old_body + (b"finished_at_utc=2026-11-28T01:25:00Z\nexit_status=0\n")
    old_record = (header + old_body + b"finished_at_utc=2026-11-28T01:25:00Z\n"
                  b"attempt_sha256=" + sha256(unsigned).hexdigest().encode() + b"\nexit_status=0\n")
    transition_history = prefix + old_record
    path.write_bytes(transition_history)
    synced = scratch_python(base, "from closeout_heads import update_heads; update_heads()\n")
    old_gate = scratch_command(base, "gate", STAGE_LOGS["environment"])
    old_parsed = parse_data(STAGE_LOGS["environment"], path.read_bytes())
    current = subprocess.run(("bash", str(run / "tools/run_stage.sh"), "environment"), cwd=base,
                             text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    final_data = path.read_bytes()
    parsed = parse_data(STAGE_LOGS["environment"], final_data)
    current_gate = scratch_command(base, "gate", STAGE_LOGS["environment"])
    checks = [synced.returncode == 0, not old_parsed["errors"], len(old_parsed["records"]) == 1,
              old_parsed["records"][0]["execution"]["format"] == LEGACY_FORMAT,
              old_gate.returncode != 0, "raw_body_format_not_current" in old_gate.stdout,
              current.returncode == 0, final_data.startswith(transition_history),
              not parsed["errors"], parsed["legacy_attempts"] == 1, len(parsed["records"]) == 2,
              parsed["records"][0]["digest"] == old_parsed["records"][0]["digest"],
              parsed["records"][1]["execution"]["format"] == CURRENT_FORMAT,
              parsed["records"][1]["status"] == 0, current_gate.returncode == 0]
    # Cleanup happens only after the append-only transition assertions above.
    path.write_bytes(saved_raw)
    head.write_bytes(saved_head)
    return all(checks)

def common_and_index_controls(base, results):
    run = base / RUN_REL
    manifest = run / "manifest.json"
    saved = manifest.read_bytes()
    manifest.write_bytes(saved + b"negative control\n")
    outcome = scratch_command(base, "preflight")
    results["common"] = outcome.returncode != 0 and "preflight_result=FAIL" in outcome.stdout
    manifest.write_bytes(saved)
    target = run / "known-issues.md"
    saved_target = target.read_bytes()
    sums = run / "SHA256SUMS"
    saved_sums = sums.read_bytes()
    target.write_bytes(saved_target + b"negative control\n")
    refused = scratch_command(base, "index")
    unchanged = sums.read_bytes() == saved_sums
    scratch_index(base)
    stale = scratch_command(base, "verify")
    results["index"] = (refused.returncode != 0 and unchanged and stale.returncode != 0
                        and "raw_snapshot_mismatch" in stale.stdout and "index_errors=0" in stale.stdout)
    target.write_bytes(saved_target)
    sums.write_bytes(saved_sums)
def suffix_and_head_controls(base, results):
    run = base / RUN_REL
    head = run / "execution-heads.json"
    for stage, label in (("verify", "raw05_suffix"), ("review", "raw06_suffix"),
                         ("precommit", "raw07_suffix")):
        path = run / STAGE_LOGS[stage]
        old_raw = path.read_bytes()
        old_heads = head.read_bytes()
        scratch_fixture(base, stage)
        path.write_bytes(old_raw)  # Exact record-boundary suffix truncation.
        outcome = scratch_command(base, "final", "--before-stage")
        results[label] = (outcome.returncode != 0 and "index_errors=0" in outcome.stdout
                          and f"execution_heads_stale={stage}" in outcome.stdout
                          and "final_pre_stage_result=FAIL" in outcome.stdout)
        path.write_bytes(old_raw)
        head.write_bytes(old_heads)
    path = run / STAGE_LOGS["precommit"]
    old_heads = head.read_bytes()
    old_raw = path.read_bytes()
    scratch_fixture(base, "precommit")
    head.write_bytes(old_heads)
    outcome = scratch_command(base, "final", "--before-stage")
    results["stale_heads"] = (outcome.returncode != 0
                              and "execution_heads_stale=precommit" in outcome.stdout)
    path.write_bytes(old_raw)
    head.write_bytes(old_heads)
    saved = head.read_bytes()
    head.unlink()
    missing = scratch_command(base, "final", "--before-stage")
    results["heads_missing"] = (missing.returncode != 0
                                and "execution_heads_missing" in missing.stdout)
    head.write_bytes(b"{malformed\n")
    malformed = scratch_command(base, "final", "--before-stage")
    results["heads_malformed"] = (malformed.returncode != 0
                                  and "execution_heads_malformed" in malformed.stdout)
    head.write_bytes(saved)
def head_and_argument_controls(base, results):
    run = base / RUN_REL
    head = run / "execution-heads.json"
    saved = head.read_bytes()
    nonobject = []
    for payload in (b"null\n", b"[]\n", b"17\n", b'"scalar"\n'):
        head.write_bytes(payload)
        outcome = scratch_command(base, "gate", STAGE_LOGS["environment"])
        nonobject.extend([outcome.returncode != 0,
                          "execution_heads_malformed=execution_heads_top_level_not_object" in outcome.stdout,
                          "AttributeError" not in outcome.stdout])
    head.write_bytes(saved)
    results["heads_nonobject"] = all(nonobject)
    argument_checks = []
    for arguments in ((), ("--before-stage", "extra"), ("--staged", "extra"),
                      ("--unknown",), ("--before-stage", "--staged")):
        outcome = scratch_command(base, "final", *arguments)
        argument_checks.extend([outcome.returncode == 2,
                                "final_argument_result=FAIL" in outcome.stdout,
                                "final_staged_result=" not in outcome.stdout,
                                "final_pre_stage_result=" not in outcome.stdout])
    results["final_arguments"] = all(argument_checks)
def manifest_semantic_controls(base):
    path = base / RUN_REL / "manifest.json"
    original = path.read_text(encoding="utf-8")
    source = ("import json\nfrom pathlib import Path\nfrom closeout_checks import check_manifest_semantics\n"
              f"data=json.loads(Path({str(path)!r}).read_text())\n"
              "print('\\n'.join(check_manifest_semantics(data)))\n")
    expected_new = len(NEW_REL)
    expected_index = len(index_paths())
    bad_new = expected_new - 1
    bad_index = expected_index - 1
    cases = (("refs", "manifest_artifact_refs_missing=tools/closeout_body.py"),
             ("modules", "manifest_closeout_modules_missing=tools/closeout_body.py"),
             ("new_count", f"manifest_integrity_new_record_file_count={bad_new}_expected_{expected_new}"),
             ("index_counts", f"manifest_verified_index_entries={bad_index}_expected_{expected_index}"),
             ("exclusions", "manifest_integrity_exclusions_mismatch"),
             ("equation", "manifest_integrity_new_coverage_equation_mismatch"))
    checks = []
    for case, expected in cases:
        data = json.loads(original)
        if case == "refs":
            data["artifact_refs"].remove("tools/closeout_body.py")
        elif case == "modules":
            data["closeout_modules"] = [entry for entry in data["closeout_modules"]
                                        if entry["path"] != "tools/closeout_body.py"]
        elif case == "new_count":
            data["integrity"]["new_record_file_count"] = bad_new
        elif case == "index_counts":
            data["integrity"].update(expected=bad_index, verified=bad_index)
            data["checks"]["C04_negative_control_and_index"]["verified_index_entries"] = bad_index
        elif case == "exclusions":
            data["integrity"]["exclusions"].pop()
        else:
            data["integrity"]["covered_new_count"] -= 1
        path.write_text(json.dumps(data) + "\n", encoding="utf-8")
        outcome = scratch_python(base, source)
        checks.extend([outcome.returncode == 0, expected in outcome.stdout])
    path.write_text(original, encoding="utf-8")
    baseline = scratch_python(base, source)
    return baseline.returncode == 0 and not baseline.stdout.strip() and all(checks)

def shell_arity_control(base):
    run = base / RUN_REL
    def state():
        files = {str(path.relative_to(run)): path.read_bytes() for path in run.rglob("*")
                 if path.is_file() and not path.is_symlink()}
        return files, index_state(base)
    cases = ((), ("--body",), ("--body", "environment", "extra"),
             ("--body", "verify", "extra"), ("--body", "index"), ("--body", "stage"),
             ("--body", "unknown"), ("environment", "extra"), ("verify", "extra"),
             ("index", "extra"), ("stage", "extra"), ("unknown",), ("--unknown",))
    checks = []
    for arguments in cases:
        before = state()
        outcome = timed_command(("bash", str(run / "tools/run_stage.sh")) + arguments, base)
        checks.extend([outcome.returncode == 2, state() == before])
    cli_cases = (("new-run",), ("new-run", RUN_ID, "extra"), ("new-run", "../escape"),
                 ("new-run", RUN_ID), ("stage-paths", "extra"), ("recover-begin",),
                 ("recover-begin", "environment"), ("recover-begin", "environment", "0"))
    for arguments in cli_cases:
        before = state()
        outcome = scratch_command(base, *arguments)
        checks.extend([outcome.returncode == 2, state() == before])
    return all(checks)

def begin_interruption_control(base, temporary):
    """Inject a real fsync error after the new header's durable write."""
    run = base / RUN_REL
    raw = run / STAGE_LOGS["environment"]
    head = run / "execution-heads.json"
    script = run / "tools/run_stage.sh"
    saved_raw, saved_head = raw.read_bytes(), head.read_bytes()
    fault_dir = Path(temporary) / "post-header-fsync-fault"
    fault_dir.mkdir()
    (fault_dir / "sitecustomize.py").write_text("""import os, sys
if len(sys.argv) == 3 and sys.argv[1] == 'begin' and sys.argv[2] == 'environment':
    real_fsync = os.fsync
    def fail_after_real_fsync(descriptor):
        real_fsync(descriptor)
        raise OSError('injected post-header fsync failure')
    os.fsync = fail_after_real_fsync
""", encoding="ascii")
    try:
        before = raw.read_bytes()
        old = parse_data(STAGE_LOGS["environment"], before)
        env = dict(os.environ, PYTHONPATH=str(fault_dir), PYTHONDONTWRITEBYTECODE="1")
        failed = subprocess.run(("bash", str(script), "environment"), cwd=base, env=env,
                                text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        interrupted = raw.read_bytes()
        sealed = parse_data(STAGE_LOGS["environment"], interrupted)
        old_digests = [record["digest"] for record in old["records"]]
        new_digests = [record["digest"] for record in sealed["records"]]
        checks = [failed.returncode == 2, "injected post-header fsync failure" in failed.stdout,
                  "fatal=attempt_begin_failed status=2" in failed.stdout,
                  "begin_recovery=sealed_failed" in failed.stdout, interrupted.startswith(before),
                  not sealed["errors"], len(sealed["records"]) == len(old["records"]) + 1,
                  new_digests[:-1] == old_digests, sealed["records"][-1]["status"] != 0,
                  not sealed["records"][-1]["execution"]["present"]]
        failed_digest = sealed["records"][-1]["digest"]
        replayed = subprocess.run(("bash", str(script), "environment"), cwd=base, text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        final = raw.read_bytes()
        parsed = parse_data(STAGE_LOGS["environment"], final)
        checks.extend([replayed.returncode == 0, final.startswith(interrupted), not parsed["errors"],
                       len(parsed["records"]) == len(old["records"]) + 2,
                       parsed["records"][-2]["digest"] == failed_digest,
                       parsed["records"][-1]["status"] == 0,
                       parsed["records"][-1]["execution"]["valid"]])
        return all(checks)
    finally:
        raw.write_bytes(saved_raw)
        head.write_bytes(saved_head)


def lifecycle_controls(base, temporary, results):
    run = base / RUN_REL
    raw = run / STAGE_LOGS["environment"]
    head = run / "execution-heads.json"
    saved_raw = raw.read_bytes()
    saved_head = head.read_bytes()
    head.write_bytes(b"{malformed\n")
    refused = subprocess.run(("bash", str(run / "tools/run_stage.sh"), "environment"),
                             cwd=base, text=True, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT)
    results["begin_failure"] = (refused.returncode != 0 and raw.read_bytes() == saved_raw
                                and "fatal=attempt_begin_failed" in refused.stdout)
    head.write_bytes(saved_head)
    sealed = scratch_command(base, "finish", "environment")
    sealed_safe = (sealed.returncode != 0 and raw.read_bytes() == saved_raw
                   and "current_attempt_already_sealed" in sealed.stdout)
    raw.write_bytes(b"")
    missing = scratch_command(base, "finish", "environment")
    missing_safe = (missing.returncode != 0 and raw.read_bytes() == b""
                    and "missing_active_attempt" in missing.stdout)
    raw.write_bytes(saved_raw)
    results["finish_guard"] = sealed_safe and missing_safe
    marker_script = Path(temporary) / "arbitrary-marker.sh"
    sentinel = Path(temporary) / "arbitrary-script-executed"
    marker_script.write_text("#!/bin/sh\nprintf 'environment_result=PASS\\n'\n"
                             f"touch {shlex.quote(str(sentinel))}\n", encoding="ascii")
    marker_script.chmod(0o755)
    arbitrary = scratch_command(base, "run-body", "environment", str(marker_script))
    arbitrary_safe = (arbitrary.returncode != 0 and raw.read_bytes() == saved_raw
                      and not sentinel.exists())
    started = scratch_command(base, "begin", "environment")
    marker_safe = started.returncode == 0
    if marker_safe:
        with raw.open("a", encoding="utf-8") as stream:
            stream.write("".join(marker + "\n" for marker in RAW_MARKERS[STAGE_LOGS["environment"]]))
        marker_finish = scratch_command(base, "finish", "environment")
        marker_record = parse_data(STAGE_LOGS["environment"], raw.read_bytes())["records"][-1]
        marker_safe = (marker_finish.returncode != 0 and marker_record["status"] != 0
                       and not marker_record["execution"]["present"]
                       and raw.read_bytes().startswith(saved_raw))
    formal = subprocess.run(("bash", str(run / "tools/run_stage.sh"), "environment"),
                            cwd=base, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT)
    parsed = parse_data(STAGE_LOGS["environment"], raw.read_bytes())
    latest = parsed["records"][-1]
    identity, digest = body_definition("environment")
    execution = latest["execution"]
    formal_safe = (formal.returncode == 0 and latest["status"] == 0
                   and execution["valid"] and execution["identity"] == identity
                   and execution["digest"] == digest and execution["status"] == 0)
    results["formal_body"] = arbitrary_safe and marker_safe and formal_safe
    raw.write_bytes(saved_raw)
    head.write_bytes(saved_head)
def body_mutation_controls(base):
    run = base / RUN_REL
    path = run / STAGE_LOGS["environment"]
    head = run / "execution-heads.json"
    saved_raw, saved_head = path.read_bytes(), head.read_bytes()
    identity, digest = body_definition("environment")
    output = "".join(marker + "\n" for marker in RAW_MARKERS[STAGE_LOGS["environment"]]).encode()
    output_digest = sha256(output).hexdigest()
    changed_output_digest = ("0" if output_digest[0] != "0" else "1") + output_digest[1:]
    changed_digest = ("0" if digest[0] != "0" else "1") + digest[1:]
    cases = (("identity", "formal_body_identity_mismatch"),
             ("digest", "formal_body_digest_mismatch"),
             ("output", "body_output_hash_mismatch"),
             ("malformed", "malformed_body_exit_status"),
             ("duplicate", "body_field_count=formal_body_exit_status:2"),
             ("trailing", "data_after_body_receipt"))
    checks = []
    for case, expected in cases:
        before = path.read_bytes()
        started = scratch_command(base, "begin", "environment")
        execution = execution_bytes_for(base, "environment", output, 0)
        if case == "identity":
            execution = execution.replace(f"formal_body={identity}\n".encode(),
                                          f"formal_body={identity}@changed\n".encode(), 1)
        elif case == "digest":
            execution = execution.replace(f"formal_body_sha256={digest}\n".encode(),
                                          f"formal_body_sha256={changed_digest}\n".encode(), 1)
        elif case == "output":
            execution = execution.replace(f"formal_body_output_sha256={output_digest}\n".encode(),
                                          f"formal_body_output_sha256={changed_output_digest}\n".encode(), 1)
        elif case == "malformed":
            execution = execution.replace(b"formal_body_exit_status=0\n",
                                          b"formal_body_exit_status=zero\n", 1)
        elif case == "duplicate":
            execution = execution.replace(b"formal_body_exit_status=0\n",
                                          b"formal_body_exit_status=0\nformal_body_exit_status=0\n", 1)
        else:
            execution += b"formal_body_output_sha256=" + output_digest.encode() + b"\n"
        with path.open("ab") as stream:
            stream.write(execution)
        finished = scratch_command(base, "finish", "environment")
        data = path.read_bytes()
        parsed = parse_data(STAGE_LOGS["environment"], data)
        checks.extend([started.returncode == 0, finished.returncode != 0,
                       data.startswith(before), len(parsed["records"]) >= 1,
                       parsed["records"][-1]["status"] != 0,
                       f"finish_error={expected}\n".encode() in data])
    scratch_fixture(base, "environment")
    data = path.read_bytes()
    start = data.rfind(b"\nattempt=") + 1
    tail = data[start:].replace(b"formal_body_exit_status=0\n", b"formal_body_exit_status=1\n", 1)
    lines = tail.splitlines(keepends=True)
    seal_index = next(i for i, line in enumerate(lines) if line.startswith(b"attempt_sha256="))
    canonical = b"".join(lines[:seal_index] + lines[seal_index + 1:])
    lines[seal_index] = b"attempt_sha256=" + sha256(canonical).hexdigest().encode() + b"\n"
    path.write_bytes(data[:start] + b"".join(lines))
    mismatch = parse_data(STAGE_LOGS["environment"], path.read_bytes())
    gate = scratch_command(base, "gate", STAGE_LOGS["environment"])
    checks.extend([any("raw_body_exit_mismatch" in error for error in mismatch["errors"]),
                   not any("raw_attempt_hash_mismatch" in error for error in mismatch["errors"]),
                   gate.returncode != 0, "raw_body_exit_mismatch" in gate.stdout])
    path.write_bytes(saved_raw)
    head.write_bytes(saved_head)
    return all(checks)

def registered_body_controls(base):
    run = base / RUN_REL
    path = run / STAGE_LOGS["environment"]
    head = run / "execution-heads.json"
    script = run / "tools/run_stage.sh"
    saved_raw, saved_head = path.read_bytes(), head.read_bytes()
    saved_script = script.read_text(encoding="utf-8")
    needle = "  printf 'environment_result=PASS\\n'\n"
    outcomes = []
    for mode in ("nonzero", "invalid"):
        addition = "  return 23\n" if mode == "nonzero" else "  printf '\\377'\n"
        script.write_text(saved_script.replace(needle, needle + addition, 1), encoding="utf-8")
        before = path.read_bytes()
        previous_count = len(parse_data(STAGE_LOGS["environment"], before)["records"])
        outcome = subprocess.run(("bash", str(script), "environment"), cwd=base, text=True,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        data = path.read_bytes()
        parsed = parse_data(STAGE_LOGS["environment"], data)
        latest = parsed["records"][-1]
        execution = latest["execution"]
        common = [data.startswith(before), len(parsed["records"]) == previous_count + 1,
                  not parsed["errors"], execution["valid"], execution["format"] == CURRENT_FORMAT]
        if mode == "nonzero":
            outcomes.append(all(common + [outcome.returncode == 23, latest["status"] == 23,
                                          execution["status"] == 23]))
        else:
            original = execution["output_bytes"]
            outcomes.append(all(common + [outcome.returncode == 2, latest["status"] == 2,
                execution["status"] == 0, execution["utf8_valid"] is False,
                original.startswith(b"environment_scope=explicit_non_secret_only\n"),
                original.endswith(b"environment_result=PASS\n\xff"),
                execution["output_digest"] == sha256(original).hexdigest(),
                f"formal_body_output_bytes={len(original)}\n".encode() in data,
                b"finish_error=formal_body_output_not_utf8\n" in data]))
            data.decode("utf-8")
    script.write_text(saved_script, encoding="utf-8")
    path.write_bytes(saved_raw)
    head.write_bytes(saved_head)
    return outcomes

def head_update_failure_control(base):
    run = base / RUN_REL
    path = run / STAGE_LOGS["precommit"]
    head = run / "execution-heads.json"
    old_raw = path.read_bytes()
    old_heads = head.read_bytes()
    started = scratch_command(base, "begin", "precommit")
    if started.returncode:
        return False
    output = "".join(marker + "\n" for marker in RAW_MARKERS[STAGE_LOGS["precommit"]]).encode()
    with path.open("ab") as stream:
        stream.write(execution_bytes_for(base, "precommit", output, 0))
    program = f"""import os, sys
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.join(os.getcwd(), {str(RUN_REL / 'tools')!r}))
import closeout_attempts as attempts
def fail_update():
    raise OSError('injected atomic head update failure')
attempts.update_heads = fail_update
try:
    attempts.finish('precommit')
except OSError:
    sys.exit(2)
sys.exit(0)
"""
    outcome = subprocess.run((sys.executable, "-c", program), cwd=base,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    final = scratch_command(base, "final", "--before-stage")
    passed = (outcome.returncode != 0 and head.read_bytes() == old_heads
              and "execution_heads_stale=precommit" in final.stdout)
    path.write_bytes(old_raw)
    head.write_bytes(old_heads)
    return passed
def entry_type_controls(base, temporary):
    run = base / RUN_REL
    outcomes = []
    entries = []
    broken = run / "broken-link"
    broken.symlink_to("does-not-exist")
    entries.append(broken)
    directory_link = run / "directory-link"
    directory_link.symlink_to("raw", target_is_directory=True)
    entries.append(directory_link)
    fifo = run / "unexpected-fifo"
    os.mkfifo(fifo)
    entries.append(fifo)
    sock = run / "unexpected-socket"
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    previous_cwd = os.getcwd()
    try:
        os.chdir(run)
        listener.bind(sock.name)
    finally:
        os.chdir(previous_cwd)
    entries.append(sock)
    for path in entries:
        outcome = scratch_command(base, "preflight")
        outcomes.append(outcome.returncode != 0
                        and f"new_non_regular_forbidden={RUN_REL / path.name}" in outcome.stdout)
        path.unlink()
    listener.close()
    raw = run / STAGE_LOGS["verify"]
    saved = raw.read_bytes()
    outside = Path(temporary) / "outside-target.txt"
    outside.write_bytes(b"must-not-change\n")
    raw.unlink()
    raw.symlink_to(outside)
    initialized = scratch_command(base, "prepare", "verify")
    safe = initialized.returncode != 0 and outside.read_bytes() == b"must-not-change\n"
    raw.unlink()
    raw.write_bytes(saved)
    started = scratch_command(base, "begin", "verify")
    if started.returncode == 0:
        output = "".join(marker + "\n" for marker in RAW_MARKERS[STAGE_LOGS["verify"]]).encode()
        with raw.open("ab") as stream:
            stream.write(execution_bytes_for(base, "verify", output, 0))
        raw.unlink()
        raw.symlink_to(outside)
        finished = scratch_command(base, "finish", "verify")
        safe = safe and finished.returncode != 0 and outside.read_bytes() == b"must-not-change\n"
        raw.unlink()
        raw.write_bytes(saved)
    else:
        safe = False
    return all(outcomes), safe
def final_review_controls(base):
    results = {}
    archive = base / "plans/evidence/closeout" / next(iter(ARCHIVES))
    cases = (("archive_broken_symlink", "broken-archive-link", "does-not-exist"),
             ("archive_fifo", "archive-fifo", "fifo"),
             ("archive_directory_symlink", "archive-directory-link", "raw"))
    for label, name, kind in cases:
        path = archive / name
        os.mkfifo(path) if kind == "fifo" else path.symlink_to(
            kind, target_is_directory=kind == "raw")
        outcome = scratch_command(base, "archive")
        expected = f"archive_non_regular_forbidden={path.relative_to(base)}"
        results[label] = outcome.returncode != 0 and expected in outcome.stdout
        path.unlink()
    moved = archive.with_name(archive.name + "-negative-saved")
    archive.rename(moved)
    archive.symlink_to(moved.name, target_is_directory=True)
    outcome = scratch_command(base, "archive")
    expected = f"archive_not_real_directory={archive.relative_to(base)}"
    results["archive_root_symlink"] = outcome.returncode != 0 and expected in outcome.stdout
    archive.unlink()
    moved.rename(archive)
    fifo = base / RUN_REL / "negative-control-fifo.md"
    os.mkfifo(fifo)
    outcome = scratch_command(base, "preflight")
    relative = fifo.relative_to(base)
    results["markdown_fifo"] = (outcome.returncode != 0
        and f"new_non_regular_forbidden={relative}" in outcome.stdout
        and f"markdown_non_regular={relative}" in outcome.stdout
        and "preflight_result=FAIL" in outcome.stdout)
    fifo.unlink()
    link = base / "plans/negative-control-link.md"
    link.symlink_to("README.md")
    outcome = markdown_command(base)
    expected = f"markdown_non_regular={link.relative_to(base)}"
    results["markdown_symlink"] = (outcome.returncode != 0 and expected in outcome.stdout
                                   and "markdown_check_result=FAIL" in outcome.stdout)
    link.unlink()
    target = base / "plans/negative-fragment-target.md"
    source = base / "plans/README.md"
    saved = source.read_bytes()
    os.mkfifo(target)
    source.write_bytes(saved + b"[fragment](negative-fragment-target.md#target)\n")
    outcome = markdown_command(base)
    results["markdown_fragment_nonregular"] = (outcome.returncode != 0
        and "non-regular link target: negative-fragment-target.md" in outcome.stdout
        and "markdown_check_result=FAIL" in outcome.stdout)
    source.write_bytes(saved)
    target.unlink()
    return results
def final_and_rollback_controls(base, temporary, results):
    run = base / RUN_REL
    subprocess.run(("git", "add", "--", str(README)), cwd=base, check=True)
    early = scratch_command(base, "final", "--before-stage")
    results["final_before_stage"] = (early.returncode != 0
                                     and "before_staged_path_mismatch" in early.stdout)
    subprocess.run(("git", "reset", "--quiet", BASE), cwd=base, check=True)
    real_git = shutil.which("git")
    bindir = Path(temporary) / "bin"
    bindir.mkdir()
    wrapper = bindir / "git"
    wrapper.write_text(f"""#!/bin/sh
mode="${{CLOSEOUT_TEST_GIT_MODE:-}}"
if [ \"$1\" = add ] && [ \"$mode\" = add-failure ]; then
  {shlex.quote(real_git)} \"$@\" closeout-negative-pathspec-does-not-exist
  exit $?
fi
if [ \"$1\" = add ]; then
  {shlex.quote(real_git)} \"$@\" || exit $?
  printf '\\nnegative control\\n' >> \"$PWD/{RUN_REL}/known-issues.md\"
  exit 0
fi
if [ \"$1\" = restore ]; then
  {shlex.quote(real_git)} \"$@\" || exit $?
  if [ \"$mode\" = rollback-status ]; then exit 75; fi
  if [ \"$mode\" = post-restore ]; then
    {shlex.quote(real_git)} add -- \"$PWD/{RUN_REL}/known-issues.md\" || exit $?
  fi
  exit 0
fi
exec {shlex.quote(real_git)} \"$@\"
""", encoding="ascii")
    wrapper.chmod(0o755)
    target = run / "known-issues.md"
    saved_target = target.read_bytes()
    for label, mode in (("staging", "add-failure"),
                        ("rollback", "rollback-status"),
                        ("rollback_state", "post-restore")):
        before = index_state(base)
        env = dict(os.environ, PATH=str(bindir) + os.pathsep + os.environ["PATH"],
                   CLOSEOUT_TEST_GIT_MODE=mode)
        outcome = subprocess.run(("bash", str(run / "tools/run_stage.sh"), "stage"),
                                 cwd=base, text=True, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, env=env)
        restored = index_state(base) == before
        if label == "staging":
            results[label] = (outcome.returncode != 0 and restored
                              and "pathspec" in outcome.stdout
                              and "post_stage_failure=true" in outcome.stdout
                              and "rollback_complete=true" in outcome.stdout)
        elif label == "rollback":
            results[label] = (outcome.returncode == 75 and restored
                              and "rollback_exit_status=75" in outcome.stdout)
        else:
            results[label] = (outcome.returncode == 76 and not restored
                              and "rollback_complete=false" in outcome.stdout
                              and "rollback_exit_status=76" in outcome.stdout)
        target.write_bytes(saved_target)
        subprocess.run(("git", "reset", "--quiet", BASE), cwd=base, check=True)
def negative_controls():
    # The real negative body is active; disposable repositories must manage their own attempts.
    os.environ.pop("CLOSEOUT_ACTIVE_STAGE", None)
    results = {}
    diagnostics = {}
    with tempfile.TemporaryDirectory(prefix=".closeout-negative-", dir=ROOT) as temporary:
        base = prepare_copy(temporary)
        results["legacy_prefix"] = legacy_prefix_control(base)
        results["legacy_transition"] = legacy_transition_control(base)
        results["manifest_semantics"] = manifest_semantic_controls(base)
        results["shell_arity"] = shell_arity_control(base)
        common_and_index_controls(base, results)
        suffix_and_head_controls(base, results)
        head_and_argument_controls(base, results)
        lifecycle_controls(base, temporary, results)
        results["begin_interruption"] = begin_interruption_control(base, temporary)
        results["body_mutations"] = body_mutation_controls(base)
        results["body_nonzero"], results["body_invalid_utf8"] = registered_body_controls(base)
        results["head_update_failure"] = head_update_failure_control(base)
        results["entry_types"], results["raw_symlink"] = entry_type_controls(base, temporary)
        results.update(final_review_controls(base))
        final_and_rollback_controls(base, temporary, results)
    for label in LABELS:
        print(f"negative_control_{label}=" + ("PASS" if results.get(label) else "FAIL"))
        if not results.get(label) and label in diagnostics:
            print(diagnostics[label][-5000:])
    passed = set(results) == set(LABELS) and all(results.values())
    print("negative_control_harness_result=" + ("PASS" if passed else "FAIL"))
    return 42 if passed else 1
