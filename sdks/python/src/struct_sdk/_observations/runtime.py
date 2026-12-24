"""One process's public SDK Observation lifetime.

Network polling, discovery and installation run off the application path. Received config,
installed generations and export outcomes remain separate facts. The compact ring holds events,
spans and span updates; health records wait in its health lane for a sender of their own. Metric
tables use a separate handoff to the data sender. Health uses Struct's OTel logs path only until the native sink first accepts a pass.
"""

from __future__ import annotations

import contextlib
import functools
import logging
import os
import sys
import threading
import time
import uuid
import weakref
from collections.abc import Callable, Mapping
from typing import Any, TYPE_CHECKING, cast

from struct_sdk import core
from struct_sdk._observations.config import Disabled, ReceivedConfig
from struct_sdk._observations.health import ObservationHealth
from struct_sdk._observations.outputs import CodeTarget, output_binding
from struct_sdk._observations.poller import (
    ObservationConfigClient,
    can_read_configuration,
    resolve_poll_interval_seconds,
    scope_from_resource,
)
from struct_sdk._observations.self_metrics import ObservationMetrics

if TYPE_CHECKING:
    from struct_sdk_native._native import LifecycleRecord, Requests
    from struct_sdk_native.lifecycle import Lifecycle


def _no_python_output(record: LifecycleRecord) -> None:
    """The native lifecycle's consumer. Every Observation output is native, so a record that
    reaches Python has nothing left to emit: a binding's events native refused, say, which are
    not captured (their Observation reports `encoding_unavailable`)."""


def _span_reset(events: Any) -> Callable[[int], bool]:
    """After a fork: resets the context the parent's open Observation spans set, natively, where
    it is still current on the calling thread. The inherited owner never ends those spans, and the
    child's table never accepts their handles. Spans set on threads the child doesn't have (any
    but the surviving thread) are dropped. False while some are left (set on the forking thread
    when another thread calls, or under a newer host context): the inherited hooks call again at
    each return or unwind on the forking thread until none is. Struct's own failure counts as
    done; the host's own exception goes on, unchanged."""

    def reset(surviving_thread: int) -> bool:
        if events is None:
            return True
        left = 0
        caught: BaseException | None = None
        try:
            left = events.native.reset_spans_after_fork(surviving_thread)
        except BaseException as error:  # noqa: BLE001 - classified below
            caught = error
        if caught is not None:
            # Classified here, after the except block, where the exception the thread handles is
            # the host's own again.
            native = _native_module()
            if not isinstance(caught, Exception) or (
                native is not None and native.is_host_exception(caught)
            ):
                raise caught
            core._contain_logged(functools.partial(_reraise, caught), site="observations.spans.fork")
            return True
        return left == 0

    return reset


def _reraise(error: BaseException) -> None:
    raise error


# Passes in a row the controller runs at once while each leaves work, before waiting its tick.
_QUICK_PASSES = 8
# The clock a failing pass's backoff is read from (`ObservationRuntime._back_off`).
_monotonic = time.monotonic


