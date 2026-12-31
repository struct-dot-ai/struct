"""Parity of the native OTLP encoder (`_native.encode_otlp_spans` / `encode_otlp_logs`) with
OpenTelemetry Python's `encode_spans` / `encode_logs`: the same bytes, and equal decoded messages.
Needs the compiled module, `opentelemetry-sdk` and `opentelemetry-exporter-otlp-proto-common`."""

from __future__ import annotations

import copy
import gc
import logging
import os
import threading
import weakref
from collections.abc import Mapping
from typing import Any

import pytest

# CI sets these where the compiled module and OpenTelemetry are installed, so a skip would
# hide a failure there.
if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_OTEL"):
    for _required in (
        "struct_sdk_native._native",
        "opentelemetry.sdk",
        "opentelemetry.exporter.otlp.proto.common",
    ):
        __import__(_required)
native = pytest.importorskip("struct_sdk_native._native")
pytest.importorskip("opentelemetry.sdk")
pytest.importorskip("opentelemetry.exporter.otlp.proto.common")

from opentelemetry import trace as trace_api
from opentelemetry._logs import LogRecord as APILogRecord
from opentelemetry._logs import SeverityNumber
from opentelemetry.attributes import BoundedAttributes
from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs
from opentelemetry.exporter.otlp.proto.common.trace_encoder import encode_spans
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
    ExportLogsServiceRequest,
)
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
    ExportTraceServiceRequest,
)
from opentelemetry.sdk._logs import LoggerProvider, LoggingHandler, ReadableLogRecord
from opentelemetry.sdk._logs.export import (
    InMemoryLogRecordExporter,
    SimpleLogRecordProcessor,
)
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import (
    Event,
    ReadableSpan,
    SpanLimits,
    SpanProcessor,
    TracerProvider,
)
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.util.instrumentation import InstrumentationScope
from opentelemetry.trace import (
    Link,
    SpanContext,
    SpanKind,
    Status,
    StatusCode,
    TraceFlags,
    TraceState,
)

IDENTITY = {
    "host.name": "web-1",
    "service.name": "ignored-present",
    "process.runtime.name": "cpython",
}
REDACTED = "[REDACTED]"


def assert_spans(spans: Any, **options: Any) -> None:
    expected = encode_spans(spans).SerializeToString()
    actual = native.encode_otlp_spans(spans, **options)
    assert ExportTraceServiceRequest.FromString(
        actual
    ) == ExportTraceServiceRequest.FromString(expected)
    assert actual == expected


def assert_logs(batch: Any, **options: Any) -> None:
    expected = encode_logs(batch).SerializeToString()
    actual = native.encode_otlp_logs(batch, **options)
    assert ExportLogsServiceRequest.FromString(
        actual
    ) == ExportLogsServiceRequest.FromString(expected)
    assert actual == expected


def tracer(
    resource: Resource | None = None, limits: SpanLimits | None = None, **scope: Any
) -> Any:
    exporter = InMemorySpanExporter()
    provider = TracerProvider(
        resource=resource or Resource.create({"service.name": "api"}),
        span_limits=limits,
    )
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    return provider.get_tracer(scope.pop("name", "app"), **scope), exporter


def asgi_spans() -> list[Any]:
    t, exporter = tracer(
        name="opentelemetry.instrumentation.asgi",
        instrumenting_library_version="0.66b2",
    )
    with t.start_as_current_span("GET /items/{item_id}", kind=SpanKind.SERVER) as span:
        span.set_attributes(
            {
                "http.method": "GET",
                "http.scheme": "http",
                "http.host": "127.0.0.1:8000",
                "net.host.port": 8000,
                "http.flavor": "1.1",
                "http.target": "/items/42",
                "http.url": "http://127.0.0.1:8000/items/42",
                "net.peer.ip": "127.0.0.1",
                "net.peer.port": 51234,
                "http.user_agent": "bench/1.0",
                "http.server_name": "127.0.0.1:8000",
                "http.route": "/items/{item_id}",
                "http.status_code": 200,
            }
        )
        with t.start_as_current_span("GET /items/{item_id} http send") as child:
            child.set_attribute("asgi.event.type", "http.response.start")
    return list(exporter.get_finished_spans())


def test_asgi_server_spans() -> None:
    assert_spans(asgi_spans())


def test_empty_batch() -> None:
    assert_spans([])
    assert_logs([])


def test_every_attribute_type_event_link_status_and_kind() -> None:
    t, exporter = tracer(
        resource=Resource(
            {"service.name": "svc", "deployment.environment": "prod", "n": 3},
            "https://schema/r",
        ),
        name="lib",
        instrumenting_library_version="1.2",
        schema_url="https://schema/s",
        attributes={"scope.a": 1, "scope.b": [True, False]},
    )
    remote = SpanContext(
        0xABC,
        0xDEF,
        is_remote=True,
        trace_flags=TraceFlags(1),
        trace_state=TraceState([("v", "1"), ("w", "x")]),
    )
    local = SpanContext(
        0x1234567890ABCDEF1234567890ABCDEF, 0x1122334455667788, is_remote=False
    )
    parent = trace_api.set_span_in_context(trace_api.NonRecordingSpan(remote))
    for kind in SpanKind:
        with t.start_as_current_span(
            f"op-{kind.name}",
            kind=kind,
            context=parent,
            links=[Link(remote, {"link.attr": "a", "n": 2}), Link(local)],
            attributes={
                "s": "text",
                "b": True,
                "i": -(2**63),
                "big": 2**63 - 1,
                "f": 1.5,
                "nan": float("nan"),
                "bytes": b"\x00\x01",
                "ss": ["a", "b"],
                "bs": (True, False),
                "is": [1, 2, 3],
                "fs": [0.5, -1.0],
                "empty": [],
                "unicode": "h\u00e9llo \u2603",
            },
        ) as span:
            span.add_event("evt", {"e.k": "v", "e.n": 7}, timestamp=123)
            span.add_event("bare")
            if kind is SpanKind.CLIENT:
                span.set_status(Status(StatusCode.ERROR, "boom"))
            elif kind is SpanKind.SERVER:
                span.set_status(StatusCode.OK)
    spans = list(exporter.get_finished_spans())
    assert len(spans) == 5
    assert_spans(spans)


