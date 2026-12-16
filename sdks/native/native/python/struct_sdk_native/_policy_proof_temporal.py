"""Reference bytecode for Temporal's workflow check, for the native capture-policy proof.

Separate from `_policy_proof` because the compiler emits a different attribute load for a name
bound by `import`, so the reference must import `asyncio` as `temporalio.workflow` does. Only
imported once `temporalio.workflow` is loaded.
"""

from __future__ import annotations

import asyncio
from typing import Any

_Runtime: Any = None


def _in_workflow() -> bool:
    return _Runtime.maybe_current() is not None


def _in_workflow_documented() -> bool:
    """Reference."""
    return _Runtime.maybe_current() is not None


def _maybe_current() -> Any:
    try:
        return getattr(asyncio.get_running_loop(), "__temporal_workflow_runtime", None)
    except RuntimeError:
        return None


def _maybe_current_documented() -> Any:
    """Reference."""
    try:
        return getattr(asyncio.get_running_loop(), "__temporal_workflow_runtime", None)
    except RuntimeError:
        return None


# Temporal 1.11 and 1.12: no guard, so a thread with no running loop raises `RuntimeError`.
def _maybe_current_unguarded() -> Any:
    return getattr(asyncio.get_running_loop(), "__temporal_workflow_runtime", None)


def _maybe_current_unguarded_documented() -> Any:
    """Reference."""
    return getattr(asyncio.get_running_loop(), "__temporal_workflow_runtime", None)
