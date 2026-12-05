# Private stage actions for run_stage.sh; sourced after canonical origin validation.
# shellcheck shell=bash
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
  run_cmd run_python "$CHECK" gate "$1"
}

index_state() {
  "$TRUSTED_GIT" ls-files --stage -z | /usr/bin/sha256sum
}

load_paths() {
  local -n output=$1
  local listing
  listing="$(run_python "$CHECK" stage-paths)" || {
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
  run_cmd /usr/bin/date -u '+observed_at_utc=%Y-%m-%dT%H:%M:%SZ' || return $?
  run_cmd /usr/bin/uname -srmo || return $?
  run_cmd "$TRUSTED_GIT" --version || return $?
  run_cmd "$TRUSTED_PYTHON" -I -B --version || return $?
  run_cmd printf 'locale_override=C.UTF-8\n' || return $?
  run_cmd printf 'working_directory=%s\n' "$ROOT" || return $?
  printf 'environment_result=PASS\n'
}

do_archive() {
  gate raw/01-environment.txt || return $?
  if run_python "$SCRIPT_DIR/closeout_config.py" fresh-run; then
    printf 'historical_current_evidence_valid=false\nhistorical_pass_reused=false\n'
    run_cmd run_python "$CHECK" archive
    return $?
  fi
  printf 'tested_snapshot=fbc8015f8ec1ed7d588a2e70d3704447dbd76927\n'
  printf 'original_archive_commit=0744e726be79239923d279cfbb73f206a0ff241d\n'
  printf 'previous_correction_commit=5018db914e113416266e19d37b4b0aed4e9bd1e5\n'
  printf 'repair_base=5018db914e113416266e19d37b4b0aed4e9bd1e5\n'
  printf 'historical_raw05=20261127T133742Z-02/raw/05-final-verification.txt\n'
  printf 'historical_raw05_external_log=not_supplied_to_this_repair\n'
  printf 'historical_raw05_fully_recoverable=false\n'
  printf 'historical_current_evidence_valid=false\nhistorical_pass_reused=false\n'
  printf 'source_archive_status=stale_invalid_historical_source\n'
  run_cmd run_python "$CHECK" archive
}

do_preflight() {
  gate raw/01-environment.txt || return $?
  gate raw/02-archive-identity.txt || return $?
  run_cmd run_python "$CHECK" preflight --stage-body
}

do_negative() {
  gate raw/03-preflight.txt || return $?
  local head_before head_after before after staged_before staged_after negative_rc
  head_before="$("$TRUSTED_GIT" rev-parse HEAD)" || return $?
  before="$(index_state)" || return $?
  staged_before="$("$TRUSTED_GIT" diff --cached --name-only)" || return $?
  if [ -n "$staged_before" ]; then
    printf 'negative_control_precheck_failed=preexisting_staged_paths\n'
    return 1
  fi
  printf 'negative_control_scope=isolated_missing_receipt_and_history_immutability_failures\n'
  run_cmd run_python "$CHECK" negative-control
  negative_rc=$?
  head_after="$("$TRUSTED_GIT" rev-parse HEAD)" || return $?
  after="$(index_state)" || return $?
  staged_after="$("$TRUSTED_GIT" diff --cached --name-only)" || return $?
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
  run_cmd run_python "$CHECK" verify --stage-body
}

do_review() {
  gate raw/05-final-verification.txt || return $?
  printf 'reviewer_identity=executor_prepared_boundary; not an independent reviewer\n'
  printf 'external_review_record_origin=not_supplied\n'
  run_cmd run_python "$CHECK" review --stage-body
}

do_precommit() {
  gate raw/06-independent-review-boundary.txt || return $?
  run_cmd run_python "$CHECK" precommit --stage-body || return $?
  run_cmd "$TRUSTED_GIT" status --short --untracked-files=all || return $?
  run_cmd "$TRUSTED_GIT" diff --stat || return $?
  run_cmd "$TRUSTED_GIT" diff --cached --stat || return $?
  printf 'repair_commit_identity=pending_outer_commit\nrepair_tree_identity=pending_outer_commit\nexternal_trust_anchor=pending_outer\n'
}

do_index() {
  gate raw/03-preflight.txt || return $?
  gate raw/04-negative-control.txt || return $?
  run_cmd run_python "$CHECK" index --stage-body
}

STAGE_PATHS=()

rollback_stage() {
  local rollback_rc state_rc
  if [ "${#STAGE_PATHS[@]}" -eq 0 ]; then
    printf 'rollback_complete=false\nrollback_exit_status=70\n' >&2
    return 70
  fi
  run_cmd "$TRUSTED_GIT" restore --staged -- "${STAGE_PATHS[@]}"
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
    run_cmd run_python "$CHECK" negative-control
    return $?
  fi
  gate raw/07-final-state.txt || return $?
  run_cmd run_python "$CHECK" final --before-stage --stage-body || return $?
  INDEX_BEFORE="$(index_state)" || return $?
  STAGE_PATHS=()
  load_paths STAGE_PATHS || return $?
  local rc
  ROLLBACK_NEEDED=1
  run_cmd "$TRUSTED_GIT" add -- "${STAGE_PATHS[@]}"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    rollback_failed_stage "$rc"
    return $?
  fi
  if [ "${CLOSEOUT_RECEIPT_CAPTURE:-0}" = 1 ]; then
    run_cmd run_python "$CHECK" final --staged --receipt-pending --stage-body
  else
    run_cmd run_python "$CHECK" final --staged
  fi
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
