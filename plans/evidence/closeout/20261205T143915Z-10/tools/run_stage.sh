#!/usr/bin/env -S -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 LANG=C.UTF-8 /bin/bash
# Append-only stage runner. No stage contains a git commit command.
# shellcheck disable=SC2329 # Actions and the EXIT trap are dispatched dynamically.
set -u
set -o pipefail
PATH=/usr/bin:/bin
LC_ALL=C.UTF-8
LANG=C.UTF-8
# Direct execution is isolated by the env -S -i shebang before Bash startup.
# This later scrub only limits child inheritance; it is not startup-file protection.
for CLOSEOUT_VARIABLE in $(compgen -v); do
  case "$CLOSEOUT_VARIABLE" in
    GIT_*|PYTHON*|BASH_ENV|ENV) unset "$CLOSEOUT_VARIABLE" ;;
  esac
done
unset CLOSEOUT_VARIABLE
export PATH LC_ALL LANG PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_TERMINAL_PROMPT=0
TRUSTED_PYTHON=/usr/bin/python3
TRUSTED_GIT=/usr/bin/git
TRUSTED_BASH=/bin/bash
PYTHON_RUNNER='import runpy,sys; from pathlib import Path; script=Path(sys.argv[1]).resolve(strict=True); sys.path.insert(0,str(script.parent)); sys.argv=[str(script),*sys.argv[2:]]; runpy.run_path(str(script),run_name="__main__")'
SEALED_PYTHON_RUNNER='import fcntl
from hashlib import sha256
import io
import os
from pathlib import Path
import re
import runpy
import stat
import sys
import zipfile
def _sealed_bootstrap_main():
    archive, expected, tools_text, logical_text = sys.argv[1:5]
    match = re.fullmatch(r"/proc/self/fd/(0|[1-9][0-9]*)", archive)
    if match is None or re.fullmatch(r"[0-9a-f]{64}", expected) is None:
        raise RuntimeError("sealed_python_bootstrap_arguments_invalid")
    number = match.group(1)
    if os.environ.get("CLOSEOUT_RUN_STAGE_ZIP_FD") != number \
            or os.environ.get("CLOSEOUT_RUN_STAGE_ZIP_SHA256") != expected \
            or os.environ.get("CLOSEOUT_SEALED_TOOLS_DIR") != tools_text:
        raise RuntimeError("sealed_python_bootstrap_context_mismatch")
    descriptor = int(number)
    opened = os.open(archive, os.O_RDONLY)
    try:
        before, after = os.fstat(descriptor), os.fstat(opened)
        if not stat.S_ISREG(before.st_mode) \
                or (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino):
            raise RuntimeError("sealed_python_bootstrap_fd_alias")
        if os.readlink(archive) != "/memfd:closeout-python-tools (deleted)":
            raise RuntimeError("sealed_python_bootstrap_memfd_mismatch")
        seals = sum(getattr(fcntl, name) for name in
                    ("F_SEAL_WRITE", "F_SEAL_GROW", "F_SEAL_SHRINK", "F_SEAL_SEAL"))
        if any(fcntl.fcntl(fd, fcntl.F_GET_SEALS) & seals != seals
               for fd in (descriptor, opened)):
            raise RuntimeError("sealed_python_bootstrap_seals_missing")
        chunks = []
        for offset in range(0, before.st_size, 1024 * 1024):
            block = os.pread(descriptor, min(1024 * 1024, before.st_size - offset), offset)
            if not block:
                raise RuntimeError("sealed_python_bootstrap_short_read")
            chunks.append(block)
        data = b"".join(chunks)
        if len(data) != before.st_size or os.pread(descriptor, 1, len(data)) \
                or sha256(data).hexdigest() != expected:
            raise RuntimeError("sealed_python_bootstrap_digest_mismatch")
    finally:
        os.close(opened)
    tools = Path(tools_text)
    logical = Path(logical_text)
    if not tools.is_absolute() or logical != tools / logical.name \
            or re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*\.py", logical.name) is None:
        raise RuntimeError("sealed_python_logical_script_invalid")
    with zipfile.ZipFile(io.BytesIO(data), "r") as source:
        if logical.name not in source.namelist():
            raise RuntimeError("sealed_python_archive_member_missing")
    sys.path.insert(0, archive)
    sys.argv = [str(logical), *sys.argv[5:]]
    runpy.run_module(logical.name[:-3], run_name="__main__")


