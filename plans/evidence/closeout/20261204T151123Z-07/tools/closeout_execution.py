#!/usr/bin/env python3
"""Controlled process environment and executable filesystem authentication.

These identities fail closed on changes after receipt capture.  They do not
protect against a malicious kernel or system binaries that were already
replaced before the first authenticated capture; those are trust anchors.
"""
import os
from hashlib import sha256
from pathlib import Path
import stat

from _closeout_zip import (TOOLS_VARIABLE, ZIP_DIGEST_VARIABLE, ZIP_FD_VARIABLE,
                           ZIP_PYTHON_RUNNER, is_zip_file, sealed_context)

TRUSTED_PATH = "/usr/bin:/bin"
TRUSTED_PYTHON = "/usr/bin/python3"
TRUSTED_BASH = "/bin/bash"
TRUSTED_GIT = "/usr/bin/git"
TRUSTED_SHA256SUM = "/usr/bin/sha256sum"
EXECUTION_IDENTITIES_FORMAT = "closeout-execution-identities-v2"
PYTHON_RUNNER = (
    "import runpy\nimport sys\nfrom pathlib import Path\n"
    "script = Path(sys.argv[1]).resolve(strict=True)\n"
    "sys.path.insert(0, str(script.parent))\n"
    "sys.argv = [str(script), *sys.argv[2:]]\n"
    "runpy.run_path(str(script), run_name='__main__')\n")


def trusted_executable(name, *, search_path=None):
    """Resolve a program only in the fixed system path, never in caller PATH."""
    if not name or name != os.path.basename(name) or name in (".", ".."):
        raise ValueError("trusted_executable_name_invalid")
    controlled_path = TRUSTED_PATH if search_path is None else search_path
    for directory in controlled_path.split(":"):
        candidate = Path(directory) / name
        try:
            mode = candidate.stat().st_mode
        except OSError:
            continue
        if stat.S_ISREG(mode) and os.access(candidate, os.X_OK):
            return str(candidate)
    raise RuntimeError(f"trusted_executable_unavailable={name}")


def git_command(*arguments, resolver=None):
    resolve = trusted_executable if resolver is None else resolver
    return (resolve("git"), *arguments)


def python_command(script, *arguments, resolver=None, runner=None, environment=None):
    """Run a controlled script from the inherited ZIP when a sealed context exists."""
    resolve = trusted_executable if resolver is None else resolver
    if runner in (None, PYTHON_RUNNER) and (environment is not None or is_zip_file(__file__)):
        source = os.environ if environment is None else environment
        context = sealed_context(source)
        if context:
            logical = Path(context[TOOLS_VARIABLE]) / Path(script).name
            archive = f"/proc/self/fd/{context[ZIP_FD_VARIABLE]}"
            return (resolve("python3"), "-I", "-B", "-c", ZIP_PYTHON_RUNNER,
                    archive, context[ZIP_DIGEST_VARIABLE], context[TOOLS_VARIABLE],
                    str(logical), *arguments)
    controlled_runner = PYTHON_RUNNER if runner is None else runner
    return (resolve("python3"), "-I", "-B", "-c", controlled_runner,
            str(script), *arguments)


def public_environment(*, trusted_path=None):
    """Exclude caller Python, Git, credential and PATH state."""
    controlled_path = TRUSTED_PATH if trusted_path is None else trusted_path
    environment = {"PATH": controlled_path, "LC_ALL": "C.UTF-8", "LANG": "C.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1", "PYTHONNOUSERSITE": "1",
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull, "GIT_TERMINAL_PROMPT": "0",
            "GIT_OPTIONAL_LOCKS": "0"}
    if is_zip_file(__file__):
        environment.update(sealed_context(os.environ))
    return environment


def git_environment(index_file=None, environment_builder=None):
    """Build clean Git state; only an explicit, absolute temporary index is permitted."""
    build = public_environment if environment_builder is None else environment_builder
    environment = build()
    if index_file is not None:
        index = Path(index_file)
        if not index.is_absolute() or "\x00" in str(index):
            raise ValueError("controlled_git_index_must_be_absolute")
        environment["GIT_INDEX_FILE"] = str(index)
    return environment


def executable_identity(path, *, require_executable=True, include_generation=False):
    """Authenticate an opened regular file and its resolved filesystem identity."""
    requested = Path(path)
    if not requested.is_absolute():
        raise ValueError("executable_identity_requires_absolute_path")
    resolved = requested.resolve(strict=True)
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    descriptor = os.open(resolved, flags)
    try:
        before = os.fstat(descriptor)
        if not stat.S_ISREG(before.st_mode) or (
                require_executable and not os.access(resolved, os.X_OK)):
            raise RuntimeError(f"trusted_file_not_executable_regular={resolved}")
        digest = sha256()
        size = 0
        while True:
            block = os.read(descriptor, 1024 * 1024)
            if not block:
                break
            digest.update(block)
            size += len(block)
        after = os.fstat(descriptor)
        identity_before = (before.st_dev, before.st_ino, before.st_size,
                           before.st_mtime_ns, before.st_ctime_ns)
        identity_after = (after.st_dev, after.st_ino, after.st_size,
                          after.st_mtime_ns, after.st_ctime_ns)
        if identity_before != identity_after or size != before.st_size:
            raise RuntimeError(f"trusted_executable_changed_while_reading={resolved}")
        identity = {"requested_path": str(requested), "realpath": str(resolved),
                    "sha256": digest.hexdigest(), "size": size, "dev": after.st_dev,
                    "inode": after.st_ino, "mode": stat.S_IMODE(after.st_mode)}
        if include_generation:
            # ctime distinguishes in-place A->B->A even when path, inode and
            # content are reused. mtime also binds the observed file generation.
            identity.update({"mtime_ns": after.st_mtime_ns,
                             "ctime_ns": after.st_ctime_ns})
        return identity
    finally:
        os.close(descriptor)


def stage_execution_identities(script, *, identity=None, resolver=None, bash_path=None,
                               sha256sum_path=None, program_identity=None):
    """Record generation-bound identities for every canonical stage launch path."""
    identify = executable_identity if identity is None else identity
    launch_identity = identify if program_identity is None else program_identity
    if identity is None and program_identity is None:
        def launch_identity(path):
            return executable_identity(path, include_generation=True)
    resolve = trusted_executable if resolver is None else resolver
    bash = TRUSTED_BASH if bash_path is None else bash_path
    checksum = TRUSTED_SHA256SUM if sha256sum_path is None else sha256sum_path
    helper = Path(script).parent / "_run_stage_actions.sh"
    return {"format": EXECUTION_IDENTITIES_FORMAT,
            "python": launch_identity(resolve("python3")),
            "bash": launch_identity(bash),
            "run_stage": identify(script, require_executable=False),
            "run_stage_helper": identify(helper, require_executable=False),
            "git": launch_identity(resolve("git")),
            "sha256sum": launch_identity(checksum)}
