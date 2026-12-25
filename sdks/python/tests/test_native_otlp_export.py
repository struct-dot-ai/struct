"""Struct's span and log exporters encode natively where the compiled module is installed,
and what reaches Struct's ingest is the same as on OpenTelemetry's encoder
path: the same spans and records, Struct's export identity on the resource, and redaction.

Each test exports one batch through the exporters ``struct.init()`` builds, to a loopback receiver,
once per path, and compares the decoded requests. The native path needs the compiled
struct-sdk-native module; CI's native job sets STRUCT_SDK_NATIVE_REQUIRE_ADAPTER, where a skip
would hide a failure.
"""

from __future__ import annotations

import contextlib
import gzip
import logging
import os
import sys
import threading
import types
from collections.abc import Mapping
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Iterator

import pytest
from opentelemetry._logs import LogRecord, SeverityNumber
from opentelemetry.attributes import BoundedAttributes
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExportResult
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import SpanKind, Status, StatusCode

from struct_sdk import core

pytestmark = pytest.mark.usefixtures("real_otlp_export")

_HEADERS = {"x-struct-ingest-key": "pk-test"}


def _compiled() -> bool:
    try:
        from struct_sdk_native import _native  # noqa: F401
    except ImportError:
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
            raise
        return False
    return True


needs_native = pytest.mark.skipif(not _compiled(), reason="needs the compiled struct-sdk-native module")


class _Receiver:
    def __init__(self) -> None:
        self.bodies: dict[str, list[bytes]] = {"/v1/traces": [], "/v1/logs": []}
        self.status = 200
        bodies, receiver = self.bodies, self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args: Any) -> None:
                pass

            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                if self.headers.get("Content-Encoding") == "gzip":
                    body = gzip.decompress(body)
                bodies.setdefault(self.path, []).append(body)
                self.send_response(receiver.status)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self.endpoint = f"http://127.0.0.1:{self._server.server_port}"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


@pytest.fixture()
def receiver() -> Iterator[_Receiver]:
    r = _Receiver()
    yield r
    r.close()


@pytest.fixture(autouse=True)
def _identity_and_no_redaction() -> Iterator[None]:
    core._set_export_identity()
    core._set_redaction([])
    yield
    core._set_redaction([])


def _spans() -> list[Any]:
    exporter = InMemorySpanExporter()
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    tracer = provider.get_tracer("opentelemetry.instrumentation.asgi", "0.66b2")
    for i in range(3):
        with tracer.start_as_current_span(
            "GET /work", kind=SpanKind.SERVER,
            attributes={"http.method": "GET", "http.route": "/work", "http.status_code": 200, "user.secret": "hidden-value"},
        ) as server:
            with tracer.start_as_current_span("work") as span:
                span.set_attribute("work.id", i)
                span.set_attribute("tags", ("a", "b"))
                span.add_event("priced", {"amount": 2.5, "card.secret": "hidden-value"})
            server.set_status(Status(StatusCode.ERROR, "boom") if i == 2 else Status(StatusCode.OK))
    provider.shutdown()
    return list(exporter.get_finished_spans())


def _logs() -> list[Any]:
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    logger = provider.get_logger("app", "1.0")
    for body in ("priced 3", {"order": {"id": 3, "at": None}, "items": [1, 2]}, 7):
        logger.emit(LogRecord(
            body=body, severity_number=SeverityNumber.INFO, severity_text="INFO",
            attributes={"code.function.name": "price", "api.secret": "hidden-value"},
        ))
    provider.shutdown()
    return list(exporter.get_finished_logs())