def _sealed_bootstrap_diagnostic(error):
    try:
        rendered = repr(error)
        if type(rendered) is not str:
            return "<unprintable exception>"
        detail = rendered[:512].encode("unicode_escape", "replace").decode("ascii")
        return detail[:512]
    except BaseException:
        return "<unprintable exception>"


try:
    _sealed_bootstrap_main()
except SystemExit:
    raise
except BaseException as error:
    try:
        sys.stderr.write("fatal=sealed_python_bootstrap_failed=" +
                         _sealed_bootstrap_diagnostic(error) + "\n")
        sys.stderr.write("closeout_result=FAIL\n")
        sys.stderr.flush()
    except BaseException:
        pass
    raise SystemExit(2) from None
'
CONTROLLED_FD=0
SEALED_ENV=()
if [ "${CLOSEOUT_RUN_STAGE_ORIGIN+x}" = x ]; then
  CONTROLLED_PATHS="$(/usr/bin/python3 -I -B - "${BASH_SOURCE[0]}" \
    "$CLOSEOUT_RUN_STAGE_ORIGIN" "${CLOSEOUT_RUN_STAGE_FD:-}" \
    "${CLOSEOUT_RUN_STAGE_SHA256:-}" "${CLOSEOUT_RUN_STAGE_HELPER_FD:-}" \
    "${CLOSEOUT_RUN_STAGE_HELPER_SHA256:-}" "${CLOSEOUT_RUN_STAGE_ZIP_FD:-}" \
    "${CLOSEOUT_RUN_STAGE_ZIP_SHA256:-}" "${CLOSEOUT_SEALED_TOOLS_DIR:-}" <<'PY'
import fcntl
from hashlib import sha256
import os
from pathlib import Path
import re
import stat
import sys
def _controlled_paths_main():
    (source, origin_text, fd_text, expected_digest, helper_fd, helper_digest,
     zip_fd, zip_digest, tools_text) = sys.argv[1:]
    match = re.fullmatch(r"/proc/self/fd/(0|[1-9][0-9]*)", source)
    if match is None or fd_text != match.group(1):
        raise RuntimeError("controlled_run_stage_proc_source_mismatch")
    origin = Path(origin_text)
    if not origin.is_absolute() or "\n" in origin_text or origin.resolve(strict=True) != origin:
        raise RuntimeError("controlled_run_stage_origin_not_canonical")
    names = ("F_SEAL_WRITE", "F_SEAL_GROW", "F_SEAL_SHRINK", "F_SEAL_SEAL")
    if not hasattr(fcntl, "F_GET_SEALS") or any(not hasattr(fcntl, name) for name in names):
        raise RuntimeError("controlled_run_stage_seals_unsupported")
    required = sum(getattr(fcntl, name) for name in names)

    def verify_fd(number, digest, memfd_name, label):
        if re.fullmatch(r"0|[1-9][0-9]*", number) is None:
            raise RuntimeError("controlled_run_stage_" + label + "_fd_invalid")
        if re.fullmatch(r"[0-9a-f]{64}", digest) is None:
            raise RuntimeError("controlled_run_stage_" + label + "_digest_invalid")
        descriptor = int(number)
        proc_path = f"/proc/self/fd/{descriptor}"
        expected_link = f"/memfd:{memfd_name} (deleted)"
        if not stat.S_ISLNK(os.lstat(proc_path).st_mode) or os.readlink(proc_path) != expected_link:
            raise RuntimeError("controlled_run_stage_" + label + "_proc_link_mismatch")
        opened = os.open(proc_path, os.O_RDONLY)
        try:
            inherited_stat = os.fstat(descriptor)
            opened_stat = os.fstat(opened)
            if not stat.S_ISREG(inherited_stat.st_mode) or (inherited_stat.st_dev,
                    inherited_stat.st_ino) != (opened_stat.st_dev, opened_stat.st_ino):
                raise RuntimeError("controlled_run_stage_" + label + "_fd_identity_mismatch")
            for candidate in (descriptor, opened):
                if fcntl.fcntl(candidate, fcntl.F_GET_SEALS) & required != required:
                    raise RuntimeError("controlled_run_stage_" + label + "_fd_unsealed")
                details = os.fstat(candidate)
                chunks = []
                offset = 0
                while offset < details.st_size:
                    block = os.pread(candidate, min(1024 * 1024, details.st_size - offset), offset)
                    if not block:
                        raise RuntimeError("controlled_run_stage_" + label + "_fd_short_read")
                    chunks.append(block)
                    offset += len(block)
                data = b"".join(chunks)
                if os.pread(candidate, 1, offset) or sha256(data).hexdigest() != digest:
                    raise RuntimeError("controlled_run_stage_" + label + "_fd_digest_mismatch")
        finally:
            os.close(opened)
        return proc_path

    verify_fd(fd_text, expected_digest, "closeout-run-stage", "execution")
    helper_path = verify_fd(helper_fd, helper_digest, "closeout-run-stage-actions", "helper")
    zip_path = verify_fd(zip_fd, zip_digest, "closeout-python-tools", "python_zip")
    paths = {f"/proc/self/fd/{fd_text}", helper_path, zip_path}
    if len(paths) != 3:
        raise RuntimeError("controlled_run_stage_fd_alias")
    script_dir = origin / "tools"
    if str(script_dir) != tools_text:
        raise RuntimeError("controlled_run_stage_tools_origin_mismatch")
    script_path = script_dir / "run_stage.sh"
    for path in (script_dir, script_path, helper_path, zip_path):
        print(path)