class _Pass:
    """The controller's side of one native pass (`Installer.step`): the pass's inputs, and what
    native asks of Python: each stop, health report and expired overlay membership, one at a time
    once selection completes, and, a slice at a time, the lifecycle's prepare and activate,
    layout documents for mixed and paired events, expiries and whether delivery is idle.
    Native takes the configuration, fences, lowers, discovers, selects, slices, paces, keeps
    each binding's key, and registers event layouts and span and metric outputs.
    Nothing here calls back into the installer, which the pass borrows throughout.
    """

    __slots__ = (
        "_clock",
        "_config",
        "_deadline",
        "_expiring",
        "_expiry",
        "_owner",
        "_pace",
        "definitions",
        "live_owners",
        "native_only",
        "new_scope",
        "observations",
        "overlays_changed",
        "overlays_unsent",
        "owe_overlays",
        "scope",
    )

    def __init__(
        self,
        owner: ObservationRuntime,
        config: ReceivedConfig,
        expiry: Any,
        pace: Any,
        *,
        changed: bool,
        new_scope: bool,
        overlays_changed: bool,
        owe_overlays: bool,
        live_owners: set[str],
        clock: Any,
        deadline: float | None,
    ) -> None:
        self._owner = owner
        self._config = config
        self._clock = clock
        self._deadline = deadline
        # Overlays selection found expired, each with the Observations it held, in the order
        # first seen: reported once the pass is over (`report_expired`).
        self._expiring: dict[str, tuple[int, dict[str, None]]] = {}
        self._expiry = expiry
        self._pace = pace
        # The configuration's records, when it changed since the last pass.
        self.observations = config.observations if changed else None
        self.definitions = config.definitions if changed else None
        self.new_scope = new_scope
        self.overlays_changed = overlays_changed
        self.owe_overlays = owe_overlays
        self.live_owners = live_owners
        # Events native emits are installed with no Python binding: they go only to Struct,
        # whatever the host's logging policy.
        self.native_only = owner._native_events is not None
        self.scope = config.scope.incarnation
        sent = owner._overlays_sent
        self.overlays_unsent = sent is not config.overlays and sent != config.overlays

    def received(self) -> None:
        """Native holds this configuration and what the clock made due: count them, and the
        deadline the pass now waits for, as taken. Not before, so a pass that fails first (the
        clock raising, say) sends them again, and an overlay deadline already passed is still owed."""
        owner, config = self._owner, self._config
        if self.new_scope:
            owner._expired.clear()
        owner._expired = {
            key: value for key, value in owner._expired.items() if key in config.overlays
        }
        owner._config = config
        owner._clock_used = self._clock
        owner._deadline = self._deadline

    def stop(self, observation_id: str, incarnation: str, stop_serial: int) -> None:
        assert self._owner.lifecycle is not None
        self._owner.lifecycle.stop(observation_id, incarnation, stop_serial)

    def health(
        self,
        condition: str,
        phase: str | None,
        code: str | None,
        reason: str | None,
        identifier: str | None,
        detail: tuple[str, str] | None = None,
    ) -> None:
        """A health report or recovery native's selection decided: a report always carries a
        code; a recovery (no phase) none."""
        health = self._owner.health
        assert health is not None
        if phase is None:
            health.recover(condition)
            return
        health.report(
            condition, code=cast("str", code), reason=reason, observation_id=identifier or "", detail=detail
        )

    def expired(self, identifier: str, owner_id: str) -> None:
        """An overlay membership whose deadline passed: its overlay is reported once per expiry,
        with every Observation it held, each once (`report_expired`)."""
        overlay = self._config.overlays.get(owner_id)
        expiry_generation = overlay.expiry_generation if overlay is not None else 0
        if self._owner._expired.get(owner_id) != expiry_generation:
            self._expiring.setdefault(owner_id, (expiry_generation, {}))[1][identifier] = None

    def report_expired(self) -> None:
        """Each overlay selection found expired, reported once with the Observations it held,
        however the pass ended."""
        owner = self._owner
        assert owner.health is not None
        for owner_id, (expiry_generation, identifiers) in self._expiring.items():
            self._pace()
            owner.health.report(
                "owner:" + owner_id, code="expired", observation_ids=list(identifiers)
            )
            owner._expired[owner_id] = expiry_generation
        self._expiring.clear()

    def stopping(self) -> bool:
        return ObservationRuntime._stopping(self._owner)

    def expiries(self, owners: list[str]) -> list[Any]:
        """Every overlay's expiry until native has this set of them; then those of the slice's
        owners. Built once a pass, native's request time and the client's clock read together, so
        a later slice sends the same deadlines."""
        owner, config = self._owner, self._config
        assert owner.lifecycle is not None
        by_overlay = owner._pass_expiries
        if by_overlay is None:
            by_overlay = {}
            native_now = owner.lifecycle.request_time_ns()
            clock = owner.client.clock
            if native_now is not None and clock is not None:
                now = clock()
                for overlay in config.overlays.values():
                    self._pace()
                    if overlay.deadline is not None:
                        by_overlay[overlay.overlay_id] = self._expiry(
                            overlay.overlay_id,
                            overlay.expiry_generation,
                            native_now,
                            max(0, int((overlay.deadline - now) * 1_000_000_000)),
                            0,
                        )
            owner._pass_expiries = by_overlay
        sent = owner._overlays_sent
        if sent is not config.overlays and sent != config.overlays:
            return list(by_overlay.values())
        return [by_overlay[o] for o in owners if o in by_overlay]

    def prepare(
        self, requests: Requests, generation: int, replace: bool, removed: list[str], expiries: list[Any]
    ) -> Any:
        owner, config = self._owner, self._config
        assert owner.lifecycle is not None
        return owner.lifecycle.prepare(
            requests=requests,
            generation=generation,
            publication_revision=config.revision,
            scope_incarnation=config.scope.incarnation,
            expiries=expiries,
            replace=replace,
            removed=removed,
        )

    def idle(self) -> bool:
        """No admitted callback in flight: retired bindings can be unbound. Native counts delivery
        before any Python allocation or callback; after the desired-set fence, no new start or
        point can use a retired key, and paired outputs already retain their own binding."""
        assert self._owner.lifecycle is not None
        return self._owner.lifecycle.drain().get("in_flight") == 0

    def unbind(self, key: tuple[int, str, str]) -> None:
        ObservationRuntime._unbind_output(self._owner, key)

    def event_layouts(
        self, generation: int, items: list[tuple[str, str, str, tuple[str, str | None, int | None]]]
    ) -> list[tuple[bytes | None, bytes | None]]:
        """Temporary layout and encoding documents; native stages and owns the registrations."""
        events = self._owner._native_events
        assert events is not None
        config = self._config
        documents: list[tuple[bytes | None, bytes | None]] = []
        for identifier, token, definition, target in items:
            self._pace()
            binding = output_binding(
                config.definition(definition), CodeTarget(*target), (generation, identifier, token)
            )
            documents.append((
                events.layout(binding),
                events.encoding(binding, config.event_encodings(definition)),
            ))
        return documents

    def activate(self, prepared: Any) -> bool:
        assert self._owner.lifecycle is not None
        return bool(self._owner.lifecycle.activate(prepared))

    def release(self, prepared: Any) -> None:
        prepared.release()

    def failed(self, generation: int) -> tuple[bool, list[tuple[str, str, Any, str]]]:
        """A slice failed. Whether native never took this change in (its desired generation
        isn't this slice's), so what the slice first named isn't held there; and the interior
        targets activation refused, if that is why: native then refuses just those memberships,
        each reported under its own binding condition, and installs the rest."""
        lifecycle = self._owner.lifecycle
        assert lifecycle is not None
        snapshot = lifecycle.drain()
        return snapshot.get("desired_generation") != generation, list(lifecycle.refused_targets)

    def slice_failed(self, observation_ids: list[str], code: str | None) -> None:
        """A slice failed as a whole: health hears the real reason, the lifecycle's or native's
        own, with up to 32 of the Observations the slice held."""
        owner = self._owner
        assert owner.lifecycle is not None and owner.health is not None
        owner.health.record_installation(
            owner.lifecycle.drain(),
            code=owner.lifecycle.reason or code or "install_failed",
            observation_ids=observation_ids,
        )

    def published(
        self,
        metrics: list[tuple[tuple[int, str, str], bool | None]],
        spans: list[tuple[tuple[int, str, str], bool]],
        events: list[tuple[str, bool]],
        published: list[str],
    ) -> None:
        owner = self._owner
        owner._overlays_sent = self._config.overlays
        metric_observations: set[str] = set()
        for key, available in metrics:
            self._pace()
            identifier = key[1]
            if available is not None:
                owner._metric_keys.setdefault(identifier, {})[key] = available
                metric_observations.add(identifier)
            else:
                owner._metric_keys.setdefault(identifier, {})
        for identifier in sorted(metric_observations):
            self._pace()
            ObservationRuntime._metrics_settle(owner, identifier)
        span_observations: set[str] = set()
        for key, available in spans:
            self._pace()
            identifier = key[1]
            owner._span_members.setdefault(identifier, {})[key] = available
            span_observations.add(identifier)
        for identifier in sorted(span_observations):
            self._pace()
            ObservationRuntime._spans_settle(owner, identifier)
        if events or owner._refused_events:
            accepted, refused = set(), set()
            for identifier, available in events:
                self._pace()
                (accepted if available else refused).add(identifier)
            ObservationRuntime._report_event_refusals(owner, refused, accepted, set(published))

    def done(self) -> None:
        owner = self._owner
        assert owner.lifecycle is not None and owner.health is not None
        owner.health.record_installation(owner.lifecycle.drain(), code=owner.lifecycle.reason)


def _check_uwsgi(health: ObservationHealth) -> None:
    """Under uWSGI, says which settings workers need to capture."""
    from struct_sdk._observations import uwsgi

    missing = uwsgi.missing_settings()
    if uwsgi.THREADS in missing:
        health.report(
            "uwsgi:threads", code="uwsgi_threads_disabled", reason="incompatible"
        )
    if uwsgi.FORK_REPAIR in missing or uwsgi.FORK_REPAIR_NO_MASTER in missing:
        health.report(
            "uwsgi:fork", code="uwsgi_fork_unrepaired", reason="incompatible"
        )
    if missing:
        logging.getLogger("struct_sdk").warning(
            "Struct: uWSGI workers capture no Observations: they need %s", " and ".join(missing)
        )


# The runtimes live in this process, at most one per SDK instance, in start order: what a forked
# child re-arms from. A runtime joins when it starts and leaves when its shutdown begins; in a
# re-arming child each SDK's entry is its parent's runtime until the child's own starts.
_live: list[ObservationRuntime] = []
# A re-arming child's owners still settling their first plan, and the bootstrap thread's own
# token while it builds: the process's re-arm finishes when the last of them leaves. Changed only
# with the GIL held (add, discard), so it needs no lock a fork could leave held.
_rearm_pending: set[object] = set()

# Inherited runtimes and native owners a re-armed child keeps for its whole life. Their native
# memory belongs to the parent's allocations; nothing in a child frees it.
_inherited: list[Any] = []


def _set_not_live() -> None:
    """Clears both live markers: a fork from now on does not re-arm."""
    _live.clear()
    native = _native_module()
    if native is not None:
        native.set_process_live(False)