def test_nan_bytes_compare() -> None:
    # NaN != NaN in message equality, so the case above also checks bytes; check bytes alone too.
    t, exporter = tracer()
    with t.start_as_current_span(
        "x", attributes={"nan": float("nan"), "inf": float("-inf")}
    ):
        pass
    spans = exporter.get_finished_spans()
    assert native.encode_otlp_spans(spans) == encode_spans(spans).SerializeToString()


def test_dropped_counts_and_trace_state() -> None:
    limits = SpanLimits(
        max_span_attributes=2,
        max_events=1,
        max_links=1,
        max_event_attributes=1,
        max_link_attributes=1,
    )
    t, exporter = tracer(limits=limits)
    ctx = SpanContext(5, 6, is_remote=False, trace_state=TraceState([("k", "v")]))
    with t.start_as_current_span(
        "x",
        links=[Link(ctx, {"a": 1, "b": 2}), Link(ctx)],
        attributes={"a": 1, "b": 2, "c": 3},
    ) as span:
        span.add_event("e1", {"a": 1, "b": 2})
        span.add_event("e2")
    spans = exporter.get_finished_spans()
    assert (
        spans[0].dropped_attributes == 1
        and spans[0].dropped_events == 1
        and spans[0].dropped_links == 1
    )
    assert_spans(spans)


def test_resource_and_scope_grouping() -> None:
    first, exporter_one = tracer(resource=Resource({"service.name": "a"}), name="one")
    second, exporter_two = tracer(
        resource=Resource({"service.name": "b"}, "https://s"),
        name="two",
        schema_url="https://x",
    )
    equal, exporter_three = tracer(
        resource=Resource({"service.name": "a"}), name="one", attributes={"other": 1}
    )
    spans = []
    for t in (first, second, equal, first):
        with t.start_as_current_span("s"):
            pass
    for exporter in (exporter_one, exporter_two, exporter_three):
        spans.extend(exporter.get_finished_spans())
    spans.reverse()
    manual = ReadableSpan(
        "manual",
        context=SpanContext(1, 2, False),
        resource=Resource({"service.name": "b"}, "https://s"),
        attributes={"plain": "dict", "huge": 2**70},
        events=[Event("e", {"x": 1}, timestamp=5)],
        links=(Link(SpanContext(3, 4, True)),),
        start_time=None,
        end_time=7,
    )
    assert_spans([*spans, manual, manual])


def test_unencodable_attribute_values_are_skipped() -> None:
    span = ReadableSpan(
        "x",
        context=SpanContext(1, 2, False),
        attributes={
            "ok": 1,
            "huge": 2**64,
            "sur": "a\ud800b",
            "nested": {"k": [1, {"z": b"y"}]},
        },
    )
    logging.disable(logging.CRITICAL)
    try:
        assert_spans([span])
    finally:
        logging.disable(logging.NOTSET)


class Proxy:
    """What the Struct exporter wraps a span in today: the resource with the identity added,
    attributes redacted."""

    def __init__(
        self, wrapped: Any, identity: Mapping[str, Any], patterns: tuple[str, ...]
    ) -> None:
        self._w, self._identity, self._patterns = wrapped, identity, patterns

    def __getattr__(self, name: str) -> Any:
        return getattr(self._w, name)

    def _redact(self, attributes: Any) -> Any:
        import fnmatch

        if not attributes or not self._patterns:
            return attributes
        return {
            k: REDACTED
            if any(fnmatch.fnmatchcase(str(k).lower(), p) for p in self._patterns)
            else v
            for k, v in attributes.items()
        }

    @property
    def attributes(self) -> Any:
        return self._redact(self._w.attributes)

    @property
    def events(self) -> Any:
        proxy = self

        class E:
            def __init__(self, e: Any) -> None:
                self._e = e

            def __getattr__(self, n: str) -> Any:
                return getattr(self._e, n)

            @property
            def attributes(self) -> Any:
                return proxy._redact(self._e.attributes)

        return tuple(E(e) for e in self._w.events)

    @property
    def resource(self) -> Any:
        r = self._w.resource
        missing = {k: v for k, v in self._identity.items() if k not in r.attributes}
        return Resource({**missing, **r.attributes}, r.schema_url) if missing else r


def test_extra_resource_attributes_and_redaction() -> None:
    spans = asgi_spans()
    t, exporter = tracer()
    with t.start_as_current_span(
        "s", attributes={"Password": "x", "user.token": "t", "keep": 1}
    ) as span:
        span.add_event("e", {"db.password": "p", "fine": True})
    spans += list(exporter.get_finished_spans())
    patterns = ("*password*", "*.tok?n", "?eep")
    expected = encode_spans(
        [Proxy(s, IDENTITY, patterns) for s in spans]
    ).SerializeToString()
    actual = native.encode_otlp_spans(
        spans, extra_resource_attributes=IDENTITY, redact=list(patterns)
    )
    assert actual == expected
    assert (
        native.encode_otlp_spans(spans, extra_resource_attributes={})
        == encode_spans(spans).SerializeToString()
    )


def logger_provider(
    resource: Resource | None = None,
) -> tuple[LoggerProvider, InMemoryLogRecordExporter]:
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(
        resource=resource or Resource.create({"service.name": "api"})
    )
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    return provider, exporter


def handler_logs() -> list[Any]:
    provider, exporter = logger_provider()
    log = logging.getLogger("bench.app")
    log.propagate = False
    log.setLevel(logging.INFO)
    handler = LoggingHandler(level=logging.INFO, logger_provider=provider)
    log.addHandler(handler)
    try:
        t, _ = tracer()
        with t.start_as_current_span("req"):
            log.info("handled request %s", "/items/42", extra={"user.id": 42})
        log.warning("no span here")
        try:
            raise ValueError("bad")
        except ValueError:
            log.exception("failed")
    finally:
        log.removeHandler(handler)
    return list(exporter.get_finished_logs())


def test_logging_handler_records() -> None:
    logs = handler_logs()
    assert any(
        "code.function.name" in (r.log_record.attributes or {})
        or "code.function" in (r.log_record.attributes or {})
        for r in logs
    )
    assert_logs(logs)


