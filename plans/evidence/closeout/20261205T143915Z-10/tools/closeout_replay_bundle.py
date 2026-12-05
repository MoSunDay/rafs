#!/usr/bin/env python3
"""Create and authenticate self-contained replay bundle directories."""
from hashlib import sha1, sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile

from closeout_replay_git import base_tree, create_git_bundle
from closeout_replay_layout import (DIRECTORY_FORMAT, GIT_BUNDLE_PATH,
    GIT_BUNDLE_REF, REPLAY_FORMAT, expand_input_tree, manifest_directories,
    plan_deletions, reject_path_overlap, replay_path, raise_scan_error,
    snapshot_inputs, snapshot_tree, workspace_directories)
from closeout_runlib import canonical_json, publish_directory, read_regular, write_new

TRUST_BOUNDARY = "Require the external bundle digest; marker self-claims are never trusted."
MANIFEST_FIELDS = {"format", "directory_format", "base_commit", "base_tree",
                   "base_files", "overlay_files", "overlay_deletions",
                   "base_directories", "overlay_directories", "workspace_directories",
                   "git_bundle", "trust_boundary"}
BASE_ENTRY_FIELDS = {"path", "sha256", "size", "mode"}
OVERLAY_ENTRY_FIELDS = BASE_ENTRY_FIELDS | {"origin"}
GIT_BUNDLE_FIELDS = {"path", "ref", "sha256", "size"}


def capture_bundle(root, base, output, inputs):
    """Capture BASE objects, deletions, exact directories, and worktree overlays."""
    root, output = Path(root).resolve(), Path(output)
    reject_path_overlap(root, output, "capture_output_workspace")
    tree, base_records = base_tree(root, base)
    base_paths = [record["path"] for record in base_records]
    overlay, overlay_directories = expand_input_tree(root, inputs, base_paths)
    initial_source = snapshot_inputs(root, overlay, overlay_directories, inputs)
    deletions = plan_deletions(inputs, base_paths, overlay, overlay_directories,
                               initial_source["selected"])
    if not overlay and not overlay_directories and not deletions:
        raise ValueError("replay_requires_explicit_nonempty_inputs")
    temporary = Path(tempfile.mkdtemp(prefix=".closeout-replay-pack-", dir=output.parent))
    try:
        (temporary / "base").mkdir()
        (temporary / "overlay").mkdir()
        base_entries = capture_base_entries(root, base_records, temporary)
        base_directories = set()
        for entry in base_entries:
            base_directories |= _parents(entry["path"])
        base_by_path = {entry["path"]: entry for entry in base_entries}
        overlay_entries = []
        for path, source in sorted(overlay.items()):
            data = read_regular(source)
            digest = sha256(data).hexdigest()
            original = base_by_path.get(path)
            origin = "untracked" if original is None else (
                "base-identical" if original["sha256"] == digest else "worktree-overlay")
            mode = stat.S_IMODE(source.lstat().st_mode)
            if mode not in (0o644, 0o755):
                raise ValueError(f"unsupported_replay_source_mode={path}:{mode:o}")
            observed = initial_source["files"][path]
            if observed["sha256"] != digest or observed["size"] != len(data) \
                    or stat.S_IMODE(observed["identity"]["mode"]) != mode:
                raise RuntimeError(f"replay_source_changed_during_capture={path}")
            stored = temporary / "overlay" / path
            stored.parent.mkdir(parents=True, exist_ok=True)
            write_new(stored, data, mode)
            overlay_entries.append({"path": path, "sha256": digest, "size": len(data),
                                    "mode": mode, "origin": origin})
        for path in sorted(overlay_directories):
            (temporary / "overlay" / path).mkdir(parents=True, exist_ok=True)
        git_bundle = create_git_bundle(root, base, temporary)
        manifest = {
            "format": REPLAY_FORMAT, "directory_format": DIRECTORY_FORMAT,
            "base_commit": base, "base_tree": tree,
            "base_files": base_entries, "overlay_files": overlay_entries,
            "overlay_deletions": deletions,
            "base_directories": sorted(base_directories),
            "overlay_directories": sorted(overlay_directories),
            "workspace_directories": [], "git_bundle": git_bundle,
            "trust_boundary": TRUST_BOUNDARY}
        manifest["workspace_directories"] = sorted(workspace_directories(manifest))
        encoded = canonical_json(manifest)
        write_new(temporary / "replay.json", encoded)
        revalidate_capture_sources(root, inputs, base_paths, initial_source, deletions)
        publish_directory(temporary, output)
    except Exception:
        if os.path.lexists(temporary):
            shutil.rmtree(temporary)
        raise
    return {"manifest": manifest, "bundle_sha256": sha256(encoded).hexdigest()}


