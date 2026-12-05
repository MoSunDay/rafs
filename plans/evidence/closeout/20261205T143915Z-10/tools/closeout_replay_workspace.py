#!/usr/bin/env python3
"""Materialize and reauthenticate exact replay workspaces."""
from hashlib import sha256
import os
from pathlib import Path
import shutil
import stat
import tempfile

from closeout_replay_bundle import load_bundle, snapshot_bundle
from closeout_replay_git import (git_text, restore_base, verify_restored_base)
from closeout_replay_layout import (MATERIALIZED_FORMAT, MARKER, final_entries,
                                    reject_path_overlap, replay_path, raise_scan_error)
from closeout_runlib import canonical_json, publish_directory, read_regular, write_new


def materialization_receipt(manifest, digest):
    return {"format": MATERIALIZED_FORMAT, "base_commit": manifest["base_commit"],
            "base_tree": manifest["base_tree"], "bundle_sha256": digest,
            "inputs": [{"path": entry["path"], "sha256": entry["sha256"],
                        "source": group, "mode": entry["mode"]}
                       for group, entry in final_entries(manifest)],
            "overlays": manifest["overlay_files"],
            "deletions": manifest["overlay_deletions"],
            "workspace_directories": manifest["workspace_directories"],
            "directory_set_verified": True, "git_required_for_replay": True,
            "base_commit_verified": True, "base_tree_verified": True,
            "materialization": "git-bundle-base-checkout-with-authenticated-overlay"}


def apply_overlays(root, bundle, manifest):
    remove_deleted_base_files(root, manifest)
    for directory in manifest["overlay_directories"]:
        path = root / directory
        if os.path.lexists(path) and not stat.S_ISDIR(path.lstat().st_mode):
            raise RuntimeError(f"replay_overlay_directory_target_not_directory={directory}")
        path.mkdir(parents=True, exist_ok=True)
    for entry in manifest["overlay_files"]:
        path = root / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        if os.path.lexists(path):
            if not stat.S_ISREG(path.lstat().st_mode):
                raise RuntimeError(f"replay_overlay_target_not_regular={entry['path']}")
            path.unlink()
        data = read_regular(Path(bundle) / "overlay" / entry["path"])
        if sha256(data).hexdigest() != entry["sha256"] or len(data) != entry["size"]:
            raise RuntimeError(f"replay_overlay_changed={entry['path']}")
        write_new(path, data, entry["mode"])


def remove_deleted_base_files(root, manifest):
    for relative in sorted(manifest["overlay_deletions"], reverse=True):
        path = root / relative
        if not os.path.lexists(path) or not stat.S_ISREG(path.lstat().st_mode):
            raise RuntimeError(f"replay_deleted_base_file_mismatch={relative}")
        path.unlink()
    obsolete = set(manifest["base_directories"]) - set(manifest["workspace_directories"])
    ordered = sorted(obsolete, key=lambda path: (path.count("/"), path), reverse=True)
    for relative in ordered:
        path = root / relative
        if not os.path.lexists(path):
            continue
        if not stat.S_ISDIR(path.lstat().st_mode):
            raise RuntimeError(f"replay_obsolete_directory_not_directory={relative}")
        try:
            path.rmdir()
        except OSError as error:
            raise RuntimeError(f"replay_obsolete_directory_not_empty={relative}") from error


def scan_materialized(root):
    files, directories = {}, set()
    for current, names, filenames in os.walk(root, topdown=True, followlinks=False,
                                              onerror=raise_scan_error):
        current_path = Path(current)
        if current_path == root:
            names[:] = [name for name in names if name != ".git"]
        for name in names:
            path = current_path / name
            if not stat.S_ISDIR(path.lstat().st_mode):
                raise RuntimeError("materialized_replay_directory_link_forbidden")
            relative = replay_path(path.relative_to(root).as_posix())
            directories.add(relative)
        for name in filenames:
            path = current_path / name
            relative = path.relative_to(root).as_posix()
            if relative == MARKER:
                if not stat.S_ISREG(path.lstat().st_mode):
                    raise RuntimeError("materialized_replay_marker_not_regular")
                continue
            relative = replay_path(relative)
            if not stat.S_ISREG(path.lstat().st_mode):
                raise RuntimeError(f"materialized_replay_not_regular={relative}")
            data = read_regular(path)
            files[relative] = {"sha256": sha256(data).hexdigest(), "size": len(data),
                               "mode": stat.S_IMODE(path.lstat().st_mode)}
    return files, directories