def test_log_bodies_severity_event_name_and_scopes() -> None:
    provider, exporter = logger_provider(Resource({"service.name": "x"}, "https://r"))
    other = provider.get_logger("other", "2.0", "https://scope", attributes={"sa": "v"})
    main = provider.get_logger("main")
    bodies: list[Any] = [
        "text",
        7,
        2.5,
        True,
        b"raw",
        None,
        ["a", 1, [2.0, None]],
        {"k": {"n": [1, {"d": b"x"}]}, "t": True},
        ("tuple", 1),
    ]
    for index, body in enumerate(bodies):
        (other if index % 2 else main).emit(
            APILogRecord(
                timestamp=1000 + index,
                observed_timestamp=2000 + index,
                trace_id=index and 0xAB,
                span_id=index and 0xCD,
                trace_flags=TraceFlags(index % 2),
                severity_text="WARN" if index % 3 else None,
                severity_number=SeverityNumber.WARN if index % 3 else None,
                body=body,
                attributes={"a": index, "nested": {"m": [1, 2]}, "list": ["x", "y"]},
                event_name="evt.name" if index == 2 else None,
            )
        )
    assert_logs(list(exporter.get_finished_logs()))


def test_log_extra_resource_redaction_and_body_normalization() -> None:
    provider, exporter = logger_provider()
    logger = provider.get_logger("l")
    logger.emit(
        APILogRecord(
            timestamp=1,
            body={
                "none": None,
                "l": [None, (1,)],
                3: "k",
            },
            attributes={"secret.key": "s", "ok": 1},
        )
    )
    logger.emit(APILogRecord(timestamp=2, body=None))
    logs = list(exporter.get_finished_logs())

    def body_value(value: Any) -> Any:
        if isinstance(value, (str, bytes, bool, int, float)):
            return value
        if isinstance(value, Mapping):
            return {str(k): body_value(v) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [body_value(v) for v in value]
        return str(value)

    class Rec:
        def __init__(self, r: Any) -> None:
            self._r = r

        def __getattr__(self, n: str) -> Any:
            return getattr(self._r, n)

        @property
        def body(self) -> Any:
            return None if self._r.body is None else body_value(self._r.body)

        @property
        def attributes(self) -> Any:
            return {
                k: REDACTED if k.startswith("secret") else v
                for k, v in self._r.attributes.items()
            }

    class Item:
        def __init__(self, i: Any) -> None:
            self._i = i

        def __getattr__(self, n: str) -> Any:
            return getattr(self._i, n)

        @property
        def log_record(self) -> Any:
            return Rec(self._i.log_record)

        @property
        def resource(self) -> Any:
            r = self._i.resource
            missing = {k: v for k, v in IDENTITY.items() if k not in r.attributes}
            return Resource({**missing, **r.attributes}, r.schema_url)

    expected = encode_logs([Item(i) for i in logs]).SerializeToString()
    actual = native.encode_otlp_logs(
        logs,
        extra_resource_attributes=IDENTITY,
        redact=["secret*"],
        normalize_body=True,
    )
    assert actual == expected


def test_faults_raise_value_error() -> None:
    bad = ReadableSpan("x", context=SpanContext(-1, 2, False))
    with pytest.raises(ValueError):
        native.encode_otlp_spans([bad])
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(APILogRecord(body=object()))
    with pytest.raises(ValueError):
        native.encode_otlp_logs(exporter.get_finished_logs())
    assert isinstance(exporter.get_finished_logs()[0], ReadableLogRecord)
    scope = InstrumentationScope("s")
    assert scope


class View:
    """An item with some attributes replaced, as Struct's exporter views are."""

    def __init__(self, wrapped: Any, **overrides: Any) -> None:
        self._w, self._overrides = wrapped, overrides

    def __getattr__(self, name: str) -> Any:
        if name in self._overrides:
            return self._overrides[name]
        return getattr(self._w, name)


def with_identity(resource: Resource, identity: Mapping[str, Any]) -> Resource:
    missing = {k: v for k, v in identity.items() if k not in resource.attributes}
    return (
        Resource({**missing, **resource.attributes}, resource.schema_url)
        if missing
        else resource
    )


def test_resources_equal_once_the_identity_is_added_share_a_group() -> None:
    """OpenTelemetry's encoder groups the resources Struct's views return, with the identity added:
    a resource lacking `host.name` and one carrying the same value become one group."""
    identity = {"host.name": "web-1"}
    bare = Resource({"service.name": "api"})
    full = Resource({"service.name": "api", "host.name": "web-1"})
    other = Resource({"service.name": "api", "host.name": "web-2"})
    spans = []
    for resource in (bare, full, other, bare):
        t, exporter = tracer(resource)
        with t.start_as_current_span("s"):
            pass
        spans += list(exporter.get_finished_spans())
    expected = encode_spans(
        [View(s, resource=with_identity(s.resource, identity)) for s in spans]
    ).SerializeToString()
    actual = native.encode_otlp_spans(spans, extra_resource_attributes=identity)
    assert ExportTraceServiceRequest.FromString(
        actual
    ) == ExportTraceServiceRequest.FromString(expected)
    assert actual == expected
    assert len(ExportTraceServiceRequest.FromString(actual).resource_spans) == 2

    logs = []
    for resource in (bare, full, other, bare):
        provider, exporter = logger_provider(resource)
        provider.get_logger("l").emit(APILogRecord(timestamp=1, body="b"))
        logs += list(exporter.get_finished_logs())
    expected = encode_logs(
        [View(i, resource=with_identity(i.resource, identity)) for i in logs]
    ).SerializeToString()
    actual = native.encode_otlp_logs(logs, extra_resource_attributes=identity)
    assert actual == expected
    assert len(ExportLogsServiceRequest.FromString(actual).resource_logs) == 2


def test_colliding_body_keys_keep_the_first_position_and_the_last_value() -> None:
    """Struct's `_body_value` builds a dict with `str()` keys: `{1: "old", "1": "new"}` becomes
    `{"1": "new"}`, at the root and inside a nested mapping."""
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(
            timestamp=1, body={1: "old", "a": 0, "1": "new", "n": {2: "x", "2": "y"}}
        )
    )
    logs = list(exporter.get_finished_logs())
    normalized = {"1": "new", "a": 0, "n": {"2": "y"}}
    expected = encode_logs(
        [View(i, log_record=View(i.log_record, body=normalized)) for i in logs]
    ).SerializeToString()
    assert native.encode_otlp_logs(logs, normalize_body=True) == expected


