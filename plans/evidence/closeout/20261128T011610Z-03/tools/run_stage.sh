#!/usr/bin/env bash
# Append-only stage runner. No stage contains a git commit command.
# shellcheck disable=SC2329 # Actions and the EXIT trap are dispatched dynamically.
set -u
set -o pipefail
export PYTHONDONTWRITEBYTECODE=1
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUN="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT="$(cd "$RUN/../../../.." && pwd)"
cd "$ROOT" || exit 2
RUN_REL="${RUN#"$ROOT"/}"
CHECK="$RUN_REL/tools/closeout_check.py"
STAGE="${1:-}"
ROLLBACK_NEEDED=0
INDEX_BEFORE=""

run_cmd() {
  printf '$'
  printf ' %q' "$@"
  printf '\n'
  "$@"
  local rc=$?
  printf 'command_exit_status=%s\n' "$rc"
  return "$rc"
}

gate() {
  run_cmd python3 "$CHECK" gate "$1"
}

index_state() {
  git ls-files --stage -z | sha256sum
}

load_paths() {
  local -n output=$1
  local listing
  listing="$(python3 "$CHECK" stage-paths)" || {
    printf 'artifact_path_load_failed=true\n' >&2
    return 2
  }
  mapfile -t output <<< "$listing"
  if [ -z "${output[0]:-}" ]; then
    printf 'artifact_path_load_failed=true\n' >&2
    return 2
  fi
}

do_environment() {
  printf 'environment_scope=explicit_non_secret_only\n'
  run_cmd date -u '+observed_at_utc=%Y-%m-%dT%H:%M:%SZ' || return $?
  run_cmd uname -srmo || return $?
  run_cmd git --version || return $?
  run_cmd python3 --version || return $?
  run_cmd printf 'locale_override=C.UTF-8\nworking_directory=/root/rafs\n' || return $?
  printf 'environment_result=PASS\n'
}

do_archive() {
  gate raw/01-environment.txt || return $?
  printf 'tested_snapshot=fbc8015f8ec1ed7d588a2e70d3704447dbd76927\n'
  printf 'original_archive_commit=0744e726be79239923d279cfbb73f206a0ff241d\n'
  printf 'previous_correction_commit=5018db914e113416266e19d37b4b0aed4e9bd1e5\n'
  printf 'repair_base=5018db914e113416266e19d37b4b0aed4e9bd1e5\n'
  printf 'historical_raw05=20261127T133742Z-02/raw/05-final-verification.txt\n'
  printf 'historical_raw05_external_log=not_supplied_to_this_repair\n'
  printf 'historical_raw05_fully_recoverable=false\n'
  printf 'historical_current_evidence_valid=false\nhistorical_pass_reused=false\n'
  printf 'source_archive_status=stale_invalid_historical_source\n'
  run_cmd python3 "$CHECK" archive
}

do_preflight() {
  gate raw/01-environment.txt || return $?
  gate raw/02-archive-identity.txt || return $?
  run_cmd python3 "$CHECK" preflight
}

do_negative() {
  gate raw/03-preflight.txt || return $?
  local head_before head_after before after staged_before staged_after negative_rc
  head_before="$(git rev-parse HEAD)" || return $?
  before="$(index_state)" || return $?
  staged_before="$(git diff --cached --name-only)" || return $?
  if [ -n "$staged_before" ]; then
    printf 'negative_control_precheck_failed=preexisting_staged_paths\n'
    return 1
  fi
  printf 'negative_control_scope=isolated_real_common_index_staging_and_rollback_failures\n'
  run_cmd python3 "$CHECK" negative-control
  negative_rc=$?
  head_after="$(git rev-parse HEAD)" || return $?
  after="$(index_state)" || return $?
  staged_after="$(git diff --cached --name-only)" || return $?
  printf 'negative_control_head_before=%s\nnegative_control_head_after=%s\n' "$head_before" "$head_after"
  printf 'negative_control_index_before_sha256=%s\nnegative_control_index_after_sha256=%s\n' "$before" "$after"
  printf 'negative_control_staged_before=%s\nnegative_control_staged_after=%s\n' "${staged_before:-EMPTY}" "${staged_after:-EMPTY}"
  if [ "$negative_rc" -ne 42 ]; then
    printf 'negative_control_expected_failure_observed=false\n'
    return 1
  fi
  printf 'negative_control_expected_failure_observed=true\n'
  if [ "$head_before" != "$head_after" ] || [ "$before" != "$after" ] || [ -n "$staged_after" ]; then
    printf 'negative_control_no_stage_or_commit=false\n'
    return 1
  fi
  printf 'negative_control_no_stage_or_commit=true\n'
  printf 'negative_control_result=PASS\n'
}

do_verify() {
  gate raw/03-preflight.txt || return $?
  gate raw/04-negative-control.txt || return $?
  run_cmd python3 "$CHECK" verify
}

