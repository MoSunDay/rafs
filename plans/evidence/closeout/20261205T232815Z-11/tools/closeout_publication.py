#!/usr/bin/env python3
"""Durable no-replace run publication, journal recovery, and registry updates."""
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat

from closeout_runlib import (RUN_PATTERN, atomic_replace, canonical_json, closeout_lock,
    fsync_parents, identity_digest, read_regular, reconcile_history, rename_noreplace,
    repository_root, tree_entries, write_new)

REGISTRY_START = "<!-- closeout-run-registry:start -->"
REGISTRY_END = "<!-- closeout-run-registry:end -->"
TRANSACTION_NAME = ".closeout-new-run-transaction.json"
TRANSACTION_TEMP_NAME = TRANSACTION_NAME + ".tmp"
TRANSACTION_FORMAT = "closeout-new-run-publication-v1"


def registry_text(manifest):
    history = manifest["run_provenance"]
    links = "、".join(f"[`{item['run_id']}`](closeout/{item['run_id']}/report.md)"
                     for item in history) or "无"
    run_id = manifest["run_id"]
    return (f"{REGISTRY_START}\n"
        f"- **历史/非当前运行：** {links}。历史身份仅用于不可变对账，不继承任何 PASS。\n"
        f"- **新 run 初始化登记：** [`{run_id}`](closeout/{run_id}/report.md)。"
        "状态仅为 `initialized/not_run`，`run_valid=false`、`current_evidence_valid=false`；"
        "须由后续受控 finish、最终 exact staging 及独立 staged receipt 认证，目录创建本身不是证据。\n"
        "- **边界：** 不声称任何既有历史 run 已修复，不推进任务、Gate、GA 或发布。\n"
        f"{REGISTRY_END}")


def registry_bytes(root, manifest):
    original = read_regular(Path(root) / "plans/evidence/README.md")
    text = original.decode("utf-8")
    if text.count(REGISTRY_START) != 1 or text.count(REGISTRY_END) != 1:
        raise RuntimeError("evidence_readme_registry_layout_mismatch")
    start = text.index(REGISTRY_START)
    end = text.index(REGISTRY_END, start) + len(REGISTRY_END)
    return original, (text[:start] + registry_text(manifest) + text[end:]).encode("utf-8")


def update_readme_registry(root, manifest, expected_original=None, expected_updated=None):
    path = Path(root) / "plans/evidence/README.md"
    original, updated = registry_bytes(root, manifest)
    if expected_original is not None and sha256(original).hexdigest() != expected_original:
        raise RuntimeError("evidence_readme_changed_during_new_run")
    if expected_updated is not None and sha256(updated).hexdigest() != expected_updated:
        raise RuntimeError("evidence_readme_recovery_digest_mismatch")
    atomic_replace(path, updated, stat.S_IMODE(path.lstat().st_mode))


def transaction_path(root):
    return Path(root) / "plans/evidence/closeout" / TRANSACTION_NAME


def begin_transaction(root, transaction):
    """Expose only a complete journal; a crash can leave a cleanable temp file."""
    path = transaction_path(root)
    temporary = path.with_name(TRANSACTION_TEMP_NAME)
    if os.path.lexists(path) or os.path.lexists(temporary):
        raise RuntimeError("new_run_transaction_already_exists")
    write_new(temporary, canonical_json(transaction))
    rename_noreplace(temporary, path)
    fsync_parents(path.parent)


def clean_unpublished_leftovers(root):
    """Clean reserved pre-journal crashes while excluding every published run."""
    root = Path(root)
    closeout = root / "plans/evidence/closeout"
    cleaned = False
    journal_temp = transaction_path(root).with_name(TRANSACTION_TEMP_NAME)
    if os.path.lexists(journal_temp):
        if not stat.S_ISREG(journal_temp.lstat().st_mode):
            raise RuntimeError("new_run_journal_temp_not_regular")
        journal_temp.unlink()
        cleaned = True
    with os.scandir(closeout) as children:
        names = [child.name for child in children if child.name.startswith(".closeout-new-run-")]
    for name in names:
        path = closeout / name
        if not stat.S_ISDIR(path.lstat().st_mode):
            raise RuntimeError(f"new_run_orphan_not_directory={name}")
        shutil.rmtree(path)
        cleaned = True
    if cleaned:
        fsync_parents(closeout)
    return cleaned


