"""Pure cancellation and recovery transitions for the process supervisors.

No function in this module observes or mutates a process, descriptor, clock, or
exception.  Callers supply snapshots and apply the returned decision exactly.
"""
import signal

TERMINATE_PHASE = 1
KILL_PHASE = 2
PIDFD_MODE = "pidfd"
NUMERIC_MODE = "numeric-before-ambiguity"


def initial_cleanup(terminate, now, grace):
    """Return ``(phase, signal, escalation_deadline)`` for one cleanup pass."""
    phase = TERMINATE_PHASE if terminate else KILL_PHASE
    number = signal.SIGTERM if terminate else signal.SIGKILL
    return phase, number, now + grace


def escalate_cleanup(phase, number, deadline, now):
    """Escalate only an expired TERM phase; all other transitions are identity."""
    if phase == TERMINATE_PHASE and now >= deadline:
        return KILL_PHASE, signal.SIGKILL
    return phase, number


def cancellation_action(body):
    """Body inners accept SIGTERM; staged inners accept control-pipe EOF."""
    return "pidfd-term" if body else "close-control"


def poll_delay(remaining, interval):
    """Bound a cancellation/recovery sleep without extending its deadline."""
    return min(interval, max(0.0, remaining))


def recovery_wait_mode(state):
    """Select the sole legal wait family from an immutable ownership snapshot."""
    if state.get("raw_pid_wait_allowed"):
        return NUMERIC_MODE
    return PIDFD_MODE


def recovery_requested(terminal_status):
    """Unknown terminal ownership requires cancellation and pidfd recovery."""
    return terminal_status is None


def cleanup_finished(empty):
    """Only an empty owned-child proof can end a kill/wait/reap loop."""
    return bool(empty)