def nested(levels: int) -> Any:
    value: Any = 1
    for _ in range(levels):
        value = [value]
    return value


@pytest.mark.parametrize("levels", [30, 31, 32, 33])
def test_values_nested_past_the_bound_refuse_the_batch(levels: int) -> None:
    """Up to 31 levels of nesting encode as OpenTelemetry's encoder does. Deeper, where that encoder
    may still keep the value or may leave the attribute out depending on its protobuf runtime
    (upb: past 50 lists or 33 mappings), the whole batch is refused with `ValueError`, so Struct's
    exporter sends it with OpenTelemetry's encoder and both paths agree."""
    span = ReadableSpan(
        "x",
        context=SpanContext(1, 2, False),
        attributes={"deep": nested(levels), "ok": 1},
    )
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(timestamp=1, body="b", attributes={"deep": nested(levels)})
    )
    logs = list(exporter.get_finished_logs())
    if levels <= 31:
        assert_spans([span])
        assert_logs(logs)
    else:
        with pytest.raises(ValueError, match="nested too deeply"):
            native.encode_otlp_spans([span])
        with pytest.raises(ValueError, match="nested too deeply"):
            native.encode_otlp_logs(logs)


class Interrupting(Mapping):
    """A mapping whose `items()` raises `KeyboardInterrupt`, as a signal arriving there would."""

    def __getitem__(self, key: Any) -> Any:
        raise KeyError(key)

    def __iter__(self) -> Any:
        raise KeyboardInterrupt

    def __len__(self) -> int:
        return 1

    def items(self) -> Any:
        raise KeyboardInterrupt


def test_code_of_the_apps_never_runs_natively() -> None:
    """Reading a mapping or sequence through its own methods, or a value through its `str()`, runs
    code of the app's that Python's path then runs again: the batch is refused before any of it
    runs, so a `KeyboardInterrupt` there is raised once, by Python's path."""
    import datetime

    span = ReadableSpan(
        "x", context=SpanContext(1, 2, False), attributes={"m": Interrupting()}
    )
    with pytest.raises(ValueError, match="value needs"):
        native.encode_otlp_spans([span])
    for body, reason in (
        (Interrupting(), "body value needs"),
        ({"when": datetime.date(2020, 1, 1)}, "body value needs"),
        ({"k": InterruptingList([1])}, "body needs"),
    ):
        provider, exporter = logger_provider()
        provider.get_logger("l").emit(APILogRecord(timestamp=1, body=body))
        with pytest.raises(ValueError, match=reason):
            native.encode_otlp_logs(
                list(exporter.get_finished_logs()), normalize_body=True
            )


def test_nested_mapping_keys_other_than_plain_values_refuse_the_batch() -> None:
    key = CountingKey("original")
    span = ReadableSpan(
        "x", context=SpanContext(1, 2, False), attributes={"m": {key: 1, "plain": 2}}
    )
    with pytest.raises(ValueError, match="mapping key"):
        native.encode_otlp_spans([span])
    assert key.calls == 0
    plain = ReadableSpan(
        "x",
        context=SpanContext(1, 2, False),
        attributes={"m": {"a": 1, 2: "b", None: "c", 1.5: True}},
    )
    assert_spans([plain])


class CountingKey(str):
    """A key whose `str()` names a secret only on its second call, and counts its calls."""

    calls = 0

    def __str__(self) -> str:
        self.calls += 1
        return "public" if self.calls == 1 else "api.secret"

    def __hash__(self) -> int:
        return str.__hash__(self)

    def __eq__(self, other: object) -> bool:
        return str.__eq__(self, other)


def test_a_str_subclass_key_refuses_the_batch() -> None:
    """Struct's `_redacted` calls `str(key)` once per pattern, and the pure-Python protobuf runtime
    calls a subclass key's own methods: such a key is left to Python, with or without patterns,
    and nothing of it runs natively."""
    key = CountingKey("public")
    span = ReadableSpan(
        "x",
        context=SpanContext(1, 2, False),
        attributes={key: "sensitive", "ok": 1},
        events=[Event("e", {key: "sensitive"}, timestamp=1)],
    )
    for redact in (["unmatched", "*secret*"], [], None):
        with pytest.raises(ValueError, match="attribute key needs"):
            native.encode_otlp_spans([span], redact=redact)
    assert key.calls == 0


@pytest.mark.parametrize(
    ("first", "second"),
    [({"n": 1}, {"n": 1.0}), ({"b": True}, {"b": 1})],
    ids=["int-float", "bool-int"],
)
@pytest.mark.parametrize(
    "identity", [None, {"host.name": "web-1"}], ids=["plain", "identity"]
)
def test_resources_group_as_a_dict_of_them_would(
    first: dict[str, Any], second: dict[str, Any], identity: dict[str, Any] | None
) -> None:
    """OpenTelemetry's encoder groups resources as dict keys: `Resource.__hash__` hashes their JSON,
    so `{"n": 1}` and `{"n": 1.0}` stay two groups although they compare equal, each with its
    own value type."""
    resources = [Resource(first), Resource(second), Resource(first)]
    spans = []
    for resource in resources:
        t, exporter = tracer(resource)
        with t.start_as_current_span("s"):
            pass
        spans += list(exporter.get_finished_spans())
    view = [
        View(s, resource=with_identity(s.resource, identity)) if identity else s
        for s in spans
    ]
    expected = encode_spans(view).SerializeToString()
    actual = native.encode_otlp_spans(spans, extra_resource_attributes=identity)
    assert actual == expected
    assert len(ExportTraceServiceRequest.FromString(actual).resource_spans) == 2

    logs = []
    for resource in resources:
        provider, exporter = logger_provider(resource)
        provider.get_logger("l").emit(APILogRecord(timestamp=1, body="b"))
        logs += list(exporter.get_finished_logs())
    view = [
        View(i, resource=with_identity(i.resource, identity)) if identity else i
        for i in logs
    ]
    expected = encode_logs(view).SerializeToString()
    actual = native.encode_otlp_logs(logs, extra_resource_attributes=identity)
    assert actual == expected
    assert len(ExportLogsServiceRequest.FromString(actual).resource_logs) == 2


