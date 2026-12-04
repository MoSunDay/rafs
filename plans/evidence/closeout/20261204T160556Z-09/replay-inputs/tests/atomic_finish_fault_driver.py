#!/usr/bin/env python3
"""Real checker-CLI subprocess fault and SIGKILL injection for atomic finish."""
import argparse
import os
from pathlib import Path
import sys


def main(arguments=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True)
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--point", required=True, choices=(
        "private-write", "index-prepare", "index-exchange", "run-exchange", "cleanup"))
    parser.add_argument("--timing", choices=("before", "after"), required=True)
    parser.add_argument("--failure", choices=("kill", "error"), required=True)
    options = parser.parse_args(arguments)
    root = Path(options.root).resolve()
    run = root / "plans/evidence/closeout/20260101T000001Z-02"
    sys.path.insert(0, str(run / "tools"))
    import closeout_check
    import closeout_finish as finish
    import closeout_transaction as transaction

    def interrupt():
        if options.failure == "kill":
            os.kill(os.getpid(), 9)
        raise OSError(f"injected_{options.point}_{options.timing}")

    def wrap(target, name, predicate=None):
        real = getattr(target, name)
        fired = []
        def injected(*args, **keywords):
            if fired or (predicate is not None and not predicate(*args)):
                return real(*args, **keywords)
            fired.append(True)
            if options.timing == "before":
                interrupt()
            result = real(*args, **keywords)
            if options.timing == "after":
                interrupt()
            return result
        setattr(target, name, injected)

    if options.point == "private-write":
        def payload_source(source, _destination):
            return "/closeout-transactions/atomic/" in str(source) \
                and str(source).endswith("/payload")
        wrap(transaction.os, "replace", payload_source)
    elif options.point == "index-prepare":
        wrap(finish, "prepare_final_index")
    elif options.point in ("index-exchange", "run-exchange"):
        wanted = "index" if options.point == "index-exchange" else "run"
        def exchange_kind(first, second):
            actual_index = str(first) == str(root / ".git/index")
            return actual_index if wanted == "index" else not actual_index
        wrap(finish, "rename_exchange", exchange_kind)
    else:
        wrap(finish, "release_final_index")
    try:
        return closeout_check.main((
            "final", "--staged", "--receipt", options.receipt,
            "--receipt-sha256", options.digest))
    except (OSError, RuntimeError, ValueError, UnicodeError) as error:
        print(f"injected_finish_failure={error}")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
