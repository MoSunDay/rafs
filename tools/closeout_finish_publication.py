#!/usr/bin/env python3
"""Durable, recoverable index-first publication of an authenticated finish snapshot.

The two public locations are exchanged separately.  A crash can therefore expose
the final index with the old, non-PASS public RUN; that mixed state is retained
for finish-staged recovery and is never authoritative current evidence.
"""
from hashlib import sha256
import os
from pathlib import Path
import shutil
import stat

from closeout_config import ROOT, RUN, RUN_ID, RUN_REL, read_regular
from closeout_finish_prepare import (FINAL_PATHS, WRITE_ORDER, blob_oid,
                                     tree_for_entries, worktree_states)
from closeout_receipt import encode_index_entries, git_bytes, parse_index_entries
from closeout_runlib import (atomic_replace, fsync_tree, identity_digest,
                             public_environment, tree_entries)
from closeout_transaction import (append_journal, durable_create, encoded,
                                  fsync_directory, read_file, rename_exchange,
                                  transaction_area)
from _closeout_finish_pin import (load_finish_pin, pin_published_snapshot,
                                  receipt_generation, require_pinned_generation)
from _closeout_finish_snapshot import capture_finish_snapshot, require_same_snapshot

def index_entries_at(path, with_tree=True):
    environment = public_environment()
    environment["GIT_INDEX_FILE"] = str(path)
    data = git_bytes(ROOT, "ls-files", "--stage", "-z", env=environment).stdout
    entries = parse_index_entries(data)
    tree = git_bytes(ROOT, "write-tree", env=environment).stdout.decode("ascii").strip() \
        if with_tree else None
    return entries, tree


def index_matches(path, entries):
    try:
        actual, tree = index_entries_at(path)
        return actual == entries and tree == tree_for_entries(entries)
    except (OSError, RuntimeError, ValueError, UnicodeError):
        return False


def retain_private(path, label):
    """Move malformed/partial private bytes aside instead of deleting evidence."""
    retained = path.with_name(f"{label}-{os.getpid()}-{os.urandom(8).hex()}")
    os.replace(path, retained)
    fsync_directory(retained.parent)
    return retained


def prepare_final_index(directory, outputs, entries):
    """Write final blobs and construct the complete final index without publishing it."""
    for name in FINAL_PATHS:
        path = str(RUN_REL / name)
        expected = blob_oid(outputs[name], path)
        actual = git_bytes(ROOT, "hash-object", "-w", f"--path={path}", "--stdin",
                           input_data=outputs[name]).stdout.decode("ascii").strip()
        if actual != expected:
            raise RuntimeError(f"controlled_finish_blob_identity_mismatch={name}")
    stable = directory / "index.final"
    if os.path.lexists(stable):
        if index_matches(stable, entries):
            return stable
        retain_private(stable, "retained-index")
    build = directory / f"index-build-{os.getpid()}-{os.urandom(8).hex()}"
    environment = public_environment()
    environment["GIT_INDEX_FILE"] = str(build)
    git_bytes(ROOT, "read-tree", "--empty", env=environment)
    git_bytes(ROOT, "update-index", "-z", "--index-info",
              input_data=encode_index_entries(entries), env=environment)
    tree = git_bytes(ROOT, "write-tree", env=environment).stdout.decode("ascii").strip()
    if tree != tree_for_entries(entries) or not index_matches(build, entries):
        raise RuntimeError("controlled_finish_private_index_tree_mismatch")
    descriptor = os.open(build, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)
    os.rename(build, stable)
    fsync_directory(stable.parent)
    return stable


def finish_transaction_directory(external, digest):
    identity = sha256(f"{RUN_ID}\0{external}\0{digest}".encode("utf-8")).hexdigest()
    return transaction_area(ROOT, "finish") / identity


