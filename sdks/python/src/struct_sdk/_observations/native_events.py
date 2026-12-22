"""Native independent-event output: captured events go only to Struct.

Configuration and immutable layouts cross into Rust once, when the event path arms. A capture never
consults the host's logger, processors, limits or redaction settings: redaction patterns, field
limits, the resource and Struct's export identity are fixed when the path arms, and the plan applies
them. The capture callback reads only the live trace context. Captured events go only
to the compact ring, in the all-native format, and Rust delivery sends it; Python never sends an
event batch.
"""

from __future__ import annotations

import fnmatch
import json
import logging
import math
import sys
from dataclasses import dataclass
from importlib import import_module
from typing import TYPE_CHECKING, Any, Callable, Mapping

from opentelemetry import trace
from opentelemetry.sdk.resources import Resource

from struct_sdk import core

if TYPE_CHECKING:
    from struct_sdk._observations.outputs import OutputBinding

# The OTLP logs route's name: where Struct's own logs path sends health records while no native
# queue runs.
SIGNAL_LOGS = "logs"
# Compact Observation batches (the all-native delivery format): events, spans, span updates, metric
# points and health, sent as typed values against definitions the server owns. Ingest queues the
# batch; the consumer rebuilds it. Rust delivery sends them; Python never does.
SIGNAL_OBSERVATION_BATCHES = "observation_batches"


def batch_url(endpoint: str) -> str:
    """Where Rust delivery sends compact batches: Struct's ingest endpoint's batch route."""
    return f"{endpoint.rstrip('/')}/v1/observations/batches"


@dataclass(frozen=True)
class NativeLimits:
    """The native queue's and Rust delivery's limits. Starting values from the design: not yet
    qualified as the best. ``usable`` clamps each, so a bad value never reaches native code."""

    # The one export allowance the compact ring charges (`EventExportBudget`).
    max_records: int = 10_000
    max_bytes: int = 32 * 1024 * 1024
    # A compact batch's targets, and how long the ring waits for one to fill.
    batch_records: int = 512
    batch_bytes: int = 1024 * 1024
    schedule_delay_seconds: float = 1.0
    # Rust delivery: how long a batch is retried, its first backoff and one attempt's timeout.
    retry_budget_seconds: float = 60.0
    attempt_timeout_seconds: float = 10.0
    initial_backoff_seconds: float = 1.0
    # The size limit includes the encoded record and its 16-byte ring header.
    # An oversized record is refused as "record_too_large".
    max_record_bytes: int = 64 * 1024
    # OpenTelemetry's attribute limits, applied to an event's layout. 128 is OpenTelemetry's
    # default count; a string is cut at 4,096 UTF-8 bytes. Compact plans need exactly these.
    attribute_count_limit: int = 128
    attribute_value_length_limit: int = 4_096

    def usable(self) -> NativeLimits:
        """Limits that can't stall the queue or raise. A bad setting must never reach the host."""
        defaults = NativeLimits()

        def number(name: str, low: float, high: float) -> Any:
            value, default = getattr(self, name), getattr(defaults, name)
            try:
                value = type(default)(value)
                if value != value:  # NaN
                    return default
            except (TypeError, ValueError, OverflowError):
                return default
            return min(max(value, low), high)

        return NativeLimits(
            max_records=number("max_records", 1, 10_000_000),
            max_bytes=number("max_bytes", 1, 1 << 40),
            batch_records=number("batch_records", 1, 1_000_000),
            batch_bytes=number("batch_bytes", 1, 1 << 40),
            schedule_delay_seconds=number("schedule_delay_seconds", 0.0, 3600.0),
            retry_budget_seconds=number("retry_budget_seconds", 0.0, 3600.0),
            attempt_timeout_seconds=number("attempt_timeout_seconds", 0.01, 300.0),
            initial_backoff_seconds=number("initial_backoff_seconds", 0.001, 30.0),
            max_record_bytes=number("max_record_bytes", 1, 1 << 40),
            attribute_count_limit=number("attribute_count_limit", 0, 1_000_000),
            attribute_value_length_limit=number("attribute_value_length_limit", 0, 1 << 30),
        )


