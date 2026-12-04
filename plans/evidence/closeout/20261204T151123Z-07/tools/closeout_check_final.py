#!/usr/bin/env python3
"""Legacy and receipt-bound fresh final-gate command implementations."""


def parse_receipt_options(options):
    """Return receipt values only for two complete, unambiguous option pairs."""
    if options and options[0] == "--stage-body":
        options = options[1:]
    values = {}
    position = 0
    while position < len(options):
        option = options[position]
        if option not in ("--receipt", "--receipt-sha256") \
                or option in values or position + 1 >= len(options):
            return None
        value = options[position + 1]
        if value.startswith("--"):
            return None
        values[option] = value
        position += 2
    if set(values) != {"--receipt", "--receipt-sha256"}:
        return None
    return values["--receipt"], values["--receipt-sha256"]


def fresh_final_gate(arguments):
    from closeout_attempts import checkpoint_errors
    from closeout_checks import check_index, check_raw, common, staging
    from closeout_config import RAW_MARKERS, RUN_REL, report
    from closeout_finish import apply_controlled_finish
    from closeout_fresh import current_pass, load_manifest, unexecuted_errors

    stage_body = "--stage-body" in arguments
    pending = "--receipt-pending" in arguments
    receipt = "--receipt" in arguments
    digest = "--receipt-sha256" in arguments
    receipt_values = None
    if not arguments or arguments[0] not in ("--before-stage", "--staged"):
        return report(["fresh_final_mode_required"], "final_argument_result")
    mode = arguments[0]
    options = arguments[1:]
    if options.count("--stage-body") > 1 or options.count("--receipt-pending") > 1:
        return report(["fresh_final_duplicate_option"], "final_argument_result")
    positional = [item for item in options if not item.startswith("--")]
    if mode == "--before-stage":
        if set(options) - {"--stage-body"} or positional:
            return report(["fresh_final_before_stage_arguments"], "final_argument_result")
    elif pending:
        if not stage_body or set(options) != {"--stage-body", "--receipt-pending"}:
            return report(["fresh_final_pending_requires_stage_body"], "final_argument_result")
    elif receipt or digest:
        receipt_values = parse_receipt_options(options)
        if receipt_values is None:
            return report(["fresh_final_receipt_arguments"], "final_argument_result")
    elif options:
        return report(["fresh_final_staged_arguments"], "final_argument_result")

    # Authenticate an explicitly supplied receipt before taking the attempt lock.
    # This also lets the in-body missing-receipt control finish without deadlock.
    if mode == "--staged" and receipt and digest:
        receipt_name, digest_name = receipt_values
        try:
            from closeout_attempts import attempt_lock
            from closeout_finish import (authenticate_finish_pin, receipt_path,
                                         recover_final_index_lock)
            from closeout_finish_prepare import validate_command_inputs
            from closeout_receipt import load_receipt
            payload = load_receipt(receipt_path(receipt_name), digest_name)
            validate_command_inputs(payload)
            authenticate_finish_pin(receipt_path(receipt_name), digest_name)
            # A killed publisher may leave its authenticated Git index lock.
            # Recover only that transaction's lock before common() revalidates PASS.
            with attempt_lock():
                recover_final_index_lock(receipt_path(receipt_name), digest_name)
        except (OSError, RuntimeError, ValueError, TypeError, AttributeError, UnicodeError) as exc:
            return report([f"fresh_staged_receipt_invalid={exc}"], "final_staged_result")
        # Only authenticated controlled-output differences may be deferred to
        # apply_controlled_finish, which reauthenticates under the attempt lock.
        errors = common(True) + check_raw(list(RAW_MARKERS)[2:]) + check_index()
        errors += checkpoint_errors()
        errors += staging("staged", receipt_name, digest_name)
        from closeout_finish import FINAL_DOCUMENTS, FINAL_PATHS
        documents = {str(RUN_REL / name) for name in FINAL_DOCUMENTS}
        outputs = {str(RUN_REL / name) for name in FINAL_PATHS}
        recoverable = {"fresh_bound_receipt_incomplete_finish",
            "fresh_bound_receipt_invalid=controlled_finish_publication_record_missing"}
        recoverable.update(f"index_hash_mismatch={name}" for name in documents)
        recoverable.update(f"fresh_staged_unstaged_path_mismatch={name}" for name in outputs)
        recoverable.update(f"{kind}={name}" for kind in
                           ("raw_snapshot_mismatch", "raw_index_mismatch")
                           for name in list(RAW_MARKERS)[2:])
        if any(error not in recoverable for error in errors):
            return report(errors, "final_staged_result")
        try:
            errors = apply_controlled_finish(receipt_name, digest_name)
        except (OSError, RuntimeError, ValueError, TypeError, AttributeError, UnicodeError) as exc:
            errors = [f"fresh_controlled_finish_failed={exc}"]
        if not errors:
            errors = common() + check_raw(list(RAW_MARKERS)[2:]) + check_index()
            errors += staging("staged", receipt_name, digest_name) + checkpoint_errors()
        return report(errors, "final_staged_result")

    passed = current_pass()
    allow = stage_body or receipt or digest or passed is not None
    errors = common(allow) + check_raw(list(RAW_MARKERS)[2:]) + check_index()
    errors += checkpoint_errors()
    if mode == "--before-stage":
        errors += staging("before")
        if not stage_body:
            errors += unexecuted_errors()
        if errors:
            return report(errors, "final_pre_stage_result")
        if passed is None:
            print("current_evidence_valid=false controlled_finish_required=true")
            print("final_pre_stage_result=READY")
        else:
            print("final_pre_stage_result=PASS")
        return 0

    receipt_name = digest_name = None
    if passed is not None:
        binding = load_manifest().get("staged_receipt", {})
        receipt_name, digest_name = binding.get("path"), binding.get("sha256")
    errors += staging("staged", receipt_name, digest_name)
    if pending:
        if passed is not None:
            errors.append("fresh_receipt_pending_after_pass_forbidden")
        if errors:
            return report(errors, "final_staged_result")
        print("final_staged_receipt_pending=true")
        print("current_evidence_valid=false")
        print("final_staged_result=NOT_RUN")
        return 0
    if not receipt_name or not digest_name:
        errors.append("fresh_staged_receipt_required")
    if errors:
        return report(errors, "final_staged_result")
    try:
        errors.extend(apply_controlled_finish(receipt_name, digest_name))
    except (OSError, RuntimeError, ValueError, TypeError, AttributeError, UnicodeError) as exc:
        errors.append(f"fresh_controlled_finish_failed={exc}")
    if not errors:
        errors = common() + check_raw(list(RAW_MARKERS)[2:]) + check_index()
        errors += staging("staged", receipt_name, digest_name) + checkpoint_errors()
    return report(errors, "final_staged_result")


def final_gate(arguments):
    from closeout_checks import check_index, check_raw, common, staging
    from closeout_config import FRESH_RUN, RAW_MARKERS, report
    from closeout_manifest import require_current_pass
    if FRESH_RUN:
        return fresh_final_gate(arguments)
    if len(arguments) != 1 or arguments[0] not in ("--before-stage", "--staged"):
        print("error=final_requires_exactly_one_of_--before-stage_or_--staged")
        print("final_argument_result=FAIL")
        return 2
    errors = common() + check_raw(list(RAW_MARKERS)[2:]) + check_index()
    errors += require_current_pass()
    stage_mode = "before" if arguments[0] == "--before-stage" else "staged"
    errors += staging(stage_mode)
    label = "final_staged_result" if stage_mode == "staged" else "final_pre_stage_result"
    return report(errors, label)
