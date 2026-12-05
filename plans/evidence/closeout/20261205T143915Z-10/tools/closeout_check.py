#!/usr/bin/env python3
"""Command-line dispatcher for fail-closed closeout evidence operations."""
import subprocess
import sys

sys.dont_write_bytecode = True

_IMPORT_ERROR = None


def _safe_text(error):
    try:
        return str(error)
    except BaseException:
        return "<unprintable exception>"


try:
    from closeout_execution_snapshot import safe_exception_text as _safe_text
    from closeout_attempts import begin, finish, prepare, recover_begin, run_body
    from closeout_checks import (check_archives, check_raw, common, final_gate,
                                 make_index, unified)
    from closeout_config import (LOG_STAGES, STAGE_LOGS, configuration_errors,
                                 content_snapshot, declared_stage_paths, report)
    from closeout_heads import validate_heads
    from closeout_logs import validate_log
    from closeout_newrun import initialize
except BaseException as error:
    # Import-time data is untrusted too.  Keep a lightweight failure path that
    # does not depend on any partially imported closeout module.
    _IMPORT_ERROR = error


def _single_line(error):
    try:
        detail = _safe_text(error)
        if not isinstance(detail, str):
            detail = "<non-string exception diagnostic>"
        detail = detail.encode("unicode_escape", "replace").decode("ascii")
        return detail or type(error).__name__
    except BaseException:
        return "<unprintable exception>"


def _emit_failure(detail, *, import_failure=False):
    label = "closeout_import_failed" if import_failure else "closeout_public_failed"
    try:
        print(f"error={label}={detail}")
        print("closeout_result=FAIL")
    except BaseException:
        # A broken diagnostic stream must not create a public traceback.
        pass
    return 2


def _argument_failure(reason):
    return _emit_failure(reason)


def main(argv):
    if type(argv) not in (list, tuple) or any(
            type(item) is not str or "\0" in item for item in argv):
        return _argument_failure("arguments_must_be_a_string_sequence_without_nul")
    if not argv:
        return _argument_failure("missing_mode")
    if _IMPORT_ERROR is not None:
        return _emit_failure(_single_line(_IMPORT_ERROR), import_failure=True)
    errors = configuration_errors()
    if errors:
        return report(errors, "closeout_result")
    mode = argv[0]
    if mode == "new-run" and len(argv) == 2:
        return initialize(argv[1])
    if mode == "stage-paths" and len(argv) == 1:
        print("\n".join(declared_stage_paths()))
        return 0
    if mode == "negative-control" and len(argv) == 1:
        from closeout_negative import negative_controls
        return negative_controls()
    if mode == "prepare" and len(argv) == 2 and argv[1] in STAGE_LOGS:
        prepare(argv[1])
        return 0
    if mode == "begin" and len(argv) == 2 and argv[1] in STAGE_LOGS:
        begin(argv[1])
        return 0
    if mode == "run-body" and len(argv) == 2 and argv[1] in STAGE_LOGS:
        return run_body(argv[1])
    if mode == "finish" and len(argv) == 2 and argv[1] in STAGE_LOGS:
        return finish(argv[1])
    if mode == "recover-begin" and len(argv) == 4 and argv[1] in STAGE_LOGS:
        return recover_begin(argv[1], argv[2], argv[3])
    if mode == "snapshot" and len(argv) == 1:
        print(f"content_snapshot_sha256={content_snapshot()}")
        return 0
    if mode == "gate" and len(argv) == 2 and argv[1] in LOG_STAGES:
        errors = validate_log(argv[1])[1] + validate_heads()
        return report(sorted(set(errors)), "gate_result")
    if mode == "archive" and len(argv) == 1:
        return report(check_archives(), "archive_identity_result")
    if mode == "preflight" and argv[1:] in ([], ["--stage-body"]):
        allow = argv[1:] == ["--stage-body"]
        return report(common(allow), "preflight_result")
    if mode == "index" and argv[1:] in ([], ["--stage-body"]):
        return make_index(argv[1:] == ["--stage-body"])
    if mode in ("verify", "review", "precommit") and argv[1:] in ([], ["--stage-body"]):
        return unified(mode, argv[1:] == ["--stage-body"])
    if mode == "final":
        return final_gate(argv[1:])
    return _argument_failure("unsupported_invocation")


def cli(argv):
    """The sole checker process boundary: no data failure escapes as a traceback."""
    try:
        return main(argv)
    except BaseException as error:
        return _emit_failure(_single_line(error))


if __name__ == "__main__":
    sys.exit(cli(sys.argv[1:]))