def _leave_live(sdk: Any) -> None:
    """`sdk`'s runtime is no longer live here; the native flag clears with the last one."""
    _live[:] = [runtime for runtime in _live if runtime._sdk() is not sdk]
    if not _live:
        _set_not_live()


def _settled(owner: object, generation: int) -> None:
    """`owner` (a runtime's `_rearm_token`, or the bootstrap's own) no longer holds this child's
    re-arm open: the last to leave finishes it."""
    _rearm_pending.discard(owner)
    if not _rearm_pending:
        native = _native_module()
        if native is not None:
            native.finish_rearm(generation)


def rearms(sdk: Any) -> bool:
    """Whether this process's bootstrap re-arms `sdk`: its runtime was live at the fork."""
    return any(runtime._sdk() is sdk for runtime in _live)


def _native_module() -> Any:
    try:
        from struct_sdk_native import _native
    except ImportError:
        return None
    return _native


def _rearm(generation: int) -> None:
    """The bootstrap thread, started by the native after-in-child hook in a repaired child of a
    process whose runtime was live. It builds the child's own Observation runtime from the
    inherited one, then exits. Everything is contained: nothing reaches the host's stderr."""
    try:
        # Only if already imported: this thread takes no import lock the fork may have left held.
        lifecycle = sys.modules.get("struct_sdk_native.lifecycle")
        if lifecycle is not None:
            lifecycle.struct_thread()
        # `_live` holds the runtimes a fork re-arms from, one per SDK instance: each joined just
        # before its controller started and leaves when its shutdown begins. An SDK's own
        # runtime can differ from its entry only in a child forked while its parent was itself
        # re-arming (built, not yet started); that one stays referenced (`rearm`), and the
        # parent's source is used. Each is re-armed in turn; the re-arm finishes once every one
        # built has settled its first plan, and this thread's token holds it open until then.
        _rearm_pending.clear()
        _rearm_pending.add(_rearm)
        for inherited in list(_live):
            sdk = inherited._sdk()
            if sdk is not None:
                core._contain_logged(
                    functools.partial(sdk._rearm_after_fork, inherited, generation),
                    site="observations.rearm",
                )
    except BaseException:
        # A raw thread's failure would reach the host's stderr.
        pass
    try:
        # An SDK whose runtime could not be rebuilt here is not live in this child.
        _live[:] = [runtime for runtime in _live if runtime.pid == os.getpid()]
        if not _live:
            # No runtime of this child's own started: the re-arm failed. Its captures count
            # `fork_rearm_failed`, and `init()` here declines as in a child that never re-armed.
            # The parent's markers it inherited are cleared, so a child forked from it does not
            # re-arm either: its parent's runtime was never live.
            native = _native_module()
            if native is not None:
                native.fail_rearm(generation)
            _set_not_live()
        else:
            _settled(_rearm, generation)
    except BaseException:
        pass


