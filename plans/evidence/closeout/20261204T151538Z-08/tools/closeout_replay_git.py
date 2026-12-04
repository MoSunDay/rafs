#!/usr/bin/env python3
"""Git object, BASE checkout, and tree authentication for replay."""
from hashlib import sha1, sha256
import os
from pathlib import Path
import re
import shutil
import stat

from closeout_replay_layout import (GIT_BUNDLE_PATH, GIT_BUNDLE_REF,
                                    parent_directories, replay_path)
from closeout_runlib import git_command, git_environment, read_regular


def git_bytes(root, *arguments):
    import subprocess
    result = subprocess.run(git_command(*arguments), cwd=root, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, check=False, env=git_environment())
    if result.returncode:
        raise RuntimeError("git_failed=" + " ".join(arguments) + ":" +
                           result.stderr.decode("utf-8", "replace").strip())
    return result.stdout


def git_text(root, *arguments):
    return git_bytes(root, *arguments).decode("utf-8").rstrip("\n")


def base_tree(root, base):
    if not re.fullmatch(r"[0-9a-f]{40}", str(base)):
        raise ValueError("base_must_be_full_lowercase_git_commit")
    commit = git_text(root, "rev-parse", "--verify", base + "^{commit}")
    if commit != base:
        raise ValueError("base_commit_identity_mismatch")
    tree = git_text(root, "rev-parse", base + "^{tree}")
    records = []
    raw = git_bytes(root, "ls-tree", "-rz", "--full-tree", base)
    for item in raw.split(b"\0"):
        if not item:
            continue
        metadata, name = item.split(b"\t", 1)
        mode, kind, blob = metadata.decode("ascii").split(" ")
        path = replay_path(name.decode("utf-8"))
        if kind != "blob" or mode not in ("100644", "100755"):
            raise RuntimeError(f"unsupported_base_tree_entry={mode}:{kind}:{path}")
        records.append({"path": path, "blob": blob,
                        "mode": 0o755 if mode == "100755" else 0o644})
    return tree, records


def create_git_bundle(root, base, temporary):
    """Export BASE through a temporary ref without mutating the source repository."""
    objects = temporary / ".base-object-repository"
    git_bytes(temporary, "init", "--bare", "-q", str(objects))
    git_bytes(objects, "fetch", "--no-tags", str(Path(root).resolve()),
              base + ":" + GIT_BUNDLE_REF)
    stored = temporary / GIT_BUNDLE_PATH
    git_bytes(objects, "bundle", "create", str(stored), GIT_BUNDLE_REF)
    heads = git_text(objects, "bundle", "list-heads", str(stored)).splitlines()
    if heads != [base + " " + GIT_BUNDLE_REF]:
        raise RuntimeError("replay_git_bundle_base_ref_mismatch")
    git_bytes(objects, "bundle", "verify", str(stored))
    shutil.rmtree(objects)
    data = read_regular(stored)
    return {"path": GIT_BUNDLE_PATH, "ref": GIT_BUNDLE_REF,
            "sha256": sha256(data).hexdigest(), "size": len(data)}


def verify_git_bundle(root, bundle, manifest):
    declaration = manifest["git_bundle"]
    stored = str((Path(bundle) / declaration["path"]).resolve())
    heads = git_text(root, "bundle", "list-heads", stored).splitlines()
    if heads != [manifest["base_commit"] + " " + declaration["ref"]]:
        raise RuntimeError("replay_git_bundle_base_identity_mismatch")
    git_bytes(root, "bundle", "verify", stored)


def verify_commit_files(root, manifest):
    tree, records = base_tree(root, manifest["base_commit"])
    if tree != manifest["base_tree"]:
        raise RuntimeError("replay_base_tree_mismatch")
    actual = []
    for record in records:
        data = git_bytes(root, "cat-file", "blob", record["blob"])
        identity = sha1(f"blob {len(data)}\0".encode("ascii") + data).hexdigest()
        if identity != record["blob"]:
            raise RuntimeError(f"replay_base_blob_mismatch={record['path']}")
        actual.append({"path": record["path"], "mode": record["mode"],
                       "sha256": sha256(data).hexdigest(), "size": len(data)})
    if actual != manifest["base_files"]:
        raise RuntimeError("replay_base_files_tree_relationship_mismatch")
    if sorted(parent_directories(record["path"] for record in records)) != \
            manifest["base_directories"]:
        raise RuntimeError("replay_base_directories_tree_relationship_mismatch")
    return tree


def verify_repository_root(root):
    root = Path(root)
    if not stat.S_ISDIR((root / ".git").lstat().st_mode):
        raise RuntimeError("materialized_replay_git_directory_required")
    top = Path(git_text(root, "rev-parse", "--show-toplevel")).resolve()
    git_dir = Path(git_text(root, "rev-parse", "--absolute-git-dir")).resolve()
    if top != root.resolve() or git_dir != (root / ".git").resolve():
        raise RuntimeError("materialized_replay_git_root_mismatch")


def verify_restored_base(root, bundle, manifest):
    verify_repository_root(root)
    verify_git_bundle(root, bundle, manifest)
    if git_text(root, "rev-parse", "HEAD") != manifest["base_commit"]:
        raise RuntimeError("materialized_replay_head_base_mismatch")
    return verify_commit_files(root, manifest)


def restore_base(root, bundle, manifest):
    base = manifest["base_commit"]
    git_bytes(root, "init", "-q")
    git_bytes(root, "config", "core.fileMode", "true")
    git_bytes(root, "config", "core.autocrlf", "false")
    verify_git_bundle(root, bundle, manifest)
    reference = manifest["git_bundle"]["ref"]
    stored = str((Path(bundle) / GIT_BUNDLE_PATH).resolve())
    git_bytes(root, "fetch", "--no-tags", stored, reference + ":refs/closeout/base")
    verify_commit_files(root, manifest)
    git_bytes(root, "checkout", "--detach", "--force", base)
    tree = verify_restored_base(root, bundle, manifest)
    for entry in manifest["base_files"]:
        path = root / entry["path"]
        data = read_regular(path)
        if sha256(data).hexdigest() != entry["sha256"] or len(data) != entry["size"]:
            raise RuntimeError(f"replay_base_checkout_mismatch={entry['path']}")
        os.chmod(path, entry["mode"], follow_symlinks=False)
    return tree