def clear_transaction(root):
    path = transaction_path(root)
    path.unlink()
    fsync_parents(path.parent)


def recover_publication(root):
    """Complete or abort the only durable publication state, without guessing."""
    root = Path(root)
    closeout = root / "plans/evidence/closeout"
    path = transaction_path(root)
    if not os.path.lexists(path):
        return "cleaned" if clean_unpublished_leftovers(root) else "none"
    transaction = json.loads(read_regular(path).decode("utf-8"))
    if transaction.get("format") != TRANSACTION_FORMAT \
            or not RUN_PATTERN.fullmatch(str(transaction.get("run_id", ""))):
        raise ValueError("new_run_transaction_format_mismatch")
    for field in ("manifest_sha256", "run_identity_sha256",
                  "readme_before_sha256", "readme_after_sha256"):
        if not re.fullmatch(r"[0-9a-f]{64}", str(transaction.get(field, ""))):
            raise ValueError(f"new_run_transaction_digest_invalid={field}")
    run_id = transaction["run_id"]
    temporary_name = transaction.get("temporary_name")
    if not isinstance(temporary_name, str) \
            or not temporary_name.startswith(".closeout-new-run-") \
            or Path(temporary_name).name != temporary_name:
        raise ValueError("new_run_transaction_temporary_name_invalid")
    destination = closeout / run_id
    readme = read_regular(root / "plans/evidence/README.md")
    readme_digest = sha256(readme).hexdigest()
    if readme_digest not in (transaction["readme_before_sha256"],
                             transaction["readme_after_sha256"]):
        raise RuntimeError("new_run_recovery_unexpected_readme_state")
    if os.path.lexists(destination):
        recover_published(root, transaction, readme_digest, destination)
        return "completed"
    if readme_digest != transaction["readme_before_sha256"]:
        raise RuntimeError("new_run_recovery_registry_without_run")
    temporary = closeout / temporary_name
    if os.path.lexists(temporary):
        if not stat.S_ISDIR(temporary.lstat().st_mode) \
                or identity_digest(tree_entries(temporary)) != transaction["run_identity_sha256"]:
            raise RuntimeError("new_run_recovery_temporary_identity_mismatch")
        shutil.rmtree(temporary)
        fsync_parents(closeout)
    clear_transaction(root)
    return "aborted"


def recover_published(root, transaction, readme_digest, destination):
    run_id = transaction["run_id"]
    if not stat.S_ISDIR(destination.lstat().st_mode):
        raise RuntimeError("new_run_recovery_destination_not_directory")
    encoded = read_regular(destination / "manifest.json")
    if sha256(encoded).hexdigest() != transaction["manifest_sha256"]:
        raise RuntimeError("new_run_recovery_manifest_mismatch")
    document = json.loads(encoded.decode("utf-8"))
    if document.get("run_id") != run_id:
        raise RuntimeError("new_run_recovery_run_id_mismatch")
    history_errors = reconcile_history(document["history_baseline"], destination.parent)
    if history_errors:
        raise RuntimeError("new_run_recovery_history_changed=" + ";".join(history_errors))
    if identity_digest(tree_entries(destination)) != transaction["run_identity_sha256"]:
        raise RuntimeError("new_run_recovery_run_identity_mismatch")
    if readme_digest == transaction["readme_before_sha256"]:
        update_readme_registry(root, document, transaction["readme_before_sha256"],
                               transaction["readme_after_sha256"])
    clear_transaction(root)


def command_reconcile_publication(root=None):
    root = Path(root).resolve() if root is not None else repository_root()
    closeout = root / "plans/evidence/closeout"
    if not closeout.is_dir() or closeout.is_symlink():
        raise RuntimeError("closeout_parent_not_real_directory")
    with closeout_lock(closeout):
        result = recover_publication(root)
    print(f"new_run_publication_reconciliation={result}")
    return 0