def ensure_finish_request(directory, external, digest, before, after, before_index, final_index,
                          receipt_pin=None):
    request = {
        "format": "closeout-atomic-finish-v1", "run": str(RUN_REL),
        "receipt": str(external), "receipt_sha256": digest,
        "run_before_identity": identity_digest(before),
        "run_after_identity": identity_digest(after),
        "index_before_sha256": sha256(encode_index_entries(before_index)).hexdigest(),
        "index_after_sha256": sha256(encode_index_entries(final_index)).hexdigest(),
    }
    if receipt_pin is not None:
        request["receipt_generation_sha256"] = receipt_pin["generation_sha256"]
        request["receipt_identity"] = receipt_pin["generation"]["receipt_identity"]
    data = encoded(request)
    if not os.path.lexists(directory):
        os.mkdir(directory, 0o700)
        fsync_directory(directory.parent)
    target = directory / "request.json"
    if os.path.lexists(target) and read_file(target) != data:
        retain_private(target, "retained-request")
    if not os.path.lexists(target):
        durable_create(target, data)
    journal = directory / "journal.jsonl"
    append_journal(journal, "request", "authenticated",
                   run_after_identity=request["run_after_identity"],
                   index_after_sha256=request["index_after_sha256"])
    return journal


def link_private_file(source, destination):
    """Keep non-final executable identities stable across the directory exchange."""
    os.link(source, destination, follow_symlinks=False)


def detach_retained_run(directory):
    """Break old/public hard links before pinning public file ctimes."""
    retained = directory / "run"
    if not os.path.lexists(retained):
        return
    detached = False
    for source in sorted((path for path in retained.rglob("*") if path.is_file()),
                         key=lambda path: path.as_posix()):
        relative = source.relative_to(retained)
        public = RUN / relative
        if not os.path.lexists(public):
            continue
        source_info = source.lstat()
        public_info = public.lstat()
        if not stat.S_ISREG(source_info.st_mode) or not stat.S_ISREG(public_info.st_mode):
            raise RuntimeError("controlled_finish_retained_run_non_regular")
        if (source_info.st_dev, source_info.st_ino) != \
                (public_info.st_dev, public_info.st_ino):
            continue
        temporary = directory / f"retained-detach-{os.getpid()}-{os.urandom(8).hex()}"
        try:
            shutil.copy2(source, temporary)
            os.replace(temporary, source)
            fsync_directory(source.parent)
            detached = True
        finally:
            if os.path.lexists(temporary):
                os.unlink(temporary)
    if detached:
        fsync_tree(retained)
        fsync_tree(RUN)


def sync_private_run(directory, payload, outputs, after, replace=atomic_replace):
    staged = directory / "run"
    if not os.path.lexists(staged):
        shutil.copytree(RUN, staged, copy_function=link_private_file)
    try:
        states = worktree_states(payload, after, staged)
    except (OSError, RuntimeError, ValueError, UnicodeError):
        retain_private(staged, "retained-partial-run")
        shutil.copytree(RUN, staged, copy_function=link_private_file)
        states = worktree_states(payload, after, staged)
    for name in WRITE_ORDER:
        target = staged / name
        if read_regular(target) != outputs[name]:
            replace(target, outputs[name], stat.S_IMODE(target.lstat().st_mode))
    states = worktree_states(payload, after, staged)
    if not all(state == "after" for state in states.values()):
        raise RuntimeError("controlled_finish_private_run_incomplete")
    fsync_tree(staged)
    return staged


def public_run_state(before, after, actual_entries=None):
    entries = tree_entries(RUN) if actual_entries is None else actual_entries
    identity = identity_digest(entries)
    if identity == identity_digest(before):
        return "before"
    if identity == identity_digest(after):
        return "after"
    raise RuntimeError("controlled_finish_public_run_identity_mismatch")


def public_index_state(before, after, actual_entries=None):
    if actual_entries is None:
        actual_entries, _tree = index_entries_at(ROOT / ".git" / "index", with_tree=False)
    actual = actual_entries
    if actual == before:
        return "before"
    if actual == after:
        return "after"
    raise RuntimeError("controlled_finish_public_index_identity_mismatch")


