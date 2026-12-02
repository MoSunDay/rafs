#!/usr/bin/env python3
"""Command-line dispatcher for fail-closed closeout evidence operations."""
import subprocess
import sys

sys.dont_write_bytecode = True

from closeout_attempts import begin, finish, prepare, recover_begin, run_body
from closeout_checks import check_archives, check_raw, common, final_gate, make_index, unified
from closeout_config import (LOG_STAGES, STAGE_LOGS, active_head_exclusion,
                             content_snapshot, declared_stage_paths, report)
from closeout_heads import validate_heads
from closeout_logs import validate_log
from closeout_negative import negative_controls
from closeout_newrun import initialize

def main(argv):
    if not argv:
        return 2
    mode = argv[0]
    if mode == "new-run" and len(argv) == 2:
        return initialize(argv[1])
    if mode == "stage-paths" and len(argv) == 1:
        print("\n".join(declared_stage_paths()))
        return 0
    if mode == "negative-control" and len(argv) == 1:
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
        errors = validate_log(argv[1])[1] + validate_heads(exclude_stage=active_head_exclusion())
        return report(sorted(set(errors)), "gate_result")
    if mode == "archive" and len(argv) == 1:
        return report(check_archives(), "archive_identity_result")
    if mode == "preflight" and len(argv) == 1:
        return report(common(), "preflight_result")
    if mode == "index" and len(argv) == 1:
        return make_index()
    if mode in ("verify", "review", "precommit") and len(argv) == 1:
        return unified(mode)
    if mode == "final":
        return final_gate(argv[1:])
    return 2

if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, RuntimeError, ValueError, UnicodeError,
            subprocess.CalledProcessError) as exc:
        print(f"fatal={exc}", file=sys.stderr)
        sys.exit(2)
