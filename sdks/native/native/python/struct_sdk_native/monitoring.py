"""Internal physical hooks for already-selected function code on CPython 3.12.

This primitive runs validated plans through the native read/condition/action evaluator. It does
not lower SIL, pair invocations, arbitrate span regions, emit telemetry or manage desired-state
updates. A caller supplies the exact code generation from structural selection and prepared reads
or a native BoundaryPlan; installation revalidates the live declaration.

The consumer is an internal synchronous SDK seam, called only with owned scalar outcomes. It must
not export or block. All consumer failures, including BaseException, are contained by native code.
Nothing imports native code, claims a tool ID, or registers a callback at module import time.
"""

from __future__ import annotations

import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from importlib import import_module
from threading import Lock
from types import CodeType
from typing import TYPE_CHECKING, Any, Literal, cast
from uuid import uuid4
from weakref import WeakSet

if TYPE_CHECKING:
    from ._native import (
        BoundaryCapture,
        BoundaryFaults,
        BoundaryMonitor,
        BoundaryPlan,
        Journal,
        LifecycleMonitor,
    )

Event = Literal["enter", "return", "unwind"]

# `sys.monitoring.free_tool_id` clears the tool's callbacks and events from 3.14 on.
FREE_CLEARS_CALLBACKS = sys.version_info >= (3, 14)

# Moves each time any lifecycle in this process puts other code on a function: an interior
# rewrite or its undo. Every lifecycle hooking that function then needs its masks on the new
# code object, so each one compares this with the value at its last mask synchronization.
_code_changes = [0]


def code_changes() -> int:
    return _code_changes[0]


def code_changed() -> None:
    _code_changes[0] += 1


# Every lifecycle's code owner. While any of them has rewritten code on a function, a mask change
# queued for that function's original code says nothing about the rewritten code it runs.
_rewriters: WeakSet[Any] = WeakSet()


def rewriter_created(owner: Any) -> None:
    _rewriters.add(owner)


def rewrites_live() -> bool:
    """Whether any lifecycle in this process has a rewrite staged or installed now."""
    return any(owner.active or owner.staged for owner in list(_rewriters))


@dataclass(frozen=True)
class BoundaryRead:
    """One prepared scalar read: args:name, locals:name, result or exception.<field>."""

    name: str
    root: str
    path: tuple[tuple[str, str], ...]
    type: Literal["bool", "int", "float", "str"]


@dataclass(frozen=True)
class BoundaryRequest:
    """A structurally selected target's code generation and independent boundary reads.

    ``code_generation`` is SelectionReport.target.code_generation in this process, never an
    address from configuration. Independent plans can share one physical code hook.
    """

    module: str
    symbol: str
    code_generation: tuple[int, int]
    reads: Mapping[Event, Sequence[BoundaryRead]]


@dataclass(frozen=True)
class PlannedBoundary:
    """A validated native plan plus the selected live code identity. No lifecycle ownership."""

    plan: BoundaryPlan
    code_generation: tuple[int, int]