def lock_final_index(directory):
    token = encoded({"format": "closeout-atomic-finish-lock-v1",
                     "transaction": directory.name})
    private = directory / "index-lock.token"
    if not os.path.lexists(private):
        durable_create(private, token)
    if read_file(private) != token:
        raise RuntimeError("controlled_finish_private_lock_mismatch")
    public = ROOT / ".git" / "index.lock"
    if os.path.lexists(public):
        if read_file(public) != token:
            raise RuntimeError("controlled_finish_index_lock_exists")
    else:
        os.link(private, public, follow_symlinks=False)
        fsync_directory(public.parent)
    return token


def release_final_index(directory, journal, token):
    public = ROOT / ".git" / "index.lock"
    if not os.path.lexists(public):
        # A retry can observe the move but not its original fsync.  Repeat both
        # directory barriers before allowing the complete journal record.
        fsync_directory(public.parent)
        fsync_directory(directory)
        return
    if read_file(public) != token:
        raise RuntimeError("controlled_finish_index_lock_ownership_mismatch")
    append_journal(journal, "index-lock-cleanup", "before")
    retained = directory / f"released-index-lock-{os.getpid()}-{os.urandom(8).hex()}"
    os.replace(public, retained)
    fsync_directory(public.parent)
    fsync_directory(retained.parent)
    append_journal(journal, "index-lock-cleanup", "after")


def recover_final_index_lock(external, digest):
    """Release only this transaction's killed lock before Git receipt validation."""
    directory = finish_transaction_directory(external, digest)
    public = ROOT / ".git" / "index.lock"
    private = directory / "index-lock.token"
    token = encoded({"format": "closeout-atomic-finish-lock-v1",
                     "transaction": directory.name})
    if os.path.lexists(public) and os.path.lexists(private) \
            and read_file(private) == token and read_file(public) == token:
        retained = directory / f"recovered-index-lock-{os.getpid()}-{os.urandom(8).hex()}"
        os.replace(public, retained)
        fsync_directory(public.parent)
        fsync_directory(retained.parent)
        append_journal(directory / "journal.jsonl", "index-lock-recovery", "retained")


