#!/usr/bin/env python3
"""Stable RUN/index/receipt snapshots with object-generation authentication."""
from hashlib import sha256
import os
from pathlib import Path
import stat
import tempfile

from closeout_config import ROOT, RUN, RUN_ID, RUN_REL, read_regular
from closeout_receipt import (encode_index_entries, git_bytes, null_lines,
                              parse_index_entries)
from closeout_runlib import canonical_json, identity_digest, public_environment, tree_entries
from closeout_transaction import transaction_area

SNAPSHOT_FORMAT = "closeout-run-index-snapshot-v1"
OBJECT_FIELDS = ("path", "type", "dev", "inode", "mode", "size", "mtime_ns", "ctime_ns")
RECEIPT_IDENTITY_FIELDS = (
    "requested_path", "realpath", "sha256", "size", "dev", "inode", "mode",
    "mtime_ns", "ctime_ns")


def _object_identity(path, relative):
    path = Path(path)
    info = path.lstat()
    kind = "directory" if stat.S_ISDIR(info.st_mode) else "file" \
        if stat.S_ISREG(info.st_mode) else "other"
    if kind == "other":
        raise RuntimeError(f"controlled_finish_snapshot_non_regular={path}")
    return {
        "path": relative, "type": kind, "dev": info.st_dev, "inode": info.st_ino,
        "mode": stat.S_IMODE(info.st_mode), "size": info.st_size,
        "mtime_ns": info.st_mtime_ns, "ctime_ns": info.st_ctime_ns,
    }


def _run_objects(run):
    run = Path(run)
    result = []
    def walk(directory):
        result.append(_object_identity(directory, directory.relative_to(run).as_posix()
                                      if directory != run else "."))
        with os.scandir(directory) as children:
            for child in sorted(children, key=lambda item: item.name):
                path = Path(child.path)
                info = path.lstat()
                if stat.S_ISDIR(info.st_mode):
                    walk(path)
                else:
                    result.append(_object_identity(path, path.relative_to(run).as_posix()))
    walk(run)
    return result


def _receipt_identity(path, digest):
    path = Path(path)
    data = read_regular(path)
    if sha256(data).hexdigest() != digest:
        raise RuntimeError("staged_receipt_digest_mismatch")
    identity = _object_identity(path, str(path))
    return {
        "requested_path": str(path), "realpath": str(path.resolve(strict=True)),
        "sha256": digest, "size": identity["size"], "dev": identity["dev"],
        "inode": identity["inode"], "mode": identity["mode"],
        "mtime_ns": identity["mtime_ns"], "ctime_ns": identity["ctime_ns"],
    }


def authenticate_receipt_object(path, digest):
    """Authenticate receipt bytes and identity without touching the Git index."""
    return _receipt_identity(Path(path).resolve(), digest)


def _public_objects(root, run, external):
    return {
        "run": _run_objects(run),
        "index": _object_identity(root / ".git" / "index", ".git/index"),
        "receipt": _object_identity(external, str(external)),
    }


def _locked_git_state(root):
    """Read the public index and derive its tree without taking its owned lock."""
    encoded = git_bytes(root, "ls-files", "--stage", "-z").stdout
    entries = parse_index_entries(encoded)
    area = transaction_area(root, "index-checks")
    with tempfile.TemporaryDirectory(prefix="closeout-snapshot-index-", dir=area) as directory:
        environment = public_environment()
        environment["GIT_INDEX_FILE"] = str(Path(directory) / "index")
        git_bytes(root, "read-tree", "--empty", env=environment)
        git_bytes(root, "update-index", "-z", "--index-info",
                  input_data=encode_index_entries(entries), env=environment)
        tree = git_bytes(root, "write-tree", env=environment).stdout.decode("ascii").strip()
    return {
        "head": git_bytes(root, "rev-parse", "HEAD").stdout.decode("ascii").strip(),
        "index_sha256": sha256(encoded).hexdigest(), "index_entries": entries,
        "index_tree": tree,
    }


def read_only_receipt_state(root):
    """Read receipt validation state without refreshing the public index."""
    state = _locked_git_state(root)
    staged = git_bytes(root, "diff", "--cached", "--name-only", "-z",
                       "--no-renames").stdout
    state["staged_paths"] = sorted(null_lines(staged))
    return state


def capture_finish_snapshot(external, digest, root=None, run=None, index_locked=False):
    """Capture content and object generations, rejecting changes during capture."""
    root = ROOT if root is None else Path(root)
    run = RUN if run is None else Path(run)
    external = Path(external)
    before = _public_objects(root, run, external)
    receipt = _receipt_identity(external, digest)
    run_entries = tree_entries(run)
    # Even an unlocked authoritative read must not refresh stat cache and replace
    # the public index object whose complete generation is being authenticated.
    git_state = _locked_git_state(root)
    after = _public_objects(root, run, external)
    if before != after:
        raise RuntimeError("controlled_finish_snapshot_changed_during_capture")
    if receipt != _receipt_identity(external, digest):
        raise RuntimeError("controlled_finish_receipt_changed_during_capture")
    return {
        "format": SNAPSHOT_FORMAT, "run_id": RUN_ID, "run_path": str(RUN_REL),
        "run_entries": run_entries, "run_identity": identity_digest(run_entries),
        "run_objects": before["run"], "git_state": git_state,
        "index_object": before["index"], "receipt_identity": receipt,
    }


def snapshot_digest(snapshot):
    """Identify both authenticated content and the exact snapshot objects."""
    return sha256(canonical_json(snapshot)).hexdigest()


def snapshot_binding(snapshot):
    """Return the durable public boundary with complete object generations."""
    git_state = snapshot["git_state"]
    return {
        "format": SNAPSHOT_FORMAT, "run_id": snapshot["run_id"],
        "run_path": snapshot["run_path"], "run_entries": snapshot["run_entries"],
        "run_identity": snapshot["run_identity"], "run_objects": snapshot["run_objects"],
        "index_object": snapshot["index_object"],
        "receipt_identity": snapshot["receipt_identity"],
        "head": git_state["head"], "index_sha256": git_state["index_sha256"],
        "index_entries": git_state["index_entries"], "index_tree": git_state["index_tree"],
    }


def require_same_snapshot(expected, actual, label="controlled_finish_snapshot_mismatch"):
    """Content equality alone is never sufficient for snapshot continuation."""
    if expected != actual or snapshot_digest(expected) != snapshot_digest(actual):
        raise RuntimeError(label)
    return actual