def _export(endpoint: str, signal: str, batch: list[Any]) -> Any:
    processor = core._span_processor(endpoint, _HEADERS) if signal == "span" else core._log_processor(endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    try:
        return exporter.export(batch)
    finally:
        processor.shutdown()


def _decoded(receiver: _Receiver, signal: str) -> Any:
    path, message = ("/v1/traces", ExportTraceServiceRequest) if signal == "span" else ("/v1/logs", ExportLogsServiceRequest)
    assert len(receiver.bodies[path]) == 1
    return message.FromString(receiver.bodies[path][0])


def _both_paths(
    monkeypatch: pytest.MonkeyPatch, signal: str, batch: list[Any]
) -> tuple[Any, Any, list[int]]:
    """The decoded request each path sent, and how often the native encoder ran."""
    calls: list[int] = []
    encoders = core._native_otlp_encoders()
    assert encoders, "the compiled module's encoders did not load"

    def counted(index: int) -> Callable[..., bytes]:
        def encode(*args: Any, **kwargs: Any) -> bytes:
            calls.append(index)
            return encoders[index](*args, **kwargs)
        return encode

    monkeypatch.setattr(core, "_native_encoders", (counted(0), counted(1)))
    native = _Receiver()
    try:
        assert _export(native.endpoint, signal, batch).name == "SUCCESS"
        native_request = _decoded(native, signal)
    finally:
        native.close()
    monkeypatch.setattr(core, "_native_encoders", ())
    python = _Receiver()
    try:
        assert _export(python.endpoint, signal, batch).name == "SUCCESS"
        python_request = _decoded(python, signal)
    finally:
        python.close()
    return native_request, python_request, calls


@needs_native
@pytest.mark.parametrize("redact", [[], ["*secret*"]])
@pytest.mark.parametrize("signal", ["span", "log"])
def test_both_paths_send_the_same_request(monkeypatch: pytest.MonkeyPatch, signal: str, redact: list[str]) -> None:
    core._set_redaction(redact)
    batch = _spans() if signal == "span" else _logs()
    native_request, python_request, calls = _both_paths(monkeypatch, signal, batch)
    assert calls == [0 if signal == "span" else 1]
    assert native_request == python_request
    resource = {kv.key for rs in getattr(native_request, "resource_spans" if signal == "span" else "resource_logs") for kv in rs.resource.attributes}
    assert {"service.name", "host.name", "process.runtime.name"} <= resource
    text = native_request.SerializeToString()
    assert (b"hidden-value" in text) is (not redact)
    assert (b"[REDACTED]" in text) is bool(redact)


@needs_native
def test_an_encoder_failure_sends_the_batch_with_opentelemetrys_encoder(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver, caplog: pytest.LogCaptureFixture
) -> None:
    def broken(*_args: Any, **_kwargs: Any) -> bytes:
        raise ValueError("cannot encode")

    monkeypatch.setattr(core, "_native_encoders", (broken, broken))
    caplog.set_level(logging.DEBUG)
    spans = _spans()
    assert _export(receiver.endpoint, "span", spans) is SpanExportResult.SUCCESS
    assert len(_decoded(receiver, "span").resource_spans[0].scope_spans[0].spans) == len(spans)
    assert all(r.levelno <= logging.DEBUG for r in caplog.records if r.name.startswith("struct_sdk"))


def test_without_the_compiled_module_opentelemetrys_encoder_sends(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver
) -> None:
    monkeypatch.setattr(core, "_native_encoders", ())
    assert _export(receiver.endpoint, "log", _logs()).name == "SUCCESS"
    assert len(_decoded(receiver, "log").resource_logs[0].scope_logs[0].log_records) == 3


@pytest.mark.parametrize("own_handle", [False, True])
@pytest.mark.parametrize("signal", ["span", "log"])
def test_without_the_compiled_module_a_log_handler_that_raises_does_not_cost_the_batch(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver, failing_log_handler: Callable[..., None],
    own_log_handle: Callable[..., list[str]], signal: str, own_handle: bool,
) -> None:
    """The first export says at DEBUG that the compiled encoder is missing: the app's handler for
    that message runs before anything is sent. So does a ``handle`` the app gave Struct's logger."""
    monkeypatch.setitem(sys.modules, "struct_sdk_native._native", None)  # importing it fails
    batch = _spans() if signal == "span" else _logs()
    make = core._span_processor if signal == "span" else core._log_processor
    processor = make(receiver.endpoint, _HEADERS)
    failing_log_handler("struct_sdk")
    seen = own_log_handle(core.logger) if own_handle else ["encoding unavailable"]

    try:
        assert processor._batch_processor._exporter.export(batch).name == "SUCCESS"
    finally:
        processor.shutdown()
    _decoded(receiver, signal)
    assert sum("encoding unavailable" in message for message in seen) == 1


@needs_native
@pytest.mark.parametrize("dropped", ["too large", "not encodable", "after shutdown"])
def test_a_dropped_batch_only_fails_its_own_export_when_the_log_handler_raises(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver, failing_log_handler: Callable[..., None], dropped: str
) -> None:
    def broken(*_args: Any, **_kwargs: Any) -> bytes:
        raise ValueError("cannot encode")

    processor = core._span_processor(receiver.endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    if dropped == "too large":
        exporter._max_request_size = 1
    elif dropped == "not encodable":
        monkeypatch.setattr(core, "_native_encoders", (broken, broken))
        monkeypatch.setattr(core, "_encode_spans", broken)
    else:
        processor.shutdown()
    failing_log_handler("struct_sdk")
    try:
        assert exporter.export(_spans()) is SpanExportResult.FAILURE
    finally:
        processor.shutdown()
    assert receiver.bodies["/v1/traces"] == []


@needs_native
def test_an_exporter_without_a_byte_client_keeps_opentelemetrys_encoder(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver
) -> None:
    calls: list[int] = []
    monkeypatch.setattr(core, "_native_encoders", (lambda *a, **k: calls.append(0) or b"", lambda *a, **k: b""))
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    exporter.__dict__["_struct_sends_encoded"] = False  # as on exporter releases before 1.45
    try:
        assert exporter.export(_spans()) is SpanExportResult.SUCCESS
    finally:
        processor.shutdown()
    assert calls == []
    assert len(receiver.bodies["/v1/traces"]) == 1


@needs_native
def test_a_refused_batch_fails_like_opentelemetrys_path(receiver: _Receiver, caplog: pytest.LogCaptureFixture) -> None:
    receiver.status = 400
    caplog.set_level(logging.DEBUG)
    assert _export(receiver.endpoint, "span", _spans()) is SpanExportResult.FAILURE
    host_visible = [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert host_visible == []


@needs_native
def test_a_shut_down_exporter_sends_nothing(receiver: _Receiver) -> None:
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    processor.shutdown()
    assert exporter.export(_spans()) is SpanExportResult.FAILURE
    assert receiver.bodies["/v1/traces"] == []


@needs_native
def test_health_records_keep_their_fields_when_redaction_is_on(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver
) -> None:
    """Health records' own fields are exempt from redaction, which only OpenTelemetry's encoder path
    applies: a batch holding one takes that path."""
    calls: list[int] = []
    encoders = core._native_otlp_encoders()
    monkeypatch.setattr(core, "_native_encoders", (encoders[0], lambda *a, **k: calls.append(1) or encoders[1](*a, **k)))
    core._set_redaction(["struct.observations.*"])
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    exporter = InMemoryLogRecordExporter()
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    provider.get_logger("struct_sdk").emit(core._ObservationHealthLogRecord(
        body="struct.observations.health", event_name="struct.observations.health",
        attributes={"struct.observations.reason": "compact_off", "struct.observations.other": "x"},
    ))
    provider.shutdown()
    assert _export(receiver.endpoint, "log", list(exporter.get_finished_logs())).name == "SUCCESS"
    assert calls == []
    record = _decoded(receiver, "log").resource_logs[0].scope_logs[0].log_records[0]
    attributes = {kv.key: kv.value.string_value for kv in record.attributes}
    assert attributes == {"struct.observations.reason": "compact_off", "struct.observations.other": "[REDACTED]"}


class _Operations:
    """Stands in for the exporter's internal metrics: one entry per export operation, with the
    item count, the error type and the error attributes it recorded."""

    def __init__(self) -> None:
        self.recorded: list[tuple[int, Any, Any]] = []

    @contextlib.contextmanager
    def export_operation(self, count: int) -> Iterator[Any]:
        result = types.SimpleNamespace(error=None, error_attrs=None)
        try:
            yield result
        finally:
            self.recorded.append(
                (count, type(result.error).__name__ if result.error is not None else None, result.error_attrs)
            )


def _export_measured(
    endpoint: str, signal: str, batch: list[Any], max_request_size: int | None = None
) -> tuple[Any, list[tuple[int, Any, Any]]]:
    processor = core._span_processor(endpoint, _HEADERS) if signal == "span" else core._log_processor(endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    operations = _Operations()
    exporter._metrics = operations
    if max_request_size is not None:
        exporter._max_request_size = max_request_size
    try:
        return exporter.export(batch).name, operations.recorded
    finally:
        processor.shutdown()


def _each_path(
    monkeypatch: pytest.MonkeyPatch, signal: str, batch: list[Any], status: int = 200, max_request_size: int | None = None
) -> dict[str, tuple[Any, list[Any], int, list[int]]]:
    """Per path: the result, the recorded operations, the requests sent, and the native calls."""
    encoders = core._native_otlp_encoders()
    assert encoders, "the compiled module's encoders did not load"
    seen: dict[str, tuple[Any, list[Any], int, list[int]]] = {}
    for path in ("native", "opentelemetry"):
        calls: list[int] = []

        def counted(index: int) -> Callable[..., bytes]:
            def encode(*args: Any, **kwargs: Any) -> bytes:
                calls.append(index)
                return encoders[index](*args, **kwargs)
            return encode

        monkeypatch.setattr(core, "_native_encoders", (counted(0), counted(1)) if path == "native" else ())
        receiver = _Receiver()
        receiver.status = status
        try:
            result, recorded = _export_measured(receiver.endpoint, signal, batch, max_request_size)
            sent = sum(len(bodies) for bodies in receiver.bodies.values())
        finally:
            receiver.close()
        seen[path] = (result, recorded, sent, calls)
    monkeypatch.setattr(core, "_native_encoders", None)
    return seen


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_the_request_size_limit_applies_alike_on_both_paths(
    monkeypatch: pytest.MonkeyPatch, signal: str, caplog: pytest.LogCaptureFixture
) -> None:
    """A batch one byte over `max_request_size` is refused before any request, one at or under it
    is sent once, and 0 turns the limit off, on either encoder path, with the same metrics."""
    caplog.set_level(logging.DEBUG)
    batch = _spans() if signal == "span" else _logs()
    size = len(core._native_otlp_encoders()[0 if signal == "span" else 1](
        batch, extra_resource_attributes=core._export_identity or None, **({} if signal == "span" else {"normalize_body": True})
    ))
    for limit, accepted in ((size - 1, False), (size, True), (size + 1, True), (0, True)):
        seen = _each_path(monkeypatch, signal, batch, max_request_size=limit)
        native, python = seen["native"], seen["opentelemetry"]
        assert native[3] == [0 if signal == "span" else 1] and python[3] == []
        assert native[:3] == python[:3]
        assert native[0] == ("SUCCESS" if accepted else "FAILURE")
        assert native[2] == (1 if accepted else 0)
        assert native[1] == [(len(batch), None if accepted else "RequestPayloadTooLargeError", None)]
    assert [r for r in caplog.records if r.levelno >= logging.WARNING] == []


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_rejected_request_records_the_same_metrics_on_both_paths(monkeypatch: pytest.MonkeyPatch, signal: str) -> None:
    batch = _spans() if signal == "span" else _logs()
    seen = _each_path(monkeypatch, signal, batch, status=400)
    assert seen["native"][:3] == seen["opentelemetry"][:3]
    result, recorded, sent, _calls = seen["native"]
    assert result == "FAILURE" and sent == 1
    assert recorded[0][0] == len(batch) and recorded[0][2] == {"http.response.status_code": 400}


@needs_native
def test_a_refused_batch_is_one_export_operation(monkeypatch: pytest.MonkeyPatch, receiver: _Receiver) -> None:
    """OpenTelemetry's encoder sends a batch the native encoder refuses, in the same operation."""
    def broken(*_args: Any, **_kwargs: Any) -> bytes:
        raise ValueError("cannot encode")

    monkeypatch.setattr(core, "_native_encoders", (broken, broken))
    result, recorded = _export_measured(receiver.endpoint, "span", _spans())
    assert result == "SUCCESS" and len(recorded) == 1 and recorded[0][1] is None
    assert len(receiver.bodies["/v1/traces"]) == 1


class _InterruptOnce(Mapping):
    """A log body whose first `items()` raises `KeyboardInterrupt`, as a signal arriving there would."""

    def __init__(self) -> None:
        self.raised = False

    def __getitem__(self, key: Any) -> Any:
        return {"k": "v"}[key]

    def __iter__(self) -> Iterator[Any]:
        return iter(["k"])

    def __len__(self) -> int:
        return 1

    def items(self) -> Any:
        if not self.raised:
            self.raised = True
            raise KeyboardInterrupt
        return {"k": "v"}.items()


@needs_native
def test_a_control_exception_while_encoding_reaches_the_flush_caller(receiver: _Receiver) -> None:
    """A `KeyboardInterrupt` raised while the native encoder reads a log body reaches the thread that
    called `force_flush()` unchanged, and OpenTelemetry's encoder does not send the batch after it."""
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(processor)
    body = _InterruptOnce()
    provider.get_logger("app").emit(LogRecord(body=body, severity_number=SeverityNumber.INFO))
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert body.raised
        assert receiver.bodies["/v1/logs"] == []
    finally:
        processor.shutdown()


def test_a_ctrl_c_inside_the_apps_log_handler_reaches_the_flush_caller(
    receiver: _Receiver, failing_log_handler: Callable[..., None]
) -> None:
    """Only errors are contained: an interrupt that lands in a handler is the app's, as anywhere else
    in its code."""
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    processor.on_end(_spans()[0])
    failing_log_handler(None, error=KeyboardInterrupt)  # urllib3 logs each request
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
    finally:
        processor.shutdown()


class _FailingOperations:
    """Metrics instruments from a host meter provider that raise on entering or leaving the operation."""

    def __init__(self, when: str) -> None:
        self.when = when

    @contextlib.contextmanager
    def export_operation(self, count: int) -> Iterator[Any]:
        if self.when == "enter":
            raise RuntimeError("instrument failed on entry")
        yield types.SimpleNamespace(error=None, error_attrs=None)
        raise RuntimeError("instrument failed on exit")


@needs_native
@pytest.mark.parametrize("when", ["enter", "exit"])
@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_failing_metrics_instrument_fails_the_export_quietly(
    monkeypatch: pytest.MonkeyPatch, receiver: _Receiver, caplog: pytest.LogCaptureFixture, signal: str, when: str
) -> None:
    """Before encoding nothing is encoded or sent; after sending, the batch is not encoded again or
    resent. Either way the export returns FAILURE and nothing logs at WARNING or above."""
    encoders = core._native_otlp_encoders()
    calls: list[int] = []
    monkeypatch.setattr(
        core, "_native_encoders",
        tuple((lambda i: lambda *a, **k: calls.append(i) or encoders[i](*a, **k))(i) for i in (0, 1)),
    )
    caplog.set_level(logging.DEBUG)
    processor = core._span_processor(receiver.endpoint, _HEADERS) if signal == "span" else core._log_processor(receiver.endpoint, _HEADERS)
    exporter = processor._batch_processor._exporter
    exporter._metrics = _FailingOperations(when)
    try:
        result = exporter.export(_spans() if signal == "span" else _logs())
    finally:
        processor.shutdown()
    assert result.name == "FAILURE"
    sent = sum(len(bodies) for bodies in receiver.bodies.values())
    assert (sent, len(calls)) == ((0, 0) if when == "enter" else (1, 1))
    assert [r for r in caplog.records if r.levelno >= logging.WARNING] == []


class _Renamed(str):
    """An attribute key whose `str()` differs from its own text."""

    shown = ""

    def __str__(self) -> str:
        return self.shown

    def __hash__(self) -> int:
        return str.__hash__(self)

    def __eq__(self, other: object) -> bool:
        return str.__eq__(self, other)


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_redaction_matches_what_str_gives_a_key_on_both_paths(monkeypatch: pytest.MonkeyPatch, signal: str) -> None:
    """A key whose text is `public` but whose `str()` names a secret is redacted on both paths, in
    span, event and log attributes: the value is in neither request."""
    core._set_redaction(["*secret*"])
    key = _Renamed("public")
    key.shown = "api.secret"
    if signal == "span":
        exporter = InMemorySpanExporter()
        provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
        provider.add_span_processor(SimpleSpanProcessor(exporter))
        with provider.get_tracer("app").start_as_current_span("s", attributes={key: "sensitive-value"}) as span:
            span.add_event("e", {key: "sensitive-value"})
        provider.shutdown()
        batch = list(exporter.get_finished_spans())
    else:
        log_exporter = InMemoryLogRecordExporter()
        log_provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
        log_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
        log_provider.get_logger("app").emit(LogRecord(body="b", attributes={key: "sensitive-value"}))
        log_provider.shutdown()
        batch = list(log_exporter.get_finished_logs())
    native_request, python_request, calls = _both_paths(monkeypatch, signal, batch)
    assert calls == [0 if signal == "span" else 1]
    assert native_request == python_request
    text = native_request.SerializeToString()
    assert b"sensitive-value" not in text and b"[REDACTED]" in text


@needs_native
@pytest.mark.parametrize(
    ("pattern", "key"),
    [("[z-a!]pi_key", "api_key"), ("\u1c89*", "\u1c89.secret")],
    ids=["bracket", "non-ascii"],
)
@pytest.mark.parametrize("signal", ["span", "log"])
def test_patterns_only_python_matches_are_redacted_on_both_paths(
    monkeypatch: pytest.MonkeyPatch, signal: str, pattern: str, key: str
) -> None:
    """CPython's `fnmatch` matches `api_key` with `[z-a!]pi_key`, and leaves U+1C89 as it is when
    lowercasing. The native encoder refuses such batches, so both requests carry `[REDACTED]` in
    span, event and log attributes, and never the value."""
    core._set_redaction([pattern])
    if signal == "span":
        exporter = InMemorySpanExporter()
        provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
        provider.add_span_processor(SimpleSpanProcessor(exporter))
        with provider.get_tracer("app").start_as_current_span("s", attributes={key: "sensitive-value"}) as span:
            span.add_event("e", {key: "sensitive-value"})
        provider.shutdown()
        batch = list(exporter.get_finished_spans())
    else:
        log_exporter = InMemoryLogRecordExporter()
        log_provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
        log_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
        log_provider.get_logger("app").emit(LogRecord(body="b", attributes={key: "sensitive-value"}))
        log_provider.shutdown()
        batch = list(log_exporter.get_finished_logs())
    native_request, python_request, calls = _both_paths(monkeypatch, signal, batch)
    assert calls == [0 if signal == "span" else 1]
    assert native_request == python_request
    text = native_request.SerializeToString()
    assert b"sensitive-value" not in text and text.count(b"[REDACTED]") == (2 if signal == "span" else 1)


class _InterruptingList(list):
    def __iter__(self) -> Iterator[Any]:
        raise KeyboardInterrupt


class _Reordered(list):
    def __iter__(self) -> Iterator[Any]:
        return iter(["from-iter"])


class _ReplacesAttributes:
    """A host log processor, ahead of Struct's, that replaces a record's attributes after the SDK
    cleaned them; the batch processor copies them without cleaning them again."""

    def __init__(self, attributes: Callable[[], dict[str, Any]]) -> None:
        self._attributes = attributes

    def on_emit(self, record: Any) -> None:
        record.log_record.attributes = self._attributes()

    def enabled(self, *_args: Any, **_kwargs: Any) -> bool:
        return True

    def shutdown(self, *_args: Any, **_kwargs: Any) -> None:
        pass

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True


@needs_native
def test_sequences_a_host_processor_supplies_are_read_as_python_iterates_them(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def batch() -> list[Any]:
        exporter = InMemoryLogRecordExporter()
        provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
        provider.add_log_record_processor(_ReplacesAttributes(lambda: {"l": _Reordered(["stored"])}))
        provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
        provider.get_logger("app").emit(LogRecord(body="b"))
        provider.shutdown()
        return list(exporter.get_finished_logs())

    native_request, python_request, calls = _both_paths(monkeypatch, "log", batch())
    assert calls == [1]
    assert native_request == python_request
    value = native_request.resource_logs[0].scope_logs[0].log_records[0].attributes[0].value
    assert [v.string_value for v in value.array_value.values] == ["from-iter"]


@needs_native
def test_an_interrupt_from_a_host_supplied_sequence_reaches_the_flush_caller(receiver: _Receiver) -> None:
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(_ReplacesAttributes(lambda: {"l": _InterruptingList([1])}))
    provider.add_log_record_processor(processor)
    provider.get_logger("app").emit(LogRecord(body="b"))
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        processor.shutdown()


class _CountingKey(str):
    """A key whose `str()` names a secret from its second call on, and counts its calls."""

    calls = 0

    def __str__(self) -> str:
        self.calls += 1
        return "public" if self.calls == 1 else "api.secret"

    def __hash__(self) -> int:
        return str.__hash__(self)

    def __eq__(self, other: object) -> bool:
        return str.__eq__(self, other)


def _keyed_batch(signal: str, key: str) -> list[Any]:
    if signal == "span":
        exporter = InMemorySpanExporter()
        provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
        provider.add_span_processor(SimpleSpanProcessor(exporter))
        with provider.get_tracer("app").start_as_current_span("s", attributes={key: "sensitive-value"}) as span:
            span.add_event("e", {key: "sensitive-value"})
        provider.shutdown()
        return list(exporter.get_finished_spans())
    log_exporter = InMemoryLogRecordExporter()
    log_provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    log_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
    log_provider.get_logger("app").emit(LogRecord(body="b", attributes={key: "sensitive-value"}))
    log_provider.shutdown()
    return list(log_exporter.get_finished_logs())


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_str_subclass_key_is_matched_per_pattern_and_never_converted_without_patterns(
    monkeypatch: pytest.MonkeyPatch, signal: str
) -> None:
    """With patterns, Struct's `_redacted` calls `str(key)` once per pattern: a key that reads
    `public` first and `api.secret` next is redacted by `["unmatched", "*secret*"]` on both paths.
    Without patterns its `str()` is never called and both requests are equal."""
    core._set_redaction([])
    plain = _CountingKey("public")
    native_request, python_request, _calls = _both_paths(monkeypatch, signal, _keyed_batch(signal, plain))
    assert native_request == python_request and plain.calls == 0

    core._set_redaction(["unmatched", "*secret*"])
    for path in ("native", "opentelemetry"):
        key = _CountingKey("public")
        encoders = core._native_otlp_encoders()
        monkeypatch.setattr(core, "_native_encoders", encoders if path == "native" else ())
        receiver = _Receiver()
        try:
            assert _export(receiver.endpoint, signal, _keyed_batch(signal, key)).name == "SUCCESS"
            text = _decoded(receiver, signal).SerializeToString()
        finally:
            receiver.close()
        monkeypatch.setattr(core, "_native_encoders", None)
        assert b"sensitive-value" not in text and b"[REDACTED]" in text, path


class _SelfKey(str):
    """A body key whose `str()` is itself and which equals only itself, as a dict key."""

    def __str__(self) -> str:
        return self

    def __hash__(self) -> int:
        return id(self)

    def __eq__(self, other: object) -> bool:
        return self is other


@needs_native
def test_structured_body_keys_keep_pythons_dict_semantics_on_both_paths(monkeypatch: pytest.MonkeyPatch) -> None:
    """Two distinct keys reading `same` stay two entries, in order, at the root and nested; `1` and
    `"1"` still become one entry with the last value."""
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    body = {_SelfKey("same"): "a", _SelfKey("same"): "b", 1: "old", "1": "new", "n": {_SelfKey("same"): "c", _SelfKey("same"): "d"}}
    provider.get_logger("app").emit(LogRecord(body=body))
    provider.shutdown()
    native_request, python_request, calls = _both_paths(monkeypatch, "log", list(exporter.get_finished_logs()))
    assert calls == [1]
    assert native_request == python_request
    values = native_request.resource_logs[0].scope_logs[0].log_records[0].body.kvlist_value.values
    assert [(kv.key, kv.value.string_value) for kv in values[:3]] == [("same", "a"), ("same", "b"), ("1", "new")]
    assert [kv.value.string_value for kv in values[3].value.kvlist_value.values] == ["c", "d"]


class _Second(str):
    """What a key's first `str()` returns: text `first`, whose own `str()` reads `second`."""

    def __str__(self) -> str:
        return "second"


class _TwoStage:
    """A body key whose `str()` returns a `str` subclass, as Struct's `_body_value` keeps it; or,
    with `interrupt`, one whose second conversion raises `KeyboardInterrupt`."""

    def __init__(self, interrupt: bool = False) -> None:
        self.interrupt = interrupt

    def __str__(self) -> str:
        if self.interrupt:
            return _Interrupting("first")
        return _Second("first")


class _Interrupting(str):
    def __str__(self) -> str:
        raise KeyboardInterrupt


class _Formatted(str):
    """A trace-state value whose f-string formatting differs from its text, or raises."""

    interrupt = False

    def __format__(self, spec: str) -> str:
        if self.interrupt:
            raise KeyboardInterrupt
        return "wire"


def _body_batch(body: Any) -> list[Any]:
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    provider.get_logger("app").emit(LogRecord(body=body, timestamp=1, observed_timestamp=1))
    provider.shutdown()
    return list(exporter.get_finished_logs())


@needs_native
def test_body_keys_are_converted_in_pythons_two_stages_on_both_paths(monkeypatch: pytest.MonkeyPatch) -> None:
    """Struct's `_body_value` keys its dict by `str(key)`, and OpenTelemetry's encoder then calls
    `str()` on that key: both paths send `second`, at the root and nested."""
    native_request, python_request, calls = _both_paths(
        monkeypatch, "log", _body_batch({_TwoStage(): "v", "n": {_TwoStage(): "w"}})
    )
    assert calls == [1]
    assert native_request == python_request
    values = native_request.resource_logs[0].scope_logs[0].log_records[0].body.kvlist_value.values
    assert [kv.key for kv in values] == ["second", "n"]
    assert [kv.key for kv in values[1].value.kvlist_value.values] == ["second"]


@needs_native
def test_an_interrupt_in_a_second_body_key_conversion_reaches_the_flush_caller(receiver: _Receiver) -> None:
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(processor)
    provider.get_logger("app").emit(LogRecord(body={_TwoStage(interrupt=True): "v"}))
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        processor.shutdown()


def _span_with_state(value: str) -> Any:
    from opentelemetry.trace import SpanContext, TraceFlags, TraceState

    exporter = InMemorySpanExporter()
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    from opentelemetry import trace as trace_api

    parent = trace_api.NonRecordingSpan(SpanContext(1, 2, True, trace_flags=TraceFlags(1), trace_state=TraceState([("k", value)])))
    with provider.get_tracer("app").start_as_current_span("s", context=trace_api.set_span_in_context(parent)):
        pass
    provider.shutdown()
    return list(exporter.get_finished_spans())


@needs_native
def test_a_formatted_trace_state_is_sent_as_python_formats_it(monkeypatch: pytest.MonkeyPatch) -> None:
    native_request, python_request, calls = _both_paths(monkeypatch, "span", _span_with_state(_Formatted("raw")))
    assert calls == [0]
    assert native_request == python_request
    assert native_request.resource_spans[0].scope_spans[0].spans[0].trace_state == "k=wire"


@needs_native
def test_an_interrupt_formatting_trace_state_reaches_the_flush_caller(receiver: _Receiver) -> None:
    value = _Formatted("raw")
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(processor)
    from opentelemetry import trace as trace_api
    from opentelemetry.trace import SpanContext, TraceFlags, TraceState

    parent = trace_api.NonRecordingSpan(SpanContext(1, 2, True, trace_flags=TraceFlags(1), trace_state=TraceState([("k", value)])))
    with provider.get_tracer("app").start_as_current_span("s", context=trace_api.set_span_in_context(parent)):
        pass
    value.interrupt = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        processor.shutdown()


class _CountingValue:
    """A body value whose `str()` counts its calls and reads differently on each."""

    def __init__(self) -> None:
        self.calls = 0

    def __str__(self) -> str:
        self.calls += 1
        return f"call-{self.calls}"


@needs_native
@pytest.mark.parametrize("nested", [False, True], ids=["root", "nested"])
def test_code_of_the_apps_runs_once_whichever_path_sends(nested: bool) -> None:
    """A batch holding a value whose conversion is the app's own is refused before that code runs,
    so it runs once, on Python's path, also when a plain record comes first."""
    sent = []
    for path in ("native", "opentelemetry"):
        value = _CountingValue()
        body = {"first": value, "later": _SelfKey("k")}
        batch = _body_batch("plain") + _body_batch({"n": body} if nested else body)
        if path == "opentelemetry":
            core._native_encoders = ()
        try:
            r = _Receiver()
            try:
                assert _export(r.endpoint, "log", batch).name == "SUCCESS"
                sent.append(_decoded(r, "log"))
            finally:
                r.close()
        finally:
            core._native_encoders = None
        assert value.calls == 1, path
    assert sent[0] == sent[1]


class _Id(int):
    """A trace or span ID whose `to_bytes()` reads another ID, as an `int` subclass may."""

    def to_bytes(self, length: int = 1, byteorder: str = "big", *, signed: bool = False) -> bytes:  # type: ignore[override]
        return int.to_bytes(int(self) + 1, length, byteorder, signed=signed)


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_ids_an_int_subclass_converts_are_sent_as_python_converts_them(monkeypatch: pytest.MonkeyPatch, signal: str) -> None:
    from opentelemetry import trace as trace_api
    from opentelemetry.trace import Link, SpanContext, TraceFlags

    parent = trace_api.NonRecordingSpan(SpanContext(_Id(5), _Id(7), True, trace_flags=TraceFlags(1)))
    context = trace_api.set_span_in_context(parent)
    if signal == "span":
        exporter = InMemorySpanExporter()
        provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
        provider.add_span_processor(SimpleSpanProcessor(exporter))
        with provider.get_tracer("app").start_as_current_span(
            "s", context=context, links=[Link(SpanContext(_Id(9), _Id(11), True))]
        ):
            pass
        provider.shutdown()
        batch = list(exporter.get_finished_spans())
    else:
        log_exporter = InMemoryLogRecordExporter()
        log_provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
        log_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
        log_provider.get_logger("app").emit(LogRecord(body="b", context=context))
        log_provider.shutdown()
        batch = list(log_exporter.get_finished_logs())
    native_request, python_request, calls = _both_paths(monkeypatch, signal, batch)
    assert calls == [0 if signal == "span" else 1]
    assert native_request == python_request
    if signal == "span":
        span = native_request.resource_spans[0].scope_spans[0].spans[0]
        assert span.trace_id == (6).to_bytes(16, "big") and span.parent_span_id == (8).to_bytes(8, "big")
        assert span.links[0].trace_id == (10).to_bytes(16, "big")
    else:
        assert native_request.resource_logs[0].scope_logs[0].log_records[0].trace_id == (6).to_bytes(16, "big")


@needs_native
def test_an_interrupt_converting_an_id_reaches_the_flush_caller(receiver: _Receiver) -> None:
    class _Interrupting(int):
        def to_bytes(self, *args: Any, **kwargs: Any) -> bytes:  # type: ignore[override]
            raise KeyboardInterrupt

    from opentelemetry import trace as trace_api
    from opentelemetry.trace import SpanContext, TraceFlags

    processor = core._span_processor(receiver.endpoint, _HEADERS)
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(processor)
    parent = trace_api.NonRecordingSpan(SpanContext(_Interrupting(5), 7, True, trace_flags=TraceFlags(1)))
    with provider.get_tracer("app").start_as_current_span("s", context=trace_api.set_span_in_context(parent)):
        pass
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        processor.shutdown()


class _CountingResource(Resource):
    hashes = 0

    def __hash__(self) -> int:
        type(self).hashes += 1
        return super().__hash__()


class _OtherFlags(int):
    """Trace flags whose `int()` reads other bits, as a `TraceFlags` subclass may."""

    def __int__(self) -> int:
        return 0


class _ComparingId(int):
    compared = 0

    def __eq__(self, other: object) -> bool:
        type(self).compared += 1
        return int.__eq__(self, other)

    def __hash__(self) -> int:
        return int.__hash__(self)


def _send(signal: str, batch: list[Any], native_path: bool) -> Any:
    core._native_encoders = None if native_path else ()
    r = _Receiver()
    try:
        assert _export(r.endpoint, signal, batch).name == "SUCCESS"
        return _decoded(r, signal)
    finally:
        r.close()
        core._native_encoders = None


@needs_native
def test_app_defined_hashing_ids_and_flags_run_as_often_as_on_pythons_path() -> None:
    """A resource subclass with every identity key (so grouping hashes it as is), an ID with its own
    `__eq__`, and flags with their own `__int__`: each path runs that code equally often and sends
    the same request."""
    identity = dict(core._export_identity)
    seen = []
    for native_path in (True, False):
        core._with_identity.cache_clear()
        _CountingResource.hashes = 0
        _ComparingId.compared = 0
        resource = _CountingResource({"service.name": "checkout", **identity})
        exporter = InMemoryLogRecordExporter()
        provider = LoggerProvider(resource=resource)
        provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
        logger = provider.get_logger("app")
        logger.emit(LogRecord(body="a", timestamp=1, observed_timestamp=1))
        # Set after construction: OpenTelemetry 1.46's LogRecord takes them from a context only.
        record = LogRecord(body="b", timestamp=1, observed_timestamp=1)
        record.trace_id, record.span_id, record.trace_flags = _ComparingId(5), 7, _OtherFlags(1)
        logger.emit(record)
        provider.shutdown()
        request = _send("log", list(exporter.get_finished_logs()), native_path)
        seen.append((request, _CountingResource.hashes, _ComparingId.compared))
    assert seen[0] == seen[1]
    record = seen[0][0].resource_logs[0].scope_logs[0].log_records[1]
    assert record.flags == 0 and record.trace_id == (5).to_bytes(16, "big")


class _CountingBytes(bytes):
    """A resource value whose `hex()`, which resource hashing calls, is the app's own."""

    calls = 0
    interrupt = False

    def hex(self, *args: Any, **kwargs: Any) -> str:  # type: ignore[override]
        type(self).calls += 1
        if type(self).interrupt:
            raise KeyboardInterrupt
        return bytes.hex(self, *args, **kwargs)


def _batch_with_resource(signal: str, resource: Resource) -> list[Any]:
    if signal == "span":
        span_exporter = InMemorySpanExporter()
        tracer_provider = TracerProvider(resource=resource)
        tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))
        for name in ("a", "b"):
            with tracer_provider.get_tracer("app").start_as_current_span(name):
                pass
        return list(span_exporter.get_finished_spans())
    log_exporter = InMemoryLogRecordExporter()
    logger_provider = LoggerProvider(resource=resource)
    logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
    for body in ("a", "b"):
        logger_provider.get_logger("app").emit(LogRecord(body=body, timestamp=1, observed_timestamp=1))
    return list(log_exporter.get_finished_logs())


@needs_native
@pytest.mark.parametrize("signal", ["span", "log"])
def test_resource_values_with_their_own_methods_run_as_often_as_on_pythons_path(signal: str) -> None:
    """An exact resource holding a `bytes` subclass, with every identity key (so grouping hashes it
    as is): native encoding refuses it before hashing, so each path calls its `hex()` equally often
    and sends the same request."""
    from struct_sdk_native import _native

    identity = dict(core._export_identity)
    batch = _batch_with_resource(signal, Resource({"service.name": "checkout", "blob": _CountingBytes(b"\x01"), **identity}))
    _CountingBytes.calls = 0
    with pytest.raises(ValueError, match="resource"):
        (_native.encode_otlp_spans if signal == "span" else _native.encode_otlp_logs)(batch)
    assert _CountingBytes.calls == 0
    seen = []
    for native_path in (True, False):
        core._with_identity.cache_clear()
        _CountingBytes.calls = 0
        request = _send(signal, batch, native_path)
        seen.append((request, _CountingBytes.calls))
    assert seen[0] == seen[1]
    assert seen[0][1] > 0


@needs_native
def test_an_interrupt_hashing_a_resource_value_reaches_the_flush_caller(receiver: _Receiver) -> None:
    core._with_identity.cache_clear()
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    provider = TracerProvider(resource=Resource({"service.name": "checkout", "blob": _CountingBytes(b"\x01")}))
    provider.add_span_processor(processor)
    with provider.get_tracer("app").start_as_current_span("s"):
        pass
    _CountingBytes.interrupt = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        _CountingBytes.interrupt = False
        processor.shutdown()
        core._with_identity.cache_clear()


class _ClassLookups:
    """A log body whose `__class__`, which `isinstance` reads, counts its lookups and whose `str()`
    depends on that count."""

    lookups = 0
    interrupt = False

    @property  # type: ignore[misc]
    def __class__(self) -> type:  # type: ignore[override]
        _ClassLookups.lookups += 1
        if _ClassLookups.interrupt:
            raise KeyboardInterrupt
        return _ClassLookups

    def __str__(self) -> str:
        return f"after-{_ClassLookups.lookups}"


@needs_native
@pytest.mark.parametrize("nested", [False, True], ids=["root", "nested"])
def test_a_body_classified_through_its_own_class_lookup_runs_it_as_often_as_on_pythons_path(nested: bool) -> None:
    from struct_sdk_native import _native

    body = {"n": [_ClassLookups()]} if nested else _ClassLookups()
    batch = _body_batch("plain") + _body_batch(body)
    _ClassLookups.lookups = 0
    with pytest.raises(ValueError, match="needs"):
        _native.encode_otlp_logs(batch, normalize_body=True)
    assert _ClassLookups.lookups == 0
    seen = []
    for native_path in (True, False):
        _ClassLookups.lookups = 0
        request = _send("log", batch, native_path)
        seen.append((request, _ClassLookups.lookups))
    assert seen[0] == seen[1]
    assert seen[0][1] > 0


@needs_native
def test_an_interrupt_looking_up_a_bodys_class_reaches_the_flush_caller(receiver: _Receiver) -> None:
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(processor)
    provider.get_logger("app").emit(LogRecord(body={"n": _ClassLookups()}))
    _ClassLookups.interrupt = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        _ClassLookups.interrupt = False
        processor.shutdown()


_overrides = {"calls": 0, "interrupt": False}


def _override(value: Any) -> Any:
    _overrides["calls"] += 1
    if _overrides["interrupt"]:
        raise KeyboardInterrupt
    return value


def _subclassed_span(kind: str, processor: Any) -> None:
    """Records one span whose parent context, link, trace state or status is an OpenTelemetry
    subclass exposing a value other than the one it stores."""
    from opentelemetry import trace as trace_api
    from opentelemetry.trace import Link, SpanContext, TraceFlags, TraceState

    class _Context(SpanContext):
        @property
        def span_id(self) -> int:  # type: ignore[override]
            return _override(8)

    class _Link(Link):
        @property
        def context(self) -> SpanContext:
            return _override(SpanContext(10, 11, False, trace_flags=TraceFlags(1)))

    class _State(TraceState):
        def items(self) -> Any:  # type: ignore[override]
            return _override([("k", "wire")])

    class _Status(Status):
        @property
        def description(self) -> str | None:
            return _override("wire")

    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(processor)
    context_type = _Context if kind == "context" else SpanContext
    state = _State([("k", "raw")]) if kind == "state" else TraceState([("k", "raw")])
    parent = trace_api.NonRecordingSpan(context_type(5, 7, True, trace_flags=TraceFlags(1), trace_state=state))
    links = [_Link(SpanContext(9, 12, False, trace_flags=TraceFlags(1)))] if kind == "link" else []
    with provider.get_tracer("app").start_as_current_span("s", context=trace_api.set_span_in_context(parent), links=links) as span:
        if kind == "status":
            span.set_status(_Status(StatusCode.ERROR, "raw"))


@needs_native
@pytest.mark.parametrize("kind", ["context", "link", "state", "status"])
def test_opentelemetry_subclasses_are_read_through_their_own_overrides_on_both_paths(kind: str) -> None:
    from struct_sdk_native import _native

    exporter = InMemorySpanExporter()
    _subclassed_span(kind, SimpleSpanProcessor(exporter))
    batch = list(exporter.get_finished_spans())
    _overrides["calls"] = 0
    with pytest.raises(ValueError, match="needs Python"):
        _native.encode_otlp_spans(batch)
    assert _overrides["calls"] == 0
    seen = []
    for native_path in (True, False):
        _overrides["calls"] = 0
        request = _send("span", batch, native_path)
        seen.append((request, _overrides["calls"]))
    assert seen[0] == seen[1]
    span = seen[0][0].resource_spans[0].scope_spans[0].spans[0]
    if kind == "context":
        assert span.parent_span_id == (8).to_bytes(8, "big")
    elif kind == "link":
        assert span.links[0].trace_id == (10).to_bytes(16, "big")
        assert span.links[0].span_id == (11).to_bytes(8, "big")
    elif kind == "state":
        assert span.trace_state == "k=wire"
    else:
        assert span.status.message == "wire"


@needs_native
@pytest.mark.parametrize("kind", ["context", "link", "state", "status"])
def test_an_interrupt_in_an_opentelemetry_subclass_override_reaches_the_flush_caller(receiver: _Receiver, kind: str) -> None:
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    _subclassed_span(kind, processor)
    _overrides["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        _overrides["interrupt"] = False
        processor.shutdown()


_record_reads = {"calls": 0, "interrupt": False}


def _record_read(value: Any) -> Any:
    _record_reads["calls"] += 1
    if _record_reads["interrupt"]:
        raise KeyboardInterrupt
    return value


class _BodyGetterRecord(LogRecord):
    """A record whose `body` getter is the app's own, its text depending on how often it ran."""

    @property  # type: ignore[override]
    def body(self) -> Any:
        return _record_read(f"read-{_record_reads['calls'] + 1}")

    @body.setter
    def body(self, value: Any) -> None:
        pass


class _SeverityGetterRecord(LogRecord):
    @property  # type: ignore[override]
    def severity_number(self) -> Any:
        return _record_read(SeverityNumber.WARN)

    @severity_number.setter
    def severity_number(self, value: Any) -> None:
        pass


class _Stamp:
    """A timestamp converted through its own `__index__`, giving a new value each time."""

    def __index__(self) -> int:
        return _record_read(1_000 + _record_reads["calls"])


def _records_with_identity(records: list[Any]) -> list[Any]:
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=Resource({"service.name": "checkout", **dict(core._export_identity)}))
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    for record in records:
        provider.get_logger("app").emit(record)
    provider.shutdown()
    return list(exporter.get_finished_logs())


def _app_code_batches() -> dict[str, Callable[[], list[Any]]]:
    import datetime

    return {
        "body-getter": lambda: [
            LogRecord(body="plain", timestamp=1, observed_timestamp=1),
            _BodyGetterRecord(body="stored", timestamp=1, observed_timestamp=1),
        ],
        "severity-getter": lambda: [
            _SeverityGetterRecord(body="b", timestamp=1, observed_timestamp=1, severity_number=SeverityNumber.INFO)
        ],
        "timestamp-then-normalized-body": lambda: [
            LogRecord(body="first", timestamp=_Stamp(), observed_timestamp=1),
            LogRecord(body={"when": datetime.date(2020, 1, 1)}, timestamp=1, observed_timestamp=1),
        ],
    }


@needs_native
@pytest.mark.parametrize("case", ["body-getter", "severity-getter", "timestamp-then-normalized-body"])
def test_log_getters_and_conversions_of_the_apps_run_as_often_as_on_pythons_path(case: str) -> None:
    from struct_sdk_native import _native

    batch = _records_with_identity(_app_code_batches()[case]())
    _record_reads["calls"] = 0
    with pytest.raises(ValueError, match="needs Python"):
        _native.encode_otlp_logs(batch, normalize_body=True)
    assert _record_reads["calls"] == 0
    seen = []
    for native_path in (True, False):
        core._with_identity.cache_clear()
        _record_reads["calls"] = 0
        request = _send("log", batch, native_path)
        seen.append((request, _record_reads["calls"]))
    assert seen[0] == seen[1]
    assert seen[0][1] > 0


@needs_native
@pytest.mark.parametrize("case", ["body-getter", "severity-getter", "timestamp-then-normalized-body"])
def test_an_interrupt_in_a_log_getter_or_conversion_reaches_the_flush_caller(receiver: _Receiver, case: str) -> None:
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(processor)
    for record in _app_code_batches()[case]():
        provider.get_logger("app").emit(record)
    _record_reads["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        _record_reads["interrupt"] = False
        processor.shutdown()


@needs_native
def test_health_records_without_redaction_still_encode_natively(monkeypatch: pytest.MonkeyPatch) -> None:
    batch = _records_with_identity([core._ObservationHealthLogRecord(body="health", timestamp=1, observed_timestamp=1)])
    native_request, python_request, calls = _both_paths(monkeypatch, "log", batch)
    assert calls == [1]
    assert native_request == python_request
    from struct_sdk_native import _native

    _native.encode_otlp_logs(batch, record_types=(core._ObservationHealthLogRecord,))
    with pytest.raises(ValueError, match="log record"):
        _native.encode_otlp_logs(batch)


_host_calls = {"calls": 0, "interrupt": False}


def _host_call(value: Any) -> Any:
    _host_calls["calls"] += 1
    if _host_calls["interrupt"]:
        raise KeyboardInterrupt
    return value


class _Unsupported:
    """An attribute value OTLP has no encoding for, whose `__str__` OpenTelemetry's error message
    runs."""

    def __str__(self) -> str:
        return _host_call("unsupported")


class _CountingBounded(BoundedAttributes):
    """Attributes whose `dropped`, which `ReadableLogRecord.dropped_attributes` reads, is the app's."""

    @property  # type: ignore[override]
    def dropped(self) -> int:
        return _host_call(3 + _host_calls["calls"])

    @dropped.setter
    def dropped(self, value: int) -> None:
        pass


class _Number(int):
    """An `int` whose `int()`, which the pure-Python protobuf runtime calls, reads another value."""

    def __int__(self) -> int:
        return _host_call(2)


class _Text(str):
    pass


def _host_batch(attributes: Callable[[], Any], body: Any = "b") -> list[Any]:
    """A plain record, then one whose attributes a host processor replaced after the SDK cleaned
    them, on a resource with every identity key."""
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=Resource({"service.name": "checkout", **dict(core._export_identity)}))
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    provider.get_logger("app").emit(LogRecord(body="plain", timestamp=1, observed_timestamp=1))
    replaced = LoggerProvider(resource=provider.resource)
    replaced.add_log_record_processor(_ReplacesAttributes(attributes))
    replaced.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    replaced.get_logger("app").emit(LogRecord(body=body, timestamp=1, observed_timestamp=1))
    provider.shutdown()
    replaced.shutdown()
    return list(exporter.get_finished_logs())


def _host_cases() -> dict[str, Callable[[], list[Any]]]:
    return {
        "unsupported-value": lambda: _host_batch(lambda: {"u": _Unsupported(), "k": "v"}),
        "bounded-subclass": lambda: _host_batch(lambda: _CountingBounded(attributes={"k": "v"})),
        "scalar-subclasses": lambda: _host_batch(
            lambda: {"n": _Number(1), "l": [_Number(1)], "s": _Text("t")}, body=_Number(1)
        ),
    }


@needs_native
@pytest.mark.parametrize("case", ["unsupported-value", "bounded-subclass", "scalar-subclasses"])
def test_host_supplied_values_of_the_apps_run_as_often_as_on_pythons_path(case: str) -> None:
    from struct_sdk_native import _native

    expected = os.environ.get("PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION")
    if expected:
        from google.protobuf.internal import api_implementation

        assert api_implementation.Type() == expected
    batch = _host_cases()[case]()
    _host_calls["calls"] = 0
    with pytest.raises(ValueError, match="needs"):
        _native.encode_otlp_logs(batch, normalize_body=True)
    assert _host_calls["calls"] == 0
    seen = []
    logging.disable(logging.CRITICAL)
    try:
        for native_path in (True, False):
            core._with_identity.cache_clear()
            _host_calls["calls"] = 0
            seen.append((_send("log", batch, native_path), _host_calls["calls"]))
    finally:
        logging.disable(logging.NOTSET)
    assert seen[0] == seen[1]
    if case != "scalar-subclasses":
        assert seen[0][1] > 0


@needs_native
@pytest.mark.parametrize("backend", ["python", "upb"])
def test_scalar_subclasses_match_on_each_protobuf_runtime(backend: str) -> None:
    """The pure-Python protobuf runtime converts an `int` subclass with its own `int()`: both paths
    send what it gives, in a fresh process selecting each runtime."""
    import subprocess
    import sys

    env = {**os.environ, "PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION": backend}
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", __file__,
         "-k", "test_host_supplied_values_of_the_apps_run_as_often_as_on_pythons_path or test_fields_of_the_apps_run_as_often_as_on_pythons_path or test_an_interrupt_in_a_field_of_the_apps_reaches_the_flush_caller or test_an_interrupt_in_a_host_supplied_value_reaches_the_flush_caller"],
        env=env, capture_output=True, text=True, timeout=600,
    )
    assert result.returncode == 0, result.stdout[-4000:] + result.stderr[-2000:]
    assert " failed" not in result.stdout and "passed" in result.stdout


@needs_native
@pytest.mark.parametrize("case", ["unsupported-value", "bounded-subclass", "scalar-subclasses"])
def test_an_interrupt_in_a_host_supplied_value_reaches_the_flush_caller(receiver: _Receiver, case: str) -> None:
    if case == "scalar-subclasses":
        from google.protobuf.internal import api_implementation

        if api_implementation.Type() != "python":
            pytest.skip("only the pure-Python protobuf runtime calls a scalar subclass's own int()")
    attributes = {
        "unsupported-value": lambda: {"u": _Unsupported()},
        "bounded-subclass": lambda: _CountingBounded(attributes={"k": "v"}),
        "scalar-subclasses": lambda: {"n": _Number(1)},
    }[case]
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(_ReplacesAttributes(attributes))
    provider.add_log_record_processor(processor)
    provider.get_logger("app").emit(LogRecord(body="b"))
    _host_calls["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        _host_calls["interrupt"] = False
        processor.shutdown()


@needs_native
@pytest.mark.parametrize("redact", [[], ["*wire*"]])
def test_a_bytes_attribute_key_is_sent_as_protobuf_decodes_it_on_both_paths(
    monkeypatch: pytest.MonkeyPatch, redact: list[str]
) -> None:
    core._set_redaction(redact)
    batch = _host_batch(lambda: {b"wire.key": "v", "k": "w"})
    native_request, python_request, calls = _both_paths(monkeypatch, "log", batch)
    assert calls == [1]
    assert native_request == python_request
    record = native_request.resource_logs[0].scope_logs[0].log_records[1]
    assert "wire.key" in [kv.key for kv in record.attributes]


class _Remote:
    """An `is_remote` whose truth is the app's own."""

    def __bool__(self) -> bool:
        return _host_call(True)


class _EncodedText(str):
    """Text the pure-Python protobuf runtime encodes through its own `encode()`."""

    def encode(self, *args: Any, **kwargs: Any) -> bytes:  # type: ignore[override]
        return _host_call(str.encode(self, *args, **kwargs))


def _field_spans(case: str, processor: Any) -> None:
    from opentelemetry import trace as trace_api
    from opentelemetry.trace import Link, SpanContext, TraceFlags

    provider = TracerProvider(resource=Resource({"service.name": "checkout", **dict(core._export_identity)}))
    provider.add_span_processor(processor)
    tracer = provider.get_tracer("app")
    if case == "remote-parent":
        parent = trace_api.NonRecordingSpan(SpanContext(5, 7, _Remote(), trace_flags=TraceFlags(1)))
        with tracer.start_as_current_span("s", context=trace_api.set_span_in_context(parent)):
            pass
    elif case == "remote-link":
        with tracer.start_as_current_span("s", links=[Link(SpanContext(9, 12, _Remote(), trace_flags=TraceFlags(1)))]):
            pass
    elif case == "string-fields":
        with tracer.start_as_current_span("s") as span:
            span.add_event(_EncodedText("event"))
            span.set_status(Status(StatusCode.ERROR, _EncodedText("description")))
            span.update_name(_EncodedText("name"))
    elif case == "dropped-counts":
        with tracer.start_as_current_span("s") as span:
            span._attributes.dropped = _Number(1)
            span._events.dropped = _Number(1)
    with tracer.start_as_current_span(_EncodedText("forces-fallback")):
        pass


def _counted_drops() -> Any:
    attributes = BoundedAttributes(attributes={"k": "v"})
    attributes.dropped = _Number(1)
    return attributes


def _field_batch(case: str) -> tuple[str, list[Any]]:
    if case in ("log-strings", "log-dropped"):
        if case == "log-strings":
            return "log", _records_with_identity(
                [LogRecord(body="b", timestamp=1, observed_timestamp=1, severity_text=_EncodedText("INFO"), event_name=_EncodedText("ev"))]
            )
        return "log", _host_batch(_counted_drops)
    exporter = InMemorySpanExporter()
    _field_spans(case, SimpleSpanProcessor(exporter))
    return "span", list(exporter.get_finished_spans())


_FIELD_CASES = ["remote-parent", "remote-link", "string-fields", "dropped-counts", "log-strings", "log-dropped"]


@needs_native
@pytest.mark.parametrize("case", _FIELD_CASES)
def test_fields_of_the_apps_run_as_often_as_on_pythons_path(case: str) -> None:
    """Values of the app's inside OpenTelemetry's own holders: an `is_remote` with its own truth, text
    with its own `encode()`, dropped counts with their own `int()`. The native encoder refuses
    before any runs; both paths run them equally often and send the same request."""
    from struct_sdk_native import _native

    signal, batch = _field_batch(case)
    _host_calls["calls"] = 0
    with pytest.raises(ValueError, match="needs"):
        (_native.encode_otlp_spans if signal == "span" else _native.encode_otlp_logs)(batch)
    assert _host_calls["calls"] == 0
    seen = []
    for native_path in (True, False):
        core._with_identity.cache_clear()
        _host_calls["calls"] = 0
        seen.append((_send(signal, batch, native_path), _host_calls["calls"]))
    assert seen[0] == seen[1]
    if case.startswith("remote"):
        assert seen[0][1] > 0


@needs_native
@pytest.mark.parametrize("case", ["remote-parent", "remote-link", "string-fields", "dropped-counts"])
def test_an_interrupt_in_a_field_of_the_apps_reaches_the_flush_caller(receiver: _Receiver, case: str) -> None:
    if not case.startswith("remote"):
        from google.protobuf.internal import api_implementation

        if api_implementation.Type() != "python":
            pytest.skip("only the pure-Python protobuf runtime calls these conversions")
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    _field_spans(case, processor)
    _host_calls["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        _host_calls["interrupt"] = False
        processor.shutdown()


@needs_native
@pytest.mark.parametrize("levels", [30, 31, 32])
@pytest.mark.parametrize("leaf", [1, None], ids=["int", "none"])
def test_structured_bodies_at_the_depth_bound_send_the_same_on_both_paths(
    monkeypatch: pytest.MonkeyPatch, levels: int, leaf: Any
) -> None:
    body: Any = leaf
    for _ in range(levels):
        body = [body]
    native_request, python_request, calls = _both_paths(monkeypatch, "log", _body_batch(body))
    assert calls == [1]
    assert native_request == python_request


class _CountingList(list):
    """A value whose iteration is the app's: OpenTelemetry encodes it before rejecting its key."""

    def __iter__(self) -> Iterator[Any]:
        _host_call(None)
        return list.__iter__(self)


class _HashedKey(str):
    def __hash__(self) -> int:
        return _host_call(str.__hash__(self))


class _StatefulItems:
    """An `items()` placed on an exact mapping's instance, answering differently on each call."""

    def __init__(self, mapping: Any) -> None:
        self._mapping = mapping

    def __call__(self) -> Any:
        _host_call(None)
        return [(key, f"{value}-{_host_calls['calls']}") for key, value in dict.items(self._mapping)]


def _shadowed_ordered() -> Any:
    from collections import OrderedDict

    mapping = OrderedDict(k="v")
    mapping.items = _StatefulItems(mapping)  # type: ignore[method-assign]
    return mapping


def _shadowed_bounded() -> Any:
    mapping = BoundedAttributes(attributes={"k": "v"})
    mapping.items = lambda: _host_call([("k", "shadowed")])  # type: ignore[method-assign]
    return mapping


def _hashed_ordered() -> Any:
    from collections import OrderedDict

    return OrderedDict([(_HashedKey("k"), "v")])


_MAPPING_CASES: dict[str, Callable[[], Any]] = {
    "numeric-key": lambda: {1: _CountingList([1]), "ok": 1},
    "surrogate-key": lambda: {"\ud800": _CountingList([1]), "ok": 1},
    "nested-surrogate-key": lambda: {"m": {"\ud800": _CountingList([1])}, "ok": 1},
    "hashed-key": lambda: {"m": _hashed_ordered()},
    "shadowed-ordered-dict": lambda: {"m": _shadowed_ordered()},
    "shadowed-bounded": _shadowed_bounded,
}


@needs_native
@pytest.mark.parametrize("case", list(_MAPPING_CASES))
def test_host_supplied_mappings_of_the_apps_run_as_often_as_on_pythons_path(case: str) -> None:
    """Exact mappings that still hold code of the app's, supplied by a host processor after a plain
    record and before a record whose body needs Python's normalization: refused natively before any
    of it runs; both paths run it equally often and send the same request."""
    import datetime
    from struct_sdk_native import _native

    batch = _host_batch(_MAPPING_CASES[case], body={"when": datetime.date(2020, 1, 1)})
    _host_calls["calls"] = 0
    with pytest.raises(ValueError, match="needs"):
        _native.encode_otlp_logs(batch, normalize_body=True)
    assert _host_calls["calls"] == 0
    seen = []
    logging.disable(logging.CRITICAL)
    try:
        for native_path in (True, False):
            core._with_identity.cache_clear()
            _host_calls["calls"] = 0
            seen.append((_send("log", batch, native_path), _host_calls["calls"]))
    finally:
        logging.disable(logging.NOTSET)
    assert seen[0] == seen[1]
    assert seen[0][1] > 0


@needs_native
@pytest.mark.parametrize("case", list(_MAPPING_CASES))
def test_an_interrupt_in_a_host_supplied_mapping_reaches_the_flush_caller(receiver: _Receiver, case: str) -> None:
    processor = core._log_processor(receiver.endpoint, _HEADERS)
    provider = LoggerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_log_record_processor(_ReplacesAttributes(_MAPPING_CASES[case]))
    provider.add_log_record_processor(processor)
    provider.get_logger("app").emit(LogRecord(body="b"))
    _host_calls["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/logs"] == []
    finally:
        _host_calls["interrupt"] = False
        processor.shutdown()


class _ReplacesSpanContext(SpanProcessor):
    """A host span processor, ahead of Struct's, that replaces an ended span's `get_span_context`
    on the instance Struct's processor then queues."""

    def on_end(self, span: Any) -> None:
        from opentelemetry.trace import SpanContext, TraceFlags

        span.get_span_context = lambda: _host_call(SpanContext(21, 22, False, trace_flags=TraceFlags(1)))

    def shutdown(self, *_args: Any, **_kwargs: Any) -> None:
        pass

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True


@needs_native
def test_a_span_context_method_replaced_on_the_instance_is_read_as_python_reads_it() -> None:
    from struct_sdk_native import _native

    exporter = InMemorySpanExporter()
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(_ReplacesSpanContext())
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    with provider.get_tracer("app").start_as_current_span("s"):
        pass
    batch = list(exporter.get_finished_spans())
    _host_calls["calls"] = 0
    with pytest.raises(ValueError, match="object needs"):
        _native.encode_otlp_spans(batch)
    assert _host_calls["calls"] == 0
    seen = []
    for native_path in (True, False):
        _host_calls["calls"] = 0
        seen.append((_send("span", batch, native_path), _host_calls["calls"]))
    assert seen[0] == seen[1] and seen[0][1] > 0
    span = seen[0][0].resource_spans[0].scope_spans[0].spans[0]
    assert span.trace_id == (21).to_bytes(16, "big") and span.span_id == (22).to_bytes(8, "big")


@needs_native
def test_an_interrupt_in_a_replaced_span_context_method_reaches_the_flush_caller(receiver: _Receiver) -> None:
    processor = core._span_processor(receiver.endpoint, _HEADERS)
    provider = TracerProvider(resource=Resource.create({"service.name": "checkout"}))
    provider.add_span_processor(_ReplacesSpanContext())
    provider.add_span_processor(processor)
    with provider.get_tracer("app").start_as_current_span("s"):
        pass
    _host_calls["interrupt"] = True
    try:
        with pytest.raises(KeyboardInterrupt):
            processor.force_flush()
        assert receiver.bodies["/v1/traces"] == []
    finally:
        _host_calls["interrupt"] = False
        processor.shutdown()
