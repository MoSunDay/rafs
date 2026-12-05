#!/usr/bin/env python3
"""Canonical paths, source snapshots, and exact replay layouts."""
from hashlib import sha256
import errno
import os
from pathlib import Path, PurePosixPath
import stat

from closeout_runlib import read_regular, safe_relative

REPLAY_FORMAT = "closeout-self-contained-replay-v1"
MATERIALIZED_FORMAT = "closeout-materialized-replay-v1"
DIRECTORY_FORMAT = "closeout-replay-directory-set-v1"
GIT_BUNDLE_PATH = "base.git-bundle"
GIT_BUNDLE_REF = "refs/heads/closeout-replay-base"
MARKER = ".closeout-replay.json"


def reject_path_overlap(first, second, label):
    """Reject equal or nested paths after resolving symlinks and missing tails."""
    one = Path(first).resolve(strict=False)
    two = Path(second).resolve(strict=False)
    if one == two or one in two.parents or two in one.parents:
        raise ValueError(f"replay_paths_overlap={label}")


def raise_scan_error(error):
    """os.walk otherwise ignores directory-scan errors and reports partial success."""
    code = errno.errorcode.get(getattr(error, "errno", None), "UNKNOWN")
    raise RuntimeError(f"replay_scan_failed={code}") from error


def path_identity(info):
    """Include change time so same-size and A->B->A replacements remain visible."""
    return {"device": info.st_dev, "inode": info.st_ino, "mode": info.st_mode,
            "size": info.st_size, "mtime_ns": info.st_mtime_ns,
            "ctime_ns": info.st_ctime_ns}


def file_snapshot(path, relative):
    before = path.lstat()
    if not stat.S_ISREG(before.st_mode):
        raise RuntimeError(f"replay_snapshot_not_regular={relative}")
    data = read_regular(path)
    after = path.lstat()
    first, second = path_identity(before), path_identity(after)
    if first != second:
        raise RuntimeError(f"replay_source_changed_during_read={relative}")
    return {"identity": second, "sha256": sha256(data).hexdigest(), "size": len(data)}


def snapshot_tree(root, files, directories):
    """Hash and version every scanned source, including otherwise empty directories."""
    root = Path(root)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode):
        raise RuntimeError("replay_snapshot_root_not_directory")
    result = {"files": {}, "directories": {".": path_identity(info)}}
    for relative in sorted(directories):
        path = root / relative
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode):
            raise RuntimeError(f"replay_snapshot_not_directory={relative}")
        result["directories"][relative] = path_identity(info)
    for relative in sorted(files):
        result["files"][relative] = file_snapshot(root / relative, relative)
    return result


def snapshot_inputs(root, files, directories, inputs):
    """Observe selected missing paths and their ancestry as well as present inputs."""
    root = Path(root)
    selected = {replay_path(value): os.path.lexists(root / replay_path(value))
                for value in inputs}
    observed = set(directories) | parent_directories(selected)
    missing = {path for path in observed if not os.path.lexists(root / path)}
    result = snapshot_tree(root, files, observed - missing)
    result["directories"].update({path: None for path in sorted(missing)})
    result["selected"] = selected
    return result


def replay_path(value):
    """Accept only one canonical, repository-relative spelling of a path."""
    if not isinstance(value, str):
        raise ValueError("replay_path_must_be_text")
    path = str(safe_relative(value))
    if path in (MARKER, ".git") or path.startswith(".git/"):
        raise ValueError(f"reserved_replay_path={path}")
    return path


def parent_directories(paths):
    """Return every implied parent, never the workspace root itself."""
    result = set()
    for value in paths:
        path = PurePosixPath(replay_path(value))
        for parent in path.parents:
            if parent != PurePosixPath("."):
                result.add(parent.as_posix())
    return result


def canonical_path_set(value, group):
    if not isinstance(value, list) or any(not isinstance(item, str) for item in value):
        raise ValueError(f"invalid_replay_path_set={group}")
    normalized = [replay_path(item) for item in value]
    if normalized != sorted(set(normalized)):
        raise ValueError(f"noncanonical_replay_path_set={group}")
    return set(normalized)


def directory_set(value, group):
    return canonical_path_set(value, group)


def validate_layout(files, directories, group):
    """Reject file/directory collisions and missing implied parents."""
    files = {replay_path(path) for path in files}
    if files & directories:
        raise ValueError(f"replay_file_directory_collision={group}")
    if parent_directories(files) - directories:
        raise ValueError(f"replay_directory_parents_missing={group}")