# The limits `configure` gives a new native owner. Production never changes them; tests replace
# this to shorten delays and budgets.
LIMITS = NativeLimits()


def _plain_value(value: Any, *, array: bool = True) -> bool:
    kind = type(value)
    if (kind is str or kind is bool):
        return True
    if kind is int:
        return -(1 << 63) <= value < (1 << 63)
    if kind is float:
        return math.isfinite(value)
    return bool(
        array
        and (kind is tuple or kind is list)
        and len(value) <= 128
        and all(_plain_value(item, array=False) for item in value)
    )


def current_trace() -> tuple[int, int, int]:
    """The live trace context of one capture: the current span's IDs and flags. Nothing else.

    The reference the native read is proved against (`struct_sdk_native._context_proof`). An event
    whose current span is of a proved class reads it natively, with no Python call, and this body
    does not run. If a span is wrapped, its class is unproved, or the instance differs
    from its proved class, the native reader falls back to calling this function
    once, under capture suppression, so it runs the span's own `get_span_context()` on that event:
    keep it this cheap. No process check: the native caller refuses in a process forked after the
    SDK armed (its fork guard).
    """
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


# The server's bound on ``X-Struct-Delivery`` (``_DELIVERY`` in its runtime routes).
_DELIVERY_HEADER_MAX = 512


def otel_span_current() -> tuple[Any, Callable[[int, int, str], Any], Callable[[Any, int, int], Any]] | None:
    """OpenTelemetry's context variable, a Context builder and a fork-time restorer, when its
    private names are what the native set expects, otherwise None.

    Checked once at ``init()``. Struct sets its Observation span current in OpenTelemetry's context
    only when Struct installed the tracer provider and ddtrace was not detected; this checks that
    ``_RUNTIME_CONTEXT`` is OpenTelemetry's ``ContextVarsRuntimeContext`` holding an exact
    ``ContextVar`` as ``_current_context``, and that ``_SPAN_KEY`` is a string.
    The builder calls OpenTelemetry's public constructors once per span.
    """
    import contextvars

    try:
        from opentelemetry import context as otel_context
        from opentelemetry.context.contextvars_context import ContextVarsRuntimeContext
        from opentelemetry.trace import (
            INVALID_SPAN,
            NonRecordingSpan,
            SpanContext,
            TraceFlags,
            TraceState,
            get_current_span,
            set_span_in_context,
        )
        from opentelemetry.trace.propagation import _SPAN_KEY

        runtime = otel_context._RUNTIME_CONTEXT
        variable = runtime.__dict__.get("_current_context")
        if type(runtime) is not ContextVarsRuntimeContext or type(variable) is not contextvars.ContextVar:
            return None
        if type(_SPAN_KEY) is not str:
            return None
    except Exception:  # noqa: BLE001 - an OpenTelemetry the check can't read is refused.
        return None
    sampled = TraceFlags(TraceFlags.SAMPLED)
    get_current = otel_context.get_current

    def build(trace_id: int, span_id: int, trace_state: str) -> Any:
        # The span's own trace state (its parent's, already checked as W3C natively), so
        # instrumentation and propagation inside it carry the vendor entries on.
        state = TraceState.from_header([trace_state]) if trace_state else None
        span = NonRecordingSpan(SpanContext(trace_id, span_id, False, sampled, state))
        return set_span_in_context(span, get_current())

    def restore(previous: Any, trace_id: int, span_id: int) -> Any:
        # In a forked child, for a parent's span that is still current here: the current Context
        # with only the span put back to what it replaced, so whatever was added since (baggage)
        # stays. None when another span is current now (another trace or span ID): the host's,
        # left as it is.
        current = get_current()
        found = get_current_span(current).get_span_context()
        if (found.trace_id, found.span_id) != (trace_id, span_id):
            return None
        parent = INVALID_SPAN if previous is contextvars.Token.MISSING else get_current_span(previous)
        return set_span_in_context(parent, current)

    return variable, build, restore


