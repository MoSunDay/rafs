"""Failure construction that cannot hide the operation which triggered cleanup."""
from closeout_execution_snapshot import safe_exception_repr


def failure(message, cause=None):
    error = RuntimeError(message)
    if cause is not None:
        error.__cause__ = cause
    return error


def nested_cleanup_error(message, original, cleanup):
    """Make cleanup the cause without rendering an arbitrary exception unsafely."""
    error = failure(message, cleanup)
    error.add_note(
        f"original failure preserved during cleanup: {safe_exception_repr(original)}")
    return error


def errors_failure(message, errors):
    """Retain secondary interrupts/faults as bounded diagnostic notes."""
    error = failure(message, errors[0])
    for secondary in errors[1:]:
        error.add_note(f"additional cleanup failure: {safe_exception_repr(secondary)}")
    return error


def preserve_original_error(cleanup, original):
    """Keep the operation visible when an explicit cleanup cause hides context."""
    cleanup.add_note(
        f"original operation failure preserved during cleanup: {safe_exception_repr(original)}")
    return cleanup