@pytest.mark.parametrize(
    ("patterns", "key"),
    [
        (["[z-a!]pi_key"], "api_key"),
        (["\u1c89*"], "\u1c89.secret"),
        (["*secret*"], "\u00fc.secret"),
    ],
    ids=["bracket", "non-ascii-pattern", "non-ascii-key"],
)
def test_redaction_python_alone_can_match_refuses_the_batch(
    patterns: list[str], key: str
) -> None:
    """Bracket patterns, and non-ASCII patterns or keys, follow CPython's `fnmatch` and lowercasing,
    which this encoder doesn't reimplement: the batch is refused, so Struct's exporter sends it
    with OpenTelemetry's encoder and `_redacted`."""
    span = ReadableSpan(
        "x", context=SpanContext(1, 2, False), attributes={key: "sensitive"}
    )
    with pytest.raises(ValueError):
        native.encode_otlp_spans([span], redact=patterns)
    assert native.encode_otlp_spans([span]) == encode_spans([span]).SerializeToString()


class Reordered(list):
    """A list whose iteration yields other elements than its storage holds."""

    def __iter__(self) -> Any:
        return iter(["from-iter"])


class InterruptingList(list):
    def __iter__(self) -> Any:
        raise KeyboardInterrupt


def test_sequences_other_than_exact_lists_and_tuples_refuse_the_batch() -> None:
    """A list subclass iterates through code of the app's, which Python's path runs once."""
    for value in (Reordered(["stored"]), InterruptingList([1])):
        span = ReadableSpan(
            "x", context=SpanContext(1, 2, False), attributes={"l": value}
        )
        with pytest.raises(ValueError, match="value needs"):
            native.encode_otlp_spans([span])
    span = ReadableSpan(
        "x",
        context=SpanContext(1, 2, False),
        attributes={"l": ["a", "b"], "t": ("c", 1)},
    )
    assert_spans([span])


class Formatted(str):
    """A trace-state value whose f-string formatting differs from its text."""

    def __format__(self, spec: str) -> str:
        return "wire"


def test_body_keys_other_than_plain_values_refuse_the_batch() -> None:
    """Only exact `str`, `int`, `float` and `bool` body keys are converted natively; any other key
    refuses the batch before its `str()` runs, so Struct's two-stage Python conversion runs it once."""
    key = CountingKey("k")
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(APILogRecord(timestamp=1, body={"n": {key: 1}}))
    logs = list(exporter.get_finished_logs())
    with pytest.raises(ValueError, match="mapping key"):
        native.encode_otlp_logs(logs, normalize_body=True)
    assert key.calls == 0

    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(timestamp=1, body={1: "old", "1": "new", 2.5: "f", "s": "t"})
    )
    logs = list(exporter.get_finished_logs())
    normalized = {"1": "new", "2.5": "f", "s": "t"}
    expected = encode_logs(
        [View(i, log_record=View(i.log_record, body=normalized)) for i in logs]
    ).SerializeToString()
    assert native.encode_otlp_logs(logs, normalize_body=True) == expected


def test_trace_state_other_than_exact_strings_refuses_the_batch() -> None:
    state = TraceState([("k", Formatted("raw"))])
    span = ReadableSpan("x", context=SpanContext(1, 2, False, trace_state=state))
    assert b"k=wire" in encode_spans([span]).SerializeToString()
    with pytest.raises(ValueError, match="trace state"):
        native.encode_otlp_spans([span])
    plain = ReadableSpan(
        "x", context=SpanContext(1, 2, False, trace_state=TraceState([("k", "v")]))
    )
    assert_spans([plain])


class CountingResource(Resource):
    """A `Resource` subclass whose hashing is its own and counted."""

    hashes = 0

    def __hash__(self) -> int:
        type(self).hashes += 1
        return super().__hash__()


class OtherFlags(TraceFlags):
    def __int__(self) -> int:
        return 0


class ComparingId(int):
    compared = 0

    def __eq__(self, other: object) -> bool:
        type(self).compared += 1
        return int.__eq__(self, other)

    def __hash__(self) -> int:
        return int.__hash__(self)


def test_holders_flags_and_ids_of_other_types_refuse_before_their_code_runs() -> None:
    CountingResource.hashes = 0
    t, exporter = tracer(CountingResource({"service.name": "api"}))
    with t.start_as_current_span("s"):
        pass
    with pytest.raises(ValueError, match="resource needs"):
        native.encode_otlp_spans(list(exporter.get_finished_spans()))
    assert CountingResource.hashes == 0

    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(
            timestamp=1, body="b", trace_id=5, span_id=7, trace_flags=OtherFlags(1)
        )
    )
    with pytest.raises(ValueError, match="trace flags"):
        native.encode_otlp_logs(list(exporter.get_finished_logs()))

    ComparingId.compared = 0
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(
            timestamp=1,
            body="b",
            trace_id=ComparingId(5),
            span_id=7,
            trace_flags=TraceFlags(1),
        )
    )
    with pytest.raises(ValueError, match="id needs"):
        native.encode_otlp_logs(list(exporter.get_finished_logs()))
    assert ComparingId.compared == 0

    provider, exporter = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(
            timestamp=1, body="b", trace_id=5, span_id=7, trace_flags=TraceFlags(1)
        )
    )
    assert_logs(list(exporter.get_finished_logs()))


class CountingBytes(bytes):
    calls = 0

    def hex(self, *args: Any, **kwargs: Any) -> str:  # type: ignore[override]
        type(self).calls += 1
        return bytes.hex(self, *args, **kwargs)


class ClassLookups:
    lookups = 0

    @property  # type: ignore[misc]
    def __class__(self) -> type:  # type: ignore[override]
        ClassLookups.lookups += 1
        return ClassLookups