def capture_base_entries(root, records, temporary):
    entries = []
    for record in records:
        path = record["path"]
        data = git_bytes_for_capture(root, record["blob"])
        identity = sha1(f"blob {len(data)}\0".encode("ascii") + data).hexdigest()
        if identity != record["blob"]:
            raise RuntimeError(f"base_blob_identity_mismatch={path}")
        stored = temporary / "base" / path
        stored.parent.mkdir(parents=True, exist_ok=True)
        write_new(stored, data, record["mode"])
        entry = {key: value for key, value in record.items() if key != "blob"}
        entry.update(sha256=sha256(data).hexdigest(), size=len(data))
        entries.append(entry)
    return entries


def revalidate_capture_sources(root, inputs, base_paths, initial, deletions):
    files, directories = expand_input_tree(root, inputs, base_paths)
    current = snapshot_inputs(root, files, directories, inputs)
    current_deletions = plan_deletions(inputs, base_paths, files, directories,
                                       current["selected"])
    if current != initial or current_deletions != deletions:
        raise RuntimeError("replay_source_inputs_changed")


def git_bytes_for_capture(root, blob):
    from closeout_replay_git import git_bytes
    return git_bytes(root, "cat-file", "blob", blob)


def _parents(path):
    from closeout_replay_layout import parent_directories
    return parent_directories([path])


def validate_entry(entry, group):
    if group not in ("base_files", "overlay_files") or not isinstance(entry, dict):
        raise ValueError("invalid_replay_entry")
    fields = BASE_ENTRY_FIELDS if group == "base_files" else OVERLAY_ENTRY_FIELDS
    if set(entry) - fields:
        raise ValueError(f"unknown_replay_entry_fields={group}")
    if set(entry) != fields:
        raise ValueError(f"incomplete_replay_entry_schema={group}")
    path = replay_path(entry["path"])
    if not re.fullmatch(r"[0-9a-f]{64}", str(entry["sha256"])):
        raise ValueError("invalid_replay_entry_digest")
    if type(entry["size"]) is not int or entry["size"] < 0 \
            or type(entry["mode"]) is not int or entry["mode"] not in (0o644, 0o755):
        raise ValueError("invalid_replay_entry_identity")
    if group == "overlay_files" and entry["origin"] not in (
            "untracked", "base-identical", "worktree-overlay"):
        raise ValueError("invalid_replay_overlay_origin")
    return path


def bundle_directories(base, overlay):
    result = {"base", "overlay"}
    result |= {"base/" + path for path in base}
    result |= {"overlay/" + path for path in overlay}
    return result


def scan_bundle(bundle):
    files, directories = set(), set()
    for current, names, filenames in os.walk(bundle, followlinks=False,
                                              onerror=raise_scan_error):
        current_path = Path(current)
        for name in names:
            path = current_path / name
            if not stat.S_ISDIR(path.lstat().st_mode):
                raise RuntimeError("replay_bundle_directory_link_forbidden")
            directories.add(path.relative_to(bundle).as_posix())
        for name in filenames:
            path = current_path / name
            if not stat.S_ISREG(path.lstat().st_mode):
                raise RuntimeError("replay_bundle_special_file_forbidden")
            files.add(path.relative_to(bundle).as_posix())
    return files, directories


def snapshot_bundle(bundle):
    files, directories = scan_bundle(bundle)
    return snapshot_tree(Path(bundle), files, directories)