do_review() {
  gate raw/05-final-verification.txt || return $?
  printf 'reviewer_identity=executor_prepared_boundary; not an independent reviewer\n'
  printf 'external_review_record_origin=not_supplied\n'
  run_cmd python3 "$CHECK" review
}

do_precommit() {
  gate raw/06-independent-review-boundary.txt || return $?
  run_cmd python3 "$CHECK" precommit || return $?
  run_cmd git status --short --untracked-files=all || return $?
  run_cmd git diff --stat || return $?
  run_cmd git diff --cached --stat || return $?
  printf 'repair_commit_identity=pending_outer_commit\nrepair_tree_identity=pending_outer_commit\nexternal_trust_anchor=pending_outer\n'
}

do_index() {
  gate raw/03-preflight.txt || return $?
  gate raw/04-negative-control.txt || return $?
  run_cmd python3 "$CHECK" index
}

rollback_stage() {
  local rollback_rc state_rc
  local -a paths
  if ! load_paths paths; then
    printf 'rollback_complete=false\nrollback_exit_status=70\n' >&2
    return 70
  fi
  run_cmd git restore --staged -- "${paths[@]}"
  rollback_rc=$?
  local after
  after="$(index_state)"
  state_rc=$?
  if [ "$state_rc" -ne 0 ]; then
    printf 'rollback_complete=false\n'
    if [ "$rollback_rc" -eq 0 ]; then
      rollback_rc=77
    fi
  elif [ "$after" = "$INDEX_BEFORE" ]; then
    printf 'rollback_complete=true\n'
  else
    printf 'rollback_complete=false\n'
    if [ "$rollback_rc" -eq 0 ]; then
      rollback_rc=76
    fi
  fi
  printf 'rollback_exit_status=%s\n' "$rollback_rc"
  return "$rollback_rc"
}

rollback_failed_stage() {
  local original_rc=$1 rollback_rc
  ROLLBACK_NEEDED=0
  printf 'post_stage_failure=true; restoring the exact pre-stage index\n'
  rollback_stage
  rollback_rc=$?
  if [ "$rollback_rc" -ne 0 ]; then
    printf 'rollback_error_propagated=true\n' >&2
    return "$rollback_rc"
  fi
  return "$original_rc"
}

stage_changes() {
  if [ "${CLOSEOUT_NEGATIVE_CONTROL:-0}" = 1 ]; then
    run_cmd python3 "$CHECK" negative-control
    return $?
  fi
  gate raw/07-final-state.txt || return $?
  run_cmd python3 "$CHECK" final --before-stage || return $?
  INDEX_BEFORE="$(index_state)" || return $?
  local -a paths
  load_paths paths || return $?
  local rc
  ROLLBACK_NEEDED=1
  run_cmd git add -- "${paths[@]}"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    rollback_failed_stage "$rc"
    return $?
  fi
  run_cmd python3 "$CHECK" final --staged
  rc=$?
  if [ "$rc" -ne 0 ]; then
    rollback_failed_stage "$rc"
    return $?
  fi
  ROLLBACK_NEEDED=0
  printf 'final_exact_staging_result=PASS\n'
  printf 'git_commit_invoked=false\n'
  printf 'commit_boundary=outer_parent_must_review_stage_then_commit\n'
  return 0
}

stage_exit() {
  local rc=$1 rollback_rc
  trap - EXIT
  if [ "$ROLLBACK_NEEDED" -eq 1 ]; then
    rollback_stage
    rollback_rc=$?
    if [ "$rollback_rc" -ne 0 ]; then
      rc=$rollback_rc
    elif [ "$rc" -eq 0 ]; then
      rc=1
    fi
  fi
  exit "$rc"
}

BODY_ONLY=0
if [ "$#" -eq 2 ] && [ "$1" = "--body" ]; then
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

python3 "$CHECK" prepare "$STAGE"
RC=$?
if [ "$RC" -ne 0 ]; then
  printf 'fatal=raw_log_initialization_failed status=%s\n' "$RC" >&2
  exit 2
fi
BEGIN_SIZE="$(stat -c %s -- "$RUN_REL/$RAW_LOG")" || exit 2
BEGIN_SHA256="$(sha256sum -- "$RUN_REL/$RAW_LOG")" || exit 2
BEGIN_SHA256="${BEGIN_SHA256%% *}"
python3 "$CHECK" begin "$STAGE"
RC=$?
if [ "$RC" -ne 0 ]; then
  printf 'fatal=attempt_begin_failed status=%s\n' "$RC" >&2
  python3 "$CHECK" recover-begin "$STAGE" "$BEGIN_SIZE" "$BEGIN_SHA256"
  RECOVERY_RC=$?
  if [ "$RECOVERY_RC" -ne 0 ]; then
    printf 'begin_recovery_failed status=%s; corrupt_or_partial_bytes_preserved=true\n' "$RECOVERY_RC" >&2
  fi
  exit "$RC"
fi
python3 "$CHECK" run-body "$STAGE"
RC=$?
python3 "$CHECK" finish "$STAGE"
exit $?
