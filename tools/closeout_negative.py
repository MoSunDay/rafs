#!/usr/bin/env python3
"""Non-destructive fresh-run negative controls; legacy archives stay read-only."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from closeout_config import FRESH_RUN, ROOT, RUN
from closeout_runlib import public_environment, python_command
from closeout_execution_snapshot import safe_exception_repr
from _closeout_zip import sealed_context, sealed_fds

SYNTHETIC_RUN_ID = "20000101T000000Z-01"


def run_control(arguments):
    if sealed_context(os.environ):
        environment = public_environment()
        command = python_command(RUN / "tools/closeout_check.py", *arguments,
                                 environment=environment)
        return subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, env=environment,
                              pass_fds=sealed_fds(environment), check=False)
    environment = public_environment()
    command = python_command(RUN / "tools/closeout_check.py", *arguments,
                             environment=environment)
    return subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, env=environment, check=False)


def make_synthetic_history(parent):
    """Create a disposable history fixture, never a copy of real evidence."""
    history = parent / "pristine"
    run = history / SYNTHETIC_RUN_ID
    (run / "raw").mkdir(parents=True)
    (run / "manifest.json").write_text(
        '{"run_id":"20000101T000000Z-01","result":"not_run","run_valid":false}\n',
        encoding="utf-8")
    report = run / "report.md"
    report.write_text("synthetic negative-control fixture; not evidence\n", encoding="utf-8")
    report.chmod(0o644)
    (run / "raw/input.txt").write_text("original synthetic input\n", encoding="utf-8")
    return history


def inject_history_mutation(history, mutation):
    run = history / SYNTHETIC_RUN_ID
    report = run / "report.md"
    if mutation == "add":
        (run / "negative-control-added.txt").write_text("must be detected\n", encoding="utf-8")
    elif mutation == "modify":
        report.write_text("modified synthetic content\n", encoding="utf-8")
    elif mutation == "delete":
        report.unlink()
    elif mutation == "mode":
        report.chmod(0o600)
    else:
        raise ValueError(f"unknown_history_mutation={mutation}")


def history_control():
    """Require reconcile_history to detect each independent synthetic mutation."""
    from closeout_runlib import history_baseline, reconcile_history
    with tempfile.TemporaryDirectory(prefix="closeout-negative-") as temporary:
        workspace = Path(temporary)
        pristine = make_synthetic_history(workspace)
        baseline = history_baseline(pristine, [SYNTHETIC_RUN_ID])
        # An empty baseline authenticates nothing and must never be a null pass.
        if not baseline["runs"] or reconcile_history(baseline, pristine):
            return False
        detected = []
        for mutation in ("add", "modify", "delete", "mode"):
            candidate = workspace / f"mutated-{mutation}"
            shutil.copytree(pristine, candidate)
            inject_history_mutation(candidate, mutation)
            errors = reconcile_history(baseline, candidate)
            detected.append(any(error.startswith(
                f"history_entries_changed={SYNTHETIC_RUN_ID}") for error in errors))
        return all(detected)


def fresh_controls():
    """Prove missing receipts and isolated history damage are hard failures."""
    checks = []
    missing = run_control(("final", "--staged", "--receipt",
                           str(ROOT / ".closeout-missing-receipt.json"),
                           "--receipt-sha256", "0" * 64))
    expected_path = str(ROOT / ".closeout-missing-receipt.json").encode("utf-8")
    missing_reason = (b"error=fresh_staged_receipt_invalid=" in missing.stdout
                      and b"No such file or directory" in missing.stdout
                      and expected_path in missing.stdout)
    checks.append(missing.returncode != 0 and missing_reason
                  and b"final_staged_result=FAIL" in missing.stdout)
    print(f"negative_control_missing_receipt={'PASS' if checks[-1] else 'FAIL'}")
    checks.append(history_control())
    print(f"negative_control_history={'PASS' if checks[-1] else 'FAIL'}")
    return all(checks)


def report_control_exception(error):
    """Emit one untrusted diagnostic line without letting stderr mask failure."""
    try:
        rendered = safe_exception_repr(error)
        single_line = rendered.replace("\r", "\\r").replace("\n", "\\n")
        print("negative_control_exception=" + single_line, file=sys.stderr)
    except BaseException:
        # The control result is already a failure.  A broken exception renderer
        # or diagnostic stream must not turn it into a different failure mode.
        pass


def negative_controls():
    if not FRESH_RUN:
        print("negative_control_legacy_reexecution=forbidden")
        print("negative_control_harness_result=FAIL")
        return 1
    try:
        passed = fresh_controls() is True
    except Exception as error:
        report_control_exception(error)
        passed = False
    print(f"negative_control_harness_result={'PASS' if passed else 'FAIL'}")
    # run_stage.sh requires this exact sentinel to distinguish an expected
    # rejected operation from a harness that accidentally returned success.
    return 42 if passed else 1


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    sys.exit(negative_controls())
