#!/usr/bin/env python3
"""Fail-closed initialization of an explicitly non-PASS closeout run."""
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

from closeout_publication import (begin_transaction, clear_transaction, recover_publication,
    registry_bytes, transaction_path, update_readme_registry)
from closeout_runlib import (canonical_json, closeout_lock, discover_run_sequence,
    fsync_parents, git_command, history_baseline, identity_digest, public_environment,
    read_regular, reconcile_history, repository_root, tree_entries, write_new)
from closeout_runlib import publish_directory, validate_run_id as validate_sequence_run_id

STAGE_LOGS = {
    "environment": "raw/01-environment.txt", "archive": "raw/02-archive-identity.txt",
    "preflight": "raw/03-preflight.txt", "negative": "raw/04-negative-control.txt",
    "verify": "raw/05-final-verification.txt", "review": "raw/06-independent-review-boundary.txt",
    "precommit": "raw/07-final-state.txt",
}
FIXED_ARTIFACTS = ("SHA256SUMS", "artifact-paths.txt", "attachments.md", "commands.txt",
    "execution-heads.json", "exit-review.md", "known-issues.md", "manifest.json",
    "raw/00-pre-repair-state.txt", *STAGE_LOGS.values(), "report.md",
    "replay-inputs.json", "verify-report.md")


def validate_run_id(value, closeout=None):
    """Keep the original one-argument helper while allowing isolated repositories."""
    location = Path(closeout) if closeout is not None else (
        repository_root() / "plans/evidence/closeout")
    return validate_sequence_run_id(value, location)


def git(root, *arguments, check=True):
    result = subprocess.run(git_command(*arguments), cwd=root, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, check=False, env=public_environment())
    if check and result.returncode:
        raise RuntimeError("git_failed=" + " ".join(arguments) + ":" +
                           result.stderr.decode("utf-8", "replace").strip())
    return result


def _source_scan_failed(error):
    """Never turn a partially enumerated source tree into authenticated inputs."""
    location = error.filename or "unknown"
    raise RuntimeError(f"source_scan_failed={location}:errno={error.errno}") from error


def source_files(root):
    """Capture current tools/tests and non-archive plans, including untracked inputs."""
    result = {}
    for top in ("tools", "tests", "plans"):
        directory = Path(root) / top
        try:
            directory_mode = directory.lstat().st_mode
        except FileNotFoundError:
            continue
        if not stat.S_ISDIR(directory_mode):
            raise RuntimeError(f"source_not_real_directory={directory}")
        for current, directories, names in os.walk(directory, followlinks=False,
                                                   onerror=_source_scan_failed):
            current_path = Path(current)
            directories[:] = sorted(name for name in directories if name != "__pycache__")
            for name in directories:
                path = current_path / name
                if not stat.S_ISDIR(path.lstat().st_mode):
                    raise RuntimeError(f"source_directory_link_forbidden={path}")
            for name in sorted(names):
                path = current_path / name
                relative = path.relative_to(root).as_posix()
                if name.endswith(".pyc") or relative.startswith("plans/evidence/closeout/"):
                    continue
                if not stat.S_ISREG(path.lstat().st_mode):
                    raise RuntimeError(f"source_not_regular={relative}")
                result[relative] = path
    if not any(name.startswith("tools/") for name in result):
        raise RuntimeError("canonical_current_tools_missing")
    launcher = result.get("tools/closeout_launcher.sh")
    if launcher is None:
        raise RuntimeError("controlled_launcher_missing")
    if not stat.S_IMODE(launcher.lstat().st_mode) & 0o111:
        raise RuntimeError("controlled_launcher_not_executable")
    return result