class WireContext(SpanContext):
    reads = 0

    @property
    def span_id(self) -> int:  # type: ignore[override]
        WireContext.reads += 1
        return 8


class WireEvent(Event):
    reads = 0

    @property
    def name(self) -> str:
        WireEvent.reads += 1
        return "wire"


def test_values_and_holders_whose_reads_are_the_apps_refuse_before_any_runs() -> None:
    """Resource contents hashing would call, a body classified through its own `__class__`, and
    OpenTelemetry subclasses exposing other values than they store: refused, nothing of theirs run."""
    CountingBytes.calls = 0
    t, exporter = tracer(
        Resource({"service.name": "api", "blob": CountingBytes(b"\x01")})
    )
    with t.start_as_current_span("s"):
        pass
    with pytest.raises(ValueError, match="resource or scope attribute"):
        native.encode_otlp_spans(list(exporter.get_finished_spans()))
    assert CountingBytes.calls == 0

    ClassLookups.lookups = 0
    for body in (ClassLookups(), {"n": [ClassLookups()]}):
        provider, logs = logger_provider()
        provider.get_logger("l").emit(APILogRecord(timestamp=1, body=body))
        batch = list(logs.get_finished_logs())
        for normalize_body in (False, True):
            with pytest.raises(ValueError, match="value needs"):
                native.encode_otlp_logs(batch, normalize_body=normalize_body)
    assert ClassLookups.lookups == 0

    WireContext.reads = WireEvent.reads = 0
    parent = ReadableSpan("p", context=SpanContext(1, 2, False))
    for span in (
        ReadableSpan(
            "x", context=SpanContext(1, 3, False), parent=WireContext(1, 7, False)
        ),
        ReadableSpan("x", context=SpanContext(1, 3, False), events=(WireEvent("raw"),)),
        ReadableSpan(
            "x",
            context=SpanContext(1, 3, False),
            links=(Link(WireContext(1, 7, False)),),
        ),
    ):
        with pytest.raises(ValueError, match="needs Python's reads"):
            native.encode_otlp_spans([parent, span])
    assert WireContext.reads == WireEvent.reads == 0


class Method(str):
    """A `str` subclass, as `StrEnum` values are."""


class Number(int):
    def __int__(self) -> int:
        return 2


def test_values_other_than_exact_built_ins_refuse_the_batch() -> None:
    """Scalar subclasses convert through their own methods in the pure-Python protobuf runtime,
    and an unsupported value is formatted with its own `__str__` into OpenTelemetry's error: each
    is Python's to encode, at the top level, nested, and as a structured log body."""
    for value in (
        Method("GET"),
        Number(1),
        [1, Number(1)],
        {"k": Method("v")},
        object(),
        {1, 2},
    ):
        span = ReadableSpan(
            "x", context=SpanContext(1, 2, False), attributes={"v": value}
        )
        with pytest.raises(ValueError, match="value needs"):
            native.encode_otlp_spans([span])
    for body in (Method("text"), Number(1), {"k": Number(1)}):
        provider, logs = logger_provider()
        provider.get_logger("l").emit(APILogRecord(timestamp=1, body=body))
        batch = list(logs.get_finished_logs())
        with pytest.raises(ValueError, match="needs"):
            native.encode_otlp_logs(batch, normalize_body=True)
        with pytest.raises(ValueError, match="value needs"):
            native.encode_otlp_logs(batch)


def test_attribute_keys_other_than_exact_strings_refuse_the_batch() -> None:
    """OpenTelemetry's encoder encodes a value before protobuf takes or rejects its key, so any key
    but an exact `str` is Python's: a `bytes` key, which protobuf decodes, and an `int` key, whose
    value's code runs before the key is rejected."""
    for key in (b"wire.key", 1):
        with pytest.raises(ValueError, match="attribute key needs"):
            native.encode_otlp_spans(
                [
                    ReadableSpan(
                        "x", context=SpanContext(1, 2, False), attributes={key: "v"}
                    )
                ]
            )


@pytest.mark.parametrize("levels", [30, 31, 32])
@pytest.mark.parametrize("leaf", [1, None], ids=["int", "none"])
def test_normalized_bodies_have_the_same_depth_bound_as_attributes(
    levels: int, leaf: Any
) -> None:
    """A structured body nested 31 levels deep encodes natively whatever its leaf, as an attribute
    does; one level deeper refuses the batch."""
    body: Any = leaf
    for _ in range(levels):
        body = [body]
    provider, exporter = logger_provider()
    provider.get_logger("l").emit(APILogRecord(timestamp=1, body=body))
    logs = list(exporter.get_finished_logs())
    if levels <= 31:
        encoded = native.encode_otlp_logs(logs, normalize_body=True)
        if leaf is not None:
            assert encoded == encode_logs(logs).SerializeToString()
    else:
        with pytest.raises(ValueError, match="nested too deeply"):
            native.encode_otlp_logs(logs, normalize_body=True)


class Remote:
    calls = 0

    def __bool__(self) -> bool:
        Remote.calls += 1
        return True


class EncodedName(str):
    calls = 0

    def encode(self, *args: Any, **kwargs: Any) -> bytes:  # type: ignore[override]
        EncodedName.calls += 1
        return str.encode(self, *args, **kwargs)


class Count(int):
    calls = 0

    def __int__(self) -> int:
        Count.calls += 1
        return 2


