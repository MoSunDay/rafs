#!/usr/bin/env python3
"""Inject equivalent-content object replacement at finish snapshot boundaries."""
import argparse
import os
from pathlib import Path
import shutil
import sys


def replace_public_objects(root, run):
    """Replace RUN/index objects without changing their authenticated content."""
    area = root / ".git" / f"consistency-fault-{os.getpid()}"
    if area.exists():
        shutil.rmtree(area)
    area.mkdir(parents=True)
    replacement_run = area / "replacement-run"
    shutil.copytree(run, replacement_run, copy_function=os.link)
    shutil.copy2(root / ".git/index", area / "replacement-index")
    os.rename(run, area / "previous-run")
    os.rename(replacement_run, run)
    os.replace(area / "replacement-index", root / ".git/index")


def main(arguments=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True)
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--point", required=True,
                        choices=("rollback-before-publish", "replace-between-prepares"))
    options = parser.parse_args(arguments)
    root = Path(options.root).resolve()
    run = root / "plans/evidence/closeout/20260101T000001Z-02"
    sys.path.insert(0, str(run / "tools"))
    import closeout_check
    import closeout_finish as finish

    if options.point == "rollback-before-publish":
        real_publish = finish.publish_snapshot
        def rollback_then_publish(*args, **keywords):
            replace_public_objects(root, run)
            return real_publish(*args, **keywords)
        finish.publish_snapshot = rollback_then_publish
    else:
        real_prepare = finish.prepare_authenticated_details
        calls = []
        def replace_on_second_prepare(*args, **keywords):
            calls.append(True)
            if len(calls) == 2:
                replace_public_objects(root, run)
            return real_prepare(*args, **keywords)
        finish.prepare_authenticated_details = replace_on_second_prepare
    try:
        return closeout_check.main((
            "final", "--staged", "--receipt", options.receipt,
            "--receipt-sha256", options.digest))
    except (OSError, RuntimeError, ValueError, UnicodeError) as error:
        print(f"injected_finish_failure={error}")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