def ddtrace_reader(trace_source: str = "auto") -> Callable[[], tuple[int, int, int]] | None:
    """The ddtrace trace source, when ddtrace is loaded and tracing now; else `None`.

    Detected once, at `init()`: ddtrace imported later is not read until the process starts again.
    With ddtrace loaded, the OpenTelemetry API is not read. The reader calls ddtrace's public
    `current_span()` on every event (one of the two named exceptions to "no Python call per
    event"), falls back to `current_trace_context()` for a context continued from a request with no
    local span, reads the IDs only (never the sampled flag, so ddtrace's sampling decision never
    moves), writes the flags "sampled", and lets every exception out to the native caller. The
    native caller sends that event without trace context and counts it `context_unproven`; what the
    host's own signal handler raised inside the call (a `KeyboardInterrupt`, a `SystemExit`, or any
    exception with an installed Python signal handler's frame in its traceback) it also raises
    again on the main thread, once none of Struct's own work is running there. ddtrace loaded with
    its tracer disabled (ddtrace's own `tracer.enabled`, which `DD_TRACE_ENABLED=false` turns off)
    leaves the OpenTelemetry source in place, and `init(trace_source="opentelemetry")` turns the
    ddtrace source off. Events the source sends without IDs are counted `context_empty`.
    """
    if trace_source == "opentelemetry":
        return None
    ddtrace = sys.modules.get("ddtrace")
    if ddtrace is None:
        return None
    try:
        # ddtrace 3 and 4 export the global tracer from `ddtrace.trace`; 2 from `ddtrace`.
        tracer = getattr(sys.modules.get("ddtrace.trace"), "tracer", None) or getattr(
            ddtrace, "tracer", None
        )
        if tracer is None or getattr(tracer, "enabled", True) is False:
            return None
        current_span = tracer.current_span
        current_trace_context = tracer.current_trace_context
    except Exception:
        # An unreadable ddtrace means no ddtrace source.
        return None

    def ddtrace_trace() -> tuple[int, int, int]:
        # A failure goes out to the native caller, which counts it and tells the host's own
        # signal handler's exceptions from the read's.
        span = current_span()
        if span is not None:
            return span.trace_id, span.span_id, 1
        context = current_trace_context()
        if context is not None and context.trace_id and context.span_id:
            return context.trace_id, context.span_id, 1
        return 0, 0, 0

    return ddtrace_trace