def _controlled_paths_diagnostic(error):
    try:
        rendered = repr(error)
        if type(rendered) is not str:
            return "<unprintable exception>"
        detail = rendered[:512].encode("unicode_escape", "replace").decode("ascii")
        return detail[:512]
    except BaseException:
        return "<unprintable exception>"


try:
    _controlled_paths_main()
except BaseException as error:
    try:
        sys.stderr.write("fatal=controlled_sealed_run_stage_error=" +
                         _controlled_paths_diagnostic(error) + "\n")
        sys.stderr.flush()
    except BaseException:
        pass
    raise SystemExit(2) from None
PY
)" || {
    printf 'fatal=controlled_sealed_run_stage_rejected\ncloseout_result=FAIL\n' >&2
    exit 2
  }
  mapfile -t CONTROLLED <<< "$CONTROLLED_PATHS"
  if [ "${#CONTROLLED[@]}" -ne 4 ]; then
    printf 'fatal=controlled_sealed_run_stage_path_invalid\ncloseout_result=FAIL\n' >&2
    exit 2
  fi
  SCRIPT_DIR="${CONTROLLED[0]}"
  SCRIPT_PATH="${CONTROLLED[1]}"
  RUN_STAGE_ACTIONS="${CONTROLLED[2]}"
  RUN_STAGE_ZIP="${CONTROLLED[3]}"
  RUN_STAGE_EXECUTION="${BASH_SOURCE[0]}"
  PYTHON_RUNNER="$SEALED_PYTHON_RUNNER"
  CONTROLLED_FD=1
  SEALED_ENV=(CLOSEOUT_RUN_STAGE_ORIGIN="$CLOSEOUT_RUN_STAGE_ORIGIN"
    CLOSEOUT_RUN_STAGE_FD="$CLOSEOUT_RUN_STAGE_FD"
    CLOSEOUT_RUN_STAGE_SHA256="$CLOSEOUT_RUN_STAGE_SHA256"
    CLOSEOUT_RUN_STAGE_HELPER_FD="$CLOSEOUT_RUN_STAGE_HELPER_FD"
    CLOSEOUT_RUN_STAGE_HELPER_SHA256="$CLOSEOUT_RUN_STAGE_HELPER_SHA256"
    CLOSEOUT_RUN_STAGE_ZIP_FD="$CLOSEOUT_RUN_STAGE_ZIP_FD"
    CLOSEOUT_RUN_STAGE_ZIP_SHA256="$CLOSEOUT_RUN_STAGE_ZIP_SHA256"
    CLOSEOUT_SEALED_TOOLS_DIR="$CLOSEOUT_SEALED_TOOLS_DIR")