def test_fields_holding_values_of_the_apps_refuse_before_any_runs() -> None:
    Remote.calls = EncodedName.calls = Count.calls = 0
    plain = ReadableSpan("p", context=SpanContext(1, 2, False))
    t, exporter = tracer()
    with t.start_as_current_span("s") as span:
        span.add_event("e")
    dropped = list(exporter.get_finished_spans())
    dropped[0]._attributes.dropped = Count(1)
    cases = [
        ReadableSpan(
            "x", context=SpanContext(1, 3, False), parent=SpanContext(1, 7, Remote())
        ),
        ReadableSpan(
            "x",
            context=SpanContext(1, 3, False),
            links=(Link(SpanContext(1, 7, Remote())),),
        ),
        ReadableSpan(EncodedName("x"), context=SpanContext(1, 3, False)),
        ReadableSpan(
            "x", context=SpanContext(1, 3, False), events=(Event(EncodedName("e")),)
        ),
        ReadableSpan(
            "x",
            context=SpanContext(1, 3, False),
            status=Status(StatusCode.ERROR, EncodedName("d")),
        ),
        dropped[0],
    ]
    for span in cases:
        with pytest.raises(ValueError, match="needs Python"):
            native.encode_otlp_spans([plain, span])
    provider, logs = logger_provider()
    provider.get_logger("l").emit(
        APILogRecord(timestamp=1, body="b", severity_text=EncodedName("INFO"))
    )
    with pytest.raises(ValueError, match="string field"):
        native.encode_otlp_logs(list(logs.get_finished_logs()))
    assert Remote.calls == EncodedName.calls == Count.calls == 0


class HashedKey(str):
    hashes = 0

    def __hash__(self) -> int:
        HashedKey.hashes += 1
        return str.__hash__(self)


def test_shadowed_methods_and_hashed_keys_refuse_before_any_runs() -> None:
    """An exact span, mapping or trace state whose instance shadows a method Python's path calls,
    and an `OrderedDict` whose iteration would hash a key of the app's: refused, nothing run."""
    from collections import OrderedDict

    calls: list[str] = []
    span = ReadableSpan("x", context=SpanContext(1, 2, False))
    span.get_span_context = lambda: calls.append("context") or SpanContext(1, 9, False)  # type: ignore[method-assign]
    with pytest.raises(ValueError, match="object needs"):
        native.encode_otlp_spans([span])

    shadowed = OrderedDict(k="v")
    shadowed.items = lambda: calls.append("items") or [("k", "w")]  # type: ignore[method-assign]
    bounded = BoundedAttributes(attributes={"k": "v"})
    bounded.items = lambda: calls.append("bounded") or [("k", "w")]  # type: ignore[method-assign]
    HashedKey.hashes = 0
    hashed = OrderedDict([(HashedKey("k"), "v")])
    HashedKey.hashes = 0
    for value, reason in (
        (shadowed, "object needs"),
        (bounded, "object needs"),
        (hashed, "key needs"),
    ):
        span = ReadableSpan(
            "x", context=SpanContext(1, 2, False), attributes={"m": value}
        )
        with pytest.raises(ValueError, match=reason):
            native.encode_otlp_spans([span])

    state = TraceState([("k", "v")])
    object.__setattr__(state, "items", lambda: calls.append("state") or [("k", "w")])
    with pytest.raises(ValueError, match="object needs"):
        native.encode_otlp_spans(
            [ReadableSpan("x", context=SpanContext(1, 2, False, trace_state=state))]
        )
    assert calls == [] and HashedKey.hashes == 0


def test_keys_with_a_lone_surrogate_refuse_the_batch() -> None:
    """Python's path encodes the value before protobuf rejects such a key, so the key is Python's."""
    for attributes in ({"\ud800": [1], "ok": 1}, {"m": {"\ud800": [1]}}):
        span = ReadableSpan(
            "x", context=SpanContext(1, 2, False), attributes=attributes
        )
        with pytest.raises(ValueError, match="key needs"):
            native.encode_otlp_spans([span])


class Queue(SpanProcessor):
    """Keep a snapshot of each prior span for comparison, not a second owner of that span."""

    def __init__(self, redact: tuple[str, ...] | None = None) -> None:
        self.waiting, self.redact = native.WaitingSpans(), redact
        self.spans: list[Any] = []
        self.entries: list[Any] = []

    def on_end(self, span: ReadableSpan) -> None:
        if self.spans:
            self.spans[-1] = copy.copy(self.spans[-1])
        self.spans.append(span)
        self.entries.append(self.waiting.add(span, redact=self.redact))

    def encoded(self) -> list[str]:
        """The names of the spans that are bytes by now."""
        entries = zip(self.spans, self.entries, strict=True)
        return [span.name for span, entry in entries if entry.span is None]


def queue_tracer(queue: Queue, resource: Resource | None = None, **scope: Any) -> Any:
    provider = TracerProvider(
        resource=resource or Resource.create({"service.name": "api"})
    )
    provider.add_span_processor(queue)
    return provider.get_tracer(scope.pop("name", "app"), **scope)


def serve(t: Any, name: str, trace_id: int, *steps: str) -> Any:
    """A request from another process, and its steps. Returns its span."""
    caller = SpanContext(trace_id, 0xB, is_remote=True, trace_flags=TraceFlags(1))
    parent = trace_api.set_span_in_context(trace_api.NonRecordingSpan(caller))
    with t.start_as_current_span(name, context=parent, kind=SpanKind.SERVER) as span:
        span.set_attributes({"http.method": "GET", "user.token": "t", "n": trace_id})
        for step in steps:
            with t.start_as_current_span(step, links=[Link(caller, {"l": 1})]) as child:
                child.set_attributes({"tags": ("a", "b"), "db.password": "p"})
                child.add_event("priced", {"amount": 2.5, "card.token": "c"})
                child.set_status(StatusCode.ERROR, "boom")
    return span


@pytest.mark.parametrize("redact", [None, ("*password*", "*.token")])
def test_waiting_spans_go_out_as_the_same_bytes(
    redact: tuple[str, ...] | None,
) -> None:
    """An upload of spans that were encoded while they waited, next to one that still is a span,
    has the bytes of an upload of the spans: the same order, groups, identity and redaction."""
    queue = Queue(redact)
    first = queue_tracer(queue, name="one", instrumenting_library_version="1.0")
    second = queue_tracer(
        queue,
        Resource({"service.name": "b", "tags": ("x", "y")}, "https://r"),
        name="two",
        schema_url="https://s",
        attributes={"scope.a": 1},
    )
    for i in range(1, 7):
        serve(first if i % 3 else second, f"GET /{i}", i, "query", "render")
    assert len(queue.encoded()) == len(queue.spans) - 1 == 17
    assert queue.entries[-1].span is queue.spans[-1]
    for identity in (None, IDENTITY):
        options = {"extra_resource_attributes": identity, "redact": redact}
        sent = native.encode_otlp_spans(queue.entries, **options)
        assert sent == native.encode_otlp_spans(queue.spans, **options)
        assert (b"[REDACTED]" in sent) is bool(redact)
    if redact is None:
        expected = encode_spans(queue.spans).SerializeToString()
        assert native.encode_otlp_spans(queue.entries) == expected


