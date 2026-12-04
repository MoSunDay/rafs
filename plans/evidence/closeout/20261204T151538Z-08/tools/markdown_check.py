#!/usr/bin/env python3
"""Read-only UTF-8, whitespace, local-link, and fragment checks."""
import os
from pathlib import Path
import re
import stat
import sys
from urllib.parse import unquote, urldefrag, urlsplit


def read_regular(path):
    """Reject special files before open; nonblocking open also covers races."""
    if not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError(f"not_a_regular_file={path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise RuntimeError(f"not_a_regular_file={path}")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            return stream.read()
    finally:
        os.close(descriptor)


def anchor_values(text):
    values = set(re.findall(r'(?:id|name)=["\']([^"\']+)["\']', text))
    counts = {}
    headings = r'^ {0,3}#{1,6}[ \t]+(.+?)[ \t]*#*[ \t]*$'
    for match in re.finditer(headings, text, re.M):
        heading = re.sub(r'<[^>]+>', '', match.group(1)).strip().lower()
        slug = re.sub(r'[^\w\- ]', '', heading, flags=re.UNICODE).replace(' ', '-')
        suffix = counts.get(slug, 0)
        counts[slug] = suffix + 1
        values.add(slug if suffix == 0 else f"{slug}-{suffix}")
    return values


def anchors(path, cache):
    if path not in cache:
        cache[path] = anchor_values(read_regular(path).decode("utf-8"))
    return cache[path]


RUN_COPY_PATTERN = re.compile(
    r"plans/evidence/closeout/[0-9]{8}T[0-9]{6}Z-[0-9]{2}")


def enumerate_markdown(root):
    """List live markdown; authenticated byte copies are not live documents."""
    files = []
    errors = []
    skipped = []
    plans = root / "plans"
    try:
        if not stat.S_ISDIR(plans.lstat().st_mode):
            return files, ["markdown_not_real_directory=plans"], skipped
    except OSError as exc:
        return files, [f"markdown_traversal_error=plans:{exc}"], skipped
    def walk(directory):
        try:
            with os.scandir(directory) as entries:
                ordered = sorted(entries, key=lambda entry: entry.name)
                for entry in ordered:
                    path = Path(entry.path)
                    relative = path.relative_to(root)
                    mode = entry.stat(follow_symlinks=False).st_mode
                    if stat.S_ISDIR(mode):
                        # A run's replay-inputs subtree stores hash-authenticated
                        # source copies; their relative links belong to the
                        # original location, never to the copy's own position.
                        if relative.name == "replay-inputs" and \
                                RUN_COPY_PATTERN.fullmatch(relative.parent.as_posix()):
                            skipped.append(relative.as_posix())
                            continue
                        walk(path)
                    elif stat.S_ISREG(mode):
                        if path.suffix == ".md":
                            files.append(path)
                    else:
                        errors.append(f"markdown_non_regular={relative}")
        except OSError as exc:
            errors.append(f"markdown_traversal_error={directory.relative_to(root)}:{exc}")
    walk(plans)
    return sorted(files), errors, skipped


def destination_mode(root, destination):
    """Lstat every component so no link target can traverse a symlink."""
    relative = destination.relative_to(root)
    if not relative.parts:
        return root.lstat().st_mode
    current = root
    mode = None
    for part in relative.parts:
        current = current / part
        mode = current.lstat().st_mode
        if current != destination and not stat.S_ISDIR(mode):
            raise RuntimeError(f"non_real_directory_ancestor={current.relative_to(root)}")
    return mode


def check(root, required=()):
    root = Path(os.path.abspath(root))
    files, errors, skipped = enumerate_markdown(root)
    required = tuple(sorted(set(required)))
    present = {path.relative_to(root).as_posix() for path in files}
    for name in required:
        path = Path(name)
        if path.is_absolute() or ".." in path.parts or path.suffix != ".md":
            raise ValueError(f"unsafe_required_markdown={name!r}")
        if name not in present:
            errors.append(f"markdown_required_input_missing={name}")
        print(f"markdown_required_input={name}")
    links_checked = 0
    fragments_checked = 0
    cache = {}
    for path in files:
        relative = path.relative_to(root)
        try:
            data = read_regular(path)
        except (OSError, RuntimeError) as exc:
            errors.append(f"{relative}: unreadable regular file: {exc}")
            continue
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError as exc:
            errors.append(f"{relative}: invalid UTF-8: {exc}")
            continue
        if data and not data.endswith(b"\n"):
            errors.append(f"{relative}: missing final newline")
        for number, line in enumerate(data.splitlines(), 1):
            if line.rstrip(b" \t") != line:
                errors.append(f"{relative}:{number}: trailing whitespace")
        for match in re.finditer(r'!?\[[^\]]*\]\(([^)]+)\)', text):
            target = match.group(1).strip()
            if target.startswith('<') and '>' in target:
                target = target[1:target.index('>')]
            else:
                target = target.split()[0]
            if urlsplit(target).scheme or target.startswith('//'):
                continue
            links_checked += 1
            target, fragment = urldefrag(target)
            destination = path if not target else Path(os.path.normpath(
                path.parent / unquote(target)))
            line = text.count('\n', 0, match.start()) + 1
            try:
                mode = destination_mode(root, destination)
            except (OSError, RuntimeError, ValueError):
                errors.append(f"{relative}:{line}: missing link target: {target}")
                continue
            if not (stat.S_ISREG(mode) or (stat.S_ISDIR(mode) and not fragment)):
                errors.append(f"{relative}:{line}: non-regular link target: {target}")
                continue
            if fragment and stat.S_ISREG(mode) and destination.suffix == '.md':
                fragments_checked += 1
                try:
                    values = anchors(destination, cache)
                except (OSError, RuntimeError, UnicodeError) as exc:
                    errors.append(f"{relative}:{line}: unreadable fragment target: {target}: {exc}")
                    continue
                if unquote(fragment) not in values:
                    errors.append(f"{relative}:{line}: missing fragment: {target}")
    print(f"markdown_files={len(files)}")
    print(f"markdown_replay_input_copies_skipped={len(skipped)}")
    for copied in skipped:
        print(f"markdown_replay_input_copy_skipped={copied}")
    print(f"local_links_checked={links_checked}")
    print(f"fragments_checked={fragments_checked}")
    print(f"errors={len(errors)}")
    for error in errors:
        print(error)
    print("markdown_check_result=" + ("FAIL" if errors else "PASS"))
    return 1 if errors else 0


def main(arguments):
    required = []
    for argument in arguments:
        if not argument.startswith("--require=") or argument == "--require=":
            print(f"markdown_argument_error={argument!r}")
            print("markdown_check_result=FAIL")
            return 2
        required.append(argument[len("--require="):])
    if len(required) != len(set(required)):
        print("markdown_argument_error=duplicate_required_input")
        print("markdown_check_result=FAIL")
        return 2
    try:
        return check(Path.cwd(), required)
    except ValueError as exc:
        print(f"markdown_argument_error={exc}")
        print("markdown_check_result=FAIL")
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