def publish_finish(external, digest, payload, outputs, before, after,
                   before_index, final_index, *, replace=atomic_replace,
                   exchange=rename_exchange, prepare_index=None, release_index=None,
                   prepared_snapshot=None, receipt_pin=None):
    """Recover only the pinned generation; exchange index first, then whole run."""
    prepare_index = prepare_final_index if prepare_index is None else prepare_index
    release_index = release_final_index if release_index is None else release_index
    receipt_pin = load_finish_pin(external, digest, required=True) \
        if receipt_pin is None else receipt_pin
    start_snapshot = capture_finish_snapshot(external, digest)
    require_pinned_generation(receipt_pin, receipt_generation(
        external, digest, payload, start_snapshot))
    if prepared_snapshot is not None:
        require_same_snapshot(prepared_snapshot, start_snapshot,
                              "controlled_finish_publish_source_snapshot_changed")
    directory = finish_transaction_directory(external, digest)
    journal = ensure_finish_request(directory, external, digest, before, after,
                                    before_index, final_index, receipt_pin)
    try:
        run_phase = public_run_state(before, after, start_snapshot["run_entries"])
        index_phase = public_index_state(
            before_index, final_index, start_snapshot["git_state"]["index_entries"])
        if run_phase == "after":
            if index_phase != "after":
                raise RuntimeError("controlled_finish_pass_with_nonfinal_index")
            staged = directory / "run"
            if not index_matches(directory / "index.final", before_index):
                raise RuntimeError("controlled_finish_retained_old_state_mismatch")
            if not os.path.lexists(staged) or identity_digest(tree_entries(staged)) != \
                    identity_digest(before):
                raise RuntimeError("controlled_finish_old_run_not_retained")
        else:
            staged = sync_private_run(directory, payload, outputs, after, replace=replace)
            append_journal(journal, "private-run", "complete",
                           identity=identity_digest(after))
            private_index = directory / "index.final"
            if public_index_state(before_index, final_index,
                                  start_snapshot["git_state"]["index_entries"]) == "before":
                private_index = prepare_index(directory, outputs, final_index)
                append_journal(journal, "private-index", "complete",
                               index_sha256=sha256(encode_index_entries(final_index)).hexdigest())
            elif not index_matches(private_index, before_index):
                raise RuntimeError("controlled_finish_retained_old_index_mismatch")
            token = lock_final_index(directory)
            critical = capture_finish_snapshot(external, digest, index_locked=True)
            require_pinned_generation(receipt_pin, receipt_generation(
                external, digest, payload, critical))
            index_phase = public_index_state(
                before_index, final_index, critical["git_state"]["index_entries"])
            if public_run_state(before, after, critical["run_entries"]) != "before" \
                    or index_phase != public_index_state(
                        before_index, final_index, start_snapshot["git_state"]["index_entries"]):
                raise RuntimeError("controlled_finish_public_run_changed_during_preparation")
            if critical["index_object"] != start_snapshot["index_object"]:
                raise RuntimeError("controlled_finish_index_object_generation_changed")
            # Authenticate the complete private RUN before opening the public
            # index-first mixed window.  No scan or tree construction belongs
            # between the two exchanges unless it is required to authenticate
            # the exchange that just occurred.
            if not all(state == "after" for state in
                       worktree_states(payload, after, staged).values()):
                raise RuntimeError("controlled_finish_staged_run_changed")
            if index_phase == "before":
                if not index_matches(private_index, final_index):
                    raise RuntimeError("controlled_finish_private_final_index_mismatch")
                append_journal(journal, "index-exchange", "before")
                exchange(ROOT / ".git" / "index", private_index)
                append_journal(journal, "index-exchange", "after")
            mixed = capture_finish_snapshot(external, digest, index_locked=True)
            if public_index_state(before_index, final_index,
                                  mixed["git_state"]["index_entries"]) != "after" \
                    or public_run_state(before, after, mixed["run_entries"]) != "before" \
                    or not index_matches(private_index, before_index):
                raise RuntimeError("controlled_finish_index_exchange_state_mismatch")
            append_journal(journal, "run-exchange", "before")
            exchange(staged, RUN)
            append_journal(journal, "run-exchange", "after")
        # Retained recovery bytes must not share inode lifetimes with the public
        # generation whose ctime is about to become durably authoritative.
        detach_retained_run(directory)
        final_snapshot = capture_finish_snapshot(external, digest, index_locked=True)
        require_pinned_generation(receipt_pin, receipt_generation(
            external, digest, payload, final_snapshot))
        if public_run_state(before, after, final_snapshot["run_entries"]) != "after" \
                or public_index_state(before_index, final_index,
                    final_snapshot["git_state"]["index_entries"]) != "after":
            raise RuntimeError("controlled_finish_incomplete_after_exchange")
        if identity_digest(tree_entries(directory / "run")) != identity_digest(before) \
                or not index_matches(directory / "index.final", before_index):
            raise RuntimeError("controlled_finish_old_state_retention_failed")
        append_journal(journal, "retention", "old-run-and-index-authenticated")
        if 'token' not in locals() and os.path.lexists(ROOT / ".git" / "index.lock"):
            token = lock_final_index(directory)
        release_index(directory, journal, locals().get("token"))
        append_journal(journal, "finish", "complete")
        final_snapshot = capture_finish_snapshot(external, digest)
        pin_published_snapshot(receipt_pin, final_snapshot)
    except BaseException as error:
        try:
            append_journal(journal, "finish", "failure", error=repr(error))
        except (OSError, RuntimeError, ValueError):
            pass
        raise
    return final_snapshot