class Installation:
    """Owns one physical installation; callers must call remove(), including after failure.

    Claim only unoccupied general-purpose IDs 3 or 4, preserving debugger/coverage/profiler and
    optimizer IDs. Never reuse an occupied ID, even when its name looks like Struct. A failed
    cleanup retains an inert handle for a later remove() retry. The ID stays claimed while our
    callbacks or local masks might remain; a pending post-free restoration (3.14) leaves it
    unclaimed. No tracing fallback or exit hook.
    """

    def __init__(self) -> None:
        self.tool_id: int | None = None
        self.reason: str | None = None
        self._name = f"struct-sdk-native:{uuid4().hex}"
        self._monitor: BoundaryMonitor | LifecycleMonitor | None = None
        self._api: Any = None
        self._callbacks: dict[int, Any] = {}
        self._restore: dict[int, Any] = {}
        # Foreign callbacks this operation put back, which 3.14's free_tool_id clears again.
        self._restored: dict[int, Any] = {}
        # The ID was freed but some of `_restored` is not back on it yet: removal must retry.
        self._freed = False
        # Every code object a mask was attempted on, by identity: code equality is structural.
        # The value keeps the object alive, so its address can't be reused while journaled.
        # Native (`masks.rs:Journal`), so journaling a code makes no Python object; made when
        # `install` first loads the native module, so a fallback wheel still constructs this.
        self._codes: Journal | dict[int, Any] = {}
        self._global = False
        self._throws = False
        self._operation = Lock()
        self._cancellation = object()
        self._install_token: object | None = None
        self._faults: BoundaryFaults | None = None
        self._lifecycle_ready = False
        # Whether the last lifecycle synchronization set every mask it was asked to.
        self.masks_synchronized = False

    def _after_in_child(self) -> None:
        """Disarm only; defer audit hooks and physical cleanup to explicit child init."""
        # The vanished parent thread may have owned this operation lock.
        self._operation = Lock()
        self._cancellation = object()
        self._install_token = None
        self._lifecycle_ready = False

    @property
    def faults(self) -> int:
        return self._faults.value if self._faults is not None else 0

    def _owns_tool(self) -> bool:
        return (
            self.tool_id is not None
            and cast("str | None", self._api.get_tool(self.tool_id)) == self._name
        )

    def _check_owner(self, *, staging: bool = True) -> None:
        if (
            staging and self._install_token is not self._cancellation
        ) or not self._owns_tool():
            raise RuntimeError("installation interrupted")

    @property
    def _journal(self) -> Journal:
        """The native journal, which `install` makes before any mask is set."""
        codes = self._codes
        assert not isinstance(codes, dict), "install makes the journal before any mask"
        return codes

    def install(
        self,
        requests: Sequence[BoundaryRequest | PlannedBoundary],
        consumer: Callable[[BoundaryCapture], None],
    ) -> bool:
        """Stage inert hooks, then recheck live code and activate. False records a refusal.

        No update-in-place semantics: remove an existing handle before using it again. This
        avoids introducing dispatch-generation or paired-invocation lifecycle behavior here.
        """
        token = self._cancellation
        if not self._operation.acquire(blocking=False):
            return False
        try:
            if self._monitor is not None or self.tool_id is not None:
                self.reason = "already_installed"
                return False
            self._install_token = token
            return self._install(requests, consumer)
        finally:
            self._operation.release()

    def _install(
        self,
        requests: Sequence[BoundaryRequest | PlannedBoundary],
        consumer: Callable[[BoundaryCapture], None],
        monitor: LifecycleMonitor | None = None,
    ) -> bool:
        succeeded = False
        self.reason = None
        try:
            if not requests and monitor is None:
                self.reason = "invalid_plan"
                return False
            self._api = getattr(sys, "monitoring", None)
            if self._api is None:
                self.reason = "unsupported_capability"
                return False
            native = import_module("struct_sdk_native._native")
            if isinstance(self._codes, dict):
                self._codes = native.Journal()
            if self._faults is None:
                self._faults = native.BoundaryFaults()
            prepared = []
            for request in requests:
                if isinstance(request, BoundaryRequest):
                    plan = native.BoundaryPlan(
                        request.module,
                        request.symbol,
                        [
                            (
                                event,
                                [(r.name, r.root, list(r.path), r.type) for r in reads],
                            )
                            for event, reads in request.reads.items()
                        ],
                    )
                else:
                    plan = request.plan
                prepared.append((plan, request.code_generation))
            self._monitor = monitor or native.BoundaryMonitor(
                prepared, consumer, self._faults
            )
            for tool in (3, 4):
                if self._api.get_tool(tool) is not None:
                    continue
                try:
                    self._api.use_tool_id(tool, self._name)
                except ValueError:
                    # Another installer won the claim after get_tool; do not touch its state.
                    continue
                self.tool_id = tool
                break
            if self.tool_id is None:
                self.reason = "tool_unavailable"
                return False
            self._check_owner()
            if self._api.get_events(self.tool_id):
                self.reason = "tool_not_clean"
                return False
            events = self._api.events
            assert self._monitor is not None
            callbacks: list[tuple[int, Any]] = [
                (events.PY_START, self._monitor.on_enter),
                (events.PY_RETURN, self._monitor.on_return),
                (events.PY_UNWIND, self._monitor.on_unwind),
            ]
            if monitor is not None:
                # Only the lifecycle tracks an invocation across suspension. These stay inert
                # until a span pair on a generator that gives context back at item yields needs them.
                callbacks += [
                    (events.PY_RESUME, monitor.on_resume),
                    (events.PY_YIELD, monitor.on_yield),
                    (events.PY_THROW, monitor.on_throw),
                ]
            for event, callback in callbacks:
                self._check_owner()
                # Record before calling: a fault after a successful registration still rolls back.
                self._callbacks[event] = callback
                previous = self._api.register_callback(self.tool_id, event, callback)
                # The audit hook runs BEFORE CPython replaces the callback. It can reclaim
                # the slot; preserve the actual displaced value before checking ownership.
                if previous is not None or not self._owns_tool():
                    self._restore[event] = previous
                    if monitor is None:
                        self._monitor.deactivate()
                    self._restore_callback(event)
                    self.reason = (
                        "tool_not_clean" if self._owns_tool() else "tool_ownership_lost"
                    )
                    return False
                self._check_owner()
            for code, enter, returned in self._monitor.local_events:
                self._check_owner()
                if self._api.get_local_events(self.tool_id, code):
                    self.reason = "tool_not_clean"
                    return False
                mask = (events.PY_START if enter else 0) | (
                    events.PY_RETURN if returned else 0
                )
                if mask:
                    self._codes[id(code)] = code
                    self._api.set_local_events(self.tool_id, code, mask)
            if self._monitor.has_unwind:
                self._check_owner()
                self._global = True
                self._api.set_events(self.tool_id, events.PY_UNWIND)
            self._check_owner()
            if not self._monitor.activate():
                self.reason = "code_changed"
                return False
            succeeded = True
            self._lifecycle_ready = monitor is not None
            return True
        except BaseException as error:  # noqa: BLE001 — instrumentation must fail open
            # Do not format an exception supplied by a host audit hook or a broken dependency.
            reason = error.args[0] if type(error) is ValueError and error.args else None
            known = {
                "code_changed",
                "invalid_plan",
                "unsupported_capability",
                "parameter_not_found",
                "operation_ambiguous",
            }
            self.reason = (
                reason if type(reason) is str and reason in known else "install_failed"
            )
            return False
        finally:
            if not succeeded:
                # An externally owned lifecycle has not committed any logical admission yet.
                # Preserve it for retry after a temporary tool/registration failure.
                self._remove(deactivate=monitor is None)

    def _install_lifecycle(self, monitor: LifecycleMonitor) -> bool:
        """Reuse the same ownership journal for the native dispatch engine."""
        token = self._cancellation
        if not self._operation.acquire(blocking=False):
            return False
        try:
            # Lifecycle activate() only makes the process-ownership and cancellation checks;
            # commit opens admission.
            # Check under the operation lock so completed shutdown cannot be followed by
            # a stale activation allocating fresh hooks. In-progress staging keeps cleanup
            # incomplete until its journal can be removed.
            if not monitor.activate():
                self.reason = "superseded"
                return False
            if self._lifecycle_ready:
                return self._monitor is monitor
            if (
                self._monitor is not None or self.tool_id is not None
            ) and not self._remove(deactivate=False):
                return False
            self._install_token = token
            return self._install([], lambda _: None, monitor)
        finally:
            self._operation.release()

    def _sync_lifecycle(
        self,
        generation: int | None = None,
        expected_codes: list[tuple[CodeType, CodeType]] | None = None,
        committed_codes: list[CodeType] | None = None,
        *,
        full: bool = True,
    ) -> bool:
        """Stage the union of prepared/current/draining code, then commit coherently.

        No logical admission opens until every required mask exists. Partial additions are
        harmless gated hooks and stay journaled for cleanup. Existing draining hooks survive.

        In full, every hooked code's mask is read and set, and the rest pruned. Otherwise only
        the codes native queued since the last synchronization are: the caller has checked that
        the masks were left as that one set them, and that no code was rewritten since, so the
        rewritten code a function runs is already hooked.
        """
        if not self._operation.acquire(blocking=False):
            return False
        committed = False
        try:
            self.masks_synchronized = False
            monitor = self._monitor
            if monitor is None or not self._lifecycle_ready:
                return False
            self.reason = None
            self._check_owner()
            lifecycle = cast("LifecycleMonitor", monitor)
            if not full:
                if not self._apply_mask_changes(lifecycle):
                    return False
                if generation is not None:
                    self._check_owner()
                    published = (
                        lifecycle.commit(generation, expected_codes)
                        if expected_codes is not None
                        else lifecycle.commit(generation)
                    )
                    if not published:
                        self.reason = "superseded"
                        return False
                    committed = True
                    # Codes the commit retired, unless an admitted call still runs them.
                    if not self._apply_mask_changes(lifecycle):
                        return committed
                self._check_owner()
                self.masks_synchronized = True
                return True
            # Every code native hooks, each set and read back in one native loop; it supersedes
            # whatever was queued before it.
            tool = cast("int", self.tool_id)
            reason, suspending = lifecycle.synchronize_masks(
                self._api, tool, self._journal, self._check_owner, committed_codes or []
            )
            # Codes the call released can run weak reference callbacks once it returns.
            self._check_owner()
            if reason is not None:
                self.reason = reason
                return False
            self._throw_events(suspending)
            self._check_owner()
            if generation is not None:
                published = (
                    lifecycle.commit(generation, expected_codes)
                    if expected_codes is not None
                    else lifecycle.commit(generation)
                )
                if not published:
                    self.reason = "superseded"
                    return False
                committed = True
                lifecycle.settle_masks(self._api, tool, self._journal, self._check_owner)
            # Commit may deliver expiry notifications that transfer the tool slot.
            self._check_owner()
            self.masks_synchronized = True
            return True
        except BaseException:  # noqa: BLE001 — preserve host behavior and retry cleanup
            try:
                ownership_lost = not self._owns_tool()
            except BaseException:  # noqa: BLE001 — an unverifiable slot cannot stay active
                ownership_lost = True
            if ownership_lost:
                self._lifecycle_ready = False
                self.reason = "tool_ownership_lost"
                if self._monitor is not None:
                    self._monitor.deactivate()
                return False
            self.reason = "cleanup_pending" if committed else "install_failed"
            # Publication already succeeded; excess inert masks do not revoke that result.
            return committed
        finally:
            self._operation.release()

    def _apply_mask_changes(self, lifecycle: LifecycleMonitor) -> bool:
        """Set or clear the mask of each code native queued, and nothing else: one native loop."""
        tool = cast("int", self.tool_id)
        reason, yielding = lifecycle.apply_mask_changes(
            self._api, tool, self._journal, self._check_owner
        )
        # Codes the call released can run weak reference callbacks once it returns.
        self._check_owner()
        self._throw_events(yielding)
        # A wrapped `set_events` can hand the slot over too.
        self._check_owner()
        if reason is not None:
            self.reason = reason
            return False
        return True

    def _throw_events(self, needed: bool) -> None:
        """PY_THROW has no per-code mask. Once a code has yield and resume hooks it stays on
        until removal, like PY_UNWIND; the native callback returns for unrelated code after one
        index lookup. Recorded only after it took effect, so a refused change is retried."""
        if needed and not self._throws:
            self._check_owner()
            events = self._api.events
            self._api.set_events(self.tool_id, events.PY_UNWIND | events.PY_THROW)
            self._throws = True

    def _lifecycle_intact(self) -> bool:
        """The constant-time part of ``_sync_lifecycle``: the hooks are staged and the slot is ours.

        It reads no mask. ``Lifecycle.drain`` uses it to skip a synchronization that has nothing
        to change; anything else here sends it through ``_sync_lifecycle``, which records why.
        """
        try:
            return (
                self._monitor is not None
                and self._lifecycle_ready
                and self._install_token is self._cancellation
                and self._owns_tool()
            )
        except BaseException:  # noqa: BLE001 — an unverifiable slot takes the full path
            return False

    def _restore_after_free(self) -> None:
        # 3.14's free_tool_id also clears the callbacks this operation put back. Leave them on
        # the free ID, as 3.12 and 3.13 do. A raise keeps the rest for the next `remove()`; a
        # tool that has claimed the ID meanwhile keeps its own state.
        if not FREE_CLEARS_CALLBACKS:
            return
        for event in list(self._restored):
            if self._api.get_tool(self.tool_id) is not None:
                return
            self._api.register_callback(self.tool_id, event, self._restored[event])
            del self._restored[event]

    def _restore_callback(self, event: int) -> None:
        self._api.register_callback(self.tool_id, event, self._restore[event])
        self._restored[event] = self._restore.pop(event)
        self._callbacks.pop(event, None)

    def remove(self) -> bool:
        """Close the capture gate first, then undo our exact masks and callbacks. Retryable.

        No invocation tracking is retained by this primitive. Calls already running in the
        application continue normally, and their subsequent boundaries perform no reads.
        """
        # Publish cancellation even before staging has constructed its native monitor.
        self._cancellation = object()
        monitor = self._monitor
        if monitor is not None:
            try:
                monitor.deactivate()
            except BaseException:  # noqa: BLE001 — native failure must remain contained
                return False
        if not self._operation.acquire(blocking=False):
            return False
        try:
            return self._remove()
        finally:
            self._operation.release()

    def _remove(self, *, deactivate: bool = True) -> bool:
        """Clean up while owning the operation lock, including an installer's rollback."""
        cleaned = True
        try:
            # An install may have completed between remove's first snapshot and lock claim.
            self._lifecycle_ready = False
            if deactivate and self._monitor is not None:
                self._monitor.deactivate()
            if self.tool_id is not None and self._freed:
                self._restore_after_free()
            elif self.tool_id is not None:
                if not self._owns_tool():
                    # Undo only a displaced callback from our exact interrupted operation.
                    # Never clear a new owner's masks or free its ID. Repeated hostile takeover
                    # cannot be made atomic with this public API; retain unresolved state.
                    self.reason = "tool_ownership_lost"
                    for event in list(self._restore):
                        self._restore_callback(event)
                    cleaned = not (self._callbacks or self._codes or self._global)
                else:
                    if self._global:
                        try:
                            self._api.set_events(self.tool_id, 0)
                            self._global = self._throws = False
                        except BaseException:  # noqa: BLE001 — keep teardown retryable and silent
                            cleaned = False
                    for identity, code in list(self._codes.items()):
                        try:
                            self._check_owner(staging=False)
                            self._api.set_local_events(self.tool_id, code, 0)
                            self._codes.pop(identity, None)
                        except BaseException:  # noqa: BLE001 — keep teardown retryable and silent
                            cleaned = False
                    for event in list(self._callbacks):
                        try:
                            self._check_owner(staging=False)
                            if event in self._restore:
                                self._restore_callback(event)
                            else:
                                previous = self._api.register_callback(
                                    self.tool_id, event, None
                                )
                                if (
                                    previous is not None
                                    and previous is not self._callbacks[event]
                                ):
                                    # Initial registration may have raised BEFORE replacing an
                                    # existing callback. Do not erase it during rollback.
                                    self._restore[event] = previous
                                    self._restore_callback(event)
                                else:
                                    del self._callbacks[event]
                        except BaseException:  # noqa: BLE001 — keep teardown retryable and silent
                            cleaned = False
                    if cleaned:
                        self._check_owner(staging=False)
                        self._api.free_tool_id(self.tool_id)
                        self._freed = True
                        self._restore_after_free()
            if cleaned:
                self._monitor = None
                self.tool_id = None
                self._codes.clear()
                self._callbacks.clear()
                self._restore.clear()
                self._restored.clear()
                self._freed = False
                self._global = self._throws = False
            return cleaned
        except BaseException:  # noqa: BLE001 — keep teardown retryable and silent
            return False