def test_a_request_encodes_the_spans_that_finished_before_it() -> None:
    """Not its own span, which a span processor after Struct's can still change."""
    queue = Queue()
    t = queue_tracer(queue)
    request = serve(t, "request", 1, "query", "render")
    assert queue.encoded() == ["query", "render"]
    t.start_span("late", context=trace_api.set_span_in_context(request)).end()
    assert queue.encoded() == ["query", "render"]
    with t.start_as_current_span("job"), t.start_as_current_span("step"):
        pass
    assert queue.encoded() == ["query", "render", "request", "late", "step"]


def test_a_request_leaves_spans_on_other_threads_even_in_its_trace() -> None:
    """They can still be on their way through the app's span processors there."""
    queue = Queue()
    t = queue_tracer(queue)

    def in_thread(name: str, context: Any = None) -> None:
        thread = threading.Thread(target=lambda: t.start_span(name, context).end())
        thread.start()
        thread.join()

    with t.start_as_current_span("request") as span:
        in_thread("step", trace_api.set_span_in_context(span))
        in_thread("other request")
    assert queue.encoded() == []
    serve(t, "next", 1)
    assert queue.encoded() == ["request"]


def test_a_change_made_after_a_span_was_queued_goes_out() -> None:
    class Scrubs(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            span._attributes = {"scrubbed": True}

    queue = Queue()
    provider = TracerProvider()
    provider.add_span_processor(queue)
    provider.add_span_processor(Scrubs())
    for i in range(1, 4):
        serve(provider.get_tracer("app"), "GET /", i, "query")
    assert len(queue.encoded()) == 5
    sent = ExportTraceServiceRequest.FromString(native.encode_otlp_spans(queue.entries))
    [scope] = sent.resource_spans[0].scope_spans
    assert [[a.key for a in span.attributes] for span in scope.spans] == [
        ["scrubbed"]
    ] * 6


@pytest.mark.parametrize(
    "refused",
    [
        {"attributes": {"m": {1, 2}}},
        {"context": SpanContext(-1, 2, False)},
        {"end_time": None},
        {"end_time": 0},
        {"resource": Resource({"\ud800": "v"})},
    ],
    ids=["value", "id", "no-end", "zero-end", "resource-key"],
)
def test_a_span_an_upload_could_not_send_encoded_stays_a_span(
    refused: dict[str, Any],
) -> None:
    fields = {
        "context": SpanContext(1, 2, False),
        "parent": SpanContext(1, 3, False),
        "resource": Resource({"service.name": "api"}),
        "end_time": 7,
    }
    waiting = native.WaitingSpans()
    span = ReadableSpan("refused", **{**fields, **refused})
    original = weakref.ref(span)
    entries = [waiting.add(span), waiting.add(ReadableSpan("sound", **fields))]
    del span
    waiting.add(ReadableSpan("request", context=SpanContext(1, 3, False), end_time=8))
    assert original() is not None and entries[0].span is original()
    assert entries[1].span is None


def test_a_redaction_pattern_only_python_can_match_leaves_every_span_a_span() -> None:
    queue = Queue(("[z-a!]pi_key",))
    serve(queue_tracer(queue), "GET /", 1, "query")
    assert queue.encoded() == []


def test_a_span_another_processor_still_holds_stays_editable() -> None:
    waiting = native.WaitingSpans()
    fields = {
        "context": SpanContext(1, 2, False),
        "resource": Resource({"service.name": "api"}),
        "end_time": 7,
    }
    held = ReadableSpan("held", **fields)
    first = waiting.add(held)
    second = waiting.add(ReadableSpan("free", **fields))
    waiting.add(ReadableSpan("next", **fields))
    assert first.span is held and second.span is None


def test_the_collector_sees_waiting_references_and_an_encoded_span_is_gone() -> None:
    waiting = native.WaitingSpans()
    resource = Resource({"service.name": "api"})

    def end(parent: SpanContext | None) -> tuple[Any, Any]:
        span = ReadableSpan(
            "x",
            context=SpanContext(1, 2, False),
            parent=parent,
            resource=resource,
            end_time=7,
        )
        return waiting.add(span), weakref.ref(span)

    step, step_span = end(SpanContext(1, 3, False))
    dropped, dropped_span = end(SpanContext(1, 3, False))
    assert gc.is_tracked(step) and step.span is step_span()
    assert any(ref is step_span() for ref in gc.get_referents(step))
    del dropped  # as a full queue drops its oldest entry
    assert dropped_span() is None
    request, request_span = end(None)
    assert step.span is None and step_span() is None
    assert any(ref is resource for ref in gc.get_referents(step))
    assert any(ref is resource for ref in gc.get_referents(waiting))
    assert request.span is request_span()
    del request
    assert request_span() is None


def test_the_collector_can_release_a_cycle_through_the_checked_resource() -> None:
    waiting = native.WaitingSpans()
    resource = Resource({"service.name": "api"})
    original = weakref.ref(resource)
    fields = {"context": SpanContext(1, 2, False), "resource": resource, "end_time": 7}
    step = waiting.add(ReadableSpan("step", **fields))
    waiting.add(ReadableSpan("next", **fields))
    assert step.span is None
    vars(resource)["cycle"] = (step, waiting)
    del resource, fields, waiting, step
    gc.collect()
    assert original() is None


def test_a_request_encodes_at_most_one_upload_of_the_newest_spans() -> None:
    queue = Queue()
    t = queue_tracer(queue)
    serve(t, "GET /", 1, *(f"query {i}" for i in range(1_005)))
    # Of the newest 1,000, the first 100. The rest wait for the next request, or go as they are.
    assert queue.encoded() == [f"query {i}" for i in range(5, 105)]
    serve(t, "GET /", 2)
    assert len(queue.encoded()) == 200
