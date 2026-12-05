#!/usr/bin/env python3
"""Pure manifest lifecycle rules; PASS requires separate sealed-finish proof."""

STATE_FIELDS = ("state", "result", "run_valid", "current_evidence_valid", "stale")


def planned_manifest_state():
    """The only state an initializer may persist before executing a body."""
    return {"state": "planned", "result": "not_executed", "run_valid": False,
            "current_evidence_valid": False, "stale": True}


def initialized_manifest_state():
    """Equivalent explicit non-PASS spelling accepted from schema-v2 runs."""
    return {"state": "initialized", "execution_state": "not_started",
            "result": "not_run", "run_valid": False,
            "current_evidence_valid": False, "stale": True}


def passed_manifest_state():
    """State values allowed only after the final attempt is successfully sealed."""
    return {"state": "executed", "result": "pass", "run_valid": True,
            "current_evidence_valid": True, "stale": False}


def failed_manifest_state(interrupted=False):
    """Failure and interruption never retain a current or valid PASS claim."""
    return {"state": "interrupted" if interrupted else "executed",
            "result": "not_executed" if interrupted else "fail",
            "run_valid": False, "current_evidence_valid": False, "stale": True}


def state_matches(data, expected):
    return all(data.get(key) is value if isinstance(value, bool)
               else data.get(key) == value for key, value in expected.items())


def is_current_pass(data):
    return isinstance(data, dict) and state_matches(data, passed_manifest_state())


def manifest_state_errors(data):
    if not isinstance(data, dict):
        return ["manifest_state_not_object"]
    candidates = (planned_manifest_state(), initialized_manifest_state(),
                  passed_manifest_state(), failed_manifest_state(),
                  failed_manifest_state(interrupted=True))
    if any(state_matches(data, expected) for expected in candidates):
        return []
    errors = []
    states = {"planned", "initialized", "executed", "interrupted"}
    if data.get("state") not in states:
        errors.append(f"manifest_state_invalid={data.get('state')!r}")
    results = {"not_executed", "not_run", "pass", "fail"}
    if data.get("result") not in results:
        errors.append(f"manifest_result_invalid={data.get('result')!r}")
    for key in ("run_valid", "current_evidence_valid", "stale"):
        if type(data.get(key)) is not bool:
            errors.append(f"manifest_{key}_not_boolean")
    if not errors:
        errors.append("manifest_state_transition_inconsistent")
    return errors


def finish_proof_errors(data, finish_errors=None):
    """Reject self-declared PASS unless the sealed final attempt also passes."""
    errors = manifest_state_errors(data)
    if is_current_pass(data):
        if finish_errors is None:
            errors.append("manifest_pass_finish_proof_missing")
        else:
            errors.extend(f"manifest_pass_without_successful_finish={error}"
                          for error in finish_errors)
    return errors
