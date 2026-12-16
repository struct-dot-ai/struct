"""Lower verified SIL to immutable boundary plans, without installing hooks.

``lower(compiled)`` consumes a native CompiledDefinition. ``load_artifact(bytes)`` delegates
downloaded artifact parsing and validation to native code, preserving stored identities without
assigning replacements. Neither path evaluates Python expressions or imports the server-only
``sil`` facade. Paired lifecycles and telemetry emission are separate.
Import is inert; a missing extension produces a refusal when called.
"""

from __future__ import annotations

from dataclasses import dataclass
from importlib import import_module
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ._native import BoundaryPlan, CompiledDefinition


@dataclass(frozen=True)
class PlanResult:
    plan: BoundaryPlan | None
    reason: str | None


def lower(compiled: CompiledDefinition) -> PlanResult:
    """Prepare an independent or paired boundary plan, or return a refusal.

    Never affect the host application.
    """
    try:
        native = import_module("struct_sdk_native._native")
        return PlanResult(native.lower_boundary_plan(compiled), None)
    except ImportError:
        return PlanResult(None, "unsupported_capability")
    except ValueError as error:
        reason = error.args[0] if type(error) is ValueError and error.args else None
        if type(reason) is str and reason in (
            "limit_exceeded",
            "unsupported_capability",
            "invalid_plan",
        ):
            return PlanResult(None, reason)
        return PlanResult(None, "plan_failed")
    except BaseException:  # noqa: BLE001 — internal instrumentation must fail open
        return PlanResult(None, "plan_failed")


def load_artifact(artifact: bytes) -> PlanResult:
    """Validate and lower a downloaded sil-definition/1; preserve every stored identity."""
    return _load("load_artifact_plan", artifact)


def _load(function: str, document: bytes) -> PlanResult:
    try:
        native = import_module("struct_sdk_native._native")
        return PlanResult(getattr(native, function)(document), None)
    except ImportError:
        return PlanResult(None, "unsupported_capability")
    except ValueError as error:
        reason = error.args[0] if type(error) is ValueError and error.args else None
        return PlanResult(
            None,
            reason
            if reason in ("invalid_plan", "limit_exceeded", "unsupported_capability")
            else "plan_failed",
        )
    except BaseException:  # noqa: BLE001 — instrumentation always fails open
        return PlanResult(None, "plan_failed")