def replay_context(root, requested_base, expected_bundle=None, bundle=None,
                   require_replay=False):
    """Authenticate a materialized workspace from its original bundle, not its marker."""
    marker = Path(root) / ".closeout-replay.json"
    marker_exists = os.path.lexists(marker)
    if require_replay and not marker_exists:
        raise RuntimeError("authenticated_replay_required=materialized_marker_missing")
    if marker_exists:
        if expected_bundle is None:
            raise ValueError("materialized_replay_external_bundle_digest_required")
        if bundle is None:
            raise ValueError("materialized_replay_original_bundle_required")
        from closeout_replay import authenticate_materialized
        manifest, receipt = authenticate_materialized(root, bundle, expected_bundle, requested_base)
        inputs = {entry["path"]: entry for entry in receipt["inputs"]}
        return {"base_commit": manifest["base_commit"],
                "base_source": "authenticated_self_contained_replay",
                "base_tree": manifest["base_tree"], "base_commit_verified": True,
                "base_tree_verified": True, "base_files_verified": True,
                "workspace_inputs_verified": True, "workspace_directories_verified": True,
                "replay_required": require_replay,
                "bundle_sha256": receipt["bundle_sha256"], "replayed_inputs": inputs}
    if expected_bundle is not None or bundle is not None:
        raise ValueError("replay_bundle_arguments_require_materialized_workspace")
    base = git(root, "rev-parse", "HEAD").stdout.decode("ascii").strip()
    if git(root, "diff", "--cached", "--quiet", check=False).returncode != 0:
        raise RuntimeError("new_run_requires_empty_staged_set")
    if not re.fullmatch(r"[0-9a-f]{40}", str(base)):
        raise ValueError("declared_base_must_be_full_commit")
    if requested_base is not None and requested_base != base:
        raise ValueError("declared_base_mismatch")
    from closeout_replay import base_tree
    tree, _records = base_tree(root, base)
    return {"base_commit": base, "replay_required": False,
            "base_source": "verified_git_head_with_hashed_worktree_inputs",
            "base_tree": tree, "base_commit_verified": True, "base_tree_verified": True,
            "bundle_sha256": None, "replayed_inputs": None}


def input_origin(root, path, context):
    replayed = context["replayed_inputs"]
    data = read_regular(Path(root) / path)
    digest = sha256(data).hexdigest()
    actual_mode = stat.S_IMODE((Path(root) / path).lstat().st_mode)
    mode = 0o755 if actual_mode & 0o111 else 0o644
    if replayed is not None:
        entry = replayed.get(path)
        if entry is None or entry.get("sha256") != digest or entry.get("mode") != mode:
            raise RuntimeError(f"unauthenticated_replay_input={path}")
        return {"path": path, "sha256": digest, "size": len(data), "mode": mode,
                "origin": "replay:" + entry["source"]}
    tracked = git(root, "ls-files", "--error-unmatch", "--", path, check=False).returncode == 0
    return {"path": path, "sha256": digest, "size": len(data), "mode": mode,
            "origin": "index-tracked-worktree-input" if tracked else "previously-untracked-input"}


def run_provenance(closeout, sequence):
    result = []
    previous_digest = None
    for position, (_sequence, _timestamp, run_id) in enumerate(sequence):
        manifest_path = Path(closeout) / run_id / "manifest.json"
        if not manifest_path.exists():
            raise RuntimeError(f"historical_manifest_missing={run_id}")
        digest = sha256(read_regular(manifest_path)).hexdigest()
        document = json.loads(read_regular(manifest_path).decode("utf-8"))
        if document.get("run_id") != run_id:
            raise RuntimeError(f"historical_run_id_mismatch={run_id}")
        declared = {"declared_correction_of": document.get("correction_of"),
                    "declared_repair_base": document.get("repair_base")}
        correction = declared["declared_correction_of"]
        known = {item[2] for item in sequence[:position]}
        if correction is not None and correction not in known:
            raise RuntimeError(f"historical_correction_provenance_invalid={run_id}")
        repair_base = declared["declared_repair_base"]
        if repair_base is not None and not re.fullmatch(r"[0-9a-f]{40}", str(repair_base)):
            raise RuntimeError(f"historical_repair_base_invalid={run_id}")
        result.append({"run_id": run_id, "sequence": position + 1,
                       "previous_run_id": sequence[position - 1][2] if position else None,
                       "previous_manifest_sha256": previous_digest,
                       "manifest_sha256": digest, **declared,
                       "current_evidence_valid": False, "pass_inherited": False})
        previous_digest = digest
    return result