else
  if [ "${CLOSEOUT_RUN_STAGE_FD+x}" = x ] || [ "${CLOSEOUT_RUN_STAGE_SHA256+x}" = x ] || \
      [ "${CLOSEOUT_RUN_STAGE_HELPER_FD+x}" = x ] || \
      [ "${CLOSEOUT_RUN_STAGE_HELPER_SHA256+x}" = x ] || \
      [ "${CLOSEOUT_RUN_STAGE_ZIP_FD+x}" = x ] || \
      [ "${CLOSEOUT_RUN_STAGE_ZIP_SHA256+x}" = x ] || \
      [ "${CLOSEOUT_SEALED_TOOLS_DIR+x}" = x ]; then
    printf 'fatal=controlled_run_stage_origin_required\ncloseout_result=FAIL\n' >&2
    exit 2
  fi
  SCRIPT_PATH="$(/usr/bin/readlink -f -- "${BASH_SOURCE[0]}")" || exit 2
  SCRIPT_DIR="$(/usr/bin/dirname "$SCRIPT_PATH")"
  RUN_STAGE_ACTIONS="$SCRIPT_DIR/_run_stage_actions.sh"
  RUN_STAGE_EXECUTION="$SCRIPT_PATH"
  RUN_STAGE_ZIP=""
fi
run_python() {
  if [ "$#" -eq 0 ]; then
    printf 'controlled_python_script_unavailable=%s\n' "${1:-}" >&2
    return 2
  fi
  if [ "$CONTROLLED_FD" -eq 1 ]; then
    "$TRUSTED_PYTHON" -I -B -c "$PYTHON_RUNNER" "$RUN_STAGE_ZIP" \
      "$CLOSEOUT_RUN_STAGE_ZIP_SHA256" "$SCRIPT_DIR" "$@"
    return $?
  fi
  if [ ! -f "$1" ]; then
    printf 'controlled_python_script_unavailable=%s\n' "$1" >&2
    return 2
  fi
  "$TRUSTED_PYTHON" -I -B -c "$PYTHON_RUNNER" "$@"
}
run_python_stdin() {
  "$TRUSTED_PYTHON" -I -B - "$@"
}
if [ "$#" -eq 2 ] && [ "$1" = "--body" ]; then
  # Formal bodies receive no inherited run/owner/Git/credential environment.
  exec /usr/bin/env -i PATH="$PATH" LC_ALL=C.UTF-8 LANG=C.UTF-8 \
    PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 GIT_CONFIG_NOSYSTEM=1 \
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0 \
    "${SEALED_ENV[@]}" "$TRUSTED_BASH" "$RUN_STAGE_EXECUTION" --body-safe "$2"
fi
CANONICAL_PATHS="$(run_python "$SCRIPT_DIR/closeout_config.py" canonical-paths \
  "$SCRIPT_DIR" "$SCRIPT_PATH" "$CONTROLLED_FD")" || {
  printf 'fatal=canonical_attempt_configuration_failed\n' >&2
  exit 2
}
mapfile -t CANONICAL <<< "$CANONICAL_PATHS"
if [ "${#CANONICAL[@]}" -ne 3 ]; then
  printf 'fatal=canonical_attempt_configuration_invalid\n' >&2
  exit 2
fi
ROOT="${CANONICAL[0]}"
RUN="${CANONICAL[1]}"
CHECK="${CANONICAL[2]}"
if [ -n "${CLOSEOUT_RUN:-}" ] && [ "$CLOSEOUT_RUN" != "$RUN" ]; then
  printf 'fatal=closeout_run_override_mismatch canonical=%s\n' "$RUN" >&2
  exit 2
fi
CLOSEOUT_RUN="$RUN"
export CLOSEOUT_RUN
cd "$ROOT" || exit 2
STAGE="${1:-}"
ROLLBACK_NEEDED=0
INDEX_BEFORE=""

# Controlled executions source only the separately sealed helper descriptor.
# Direct executions retain the canonical source-tree behavior.
# shellcheck source=tools/_run_stage_actions.sh
. "$RUN_STAGE_ACTIONS" || {
  printf 'fatal=run_stage_actions_load_failed\n' >&2
  exit 2
}