class NativeEvents:
    def __init__(self, native: Any, patterns: tuple[str, ...], limits: NativeLimits, budget: Any) -> None:
        self.native, self.patterns, self.limits = native, patterns, limits
        self.budget = budget
        self.trace_source = "opentelemetry"
        self._routing: Any = None
        self._routing_sent: Any = None
        self._routing_version = 0
        self._refused_sent: dict[str, int] = {}
        self._refused_answered: dict[str, int] = {}
        self._compact_refused = False
        # Why Python turned compact off, as a health code, or None (`compact_off_code`).
        self._compact_off: str | None = None

    def start_rust_delivery(self, endpoint: str, headers: Mapping[str, str]) -> bool:
        """Rust delivers the compact ring and its health lane to ``endpoint``'s batch route from now
        on, with Struct's own ``headers``: one data sender and one health-only sender, threads of
        their own that never take the GIL. False with a URL or
        header that can never be sent, or any failure here: then compact is turned off before
        event registration, so registrations are refused and their captures are dropped without a
        `compact_off` count. Observations still start; Python never sends a batch."""
        started = [False]
        core._contain_logged(
            lambda: started.__setitem__(0, self._start_rust_delivery(endpoint, headers)),
            site="observations.native_events.start_rust_delivery",
        )
        if not started[0]:
            self._compact_off = self._compact_off or "delivery_unavailable"
            core._contain_logged(
                self.native.disable_compact, site="observations.native_events.disable_compact"
            )
        return started[0]

    def _start_rust_delivery(self, endpoint: str, headers: Mapping[str, str]) -> bool:
        from struct_sdk._observations.routing import RoutingResolver

        url = batch_url(endpoint)
        # The first routing set goes to Rust before delivery is configured, so no sender starts
        # without one.
        self._routing = RoutingResolver(url)
        self._refresh_routing()
        limits = self.limits
        return bool(self.native.configure_delivery(
            url,
            [(key, value) for key, value in headers.items()],
            retry_budget=limits.retry_budget_seconds,
            initial_backoff=limits.initial_backoff_seconds,
            attempt_timeout=limits.attempt_timeout_seconds,
        ))

    def delivery_header(self) -> str | None:
        """Rust delivery's status as the ``X-Struct-Delivery`` header's value: ``key=value`` pairs
        separated by ``; ``. Ages are seconds, to a tenth; a key with nothing to report is left
        out; ``refused`` lists ``reason:count`` pairs. None without Rust delivery."""
        if self._routing is None:
            return None
        status = self.native.delivery_status()
        if not status:
            # A forked child's inherited owner reports nothing: no header rather than an empty one.
            return None
        parts = ["v=1"]
        for key in ("ok_age", "failure_age", "tick_age", "swap_age"):
            if (value := status.get(key)) is not None:
                parts.append(f"{key}={min(float(value), 1e9):.1f}")
        for key in ("failure", "probe"):
            if (value := status.get(key)) is not None:
                parts.append(f"{key}={value}")
        # Which came last, from the unrounded ages: two ages a few milliseconds apart round to
        # the same tenth, and the server must not mistake a fresh failure for a recovery.
        ok_age, failure_age = status.get("ok_age"), status.get("failure_age")
        if failure_age is not None and (ok_age is None or float(failure_age) < float(ok_age)):
            parts.append("latest=failure")
        elif ok_age is not None:
            parts.append("latest=ok")
        # Refusals since the last request the server answered, so a count goes back to zero once
        # it was seen; `delivery_answered` moves the base.
        refused = {reason: int(count) for reason, count in (status.get("refused") or {}).items()}
        # Captures this process refused after a fork, before it re-armed (or because it could
        # not): its first request after re-arm reports them.
        refused.update(_fork_refusals())
        self._refused_sent = refused
        since = {
            reason: count - self._refused_answered.get(reason, 0)
            for reason, count in refused.items()
            if count > self._refused_answered.get(reason, 0)
        }
        if since:
            parts.append("refused=" + ",".join(f"{reason}:{count}" for reason, count in sorted(since.items())))
        value = "; ".join(parts)
        # The server bounds the header at 512 characters and would refuse the whole request past
        # it: the status is left out instead.
        return value if len(value) <= _DELIVERY_HEADER_MAX else None

    def delivery_answered(self) -> None:
        """A configuration request that carried the status was answered: its refusals were seen."""
        self._refused_answered = self._refused_sent

    def refresh_routing(self) -> None:
        """Resolves proxy and trust again and hands Rust a new routing set if they changed, and
        starts any sender that could not start before. Runs on the configuration poller's thread
        after every poll; a failure leaves the last set in force."""
        core._contain_logged(self._refresh_routing, site="observations.native_events.refresh_routing")
        if self._routing is not None:
            core._contain_logged(self.native.keep_delivery, site="observations.native_events.keep_delivery")

    def _refresh_routing(self) -> None:
        resolver = self._routing
        if resolver is None:
            return
        routing = resolver.resolve()
        if not routing.rust_can_use_proxy:
            # A proxy Rust would use differently from `requests` (a SOCKS proxy, or credentials
            # sent another way): compact capture stops for this process, so new events are refused
            # and counted; records already queued are still sent by Rust.
            self._compact_off = self._compact_off or "proxy_unsupported"
            self.native.disable_compact()
            if not self._compact_refused:
                self._compact_refused = True
                logging.getLogger("struct_sdk").warning(
                    "Struct: Observation events are off: Rust delivery can't use this proxy as "
                    "requests does; events are not captured"
                )
        if routing == self._routing_sent:
            return
        self._routing_version += 1
        # A set Rust could not build still replaces the last one there, so it is never treated
        # as sent: whatever set comes next, the same as an earlier one included, is handed over.
        built = self.native.set_routing(
            self._routing_version, routing.proxy, list(routing.ca_files), list(routing.ca_dirs), routing.https
        )
        self._routing_sent = routing if built else None

    def encoding(self, binding: OutputBinding, encoding: Mapping[str, Any] | None) -> bytes | None:
        """The document that goes beside a binding's layouts: the server's compact encodings for
        its event outputs, or None. ``encoding`` maps each event output's ID to its block (``id``
        and canonical ``definition``); a single block (``id`` at its top) is the one event output's.
        For a binding with one layout the document is that block, for several an object keyed by
        output ID. If an encoding cannot be written, this returns None and native registration
        refuses the binding's event outputs."""
        if not encoding:
            return None
        try:
            events = [action.output_id for action in binding.actions.values() if action.kind == "event"]
            blocks = {events[0]: encoding} if "id" in encoding and len(events) == 1 else dict(encoding)
            entries = {
                output: {"definition_id": binding.definition_id, **blocks[output]}
                for output in events
                if isinstance(blocks.get(output), Mapping)
            }
            if not entries:
                return None
            if len(events) == 1 and binding.actions.get("/emit/event") is not None and len(binding.actions) == 1:
                return json.dumps(next(iter(entries.values())), ensure_ascii=False).encode()
            return json.dumps(entries, ensure_ascii=False).encode()
        except Exception:  # noqa: BLE001 - see the docstring
            return None

    def layout(self, binding: OutputBinding) -> bytes | None:
        """The native layout document of a binding's event outputs, or None when it has none or
        one of them can't be written natively (all of a binding's events take one path). One
        independent event is a single layout; anything else (a point definition with several
        outputs, a paired definition's event rules) is an array of them, one per event output.
        Spans, span updates and metrics are captured natively whatever this returns."""
        events = [(path, action) for path, action in binding.actions.items() if action.kind == "event"]
        if not events:
            return None
        documents = []
        for path, action in events:
            document = self._event_layout(binding, path, action)
            if document is None:
                return None
            documents.append(document)
        single = len(binding.actions) == 1 and events[0][0] == "/emit/event"
        return json.dumps(documents[0] if single else documents, ensure_ascii=False).encode()

    def _event_layout(self, binding: OutputBinding, path: str, action: Any) -> dict[str, Any] | None:
        """One event output's layout, or None when an attribute is neither a captured field nor a
        plain value."""
        if any(
            not (type(value) is dict and set(value) == {"field"})
            and not _plain_value(value)
            for value in action.spec.get("attributes", {}).values()
        ):
            return None
        keys = (
            *action.spec.get("attributes", {}),
            *binding.code,
            "struct.capture.metadata_version",
            "struct.capture.refs",
            "struct.capture.field_states",
            "log.record.uid",
        )
        return dict(
            path=path,
            output=action.output_id,
            prefix=action.prefix,
            name=action.spec["name"],
            severity=action.spec.get("severity", "info").upper(),
            attributes=list(action.spec.get("attributes", {}).items()),
            code=list(binding.code.items()),
            redact=[
                k
                for k in keys
                if any(fnmatch.fnmatchcase(k.lower(), p) for p in self.patterns)
            ],
            # Struct's own limits, not the host logger's: at most this many attributes, and no
            # string over this many UTF-8 bytes (a longer one is cut to it at a character and
            # marked `truncated`).
            count_limit=self.limits.attribute_count_limit,
            length_limit=self.limits.attribute_value_length_limit,
        )

    def compact_off_code(self) -> str | None:
        """Why events are no longer captured, as a health code, or None while the native queue
        takes them. Native keeps the first stop reason: a specific one wins, and Python's own cause
        names native's generic `disabled`, so a later proxy refusal never hides an earlier stop."""
        reason = self.native.compact_off_reason()
        if reason is not None and reason != "disabled":
            return _COMPACT_OFF_CODES.get(reason, "compact_off")
        return self._compact_off or (None if reason is None else "compact_off")

    def arm_context(self) -> bool:
        """Prove the native trace-context read again if no proof stands, or a span class was met
        since the last proof. Controller thread only; Python (the proof) runs here. True when a
        proof stands or the source is not read natively (ddtrace)."""
        from struct_sdk_native._context_proof import prove

        return bool(self.native.arm_context(prove))

    def unbind(self, key: tuple[int, str, str]) -> None:
        """Ends a binding's native layouts, metrics and span outputs. Native keeps those of a key
        with a paired invocation still open until it ends, and open spans keep the plans they
        name."""
        self.native.unregister(*key)
        self.native.unregister_spans(*key)
        self.native.release_binding(*key)