def manifest_directories(manifest):
    if manifest.get("directory_format") != DIRECTORY_FORMAT:
        raise ValueError("replay_directory_format_required")
    base = directory_set(manifest.get("base_directories"), "base")
    overlay = directory_set(manifest.get("overlay_directories"), "overlay")
    workspace = directory_set(manifest.get("workspace_directories"), "workspace")
    deleted = canonical_path_set(manifest.get("overlay_deletions"), "deletions")
    base_files = [entry["path"] for entry in manifest["base_files"]]
    overlay_files = [entry["path"] for entry in manifest["overlay_files"]]
    if base != parent_directories(base_files):
        raise ValueError("replay_base_directories_tree_mismatch")
    if not deleted <= set(base_files) or deleted & set(overlay_files):
        raise ValueError("replay_deletions_base_relationship_mismatch")
    validate_layout(base_files, base, "base")
    validate_layout(overlay_files, overlay, "overlay")
    final = [entry["path"] for _group, entry in final_entries(manifest)]
    validate_layout(final, workspace, "workspace")
    expected = parent_directories(final) | overlay
    if workspace != expected:
        raise ValueError("replay_workspace_directories_relationship_mismatch")
    return base, overlay, workspace


def expand_input_tree(root, inputs, tracked_paths=()):
    """Capture exact selected trees; tracked paths may be explicitly absent."""
    root = Path(root)
    tracked = {replay_path(path) for path in tracked_paths}
    files, directories = {}, set()
    for value in sorted(set(inputs)):
        relative = replay_path(value)
        source = root / relative
        if not os.path.lexists(source):
            prefix = relative + "/"
            if relative not in tracked and not any(path.startswith(prefix) for path in tracked):
                raise RuntimeError(f"replay_input_missing={relative}")
            continue
        mode = source.lstat().st_mode
        if stat.S_ISREG(mode):
            files[relative] = source
            continue
        if not stat.S_ISDIR(mode):
            raise RuntimeError(f"replay_input_not_regular={relative}")
        directories.add(relative)
        for current, names, filenames in os.walk(source, followlinks=False,
                                                  onerror=raise_scan_error):
            current_path = Path(current)
            for name in sorted(names):
                path = current_path / name
                if not stat.S_ISDIR(path.lstat().st_mode):
                    raise RuntimeError("replay_input_link_forbidden=" +
                                       path.relative_to(root).as_posix())
                directories.add(replay_path(path.relative_to(root).as_posix()))
            for name in sorted(filenames):
                path = current_path / name
                if not stat.S_ISREG(path.lstat().st_mode):
                    raise RuntimeError("replay_input_not_regular=" +
                                       path.relative_to(root).as_posix())
                relative_file = replay_path(path.relative_to(root).as_posix())
                files[relative_file] = path
    directories |= parent_directories(files) | parent_directories(directories)
    return files, directories


def plan_deletions(inputs, base_paths, files, directories, selected):
    """Describe absent tracked files and every base file incompatible with final types."""
    base = {replay_path(path) for path in base_paths}
    deleted = set()
    for value in inputs:
        path = replay_path(value)
        prefix = path + "/"
        if not selected[path]:
            deleted |= {item for item in base if item == path or item.startswith(prefix)}
        elif path in directories and path not in files:
            deleted |= {item for item in base
                        if (item == path or item.startswith(prefix)) and item not in files}
    for path in files:
        prefix = path + "/"
        deleted |= {item for item in base if item.startswith(prefix)}
        deleted |= {item for item in base if path.startswith(item + "/")}
    for path in directories:
        deleted |= {item for item in base if item == path or path.startswith(item + "/")}
    return sorted(deleted)


def workspace_directories(manifest):
    paths = [entry["path"] for _group, entry in final_entries(manifest)]
    return parent_directories(paths) | set(manifest["overlay_directories"])


def expand_inputs(root, inputs):
    """Retain the original file-map helper for callers of the public module."""
    return expand_input_tree(root, inputs)[0]


def final_entries(manifest):
    overlays = {entry["path"] for entry in manifest["overlay_files"]}
    deleted = set(manifest["overlay_deletions"])
    entries = [("base", entry) for entry in manifest["base_files"]
               if entry["path"] not in overlays and entry["path"] not in deleted]
    entries += [("overlay", entry) for entry in manifest["overlay_files"]]
    return sorted(entries, key=lambda item: item[1]["path"])
