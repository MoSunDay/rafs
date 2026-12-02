#!/usr/bin/env python3
"""Subprocess fault injector for an installed, disposable closeout run."""
import argparse
from pathlib import Path
import sys


def main(arguments=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True)
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--write-point", type=int, default=0)
    parser.add_argument("--write-after", action="store_true")
    parser.add_argument("--add-failure", choices=("none", "before", "partial", "full", "crash"),
                        default="none")
    options = parser.parse_args(arguments)
    root = Path(options.root).resolve()
    sys.path.insert(0, str(root / "tools"))
    import closeout_finish as finish

    real_replace = finish.atomic_replace
    real_exchange = finish.rename_exchange
    writes = [0]

    def replacing(path, data, mode=0o644):
        writes[0] += 1
        if writes[0] == options.write_point and not options.write_after:
            raise OSError("injected finish write failure")
        result = real_replace(path, data, mode)
        if writes[0] == options.write_point and options.write_after:
            raise OSError("injected finish durable write failure")
        return result

    def exchanging(first, second):
        is_index = Path(first) == root / ".git" / "index"
        if not is_index or options.add_failure == "none":
            return real_exchange(first, second)
        if options.add_failure in ("before", "partial"):
            raise RuntimeError("controlled_finish_git_add_failed=injected private index failure")
        result = real_exchange(first, second)
        if options.add_failure == "crash":
            raise KeyboardInterrupt("injected crash with old run and complete final index")
        if options.add_failure == "full":
            raise RuntimeError("controlled_finish_git_add_failed=injected durable index failure")
        return result

    finish.atomic_replace = replacing
    finish.rename_exchange = exchanging
    try:
        finish.apply_controlled_finish(options.receipt, options.digest)
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        print(f"injected_finish_failure={exc}")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