# Native's reasons for stopping the compact queue, as health codes.
_COMPACT_OFF_CODES = {
    "no_seed": "no_random_bytes",
    "route_missing": "batch_route_missing",
    "ring_unavailable": "ring_unavailable",
    "disabled": "compact_off",
}


def _fork_refusals() -> dict[str, int]:
    """This process's non-zero fork refusal counts, by reason (`fork_counts`); none without the
    native module."""
    try:
        counts = import_module("struct_sdk_native._native").fork_counts
    except ImportError:
        return {}
    return {str(reason): int(count) for reason, count in counts().items() if count}


def configure(
    resource: Any,
    trace_source: str = "auto",
    instance_id: str | None = None,
) -> NativeEvents | None:
    """Called during explicit init, or in a forked child's re-arm (with its own ``instance_id``).
    None when the extension is missing or the owner can't be made: then no Observation output has
    a path, standalone events are not installed (`events_unavailable`), and the health records go
    through the SDK's own logs path.

    ``resource`` is the SDK's own resource, read here once, with Struct's export identity added;
    the owner takes `LIMITS`. The runtime gives the installer its redaction patterns when it
    configures events.
    """
    events: Any = None
    try:
        native = import_module("struct_sdk_native._native")
        if type(resource) is not Resource:
            return None
        resource = core._with_identity(resource)
        if instance_id is not None:
            # A re-armed child: its own instance, without changing the SDK's resource.
            resource = Resource(
                {**resource.attributes, "service.instance.id": instance_id},
                resource.schema_url,
            )
        if any(
            type(key) is not str or not _plain_value(value)
            for key, value in resource.attributes.items()
        ):
            return None
        limits = LIMITS.usable()
        document = dict(
            resource=list(resource.attributes.items()),
            schema_url=resource.schema_url or "",
            record_bytes=limits.max_record_bytes,
            batch_records=limits.batch_records,
            batch_bytes=limits.batch_bytes,
            delay=limits.schedule_delay_seconds,
        )
        budget = native.EventExportBudget(limits.max_records, limits.max_bytes)
        ddtrace = ddtrace_reader(trace_source)
        source = ddtrace or current_trace
        encoded = json.dumps(document, ensure_ascii=False).encode()
        events = native.ObservationEvents(
            budget, source, encoded, native_context=ddtrace is None
        )
        owner = NativeEvents(events, core._redact_patterns, limits, budget)
        owner.trace_source = "opentelemetry" if ddtrace is None else "ddtrace"
        owner.arm_context()
        return owner
    except BaseException:  # noqa: BLE001 - native optimization must never prevent SDK init
        core._contain_logged(lambda: None, site="observations.native_events.configure")
        if events is not None:
            core._contain_logged(events.close, site="observations.native_events.configure")
        return None