def reject_duplicate_fields(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate_replay_json_field")
        result[key] = value
    return result


def validate_manifest_schema(manifest):
    if not isinstance(manifest, dict) or manifest.get("format") != REPLAY_FORMAT:
        raise ValueError("replay_bundle_format_mismatch")
    if set(manifest) - MANIFEST_FIELDS:
        raise ValueError("unknown_replay_manifest_fields")
    if set(manifest) != MANIFEST_FIELDS:
        raise ValueError("incomplete_replay_manifest_schema")
    if manifest["trust_boundary"] != TRUST_BOUNDARY:
        raise ValueError("replay_trust_boundary_mismatch")


def validate_git_declaration(declaration):
    if not isinstance(declaration, dict):
        raise ValueError("replay_git_bundle_declaration_required")
    if set(declaration) - GIT_BUNDLE_FIELDS:
        raise ValueError("unknown_replay_git_bundle_fields")
    if set(declaration) != GIT_BUNDLE_FIELDS:
        raise ValueError("incomplete_replay_git_bundle_schema")
    if declaration["path"] != GIT_BUNDLE_PATH or declaration["ref"] != GIT_BUNDLE_REF:
        raise ValueError("replay_git_bundle_declaration_required")
    if not re.fullmatch(r"[0-9a-f]{64}", str(declaration["sha256"])) \
            or type(declaration["size"]) is not int or declaration["size"] < 0:
        raise ValueError("invalid_replay_git_bundle_identity")


def load_bundle(bundle, expected_digest):
    if not re.fullmatch(r"[0-9a-f]{64}", str(expected_digest)):
        raise ValueError("expected_bundle_sha256_required")
    bundle = Path(bundle)
    initial_source = snapshot_bundle(bundle)
    encoded = read_regular(bundle / "replay.json")
    actual_digest = sha256(encoded).hexdigest()
    if actual_digest != expected_digest:
        raise RuntimeError(f"replay_bundle_digest_mismatch={actual_digest}")
    manifest = json.loads(encoded.decode("utf-8"), object_pairs_hook=reject_duplicate_fields)
    validate_manifest_schema(manifest)
    if not re.fullmatch(r"[0-9a-f]{40}", str(manifest["base_commit"])) \
            or not re.fullmatch(r"[0-9a-f]{40}", str(manifest["base_tree"])):
        raise ValueError("replay_base_identity_invalid")
    expected_files = {"replay.json", GIT_BUNDLE_PATH}
    seen = set()
    for group in ("base_files", "overlay_files"):
        entries = manifest[group]
        if not isinstance(entries, list):
            raise ValueError(f"invalid_replay_entries={group}")
        for entry in entries:
            path = validate_entry(entry, group)
            if (group, path) in seen:
                raise ValueError(f"duplicate_replay_path={group}:{path}")
            seen.add((group, path))
            stored = bundle / group[:-6] / path
            data = read_regular(stored)
            if sha256(data).hexdigest() != entry["sha256"] or len(data) != entry["size"]:
                raise RuntimeError(f"replay_input_digest_mismatch={group}:{path}")
            expected_files.add(stored.relative_to(bundle).as_posix())
    base, overlay, _workspace = manifest_directories(manifest)
    declaration = manifest["git_bundle"]
    validate_git_declaration(declaration)
    packed = read_regular(bundle / GIT_BUNDLE_PATH)
    if declaration["sha256"] != sha256(packed).hexdigest() \
            or declaration["size"] != len(packed):
        raise RuntimeError("replay_git_bundle_digest_mismatch")
    final_source = snapshot_bundle(bundle)
    if final_source != initial_source:
        raise RuntimeError("replay_bundle_inputs_changed")
    actual_files = set(final_source["files"])
    actual_directories = set(final_source["directories"]) - {"."}
    if actual_files != expected_files:
        raise RuntimeError("replay_bundle_exact_file_set_mismatch")
    if actual_directories != bundle_directories(base, overlay):
        raise RuntimeError("replay_bundle_exact_directory_set_mismatch")
    return manifest, actual_digest