BODY_ONLY=0
if [ "$#" -eq 2 ] && { [ "$1" = "--body" ] || [ "$1" = "--body-safe" ]; }; then
  STAGE="$2"
  BODY_ONLY=1
elif [ "$#" -eq 1 ] && [ "$1" != "--body" ]; then
  STAGE="$1"
else
  printf 'usage: %s [--body] environment|archive|preflight|negative|verify|review|precommit; %s index|stage\n' "$0" "$0" >&2
  exit 2
fi

case "$STAGE" in
  environment) ACTION=do_environment; RAW_LOG=raw/01-environment.txt ;;
  archive) ACTION=do_archive; RAW_LOG=raw/02-archive-identity.txt ;;
  preflight) ACTION=do_preflight; RAW_LOG=raw/03-preflight.txt ;;
  negative) ACTION=do_negative; RAW_LOG=raw/04-negative-control.txt ;;
  verify) ACTION=do_verify; RAW_LOG=raw/05-final-verification.txt ;;
  review) ACTION=do_review; RAW_LOG=raw/06-independent-review-boundary.txt ;;
  precommit) ACTION=do_precommit; RAW_LOG=raw/07-final-state.txt ;;
  index) if [ "$BODY_ONLY" -eq 0 ]; then do_index; exit $?; else exit 2; fi ;;
  stage) if [ "$BODY_ONLY" -eq 0 ]; then
    trap 'stage_exit $?' EXIT
    trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
    stage_changes
    exit $?
  else
    exit 2
  fi ;;
  *) printf 'usage: %s environment|archive|preflight|negative|index|verify|review|precommit|stage\n' "$0" >&2; exit 2 ;;
esac

if [ "$BODY_ONLY" -eq 1 ]; then
  "$ACTION"
  exit $?
fi

CLOSEOUT_ATTEMPT_OWNER="$(run_python_stdin <<'PY'
import secrets
print(secrets.token_hex(32))
PY
)" || {
  printf 'fatal=attempt_owner_generation_failed\n' >&2
  exit 2
}
export CLOSEOUT_ATTEMPT_OWNER
CLOSEOUT_ATTEMPT_OWNER_PID="$$"
export CLOSEOUT_ATTEMPT_OWNER_PID
run_python "$CHECK" prepare "$STAGE"
RC=$?
if [ "$RC" -ne 0 ]; then
  printf 'fatal=raw_log_initialization_failed status=%s\n' "$RC" >&2
  exit 2
fi
BEGIN_SIZE="$(/usr/bin/stat -c %s -- "$RUN/$RAW_LOG")" || exit 2
BEGIN_SHA256="$(/usr/bin/sha256sum -- "$RUN/$RAW_LOG")" || exit 2
BEGIN_SHA256="${BEGIN_SHA256%% *}"
CLOSEOUT_ATTEMPT_RECOVER_ORPHAN=1 run_python "$CHECK" begin "$STAGE"
RC=$?
if [ "$RC" -ne 0 ]; then
  printf 'fatal=attempt_begin_failed status=%s\n' "$RC" >&2
  CLOSEOUT_ATTEMPT_OWNER="$CLOSEOUT_ATTEMPT_OWNER" \
    run_python "$CHECK" recover-begin "$STAGE" "$BEGIN_SIZE" "$BEGIN_SHA256"
  RECOVERY_RC=$?
  if [ "$RECOVERY_RC" -ne 0 ]; then
    printf 'begin_recovery_failed status=%s; corrupt_or_partial_bytes_preserved=true\n' "$RECOVERY_RC" >&2
  fi
  exit "$RC"
fi
run_python "$CHECK" run-body "$STAGE"
BODY_RC=$?
printf 'run_body_exit_status=%s\n' "$BODY_RC" >&2
CLOSEOUT_RUN_BODY_STATUS="$BODY_RC" run_python "$CHECK" finish "$STAGE"
FINISH_RC=$?
if [ "$BODY_RC" -ne 0 ]; then
  printf 'finish_exit_status=%s; nonzero_run_body_status_preserved=%s\n' \
    "$FINISH_RC" "$BODY_RC" >&2
  exit "$BODY_RC"
fi
exit "$FINISH_RC"