def empty_heads():
    stages = {stage: {"attempt_sha256": None, "latest_attempt": None,
        "latest_attempt_kind": "empty", "legacy_attempts": 0,
        "legacy_history_sha256": None, "raw_log": name,
        "raw_sha256": sha256(b"").hexdigest()} for stage, name in STAGE_LOGS.items()}
    return canonical_json({"format": "closeout-execution-heads-v1", "stages": stages,
        "trust": "internal tamper evidence only; colluding rewrite requires outer Git or an independent anchor"})


def initial_reports(run_id):
    shared = ("\nInitialization is not execution. No historical run was repaired or inherited as current evidence. "
              "Formal product evidence=false; Gates and release remain unadvanced.\n")
    return {name: (f"# {title} {run_id}\n\n**NOT RUN / INVALID / NON-PASS.**{shared}")
            for name, title in (("report.md", "Initialized closeout replay"),
                ("verify-report.md", "Verification not executed"),
                ("known-issues.md", "Initialization limitations"),
                ("exit-review.md", "Exit review not performed"),
                ("attachments.md", "Declared inputs and attachments"))}


def build_manifest(run_id, created, previous, context, provenance, history, inputs, artifacts):
    return {
        "record_type": "repository-verification-closeout-fresh-replay",
        "schema_version": "closeout-fresh-run-v2", "run_id": run_id, "created_at": created,
        "previous_run_id": previous, "historical_repair_claim": False,
        "replay_base": {key: value for key, value in context.items() if key != "replayed_inputs"},
        "run_provenance": provenance, "history_baseline": history,
        "starting_inputs": {"format": "closeout-authenticated-inputs-v1", "files": inputs},
        "artifact_refs": artifacts,
        "integrity": {"new_record_file_count": len(artifacts), "verified": 0,
                      "historical_archive_count": sum(len(run["entries"]) for run in history["runs"])},
        "state": "initialized", "execution_state": "not_started", "result": "not_run",
        "run_valid": False, "current_evidence_valid": False, "stale": True,
        "formal_evidence": False, "release_ready": False,
        "finish_requirements": {"controlled_finish": True, "final_staged_validation": True,
            "independent_staged_receipt": True, "history_reconciliation": True},
        "receipt_boundary": "The receipt is written outside this staged run and never replaced by raw07.",
    }


def initial_baseline(run_id, previous, context, provenance, history, inputs):
    lines = ["record=closeout-fresh-run-baseline-v2", f"run_id={run_id}",
             f"previous_run_id={previous or 'none'}", f"declared_base={context['base_commit']}",
             "execution_state=not_started", "result=not_run", "run_valid=false"]
    lines += [f"run_provenance={item['sequence']}:{item['run_id']}:{item['manifest_sha256']}"
              for item in provenance]
    lines += [f"history_run={item['run_id']} identity_sha256={item['identity_sha256']}"
              for item in history["runs"]]
    lines += [f"history_file={entry['sha256']} mode={entry['mode']:o} path={run['run_id']}/{entry['path']}"
              for run in history["runs"] for entry in run["entries"] if entry["type"] == "file"]
    lines += [f"starting_input={item['sha256']} mode={item['mode']:o} origin={item['origin']} path={item['path']}"
              for item in inputs]
    return ("\n".join(lines) + "\n").encode("utf-8")


