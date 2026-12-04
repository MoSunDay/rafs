#!/usr/bin/env python3
"""Fail-closed fresh-run initialization and authenticated replay command line."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True

from closeout_initialization import (FIXED_ARTIFACTS, STAGE_LOGS, empty_heads, git,
    initial_reports, initialize as initialize_run, input_origin, replay_context,
    run_provenance, source_files, validate_run_id)
from closeout_publication import (REGISTRY_END, REGISTRY_START, TRANSACTION_FORMAT,
    TRANSACTION_NAME, TRANSACTION_TEMP_NAME, begin_transaction, clean_unpublished_leftovers,
    clear_transaction, command_reconcile_publication, recover_publication, registry_bytes,
    registry_text, transaction_path, update_readme_registry)
from closeout_runlib import (RUN_PATTERN, canonical_json, closeout_lock,
    discover_run_sequence, fsync_parents, history_baseline, identity_digest,
    publish_directory, public_environment, python_command, read_regular, reconcile_history,
    rename_noreplace, repository_root, tree_entries, write_new)
from closeout_runlib import validate_run_id as validate_sequence_run_id
from _closeout_zip import sealed_fds
from closeout_execution_snapshot import (attach_close_failure, close_execution_snapshot,
    create_execution_snapshot, launch_environment, snapshot_fds)
from closeout_finish_prepare import (authenticate_execution_receipt, receipt_path,
                                     validate_command_inputs)
from closeout_receipt import load_receipt


def initialize(run_id, root=None, base=None, bundle_sha256=None, bundle=None,
               require_replay=False):
    """Compatibility entry point; hooks remain patchable at their original path."""
    return initialize_run(run_id, root, base, bundle_sha256, bundle, require_replay,
                          publish=publish_directory, registry_update=update_readme_registry,
                          lock=closeout_lock)


def _history_manifest_baseline(manifest):
    """Validate public JSON container types before any schema field is indexed."""
    if not isinstance(manifest, dict):
        raise ValueError("invalid_history_manifest_type")
    if "history_baseline" not in manifest:
        raise ValueError("invalid_history_manifest_missing_baseline")
    baseline = manifest["history_baseline"]
    if not isinstance(baseline, dict):
        raise ValueError("invalid_history_baseline_type")
    return baseline


def _history_identity_failure(error):
    print(f"error=history_identity_invalid={error}")
    print("history_identity_result=FAIL")
    return 2


def command_reconcile(run):
    run = Path(run).resolve()
    try:
        manifest = json.loads(read_regular(run / "manifest.json").decode("utf-8"))
        baseline = _history_manifest_baseline(manifest)
        errors = reconcile_history(baseline, run.parent)
    except (OSError, RuntimeError, ValueError, TypeError, KeyError, UnicodeError) as error:
        return _history_identity_failure(error)
    for error in errors:
        print(f"error={error}")
    print("history_identity_result=" + ("FAIL" if errors else "PASS"))
    return 1 if errors else 0


def parser():
    result = argparse.ArgumentParser(description=__doc__)
    commands = result.add_subparsers(dest="mode", required=True)
    new = commands.add_parser("new-run")
    new.add_argument("run_id")
    new.add_argument("--root")
    new.add_argument("--base")
    new.add_argument("--bundle", help="original replay bundle; required for a materialized workspace")
    new.add_argument("--bundle-sha256", help="externally authenticated replay.json digest")
    new.add_argument("--require-replay", action="store_true",
                     help="fail rather than downgrade a missing marker to an ordinary fresh run")
    reconcile_publication = commands.add_parser("reconcile-new-run")
    reconcile_publication.add_argument("--root")
    pack = commands.add_parser("pack-replay")
    pack.add_argument("--root", default=str(repository_root()))
    pack.add_argument("--base", required=True)
    pack.add_argument("--output", required=True)
    pack.add_argument("--input", action="append", dest="inputs")
    replay = commands.add_parser("replay")
    replay.add_argument("--bundle", required=True)
    replay.add_argument("--workspace", required=True)
    replay.add_argument("--bundle-sha256", required=True)
    reconcile = commands.add_parser("reconcile-history")
    reconcile.add_argument("run")
    receipt = commands.add_parser("staged-receipt")
    receipt.add_argument("run")
    receipt.add_argument("--root", default=str(repository_root()))
    receipt.add_argument("--output", required=True)
    receipt.add_argument("command", nargs=argparse.REMAINDER)
    finish = commands.add_parser("finish-staged", allow_abbrev=False)
    finish.add_argument("run")
    finish.add_argument("--root", default=str(repository_root()))
    finish.add_argument("--receipt", required=True)
    finish.add_argument("--receipt-sha256", required=True)
    return result


def _ordinary_finish(root, run, checker, receipt, digest, environment):
    """Authenticate first, then execute only a newly sealed ZIP generation."""
    try:
        external = receipt_path(receipt, run=run)
        payload = load_receipt(external, digest)
        validate_command_inputs(payload)
    except (OSError, RuntimeError, ValueError, TypeError, AttributeError, UnicodeError,
            json.JSONDecodeError) as error:
        raise ValueError("fresh_staged_receipt_invalid") from error
    rebuilt = authenticate_execution_receipt(payload, root=root, run=run)
    identities = payload["execution_identities"]
    sealed = None
    try:
        sealed = create_execution_snapshot(
            run / "tools/run_stage.sh", identities["run_stage"],
            identities["run_stage_helper"], archive=rebuilt)
        controlled = launch_environment(environment, sealed, run)
        command = python_command(checker, "final", "--staged", "--receipt", str(external),
                                 "--receipt-sha256", digest, environment=controlled)
        completed = subprocess.run(command, cwd=root, env=controlled,
                                   pass_fds=snapshot_fds(sealed), check=False)
    except BaseException as primary:
        if sealed is not None:
            try:
                close_execution_snapshot(sealed)
            except BaseException as close_error:
                attach_close_failure(primary, close_error)
        raise
    try:
        if sealed is not None:
            close_execution_snapshot(sealed)
    except BaseException as close_error:
        # The completed checker owns the result, including after interruption
        # or an unusable diagnostic stream. Cleanup is diagnostic only here.
        try:
            print(f"error=close_execution_snapshot_failed={close_error}", file=sys.stderr)
        except BaseException:
            pass
    return completed.returncode


def _finish_argument_failure():
    print("error=fresh_final_receipt_arguments")
    print("final_argument_result=FAIL")
    return 2


def _duplicate_finish_receipt_option(arguments):
    for option in ("--receipt", "--receipt-sha256"):
        occurrences = sum(item == option or item.startswith(option + "=")
                          for item in arguments)
        if occurrences > 1:
            return True
    return False


def main(argv=None):
    raw_arguments = list(sys.argv[1:] if argv is None else argv)
    if raw_arguments[:1] == ["finish-staged"] \
            and _duplicate_finish_receipt_option(raw_arguments):
        return _finish_argument_failure()
    try:
        arguments = parser().parse_args(raw_arguments)
    except SystemExit as error:
        if error.code and raw_arguments[:1] == ["finish-staged"]:
            return _finish_argument_failure()
        raise
    if arguments.mode == "new-run":
        return initialize(arguments.run_id, arguments.root, arguments.base,
                          arguments.bundle_sha256, arguments.bundle, arguments.require_replay)
    if arguments.mode == "reconcile-new-run":
        return command_reconcile_publication(arguments.root)
    if arguments.mode == "reconcile-history":
        return command_reconcile(arguments.run)
    if arguments.mode == "pack-replay":
        from closeout_replay import capture_bundle
        inputs = arguments.inputs or [name for name in ("tools", "tests", "plans")
                                      if (Path(arguments.root) / name).exists()]
        captured = capture_bundle(arguments.root, arguments.base, arguments.output, inputs)
        print(f"replay_bundle={arguments.output}")
        print(f"replay_bundle_sha256={captured['bundle_sha256']}")
        print("replay_execution_performed=false")
        return 0
    if arguments.mode == "replay":
        from closeout_replay import materialize_bundle
        receipt = materialize_bundle(arguments.bundle, arguments.workspace, arguments.bundle_sha256)
        print(f"replay_workspace={arguments.workspace} inputs={len(receipt['inputs'])}")
        print("replay_materialization_result=PASS replay_execution_performed=false")
        return 0
    if arguments.mode == "staged-receipt":
        from closeout_receipt import execute_staged_receipt
        command = arguments.command[1:] if arguments.command[:1] == ["--"] else arguments.command
        receipt, digest = execute_staged_receipt(arguments.root, arguments.run,
                                                arguments.output, command)
        payload = receipt["payload"]
        print(f"staged_final_receipt={arguments.output} receipt_sha256={digest}")
        print(f"staged_final_exit_code={payload['exit_code']} post_stage_status={payload['post_stage_status']}")
        print("current_evidence_valid=false controlled_finish_required=true")
        return payload["exit_code"] if payload["exit_code"] else (0 if payload["post_stage_status"] == "PASS" else 1)
    if arguments.mode == "finish-staged":
        root, run = Path(arguments.root).resolve(), Path(arguments.run).resolve()
        run.relative_to(root)
        checker = run / "tools/closeout_check.py"
        environment = public_environment()
        try:
            inherited = sealed_fds(environment, root=root, run=run)
            if not inherited:
                return _ordinary_finish(root, run, checker, arguments.receipt,
                                        arguments.receipt_sha256, environment)
            completed = subprocess.run(python_command(checker, "final", "--staged",
                "--receipt", arguments.receipt, "--receipt-sha256", arguments.receipt_sha256,
                environment=environment), cwd=root, env=environment,
                pass_fds=inherited, check=False)
            return completed.returncode
        except (OSError, RuntimeError, ValueError, TypeError, AttributeError, UnicodeError,
                json.JSONDecodeError) as error:
            # Preserve the controlled checker's rejection surface while
            # making clear that no checker was executed on this path.
            if isinstance(error, ValueError) \
                    and error.args == ("fresh_staged_receipt_invalid",) \
                    and error.__cause__ is not None:
                print(f"error=fresh_staged_receipt_invalid={error.__cause__}")
            else:
                print(f"error=fresh_controlled_finish_failed={error}")
            print("final_staged_result=FAIL")
            return 2
    return 2


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    try:
        sys.exit(main())
    except (OSError, RuntimeError, ValueError, UnicodeError, json.JSONDecodeError,
            subprocess.CalledProcessError) as error:
        print(f"fatal={error}", file=sys.stderr)
        sys.exit(2)