def verify_materialized_files(root, manifest):
    expected = {entry["path"]: entry for _group, entry in final_entries(manifest)}
    actual, actual_directories = scan_materialized(Path(root))
    expected_directories = set(manifest["workspace_directories"])
    if actual_directories != expected_directories:
        missing = sorted(expected_directories - actual_directories)
        extra = sorted(actual_directories - expected_directories)
        raise RuntimeError("materialized_replay_exact_directory_set_mismatch="
                           f"missing:{','.join(missing) or 'none'};"
                           f"extra:{','.join(extra) or 'none'}")
    if set(actual) != set(expected):
        raise RuntimeError("materialized_replay_exact_file_set_mismatch")
    for path, entry in expected.items():
        wanted = {key: entry[key] for key in ("sha256", "size", "mode")}
        if actual[path] != wanted:
            raise RuntimeError(f"materialized_replay_input_mismatch={path}")


def revalidate_bundle_sources(bundle, expected_digest, manifest, digest, initial):
    current_manifest, current_digest = load_bundle(bundle, expected_digest)
    if current_digest != digest or current_manifest != manifest \
            or snapshot_bundle(bundle) != initial:
        raise RuntimeError("replay_bundle_inputs_changed")


def _authenticate_materialized(root, bundle, expected_digest, initial_source,
                               requested_base=None):
    root = Path(root)
    reject_path_overlap(bundle, root, "replay_bundle_workspace")
    manifest, digest = load_bundle(bundle, expected_digest)
    if requested_base is not None and requested_base != manifest["base_commit"]:
        raise ValueError("declared_base_mismatch")
    receipt = materialization_receipt(manifest, digest)
    if read_regular(root / MARKER) != canonical_json(receipt):
        raise RuntimeError("materialized_replay_marker_authentication_failed")
    verify_restored_base(root, bundle, manifest)
    if git_text(root, "diff", "--cached", "--name-only", "--no-renames", "--"):
        raise RuntimeError("materialized_replay_staged_changes_forbidden")
    verify_materialized_files(root, manifest)
    revalidate_bundle_sources(bundle, expected_digest, manifest, digest, initial_source)
    return manifest, receipt


def authenticate_materialized(root, bundle, expected_digest, requested_base=None):
    """Reauthenticate marker, Git BASE/tree/files, modes, and exact workspace paths."""
    root = Path(root)
    reject_path_overlap(bundle, root, "replay_bundle_workspace")
    initial_source = snapshot_bundle(bundle)
    return _authenticate_materialized(root, bundle, expected_digest, initial_source,
                                      requested_base)


def _verify_published_generation(workspace, pinned):
    """The public path must still name the exact directory pinned before rename."""
    current = workspace.lstat()
    original = os.fstat(pinned)
    if not stat.S_ISDIR(current.st_mode) \
            or (current.st_dev, current.st_ino) != (original.st_dev, original.st_ino):
        raise RuntimeError("replay_published_workspace_generation_mismatch")


def _publish_and_authenticate(temporary, workspace, bundle, expected_digest,
                              manifest, receipt, initial_source):
    """Close the synchronous publisher gap without claiming post-return immutability."""
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    pinned = os.open(temporary, flags)
    try:
        publish_directory(temporary, workspace)
        if os.path.lexists(temporary):
            raise RuntimeError("replay_publication_temporary_not_consumed")
        _verify_published_generation(workspace, pinned)
        published = _authenticate_materialized(workspace, bundle, expected_digest,
                                               initial_source, manifest["base_commit"])
        if published != (manifest, receipt):
            raise RuntimeError("replay_published_workspace_authentication_mismatch")
        _verify_published_generation(workspace, pinned)
    finally:
        os.close(pinned)


def materialize_bundle(bundle, workspace, expected_digest):
    """Restore and authenticate the published Git BASE and authenticated overlays.

    The directory pin and post-rename authentication cover synchronous mutations by
    a wrapped publisher. A returned workspace is not immutable: later consumers must
    reauthenticate it if unrelated same-UID writers or post-return changes matter.
    """
    reject_path_overlap(bundle, workspace, "replay_output_workspace")
    workspace = Path(workspace)
    if os.path.lexists(workspace):
        raise RuntimeError("replay_workspace_already_exists")
    initial_source = snapshot_bundle(bundle)
    manifest, bundle_digest = load_bundle(bundle, expected_digest)
    temporary = Path(tempfile.mkdtemp(prefix=".closeout-replay-workspace-", dir=workspace.parent))
    try:
        restore_base(temporary, bundle, manifest)
        apply_overlays(temporary, bundle, manifest)
        receipt = materialization_receipt(manifest, bundle_digest)
        write_new(temporary / MARKER, canonical_json(receipt))
        verify_materialized_files(temporary, manifest)
        revalidate_bundle_sources(bundle, expected_digest, manifest, bundle_digest,
                                  initial_source)
        _publish_and_authenticate(temporary, workspace, bundle, expected_digest,
                                  manifest, receipt, initial_source)
    except Exception:
        if os.path.lexists(temporary):
            shutil.rmtree(temporary)
        raise
    return receipt
