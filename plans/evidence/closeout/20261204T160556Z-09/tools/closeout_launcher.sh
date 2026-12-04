#!/usr/bin/env -S -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 LANG=C.UTF-8 /bin/bash
# Sole public entry point for closeout Python tools and controlled Bash bodies.
# env -i in the shebang clears BASH_ENV/ENV before Bash reads startup files.
set -u
set -o pipefail

PYTHON_RUNNER='import runpy,sys; from pathlib import Path; script=Path(sys.argv[1]).resolve(strict=True); sys.path.insert(0,str(script.parent)); sys.argv=[str(script),*sys.argv[2:]]; runpy.run_path(str(script),run_name="__main__")'
CONTROLLED_ENV=(PATH=/usr/bin:/bin LC_ALL=C.UTF-8 LANG=C.UTF-8
  PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
  GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0)

MODE=python
if [ "${1:-}" = "--bash" ]; then
  MODE=bash
  shift
elif [ "${1:-}" = "--python" ]; then
  shift
fi
if [ "$#" -eq 0 ]; then
  printf 'usage: %s [--python] TOOL [ARG ...] | --bash SCRIPT [ARG ...]\n' "$0" >&2
  exit 2
fi
SCRIPT="$(/usr/bin/readlink -f -- "$1")" || {
  printf 'controlled_script_unavailable=%s\n' "$1" >&2
  exit 2
}
if [ ! -f "$SCRIPT" ]; then
  printf 'controlled_script_not_regular=%s\n' "$SCRIPT" >&2
  exit 2
fi
shift
if [ "$MODE" = bash ]; then
  exec /usr/bin/env -i "${CONTROLLED_ENV[@]}" /bin/bash "$SCRIPT" "$@"
fi
exec /usr/bin/env -i "${CONTROLLED_ENV[@]}" \
  /usr/bin/python3 -I -B -c "$PYTHON_RUNNER" "$SCRIPT" "$@"
