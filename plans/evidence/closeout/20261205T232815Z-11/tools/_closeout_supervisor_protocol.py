"""Pure validation of the strict supervisor result wire format."""
import json
import re


def _invalid(cause=None):
    error = RuntimeError("run_body_supervisor_result_invalid")
    if cause is not None:
        error.__cause__ = cause
    return error


def decode_result(data):
    """Decode one bounded ASCII result without performing any process operation."""
    try:
        result = json.loads(data.decode("ascii"))
    except (ValueError, UnicodeError) as exc:
        raise _invalid(exc) from exc
    if not isinstance(result, dict) or set(result) - {"returncode", "timed_out", "error"}:
        raise _invalid()
    if "error" in result:
        if (set(result) != {"error"} or type(result["error"]) is not str or
                not re.fullmatch(r"[a-z0-9_]+", result["error"])):
            raise _invalid()
        raise RuntimeError(result["error"])
    if (set(result) != {"returncode", "timed_out"} or
            type(result["returncode"]) is not int or
            not -128 <= result["returncode"] <= 255 or
            type(result["timed_out"]) is not bool):
        raise _invalid()
    return result["returncode"], result["timed_out"]