def initialize(run_id, root=None, base=None, bundle_sha256=None, bundle=None,
               require_replay=False, publish=None, registry_update=None, lock=None):
    """Create an invalid run in one bounded-lock, durable, recoverable publication."""
    publish = publish_directory if publish is None else publish
    registry_update = update_readme_registry if registry_update is None else registry_update
    lock = closeout_lock if lock is None else lock
    root = Path(root).resolve() if root is not None else repository_root()
    closeout = root / "plans/evidence/closeout"
    if not closeout.is_dir() or closeout.is_symlink():
        raise RuntimeError("closeout_parent_not_real_directory")
    with lock(closeout):
        recover_publication(root)
        validate_run_id(run_id, closeout)
        sequence = discover_run_sequence(closeout)
        provenance = run_provenance(closeout, sequence)
        history = history_baseline(closeout, [item[2] for item in sequence]) if sequence else {
            "format": "closeout-history-identity-v1", "runs": []}
        original_readme = read_regular(root / "plans/evidence/README.md")
        original_readme_digest = sha256(original_readme).hexdigest()
        context = replay_context(root, base, bundle_sha256, bundle, require_replay)
        sources = source_files(root)
        inputs = [input_origin(root, path, context) for path in sorted(sources)]
        created = datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
        previous = sequence[-1][2] if sequence else None
        copied = {path: path if path.startswith("tools/") else "replay-inputs/" + path
                  for path in sources}
        artifacts = sorted(set(FIXED_ARTIFACTS) | set(copied.values()))
        manifest = build_manifest(run_id, created, previous, context, provenance,
                                  history, inputs, artifacts)
        manifest_encoded = canonical_json(manifest)
        destination = closeout / run_id
        if os.path.lexists(destination):
            raise RuntimeError("new_run_destination_already_exists")
        temporary = Path(tempfile.mkdtemp(prefix=".closeout-new-run-", dir=closeout))
        try:
            reports = initial_reports(run_id)
            input_by_path = {item["path"]: item for item in inputs}
            copied_sources = {target: source for source, target in copied.items()}
            for name in artifacts:
                if name == "raw/00-pre-repair-state.txt":
                    continue
                target = temporary / name
                target.parent.mkdir(parents=True, exist_ok=True)
                source_name = copied_sources.get(name)
                if name in ("SHA256SUMS", *STAGE_LOGS.values()):
                    data = b""
                elif name == "execution-heads.json":
                    data = empty_heads()
                elif name == "manifest.json":
                    data = manifest_encoded
                elif name == "artifact-paths.txt":
                    data = ("\n".join(artifacts) + "\n").encode("utf-8")
                elif name == "replay-inputs.json":
                    data = canonical_json(manifest["starting_inputs"])
                elif name in reports:
                    data = reports[name].encode("utf-8")
                elif name == "commands.txt":
                    hint = (f"# Materialized replay requires the original bundle and external digest "
                            f"{bundle_sha256}.\n# Authenticate with new-run --bundle ORIGINAL_BUNDLE "
                            f"--bundle-sha256 {bundle_sha256} before initialization.\n"
                            if bundle_sha256 else "")
                    run_rel = destination.relative_to(root).as_posix()
                    lines = [
                        "# Planned replay transcript; initialization executed none of these commands.",
                        hint.rstrip("\n"),
                        "# Run with /bin/bash from the authenticated repository root; replace only RECEIPT if needed.",
                        "set -euo pipefail",
                        'ROOT="$(/usr/bin/readlink -f -- "$PWD")" || exit 2',
                        f'RUN="$(/usr/bin/readlink -f -- "$ROOT/{run_rel}")" || exit 2',
                        'LAUNCHER="$RUN/tools/closeout_launcher.sh"',
                        'RECEIPT="${TMPDIR:-/tmp}/closeout-receipt.json"',
                        '"$LAUNCHER" "$RUN/tools/closeout_newrun.py" reconcile-history "$RUN"',
                    ]
                    lines.extend(f'"$LAUNCHER" --bash "$RUN/tools/run_stage.sh" {stage}' for stage in (
                        "environment", "archive", "preflight", "negative", "index",
                        "verify", "review", "precommit"))
                    lines.extend((
                        '"$LAUNCHER" "$RUN/tools/closeout_newrun.py" staged-receipt --root "$ROOT" '
                        '--output "$RECEIPT" "$RUN" -- /bin/bash "$RUN/tools/run_stage.sh" stage',
                        'RECEIPT_SHA256="$(/usr/bin/sha256sum -- "$RECEIPT")"; '
                        'RECEIPT_SHA256="${RECEIPT_SHA256%% *}"',
                        '"$LAUNCHER" "$RUN/tools/closeout_newrun.py" finish-staged --root "$ROOT" '
                        '--receipt "$RECEIPT" --receipt-sha256 "$RECEIPT_SHA256" "$RUN"',
                        "# No commit, external review, trust anchor, Gate, or GA is implied.",
                    ))
                    data = ("\n".join(line for line in lines if line) + "\n").encode("utf-8")
                else:
                    data = read_regular(root / source_name)
                source_input = input_by_path.get(source_name)
                write_new(target, data, source_input["mode"] if source_input else 0o644)
            for source_name, copied_name in copied.items():
                expected = input_by_path[source_name]
                copied_data = read_regular(temporary / copied_name)
                copied_mode = stat.S_IMODE((temporary / copied_name).lstat().st_mode)
                if sha256(copied_data).hexdigest() != expected["sha256"] \
                        or len(copied_data) != expected["size"] or copied_mode != expected["mode"]:
                    raise RuntimeError(f"new_run_copied_input_mismatch={source_name}")
            write_new(temporary / "raw/00-pre-repair-state.txt",
                      initial_baseline(run_id, previous, context, provenance, history, inputs))
            validate_run_id(run_id, closeout)
            if discover_run_sequence(closeout) != sequence:
                raise RuntimeError("new_run_sequence_changed_during_initialization")
            history_errors = reconcile_history(history, closeout)
            if history_errors:
                raise RuntimeError("new_run_history_changed=" + ";".join(history_errors))
            if sorted(source_files(root)) != sorted(sources) or [
                    input_origin(root, path, context) for path in sorted(sources)] != inputs:
                raise RuntimeError("new_run_starting_inputs_changed_during_initialization")
            if sha256(read_regular(root / "plans/evidence/README.md")).hexdigest() != original_readme_digest:
                raise RuntimeError("evidence_readme_changed_during_new_run")
            _original, updated_readme = registry_bytes(root, manifest)
            transaction = {"format": "closeout-new-run-publication-v1", "run_id": run_id,
                "temporary_name": temporary.name,
                "manifest_sha256": sha256(manifest_encoded).hexdigest(),
                "run_identity_sha256": identity_digest(tree_entries(temporary)),
                "readme_before_sha256": original_readme_digest,
                "readme_after_sha256": sha256(updated_readme).hexdigest()}
            begin_transaction(root, transaction)
            publish(temporary, destination)
            registry_update(root, manifest, original_readme_digest, transaction["readme_after_sha256"])
            clear_transaction(root)
            fsync_parents(destination)
        except Exception as error:
            if os.path.lexists(temporary):
                shutil.rmtree(temporary)
            if os.path.lexists(transaction_path(root)):
                raise RuntimeError("new_run_publication_recovery_required; run tools/closeout_launcher.sh "
                    f"tools/closeout_newrun.py reconcile-new-run --root {root}; cause={error}") from error
            raise
    print(f"new_run={destination.relative_to(root)}")
    print(f"new_run_files={len(artifacts)} authenticated_starting_inputs={len(inputs)}")
    print(f"previous_run_id={previous or 'none'} historical_repair_claim=false")
    print("new_run_result=INITIALIZED execution_state=NOT_STARTED result=NOT_RUN run_valid=false")
    return 0