class ObservationRuntime:
    def _set_span_current(self, sdk: Any, native_owner: Any) -> None:
        """Struct is the only tracer (it installed the tracer provider, and ddtrace was not detected
        at ``init()``): Observation spans are also made current in OpenTelemetry's context, so
        Struct's own instrumentation spans nest under them.
        Otherwise they never enter it. A failed startup check of OpenTelemetry's private names is
        reported as a health condition, and the spans are then not made current."""
        from opentelemetry import trace as otel_trace

        from struct_sdk._observations.native_events import ddtrace_reader, otel_span_current

        provider = getattr(sdk, "_tracer_provider", None)
        # ddtrace tracing here is another tracer, whichever source `trace_source` picked: the
        # detection itself, not the selected source (`init(trace_source="opentelemetry")` turns
        # the ddtrace source off but leaves ddtrace tracing).
        if (
            provider is None
            or ddtrace_reader("auto") is not None
            or otel_trace.get_tracer_provider() is not provider
        ):
            return
        found = otel_span_current()
        if found is None or not native_owner.native.set_span_current(*found):
            if self.health is not None:
                self.health.report(
                    "span_context", code="opentelemetry_unproven", reason="incompatible"
                )

    def __init__(self, sdk: core.StructSDK) -> None:
        self.pid = os.getpid()
        self._sdk = weakref.ref(sdk)
        self._api_url: str | None = None
        # The fork generation this runtime re-arms in a child; None in a runtime `init()` made, or
        # once its re-arm finished.
        self._rearm_generation: int | None = None
        # What this runtime holds a re-arm open with: a plain object, since the controller sees
        # the runtime only through a weak proxy, which can't be hashed.
        self._rearm_token = object()
        self._accepting = True
        self._stop = threading.Event()
        # Set when the controller should pass now rather than at its next tick: a configuration
        # or policy withdrawal arrived, the last pass left work, or shutdown began.
        self._wake = threading.Event()
        self._cancelled = sdk._shutdown_requested
        self._trace_source = getattr(sdk, "_trace_source", "auto")
        self._poll_interval_seconds: float | None = sdk._observations_poll_interval_seconds
        self._thread: threading.Thread | None = None
        self._closed = False
        # One pass at a time: the controller's, or a direct `tick()` (tests). The native
        # installer is borrowed while it works with the GIL released, so a second pass entering
        # it then would fail.
        self._passing = threading.Lock()
        self.lifecycle: Lifecycle | None = None
        self.health: ObservationHealth | None = None
        # Native install state: each configuration's records and their diff, the Observations
        # owed a selection, stop fences, plans, the target index, discovery, selection and
        # publication (what native holds, each installed membership's output binding key, the
        # retired keys awaiting completion of admitted callbacks). `_configure` sets it once the
        # native lifecycle starts. The per-tick checks handle an early return leaving it unset.
        self._installer: Any = None
        # Native pacing for the controller's own loops between native calls.
        self._pace: Any = None
        self._watch_owner = 0
        self._native_events: Any = None
        # The overlay deadline the last settled pass was waiting for.
        self._deadline: float | None = None
        # The overlays whose expiries native last received: a changed set is sent in full;
        # later activated changes send just the owners they name. A change to one (an
        # extension, say) is sent even when no binding changes.
        self._overlays_sent: Mapping[str, Any] = {}
        # This pass's expiries by overlay, built once when its first slice is published.
        self._pass_expiries: dict[str, Any] | None = None
        # The clock overlay memberships were last judged with: another one (or none) can end or
        # restore every overlay's membership, so those observations are owed again.
        self._clock_used: Any = None
        # Retired keys can outlive configuration changes while admitted callbacks complete.
        self._metric_keys: dict[str, dict[tuple[int, str, str], bool]] = {}
        self._metric_observations: set[str] = set()
        self._metrics_reported: set[str] = set()
        self._spans_reported: set[str] = set()
        # Per Observation, each installed span binding and whether all of its outputs run.
        self._span_members: dict[str, dict[tuple[int, str, str], bool]] = {}
        # Set once the compact tier stopped: no span starts from then on.
        self._compact_stopped = False
        # Observations with event layouts native could not register (`_report_event_refusals`).
        self._refused_events: set[str] = set()
        self._compact_off_reported = False
        # The scope incarnation and revision the last settled pass installed.
        self._signature: tuple[str, int] | None = None
        self._expired: dict[str, int] = {}
        self._config: ReceivedConfig | None = None
        # What the last reconciliation that left nothing to retry was computed from: the
        # configuration, the client's clock and the next overlay deadline. See `_reconcile_due`.
        self._settled: tuple[ReceivedConfig, Any, float | None] | None = None
        # Passes over one configuration that raised in a row, and the monotonic time before which
        # the next is not due (`_back_off`).
        self._failures: tuple[ReceivedConfig, int, float] | None = None
        # The watcher kinds last reported as having no free slot (`change_watch:<kinds>`).
        self._unwatched_reported: tuple[str, ...] | None = None
        self._slow_reported = False
        self._disabled_reported: tuple[str, str] | None = None
        # None until the first controller pass proves (or fails to prove) the policy read.
        self._policy_armed: bool | None = None
        self._context_armed: bool | None = None

    @property
    def accepting(self) -> bool:
        return self._accepting and self.pid == os.getpid()

    def _stopping(self) -> bool:
        return self._stop.is_set() or self._cancelled.is_set()

    def _configure(
        self,
        sdk: core.StructSDK,
        api_url: str | None,
        *,
        inherited: ObservationRuntime | None = None,
    ) -> None:
        """Allocate services only after the SDK lifecycle has taken ownership.

        With ``inherited``, in a forked child re-arming from its parent's runtime: the child takes
        no lock OpenTelemetry leaves unreset at fork. It adds no processor or metric reader and
        makes no provider; its health reuses the logger its parent obtained. Its self-metrics and
        capture metrics go to its own native owner, as a parent's do.
        """
        from struct_sdk_native import capability_report
        from struct_sdk_native.lifecycle import Lifecycle

        assert sdk._tracer_provider is not None and sdk._logger_provider is not None
        self._api_url = api_url
        resource = sdk._tracer_provider.resource
        headers = {"x-struct-ingest-key": sdk._ingest_key}
        service, environment = scope_from_resource(resource.attributes)
        interval_seconds = resolve_poll_interval_seconds(
            self._poll_interval_seconds, os.environ
        )
        self.client = ObservationConfigClient(
            api_url=api_url,
            api_key=sdk._ingest_key,
            service=service,
            environment=environment,
            on_change=self._wake.set,
            interval_seconds=interval_seconds,
        )
        report = capability_report()
        configured = bool(
            api_url
            and sdk._ingest_key
            and service
            and environment
            and can_read_configuration(sdk._ingest_key)
        )
        # Self-metrics go to the native owner once there is one (below), as metric points under
        # the codec's built-in definitions; until then, and without one, nowhere.
        self.metrics = ObservationMetrics(None, None)
        # Its records go to the native event owner once there is one (`attach` below); until then,
        # or when that owner never takes a pass, through the SDK's own logs path: Struct's private
        # logger provider, whose own processor sends them to Struct, never a host's. A re-armed
        # child reuses the parent's logger rather than call the provider it inherited:
        # OpenTelemetry releases before 1.44 do not reset a provider's cache lock at fork.
        self.health = (
            ObservationHealth(sdk._logger_provider, config_client=self.client)
            if inherited is None or inherited.health is None
            else ObservationHealth(logger=inherited.health._logger, config_client=self.client)
        )
        if not report.available:
            # The native reason (`unsupported_platform`, `native_module_missing`, ...) tells the
            # product why; the record's resource carries the Python version and platform.
            self.health.report(
                "capability",
                code=report.reason or "unsupported_capability",
                reason="incompatible",
            )
            return
        if not configured:
            # start() records the precise local refusal without creating an HTTP worker.
            self.client.start()
            return
        from struct_sdk_native._native import Installer, Pace

        health = self.health
        if inherited is None:
            # A re-armed child is past the fork the check is about.
            core._contain_logged(lambda: _check_uwsgi(health), site="observations.uwsgi")
        native_owner = None
        try:
            from struct_sdk._observations.native_events import configure
            native_owner = configure(
                resource,
                trace_source=self._trace_source,
                # A re-armed child is its own process: its compact stream gets its own instance.
                instance_id=None if inherited is None else str(uuid.uuid4()),
            )
        except ImportError:
            # Without the native event path, no Observation output can run.
            pass
        # Held from now on, so shutdown closes it whatever happens below.
        self._native_events = native_owner
        if native_owner is not None:
            # Health records travel in the compact queue's health lane under the codec's built-ins.
            self.health.attach(native_owner.native.offer_health)
            # Rust delivers the compact ring; the poller re-resolves its proxy and trust.
            if native_owner.start_rust_delivery(sdk._endpoint, headers):
                self.client.on_poll = native_owner.refresh_routing
                self.client.delivery_status = native_owner.delivery_header
                self.client.delivery_answered = native_owner.delivery_answered
        self.lifecycle = Lifecycle(_no_python_output, **(
            {"native_events": native_owner.native} if native_owner is not None else {}
        ))
        if self.lifecycle.reason:
            self.health.report(
                "runtime",
                code=self.lifecycle.reason,
                reason="installation_failed",
            )
            return
        self._installer = Installer()
        self._pace = Pace()
        # Read now: shutdown may run while the controller is inside an installer call, which
        # holds the installer, so shutdown closes the watch by this number alone.
        self._watch_owner = self._installer.watch_owner
        if native_owner is not None:
            # Event Observations native can emit get only a native layout at install, built and
            # registered in native. The installer uses the owner's redaction snapshot, as the
            # mixed and paired layouts do.
            limits = native_owner.limits
            # A redaction pattern native can't take, such as a lone surrogate kept from
            # `STRUCT_REDACT_ATTRIBUTES`, fails this: the installer builds no layout, so no
            # standalone event is installed and each reports `events_unavailable`.
            with contextlib.suppress(Exception):
                self._installer.configure_events(
                    native_owner.native,
                    list(native_owner.patterns),
                    limits.attribute_count_limit,
                    limits.attribute_value_length_limit,
                )
        if native_owner is not None:
            self.metrics = ObservationMetrics(native_owner.native, native_owner.native.report_self_metrics)
            self._set_span_current(sdk, native_owner)
        native = _native_module()
        if native is not None:
            # Registered now, after the fork hooks of everything the SDK made before (its
            # providers and readers), so in a child each of those has repaired itself before the
            # bootstrap thread can run. Once per process; children inherit it, so objects a
            # re-armed child makes repair themselves after a grandchild's bootstrap thread
            # starts, which uses none of them.
            native.register_rearm(_rearm)

    @classmethod
    def rearm(
        cls,
        sdk: core.StructSDK,
        inherited: ObservationRuntime,
        generation: int,
        publish: Callable[[ObservationRuntime], None],
    ) -> ObservationRuntime:
        """On a forked child's bootstrap thread: the child's own runtime, built from the
        inherited one without using any of its native state or taking any lock it held.

        The inherited runtime gives up capture first: its hooks and rewrites are removed, or kept
        only to finish restoring Context on the forking thread. It and its native owners stay
        referenced for the child's life, never freed. Delivery sockets the parent opened were
        already closed (``close(2)`` alone) by the native fork handler, before any child code ran. The child's first plan comes
        from the configuration the parent last applied, so it need not wait for a poll; a parent
        whose policy disabled Observations gives none.

        The new runtime is handed to `publish` before anything that can fail, so a build that
        raises still leaves it to its shutdown job, which stops it and releases its hold on the
        re-arm."""
        _inherited.append(inherited)
        building = sdk._observation_runtime
        if building is not None and building is not inherited:
            # Forked while the parent was building its own re-armed runtime: keep that too.
            _inherited.append(building)
        inherited._give_up_after_fork()
        owner = cls(sdk)
        owner._rearm_generation = generation
        _rearm_pending.add(owner._rearm_token)
        publish(owner)
        owner._configure(sdk, inherited._api_url, inherited=inherited)
        seed = cls._inherited_seed(inherited)
        client = getattr(owner, "client", None)
        if seed is not None and client is not None and owner.lifecycle is not None:
            client.seed(seed)
        return owner

    @staticmethod
    def _inherited_seed(inherited: ObservationRuntime) -> ReceivedConfig | None:
        """The configuration a re-armed child starts from: one the parent settled on, never the
        empty stand-in a policy withdrawal reconciles (it keeps the real artifact ID, so a poll
        would find nothing new), and none while a withdrawal stands, including one the parent's
        client accepted before the fork that its controller had not yet reconciled."""
        settled = inherited._settled[0] if inherited._settled is not None else None
        client = getattr(inherited, "client", None)
        if (
            settled is None
            or settled is not inherited._config
            or inherited._disabled_reported is not None
            or (client is not None and client.disabled is not None)
        ):
            return None
        return settled if (settled.observations or settled.definitions or settled.overlays) else None

    def _give_up_after_fork(self) -> None:
        """In a re-arming child: release this inherited runtime's capture without taking any
        lock it held. Its native monitor stays referenced (`_inherited`) when the lifecycle
        replaces it."""
        lifecycle = self.lifecycle
        if self.pid == os.getpid():
            return
        if self._watch_owner:
            # Discovery's watch for the parent's installer stops recording here: the child's
            # installer opens its own. Its lock is only ever held with the GIL, which this
            # thread holds, so no thread of the parent could have held it at fork.
            _native_module().close_watch(self._watch_owner)
        if lifecycle is None:
            return
        _inherited.append(lifecycle._monitor)
        # On this thread, which holds no inherited Context token: it keeps only the forking
        # thread's, which the inherited hooks restore as that thread's frames return.
        reset = _span_reset(self._native_events)
        if not reset(lifecycle.fork_thread_id):
            # The child's own installation then takes the other monitoring tool ID, and an
            # Observation whose code is still rewritten waits until the cleanup removes it.
            lifecycle.retain_fork_cleanup(reset)
            return
        if lifecycle.initialize(_no_python_output):
            lifecycle.close()

    def start(self) -> None:
        if self._thread is not None:
            return
        if not self.accepting or self._stopping():
            # A refused or stopping startup holds no re-arm open.
            self._leave()
            return
        if self.lifecycle is None or self.lifecycle.reason:
            # It captures nothing, so nothing of it will settle a re-arm: it holds none open.
            self._leave()
        else:
            # Before the controller starts, so a fork from now on re-arms from this runtime, in
            # place of its SDK's entry (the parent's runtime, in a re-arming child). The native
            # flag first: a shutdown seeing this runtime live clears it.
            _native_module().set_process_live(True)
            sdk = self._sdk()
            _live[:] = [runtime for runtime in _live if runtime._sdk() is not sdk] + [self]
            self.client.start()
        self._thread = threading.Thread(
            target=self._run,
            args=(weakref.proxy(self), self._stop, self._wake, self.pid),
            name="struct-observations",
            daemon=True,
        )
        try:
            self._thread.start()
        finally:
            # Shutdown may have begun while this started: it clears the markers only if it saw
            # them set, so look again.
            if self._stopping() or not self._thread.is_alive():
                self._leave()

    @staticmethod
    def _run(
        owner: ObservationRuntime,
        stop: threading.Event,
        wake: threading.Event,
        pid: int,
    ) -> None:
        # This thread is Struct's own: what a consumer kept here for the host is let go.
        from struct_sdk_native.lifecycle import struct_thread

        struct_thread()
        quick = 0
        while pid == os.getpid():
            more = [False]
            try:
                if ObservationRuntime._stopping(owner):
                    return
                core._contain_logged(
                    lambda: more.__setitem__(0, ObservationRuntime.tick(owner)),
                    site="observations.tick",
                )
                # A proof on this thread may have kept a host's exception for its caller; this
                # thread is Struct's own, where none is the host's: let it go.
                core._contain_logged(core._drop_host_interrupt, site="observations.tick")
            except ReferenceError:
                return
            if stop.is_set():
                return
            # A pass that left work goes on at once, a few times in a row; then the tick waits.
            if more[0] and quick < _QUICK_PASSES:
                quick += 1
                continue
            quick = 0
            # Cleared before the next pass, so whatever sets it during that pass is seen.
            wake.wait(1.0)
            wake.clear()

    def tick(self) -> bool:
        """One serialized background pass; exposed internally for deterministic verification.
        Whether it left work the next pass can do at once (targets its looks didn't reach)."""
        # The controller passes a weak proxy as self. Call our methods through
        # the class to keep that proxy in every controller frame; resolving a
        # bound method through the proxy would retain the real owner after fork.
        if ObservationRuntime._stopping(self) or self.pid != os.getpid():
            return False
        from struct_sdk_native.lifecycle import suppress_capture

        more = False

        try:
            with self._passing, suppress_capture():
                if self.lifecycle is not None:
                    # Under the interpreter lock, so no capture is mid-write: return the ring's
                    # spare memory that the recent write rate no longer needs.
                    if self._native_events is not None:
                        self._native_events.native.retire()
                    ObservationRuntime._arm_capture_policy(self)
                    ObservationRuntime._arm_trace_context(self)
                    ObservationRuntime._check_metrics_stopped(self)
                    ObservationRuntime._release_retired_bindings(self)
                    current = self.client.current
                    if current is not None:
                        self._disabled_reported = None
                        if ObservationRuntime._reconcile_due(self, current):
                            ObservationRuntime._reconcile(self, current)
                    elif self.client.disabled is not None:
                        ObservationRuntime._retire_disabled(self, self.client.disabled)
                    ObservationRuntime._report_watching(self)
                    ObservationRuntime._report_compact_off(self)
                    ObservationRuntime._report_slow_retries(self)
                    if self._rearm_generation is not None:
                        ObservationRuntime._finish_rearm(self)
                    snapshot = self.lifecycle.drain()
                    self.metrics.record_capture(snapshot)
                    if self.health is not None and self._failures is None:
                        # Not while a failed pass waits for its retry (`_back_off`): a snapshot
                        # with no failure code reads as recovery, and nothing has recovered. The
                        # failure stands, with its IDs, until a pass gets through.
                        self.health.record_installation(snapshot)
                    # Targets its looks didn't reach, or a slice whose refused rewrites are now
                    # dropped from it: the next pass can do more at once.
                    more = self._installer is not None and bool(
                        self._installer.unreached or self._installer.refusals_recorded
                    )
        finally:
            # A failed installation must still emit health. Do not record a success
            # snapshot on that path; collection runs outside native suppression.
            if self.health is not None:
                self.health.collect()
        return more

    def _finish_rearm(self) -> None:
        """A re-armed child's re-arm finishes once its first plan is installed: the pass over
        the seeded configuration settled, or there was none to install."""
        # Only a runtime whose lifecycle started: one whose lifecycle failed never became live,
        # and the bootstrap thread marks its re-arm failed instead. (The controller calls this
        # through a weak proxy, so identity with `_live` can't be checked here.)
        if self.lifecycle is None or self.lifecycle.reason:
            return
        if self._settled is None and self.client.current is not None:
            return
        if self._rearm_generation is not None:
            _settled(self._rearm_token, self._rearm_generation)
        self._rearm_generation = None

    def _leave(self) -> None:
        """This runtime stops being live: a child forked from now on does not re-arm it, and it
        no longer holds this process's re-arm open."""
        if self in _live:
            _leave_live(self._sdk())
        if self._rearm_generation is not None:
            _settled(self._rearm_token, self._rearm_generation)
            self._rearm_generation = None

    def _arm_capture_policy(self) -> None:
        """Prove the native capture-policy read again when no proof stands: on this controller
        thread, never in a hook. Until one stands, captures are refused and counted
        `policy_unproven`; that is reported once as a health condition, and cleared when a proof
        stands again."""
        assert self.lifecycle is not None
        # A closing lifecycle captures nothing: its answer recovers no loss.
        if ObservationRuntime._stopping(self):
            return
        armed = self.lifecycle.arm_policy()
        if self.health is not None and armed != self._policy_armed:
            if armed:
                if self._policy_armed is False:
                    self.health.recover("capture_policy")
            else:
                self.health.report("capture_policy", code="policy_unproven", reason="incompatible")
        self._policy_armed = armed

    def _arm_trace_context(self) -> None:
        """Prove the native trace-context read again when needed, on this controller thread.
        Until a proof stands, events are sent without trace context and counted
        `context_unproven`; reported once as a health condition and cleared when one stands."""
        events = self._native_events
        if events is None:
            return
        try:
            armed = events.arm_context()
        except Exception:
            # A failed proof leaves events without trace context; it never reaches the host.
            armed = False
        if self.health is not None and armed != self._context_armed:
            if armed:
                if self._context_armed is False:
                    self.health.recover("trace_context")
            else:
                self.health.report("trace_context", code="context_unproven", reason="incompatible")
        self._context_armed = armed

    def _metrics_state(self, identifier: str, *, available: bool) -> None:
        """Whether an Observation's metric outputs run here: the `metrics:<ID>` condition is
        reported when they can't, and recovered once they can."""
        assert self.health is not None
        key = "metrics:" + identifier
        if available:
            self._metric_observations.add(identifier)
            if identifier in self._metrics_reported:
                self._metrics_reported.discard(identifier)
                self.health.recover(key)
        else:
            self._metric_observations.discard(identifier)
            if identifier not in self._metrics_reported:
                self._metrics_reported.add(identifier)
                self.health.report(key, code="metrics_unavailable", reason="incompatible", observation_id=identifier)

    def _metrics_settle(self, identifier: str) -> None:
        """Recover the condition once every remaining metric binding can run or all have retired."""
        known = self._metric_keys.get(identifier)
        if not known:
            ObservationRuntime._metrics_withdrawn(self, identifier)
            return
        available = not self._compact_stopped and all(known.values())
        ObservationRuntime._metrics_state(self, identifier, available=available)

    def _spans_state(self, identifier: str, *, available: bool) -> None:
        """Whether an Observation's span outputs run here: the `spans:<ID>` condition is reported
        when one can't (no encoding, no native owner, an output that could not register, or a
        stopped compact tier), and recovered once they all can."""
        assert self.health is not None
        key = "spans:" + identifier
        if available:
            if identifier in self._spans_reported:
                self._spans_reported.discard(identifier)
                self.health.recover(key)
        elif identifier not in self._spans_reported:
            self._spans_reported.add(identifier)
            self.health.report(key, code="spans_unavailable", reason="incompatible", observation_id=identifier)

    def _spans_settle(self, identifier: str) -> None:
        """Recover the condition once every remaining span binding can run or all have retired."""
        known = self._span_members.get(identifier)
        available = not known or (not self._compact_stopped and all(known.values()))
        ObservationRuntime._spans_state(self, identifier, available=available)

    def _metrics_withdrawn(self, identifier: str) -> None:
        """A withdrawn Observation's metric condition no longer applies: it is recovered, so it
        neither repeats nor holds one of the reporter's conditions."""
        assert self.health is not None
        self._metric_observations.discard(identifier)
        if identifier in self._metrics_reported:
            self._metrics_reported.discard(identifier)
            self.health.recover("metrics:" + identifier)

    def _check_metrics_stopped(self) -> None:
        """Once the compact tier stops (a route that can never take its batches), every installed
        Observation with metrics reports `metrics_unavailable`, and every one with span outputs
        `spans_unavailable`: native starts no span from then on."""
        events = self._native_events
        if events is None or self._compact_stopped or not (self._metric_observations or self._span_members):
            return
        try:
            stopped = events.native.stats().get("disabled", 0)
        except Exception:  # noqa: BLE001 - the controller's pass goes on
            return
        if not stopped:
            return
        self._compact_stopped = True
        for identifier in sorted(self._metric_observations):
            ObservationRuntime._metrics_state(self, identifier, available=False)
        self._metric_observations.clear()
        for identifier in sorted(self._span_members):
            ObservationRuntime._spans_state(self, identifier, available=False)

    def _unbind_output(self, key: tuple[int, str, str]) -> None:
        events = self._native_events
        if events is not None:
            core._contain_logged(functools.partial(events.unbind, key), site="observations.unbind")
        identifier = key[1]
        keys = self._metric_keys.get(identifier)
        if keys is not None and key in keys:
            del keys[key]
            if not keys:
                del self._metric_keys[identifier]
                ObservationRuntime._metrics_withdrawn(self, identifier)
            else:
                ObservationRuntime._metrics_settle(self, identifier)
        spans = self._span_members.get(identifier)
        if spans is not None and key in spans:
            del spans[key]
            if not spans:
                del self._span_members[identifier]
            ObservationRuntime._spans_settle(self, identifier)

    def _release_retired_bindings(self) -> None:
        assert self.lifecycle is not None
        # Native counts delivery before any Python allocation/callback. After the
        # desired-set fence, no new start/point can use a retired alias. Existing
        # paired outputs already retain their own binding after acquiring ownership.
        installer = self._installer
        if installer is not None and installer.retired and self.lifecycle.drain().get("in_flight") == 0:
            for key in installer.take_retired():
                ObservationRuntime._unbind_output(self, key)

    def _retire_disabled(self, disabled: Disabled) -> None:
        """An authenticated policy withdrawal: desire nothing, so native fences every installed
        capture and bindings retire once admitted callbacks finish. Polling continues; a later
        ``full`` descriptor re-enables through the ordinary path."""
        assert self.health is not None
        if self._config is not None:
            empty = self._config
            if empty.observations or empty.definitions or empty.overlays:
                empty = ReceivedConfig(
                    scope=empty.scope, revision=empty.revision,
                    artifact_id=empty.artifact_id, definitions={}, observations={},
                    overlays={}, _definitions_used={},
                )
            # Once reconciled, the empty set is `_config` itself, so later passes are skipped.
            if ObservationRuntime._reconcile_due(self, empty):
                ObservationRuntime._reconcile(self, empty)
        if self._disabled_reported != (disabled.code, disabled.message):
            self._disabled_reported = (disabled.code, disabled.message)
            self.health.report("client_policy", code=disabled.code, reason="stopped")

    def _reconcile_due(self, config: ReceivedConfig) -> bool:
        """Whether ``_reconcile`` could do anything its last settled pass didn't.

        A pass settles when it ends with the desired set installed: nothing to install, or an
        installation that succeeded. A pass that was refused or cut short by shutdown never
        settles, so the next tick retries it; one that raised is retried with backoff
        (`_back_off`) until the configuration changes. Everything a pass reads, and why
        each can't have changed when this returns False:

        - the configuration: the same ``ReceivedConfig`` object, which never changes once
          received (a new revision, and a policy withdrawal's empty set, are new objects);
        - which overlays have ended: the clock is the same object and hasn't reached the
          nearest deadline that was still ahead when that pass began. A deadline never moves
          within one configuration, and the clock never goes back;
        - loaded code: ``Installer.changed`` looks again at the targets CPython's dict, type
          and function watchers reported a change under, and only at those, and is always true
          after a fault or an unfinished pass;
        - this runtime's own state (the native installer's records, owed set and plans, reported
          expiries, bindings, the installed signature and generation): only ``_reconcile``
          writes it. Retired bindings are released by every tick, outside it;
        - native and output state: read only when installing, which a settled pass finished.

        Health conditions are restated from their table, not from here. One the full table
        refused is counted as overflow; it is offered again only if a later pass reports it.
        """
        if self._installer is None:
            # The native lifecycle didn't start, so there is nothing to reconcile with.
            return False
        failures = self._failures
        if failures is not None and failures[0] is config and _monotonic() < failures[2]:
            # The last passes over this configuration failed: retried with backoff.
            return False
        settled = self._settled
        if settled is None or settled[0] is not config:
            return True
        clock = self.client.clock
        if clock is not settled[1]:
            return True
        if settled[2] is not None and (clock is None or clock() >= settled[2]):
            return True
        return bool(self._installer.changed())

    def _report_slow_retries(self) -> None:
        """A health condition while discovery retries, with backoff, a selection that keeps
        failing for a reason that says nothing lasting, such as a host audit hook refusing every
        compile. It recovers once a pass gets through."""
        slow = self._installer.retrying_slowly if self._installer is not None else False
        if self.health is None or not isinstance(slow, bool) or slow == self._slow_reported:
            return
        self._slow_reported = slow
        if slow:
            self.health.report(
                "discovery_retries",
                code="transient_failure_retrying",
                reason="installation_failed",
            )
        else:
            self.health.recover("discovery_retries")

    def _report_watching(self) -> None:
        """A health condition while CPython had no free watcher slot of some kind for discovery,
        which then looks at every target in turn instead of being told what changed. CPython has no
        API that says who holds the slots, so the condition names the kinds that were full."""
        found = self._installer.unwatched if self._installer is not None else None
        kinds = tuple(found) if found is not None else None
        if self.health is None or kinds is None or kinds == self._unwatched_reported:
            return
        if self._unwatched_reported:
            self.health.recover("change_watch:" + ",".join(self._unwatched_reported))
        self._unwatched_reported = kinds
        if kinds:
            self.health.report(
                "change_watch:" + ",".join(kinds),
                code="watching_incomplete" if kinds == ("incomplete",) else "watcher_slots_full",
                reason="runtime_conflict",
            )

    @property
    def _bindings(self) -> list[tuple[int, str, str]]:
        """Snapshot for probes outside a controller pass.

        The installer releases the GIL while mutably borrowed. Serialize the
        entire read with tick(), including materializing the binding list.
        """
        if self.pid != os.getpid():
            return []  # Never wait on a lock inherited from a vanished thread.
        with self._passing:
            return [] if self._installer is None else list(self._installer.bindings())

    def _reconcile(self, config: ReceivedConfig) -> None:
        """Install what changed since the last pass, in bounded slices.

        Owed a selection: an observation whose record changed (or that is new or gone), one an
        overlay contributes to when overlays changed or a deadline passed, and one whose target
        discovery found changed. This controller works out what the configuration and the clock
        changed and which overlays are live; then one native call (`Installer.step`) does the
        pass: the records, the owed set, fences, plans, discovery, selection of every owed
        Observation, and publication of what differs from what is installed, in slices it cuts
        (grouped by module, bounded by count and names). It asks this controller only for what
        is Python's (`_Pass`), and offers the GIL once a burst of work fills just under the 1 ms
        hold budget. Each slice captures from its activation; one that fails leaves its
        observations owed, so the next pass tries again (with backoff, `_back_off`). A slice that
        fails only because activation refused interior rewrites at some targets doesn't raise:
        native refuses those memberships under their binding conditions, and the next pass, run
        at once, installs the rest.
        """
        from struct_sdk_native.lifecycle import Expiry

        assert self.lifecycle is not None and self.health is not None
        # What decided this pass is due (a look at changed targets, say) ran just before: let a
        # waiting thread in before the pass's own work starts.
        pace = self._pace
        if pace is None:
            from struct_sdk_native._native import Pace

            pace = self._pace = Pace()
        pace.offer()
        installer = self._installer
        self._pass_expiries = None
        # What the configuration and the clock changed is counted as taken only once native holds
        # it (`_Pass.received`): a pass that fails before then sends it again.
        changed = config is not self._config
        new_scope = overlays_changed = False
        if changed:
            previous = self._config
            new_scope = previous is None or previous.scope != config.scope
            if not new_scope:
                overlays_changed = previous.overlays != config.overlays
        self._settled = None
        # Read before any membership is judged: a deadline at or before this is over for
        # every membership below, and the nearest one after it is when to look again.
        clock = self.client.clock
        owe_overlays = clock is not self._clock_used
        started = clock() if clock is not None and config.overlays else None
        if started is not None and self._deadline is not None and started >= self._deadline:
            owe_overlays = True
        # Overlay memberships are judged with the clock read at the pass's start: one whose
        # deadline passes during the pass is withdrawn by the next, due at that deadline, and
        # native's expiry stops its captures in between. One paced scan: a configuration may
        # hold many overlays.
        deadline: float | None = None
        live: set[str] = set()
        if started is not None:
            for overlay_id, overlay in config.overlays.items():
                pace()
                if overlay.deadline is not None and started < overlay.deadline:
                    live.add(overlay_id)
                    if deadline is None or overlay.deadline < deadline:
                        deadline = overlay.deadline
        settled = (config, clock, deadline)
        # One native call: the configuration, fences, plans, discovery, selection and
        # publication, asking this controller only for what is Python's.
        host = _Pass(
            self,
            config,
            Expiry,
            pace,
            changed=changed,
            new_scope=new_scope,
            overlays_changed=overlays_changed,
            owe_overlays=owe_overlays,
            live_owners=live,
            clock=clock,
            deadline=deadline,
        )
        try:
            raised, waiting_only = installer.step(host)
        except BaseException:
            ObservationRuntime._back_off(self, config)
            raise
        finally:
            host.report_expired()
        if ObservationRuntime._stopping(self):
            return
        if raised is not None:
            # What the host raised during selection (a proof's `KeyboardInterrupt`, say), raised
            # once what selection finished before it is published, withdrawals first: what it
            # hadn't finished stays owed, and the pass doesn't settle.
            ObservationRuntime._back_off(self, config)
            raise raised
        self._failures = None
        # What is still owed only for a transient selection failure waits for discovery's
        # retry schedule (`Installer.changed`), which backs off, rather than every pass.
        if waiting_only:
            self._signature = (config.scope.incarnation, config.revision)
            self._settled = settled

    def _back_off(self, config: ReceivedConfig) -> None:
        """A pass over ``config`` raised: a slice that failed as a whole (an output binding
        budget, cleanup a host audit hook refuses) or what the host raised. The first is retried
        at the next tick, then after 2, 4, 8 and so on seconds, at most a minute, so a failure
        that repeats doesn't rebuild the same slice every second. A new configuration is tried
        at once. (Interior rewrites refused at a target don't raise: native refuses just those
        memberships, and tries them again when the target's code or the configuration changes.)
        """
        failures = self._failures
        count = failures[1] + 1 if failures is not None and failures[0] is config else 1
        delay = 0.0 if count == 1 else float(min(60, 2 ** (count - 1)))
        self._failures = (config, count, _monotonic() + delay)

    def _report_compact_off(self) -> None:
        """Report once why the native queue stopped taking events; a registered binding's events
        are then refused and counted `compact_off`. Health uses OTel logs only if its native sink
        has never accepted a pass."""
        events = self._native_events
        if events is None or self._compact_off_reported or self.health is None:
            return
        code = events.compact_off_code()
        if code is not None:
            self._compact_off_reported = True
            self.health.report("process:events_delivery", code=code, reason="incompatible")

    def _report_event_refusals(self, refused: set[str], accepted: set[str], published: set[str]) -> None:
        """One health condition per Observation whose event layouts native could not register.
        A later slice that publishes that Observation again settles it: recovered once every
        native membership it selects registers, stopped when it selects none (removed, disabled,
        its last owner expired, or no longer emits events), so the state never outlives the
        capture it describes."""
        assert self.health is not None
        for identifier in sorted(refused):
            self._refused_events.add(identifier)
            self.health.report(
                "events:" + identifier,
                code="encoding_unavailable",
                reason="incompatible",
                observation_id=identifier,
            )
        for identifier in sorted((published & self._refused_events) - refused):
            self._refused_events.discard(identifier)
            if identifier in accepted:
                self.health.recover("events:" + identifier)
            else:
                # Withdrawn, which does not prove a repair: reported once as stopped, then retired.
                self.health.report(
                    "events:" + identifier,
                    code="encoding_unavailable",
                    reason="stopped",
                    observation_id=identifier,
                )

    def stop_admission(self) -> None:
        if self.pid != os.getpid():
            return
        self._stop.set()
        self._leave()
        self._wake.set()
        if self.lifecycle is not None and self.lifecycle._monitor is not None:
            self.lifecycle._monitor.disarm()
        # The cleanup worker stops the client; startup can hold its lock.

    def flush(self, timeout: float) -> None:
        """Sends the events, spans and metrics captured so far, and captures on."""
        if self.pid != os.getpid() or self._native_events is None:
            return
        native, deadline = self._native_events.native, time.monotonic() + timeout
        native.wait(native.mark(), timeout / 2)
        native.flush_metrics(max(0.0, deadline - time.monotonic()))

    def shutdown(self, deadline: float) -> None:
        if self.pid != os.getpid():
            return
        self._leave()
        if self._closed:
            # Physical hook removal may have been refused by a host audit hook.
            # Retry using native's existing executor and the original deadline.
            if self.lifecycle is not None:
                self.lifecycle.shutdown(deadline)
            return
        self._closed = True
        self._stop.set()
        self._wake.set()

        def remaining() -> float:
            return max(0.0, deadline - time.monotonic())

        if self._native_events is not None:
            # The first of the exit steps: every open Observation span ends `shutdown`, its record
            # written now, so the drain below sends it.
            native_events = self._native_events.native
            core._contain_logged(native_events.end_spans, site="observations.spans.end")
        if self.lifecycle is not None:
            self.lifecycle.shutdown(deadline)
        if hasattr(self, "client"):
            self.client.shutdown(remaining())
        if self._thread is not None and self._thread is not threading.current_thread():
            try:
                self._thread.join(remaining())
            except RuntimeError:
                # Thread.start may be rejected by the host; still release every owner.
                pass
        if self._installer is not None:
            # Releases what discovery watches, pending targets' modules included, by the watch's
            # owner: a controller whose join timed out may still be in a pass, holding the
            # installer. A closed watch records nothing, and discovery stops watching and
            # sweeping from its next call.
            from struct_sdk_native._native import close_watch

            owner = self._watch_owner
            core._contain_logged(
                lambda: close_watch(owner), site="observations.discovery.close"
            )
        if self.health is not None:
            self.health.collect()
            self.health.shutdown(remaining())
        if self._native_events is not None:
            # Capture has stopped. What the ring holds is delivered first, with delivery still
            # open, so its export outcomes are in the counters; those are reported once more,
            # then the last metric interval is swapped out and handed to delivery, which the
            # drain below sends. The flush and the swap each wait at most half the time left, so
            # the drain always has its share of the one deadline.
            native = self._native_events.native
            lifecycle = self.lifecycle

            def flush() -> None:
                native.wait(native.mark(), remaining() / 2)

            core._contain_logged(flush, site="observations.metrics.flush")
            if lifecycle is not None:
                core._contain_logged(
                    lambda: self.metrics.record_capture(lifecycle.drain()), site="observations.metrics.report"
                )
            core._contain_logged(
                lambda: native.collect_metrics(remaining() / 2), site="observations.metrics.collect"
            )
        self._accepting = False
        if self._native_events is not None:
            native = self._native_events.native

            def drain() -> None:
                # The ring takes nothing more. Rust delivery sends what it holds until the
                # deadline, with the GIL released while it waits; at the deadline it gives up on
                # what it still holds, and the rest is abandoned and counted.
                native.close()
                native.close_delivery(remaining())
                native.finish_delivery()
                native.abandon()

            core._contain_logged(drain, site="observations.native_events.close")

    def release_after_fork(self) -> None:
        """Explicit child init, after native's lock-free disarm; never invoke parent exporters."""
        if self.pid == os.getpid():
            return
        if self.lifecycle is None:
            return
        reset = _span_reset(self._native_events)
        if not reset(self.lifecycle.fork_thread_id):
            # Retain the original code masks: a declaration may have been replaced while its
            # inherited frame is still running. Only child-owned Context cleanup is allowed; no
            # parent capture state or exporter is resumed.
            self.lifecycle.retain_fork_cleanup(reset)
            return
        if self.lifecycle.initialize(_no_python_output):
            self.lifecycle.close()
