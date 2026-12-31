"""Full-app mode: ``struct.init()`` (``auto_instrument=True`` by default).

APM-style instrumentation (HTTP servers/clients, databases, queues, threads,
uncaught exceptions, app logs, process metrics) on top of the GenAI SDK.
Contracts covered here:

* Full-app mode is the default; ``auto_instrument=False`` installs nothing
  global (the good-citizen baseline).
* With no host OpenTelemetry setup, Struct owns the global providers and
  instruments installed libraries; host manual spans and app logs reach Struct.
* Each signal is decided on its own: Struct only adds its exporters to a host
  SDK provider, and installs its own for a signal the host left unset, with
  the instrumentation for that signal. Libraries Datadog ddtrace patches are
  left to it.
* Struct's GenAI spans use the host's SDK tracer provider; AI-only mode leaves
  the host's provider alone.
* Struct exports never carry the host's OTLP headers, and redacted attribute
  patterns are replaced on the wire without changing the host's own spans.
* ``OTEL_PYTHON_DISTRO=struct opentelemetry-instrument`` runs full-app mode
  from the environment; an installed SDK never replaces another distro.
* Exporting from a process forked after init() logs one hint.
* Instrumentation failures, missing target libraries and libraries the host
  already instrumented never raise, never log at WARNING+, and never disable
  the GenAI SDK.
* The log bridge cannot feed the export path back into itself.
* structlog events are exported once (natively, or through the log bridge
  when routed via stdlib logging), any field type converts silently, and a
  failing export never raises into the app's log call.
* Serving model: one SERVER span per FastAPI request with the agent nested in it,
  and none for its HTTP messages unless the app asks for them.
* Temporal helpers route Core metrics and workflow/activity spans to Struct,
  keep failed metric exports off Core's console, and a failing span
  processor never blocks a Temporal call or replaces its exception.
* Host OTEL_METRIC_EXPORT_* settings cannot break full-app setup, and log
  extras of any type export without OpenTelemetry warnings.
"""

from __future__ import annotations

import asyncio
import datetime
import io
import json
import logging
import logging.config
import os
import select
import signal
import subprocess
import sys
import textwrap
import threading
import time
import types
import uuid
import warnings
from importlib.metadata import entry_points
from typing import Any, AsyncIterator, Callable, Optional, Sequence
from unittest.mock import Mock

import pytest
import requests
import structlog
from opentelemetry import _logs, context, metrics, trace
from opentelemetry.context import _SUPPRESS_INSTRUMENTATION_KEY
from opentelemetry.instrumentation.fastapi import FastAPIInstrumentor
from opentelemetry.instrumentation.logging.handler import LoggingHandler
from opentelemetry.instrumentation.requests import RequestsInstrumentor
from opentelemetry.sdk._logs import LoggerProvider
from struct_sdk._otel_logs import LogRecordExportResult
from opentelemetry.sdk.metrics.export import (
    AggregationTemporality,
    Histogram,
    MetricExportResult,
)
from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)
from opentelemetry.trace import SpanKind
from starlette.websockets import WebSocket

from struct_sdk import _auto
from struct_sdk import temporal as struct_temporal
from struct_sdk import core
from struct_sdk.core import StructSDK, _patched_integrations

_ORIGINAL_LOGGING_CONFIG = (logging.basicConfig, logging.config.dictConfig, logging.config.fileConfig)


@pytest.fixture(autouse=True)
def _repatch_ai_integrations_per_test() -> None:
    _patched_integrations.clear()


@pytest.fixture()
def sdk() -> StructSDK:
    return StructSDK()


class _Captured:
    """What Struct's OTLP exporters were asked to send."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.spans: list[ReadableSpan] = []
        self.logs: list[Any] = []
        self.metrics: list[Any] = []

    def span_names(self) -> list[str]:
        with self.lock:
            return [s.name for s in self.spans]

    def log_records(self) -> list[Any]:
        """Every exported log record but Struct's own Observation health records, which take this
        logs path while no native queue runs."""
        with self.lock:
            records = [getattr(item, "log_record", item) for item in self.logs]
        return [r for r in records if not str(getattr(r, "event_name", "") or "").startswith("struct.observations.")]

    def metric_items(self) -> list[Any]:
        with self.lock:
            return [
                metric
                for data in self.metrics
                for rm in data.resource_metrics
                for sm in rm.scope_metrics
                for metric in sm.metrics
            ]


@pytest.fixture()
def captured(monkeypatch: pytest.MonkeyPatch) -> _Captured:
    cap = _Captured()

    def span_export(self: Any, spans: Sequence[ReadableSpan], *a: Any, **k: Any) -> SpanExportResult:
        with cap.lock:
            cap.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def log_export(self: Any, batch: Sequence[Any], *a: Any, **k: Any) -> LogRecordExportResult:
        with cap.lock:
            cap.logs.extend(batch)
        return LogRecordExportResult.SUCCESS

    def metric_export(self: Any, data: Any, *a: Any, **k: Any) -> MetricExportResult:
        with cap.lock:
            cap.metrics.append(data)
        return MetricExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPSpanExporter, "export", span_export)
    monkeypatch.setattr(core.OTLPLogExporter, "export", log_export)
    monkeypatch.setattr(core.OTLPMetricExporter, "export", metric_export)
    return cap


class _InMemorySpanExporter(SpanExporter):
    def __init__(self) -> None:
        self.spans: list[ReadableSpan] = []

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        self.spans.extend(spans)
        return SpanExportResult.SUCCESS


class _OkAdapter(requests.adapters.BaseAdapter):
    """Answers every request in-process so no socket is opened."""

    def send(self, request: requests.PreparedRequest, **kwargs: Any) -> requests.Response:
        response = requests.Response()
        response.status_code = 200
        response.request = request
        response.url = request.url or ""
        response._content = b"ok"
        return response

    def close(self) -> None:
        pass


def _payments_session() -> requests.Session:
    session = requests.Session()
    session.mount("http://payments.test", _OkAdapter())
    return session


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(
        ingest_key="pk-test",
        service_name="checkout-api",
        environment="test",
        endpoint="http://localhost:4318",
        **kwargs,
    )


def _flush(sdk: StructSDK) -> None:
    for provider in (sdk._tracer_provider, sdk._logger_provider, sdk._meter_provider):
        if provider is not None:
            provider.force_flush()


def test_explicit_logging_handler_is_detached_and_silent_without_init(sdk: StructSDK) -> None:
    before = list(logging.getLogger().handlers)
    handler = sdk.get_logging_handler()
    assert isinstance(handler, logging.NullHandler)
    assert logging.getLogger().handlers == before


def test_explicit_logging_handler_exports_and_public_shutdown_flushes(
    sdk: StructSDK, captured: _Captured,
) -> None:
    _init(sdk, auto_instrument=False)
    before = list(logging.getLogger().handlers)
    handler = sdk.get_logging_handler()
    assert handler.lock is None
    record = logging.LogRecord("access.example", logging.INFO, __file__, 123, "access %s", ("marker",), None)
    with sdk.get_tracer().start_as_current_span("request") as span:
        handler.handle(record)
        expected = span.get_span_context()
    sdk.shutdown()
    assert logging.getLogger().handlers == before
    records = captured.log_records()
    assert len(records) == 1
    assert records[0].body == "access marker"
    assert (records[0].trace_id, records[0].span_id) == (expected.trace_id, expected.span_id)
    assert records[0].attributes["code.file.path"] == __file__
    assert records[0].attributes["code.line.number"] == 123


def _warnings_or_worse(caplog: pytest.LogCaptureFixture) -> list[logging.LogRecord]:
    return [r for r in caplog.records if r.levelno >= logging.WARNING]


def _get(url: str, session: Optional[requests.Session] = None) -> requests.Response:
    return (session or _payments_session()).get(url)


# ---------------------------------------------------------------------------
# Default mode stays a good citizen
# ---------------------------------------------------------------------------


def test_full_app_mode_is_the_default(sdk: StructSDK) -> None:
    _init(sdk)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert RequestsInstrumentor().is_instrumented_by_opentelemetry


def test_ai_only_mode_installs_nothing_global(sdk: StructSDK) -> None:
    root_handlers = list(logging.getLogger().handlers)
    _init(sdk, auto_instrument=False)

    assert isinstance(trace.get_tracer_provider(), trace.ProxyTracerProvider)
    assert type(metrics.get_meter_provider()).__name__ == "_ProxyMeterProvider"
    assert type(_logs.get_logger_provider()).__name__ == "ProxyLoggerProvider"
    assert sdk._meter_provider is None
    assert logging.getLogger().handlers == root_handlers
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry


# ---------------------------------------------------------------------------
# Full-app mode with no host OpenTelemetry setup: Struct owns the globals
# ---------------------------------------------------------------------------


def test_owns_global_providers_when_host_has_none(sdk: StructSDK) -> None:
    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert sdk._meter_provider is not None
    assert metrics.get_meter_provider() is sdk._meter_provider
    assert _logs.get_logger_provider() is sdk._logger_provider


def test_host_manual_spans_reach_struct(sdk: StructSDK, captured: _Captured) -> None:
    _init(sdk, auto_instrument=True)

    with trace.get_tracer("host.app").start_as_current_span("reserve-inventory"):
        pass
    _flush(sdk)

    assert "reserve-inventory" in captured.span_names()


def test_outbound_requests_are_traced(sdk: StructSDK, captured: _Captured) -> None:
    _init(sdk, auto_instrument=True)

    assert _get("http://payments.test/charge").status_code == 200
    _flush(sdk)

    clients = [s for s in captured.spans if s.kind == SpanKind.CLIENT]
    assert len(clients) == 1
    attrs = clients[0].attributes or {}
    assert attrs.get("http.response.status_code", attrs.get("http.status_code")) == 200


def test_fastapi_request_has_one_server_span_with_agent_nested(
    sdk: StructSDK, captured: _Captured
) -> None:
    import fastapi
    from fastapi.testclient import TestClient

    _init(sdk, auto_instrument=True)
    app = fastapi.FastAPI()

    @app.get("/checkout")
    async def checkout() -> dict[str, bool]:
        async with sdk.agent(name="checkout"):
            return {"ok": True}

    with TestClient(app) as client:
        assert client.get("/checkout").status_code == 200
    _flush(sdk)

    servers = [s for s in captured.spans if s.kind == SpanKind.SERVER]
    assert len(servers) == 1
    agent = next(s for s in captured.spans if s.name == "invoke_agent checkout")
    by_id = {s.context.span_id: s for s in captured.spans}
    ancestors = []
    parent = agent.parent
    while parent is not None:
        ancestors.append(parent.span_id)
        parent = by_id[parent.span_id].parent if parent.span_id in by_id else None
    assert servers[0].context.span_id in ancestors


def test_request_duration_histogram_uses_delta_temporality(
    sdk: StructSDK, captured: _Captured
) -> None:
    import fastapi
    from fastapi.testclient import TestClient

    _init(sdk, auto_instrument=True)
    app = fastapi.FastAPI()

    @app.get("/health")
    async def health() -> dict[str, bool]:
        return {"ok": True}

    with TestClient(app) as client:
        client.get("/health")
    _flush(sdk)

    histograms = [
        m for m in captured.metric_items()
        if m.name.startswith("http.server") and isinstance(m.data, Histogram)
    ]
    assert histograms
    assert all(
        m.data.aggregation_temporality == AggregationTemporality.DELTA for m in histograms
    )


def test_process_metrics_exported_without_host_wide_series(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=True)
    _flush(sdk)

    names = {m.name for m in captured.metric_items()}
    assert any(n.startswith("process.") for n in names)
    assert not any(n.startswith("system.") for n in names)
    assert not any(n.startswith("process.runtime.") for n in names)


def test_instrumentation_options_disable_a_library(sdk: StructSDK) -> None:
    _init(
        sdk,
        auto_instrument=True,
        instrumentation_options={"requests": {"enabled": False}},
    )

    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert FastAPIInstrumentor().is_instrumented_by_opentelemetry


def test_otel_disabled_instrumentations_env_disables_listed_libraries(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", "urllib3 , requests")
    _init(sdk, auto_instrument=True)

    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert FastAPIInstrumentor().is_instrumented_by_opentelemetry


def test_instrumentation_options_override_otel_disabled_instrumentations_env(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", "requests")
    _init(
        sdk,
        auto_instrument=True,
        instrumentation_options={"requests": {"enabled": True}},
    )

    assert RequestsInstrumentor().is_instrumented_by_opentelemetry


def test_otel_disabled_instrumentations_wildcard_disables_everything(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", "*")
    root_handlers = list(logging.getLogger().handlers)
    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert not FastAPIInstrumentor().is_instrumented_by_opentelemetry
    assert logging.getLogger().handlers == root_handlers
    assert sdk._full_app is not None and sdk._full_app.runtime is None


def test_thread_pool_work_stays_in_the_callers_trace(sdk: StructSDK, captured: _Captured) -> None:
    from concurrent.futures import ThreadPoolExecutor

    _init(sdk)
    tracer = trace.get_tracer("host.app")

    with tracer.start_as_current_span("checkout") as parent:
        with ThreadPoolExecutor(max_workers=1) as pool:
            pool.submit(lambda: tracer.start_span("charge-card").end()).result()
    _flush(sdk)

    child = next(s for s in captured.spans if s.name == "charge-card")
    assert child.parent is not None
    assert child.parent.span_id == parent.get_span_context().span_id


def test_uncaught_thread_exceptions_are_exported_and_the_previous_hook_still_runs(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    seen: list[type] = []
    monkeypatch.setattr(threading, "excepthook", lambda args: seen.append(args.exc_type))
    _init(sdk)

    def charge() -> None:
        raise ValueError("card declined")

    worker = threading.Thread(target=charge)
    worker.start()
    worker.join()
    _flush(sdk)

    assert seen == [ValueError]
    record = next(r for r in captured.log_records() if r.body == "card declined")
    assert record.attributes["exception.type"] == "ValueError"


def test_sqlite_queries_are_traced(sdk: StructSDK, captured: _Captured) -> None:
    import sqlite3

    _init(sdk)
    connection = sqlite3.connect(":memory:")
    cursor = connection.cursor()
    cursor.execute("CREATE TABLE orders (id INTEGER)")
    cursor.execute("SELECT id FROM orders")
    connection.close()
    _flush(sdk)

    db_spans = [
        s for s in captured.spans
        if (s.attributes or {}).get("db.system", (s.attributes or {}).get("db.system.name")) == "sqlite"
    ]
    assert db_spans
    assert all(s.kind == SpanKind.CLIENT for s in db_spans)


def test_host_metric_export_env_cannot_break_full_app_setup(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setenv("OTEL_METRIC_EXPORT_INTERVAL", "0")
    monkeypatch.setenv("OTEL_METRIC_EXPORT_TIMEOUT", "not-a-number")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_TIMEOUT", "bad")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT", "bad")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_COMPRESSION", "bad")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "bad")
    caplog.set_level(logging.DEBUG)
    root_handlers = list(logging.getLogger().handlers)

    _init(sdk, auto_instrument=True)

    assert RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert len(logging.getLogger().handlers) == len(root_handlers) + 1
    assert _warnings_or_worse(caplog) == []


def test_full_app_init_is_silent(sdk: StructSDK, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)

    assert _warnings_or_worse(caplog) == []


def _fake_azure_core(monkeypatch: pytest.MonkeyPatch, current: Any) -> tuple[Any, type]:
    """Stand-in for azure-core's settings API: calling
    ``settings.tracing_implementation()`` reads the choice, assigning sets it."""

    class _Settings:
        def tracing_implementation(self) -> Any:
            return current

    settings = _Settings()
    span_class = type("OpenTelemetrySpan", (), {})
    modules = {
        name: types.ModuleType(name)
        for name in (
            "azure",
            "azure.core",
            "azure.core.settings",
            "azure.core.tracing",
            "azure.core.tracing.ext",
            "azure.core.tracing.ext.opentelemetry_span",
        )
    }
    modules["azure.core.settings"].settings = settings  # type: ignore[attr-defined]
    modules["azure.core.tracing.ext.opentelemetry_span"].OpenTelemetrySpan = span_class  # type: ignore[attr-defined]
    for name, module in modules.items():
        monkeypatch.setitem(sys.modules, name, module)
    return settings, span_class


def test_azure_sdk_calls_traced_when_host_chose_no_implementation(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    settings, span_class = _fake_azure_core(monkeypatch, current=None)

    _init(sdk, auto_instrument=True)

    assert settings.tracing_implementation is span_class


def test_azure_sdk_tracing_choice_of_host_is_kept(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    host_choice = object()
    settings, _ = _fake_azure_core(monkeypatch, current=host_choice)

    _init(sdk, auto_instrument=True)

    assert settings.tracing_implementation() is host_choice


# ---------------------------------------------------------------------------
# App log bridge
# ---------------------------------------------------------------------------


def test_app_logs_exported_with_trace_context(sdk: StructSDK, captured: _Captured) -> None:
    _init(sdk, auto_instrument=True)
    app_logger = logging.getLogger("tests.app")
    app_logger.setLevel(logging.INFO)

    with trace.get_tracer("host.app").start_as_current_span("charge") as span:
        app_logger.info("payment declined")
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "payment declined")
    assert record.trace_id == span.get_span_context().trace_id
    assert record.severity_text == "INFO"


class _FakeDdtraceSpan:
    def __init__(self, trace_id: int, span_id: int) -> None:
        self.trace_id, self.span_id = trace_id, span_id


def _fake_ddtrace_tracer(monkeypatch: pytest.MonkeyPatch, current: Any, enabled: bool = True) -> None:
    """ddtrace's global tracer, as `ddtrace.trace.tracer`, with `current` as its current span
    (or a function that raises)."""
    _fake_ddtrace(monkeypatch, set())
    module = types.ModuleType("ddtrace.trace")
    module.tracer = types.SimpleNamespace(  # type: ignore[attr-defined]
        enabled=enabled,
        current_span=current if callable(current) else lambda: current,
        current_trace_context=lambda: None,
    )
    monkeypatch.setitem(sys.modules, "ddtrace.trace", module)


# A 128-bit ddtrace trace id, as ddtrace generates by default, and its current span's id.
_DD_TRACE_ID = 0x6B20DAE600000000A7DB7471379BCDE3
_DD_SPAN_ID = 0x90FAE540317F426A


@pytest.mark.parametrize("handler", ["root bridge", "get_logging_handler"])
def test_app_logs_in_a_request_ddtrace_owns_carry_ddtraces_ids(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
    handler: str,
) -> None:
    # Struct left the framework to ddtrace, so no OpenTelemetry span is current.
    _fake_ddtrace_tracer(monkeypatch, _FakeDdtraceSpan(_DD_TRACE_ID, _DD_SPAN_ID))
    caplog.set_level(logging.DEBUG)
    _init(sdk)
    app_logger = logging.getLogger("tests.app.ddtrace")
    app_logger.setLevel(logging.INFO)
    if handler == "get_logging_handler":
        app_logger.propagate = False
        app_logger.addHandler(sdk.get_logging_handler())
    try:
        app_logger.info("payment declined")
        with trace.get_tracer("host.app").start_as_current_span("charge") as span:
            app_logger.info("charge retried")
    finally:
        app_logger.handlers.clear()
        app_logger.propagate = True
    _flush(sdk)

    records = {r.body: r for r in captured.log_records()}
    declined = records["payment declined"]
    assert (declined.trace_id, declined.span_id, int(declined.trace_flags)) == (_DD_TRACE_ID, _DD_SPAN_ID, 1)
    # A current OpenTelemetry span still wins.
    retried = records["charge retried"]
    assert (retried.trace_id, retried.span_id) == (
        span.get_span_context().trace_id, span.get_span_context().span_id,
    )
    assert trace.get_current_span() is trace.INVALID_SPAN
    assert _warnings_or_worse(caplog) == []


def test_app_logs_in_a_context_ddtrace_continued_carry_its_ids(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A request continued from another service before ddtrace starts a local span.
    _fake_ddtrace_tracer(monkeypatch, None)
    sys.modules["ddtrace.trace"].tracer.current_trace_context = lambda: _FakeDdtraceSpan(  # type: ignore[attr-defined]
        _DD_TRACE_ID, _DD_SPAN_ID
    )
    _init(sdk)
    app_logger = logging.getLogger("tests.app.ddtrace")
    app_logger.setLevel(logging.INFO)

    app_logger.info("payment declined")
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "payment declined")
    assert (record.trace_id, record.span_id) == (_DD_TRACE_ID, _DD_SPAN_ID)


@pytest.mark.parametrize("handler", ["root bridge", "get_logging_handler"])
def test_a_translation_failing_inside_ddtraces_context_restores_the_callers_context(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
    handler: str,
) -> None:
    from opentelemetry import baggage

    current: list[Any] = [_FakeDdtraceSpan(_DD_TRACE_ID, _DD_SPAN_ID)]
    _fake_ddtrace_tracer(monkeypatch, lambda: current[0])
    caplog.set_level(logging.DEBUG)
    _init(sdk)
    app_logger = logging.getLogger("tests.app.ddtrace")
    app_logger.setLevel(logging.INFO)
    if handler == "get_logging_handler":
        struct_handler = sdk.get_logging_handler()
        app_logger.propagate = False
        app_logger.addHandler(struct_handler)
    else:
        assert sdk._full_app is not None
        struct_handler = sdk._full_app.log_handler
    inner = struct_handler._inner  # type: ignore[union-attr]
    translate = inner.emit
    seen: list[Any] = []

    def fails_once_attached(record: logging.LogRecord) -> None:
        seen.append(trace.get_current_span().get_span_context().span_id)
        if len(seen) == 1:
            raise RuntimeError("translation failed")
        translate(record)

    monkeypatch.setattr(inner, "emit", fails_once_attached)
    token = context.attach(baggage.set_baggage("tenant", "acme"))
    try:
        before = context.get_current()
        app_logger.info("payment declined")
        assert context.get_current() is before
        assert baggage.get_baggage("tenant") == "acme"
        current[0] = _FakeDdtraceSpan(_DD_TRACE_ID, _DD_SPAN_ID + 1)
        app_logger.info("charge retried")
    finally:
        context.detach(token)
        app_logger.handlers.clear()
        app_logger.propagate = True
    _flush(sdk)

    assert seen == [_DD_SPAN_ID, _DD_SPAN_ID + 1]
    records = {r.body: r for r in captured.log_records()}
    assert "payment declined" not in records
    assert (records["charge retried"].trace_id, records["charge retried"].span_id) == (_DD_TRACE_ID, _DD_SPAN_ID + 1)
    assert _warnings_or_worse(caplog) == []


@pytest.mark.parametrize("handler", ["root bridge", "get_logging_handler"])
def test_a_failing_ddtrace_read_with_a_failing_debug_handler_still_exports_the_record(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, handler: str
) -> None:
    from opentelemetry import baggage

    reads: list[Any] = ["raises", _FakeDdtraceSpan(_DD_TRACE_ID, _DD_SPAN_ID)]

    def current_span() -> Any:
        span = reads.pop(0)
        if span == "raises":
            raise RuntimeError("ddtrace read failed")
        return span

    _fake_ddtrace_tracer(monkeypatch, current_span)
    _init(sdk)
    app_logger = logging.getLogger("tests.app.ddtrace")
    app_logger.setLevel(logging.INFO)
    if handler == "get_logging_handler":
        app_logger.propagate = False
        app_logger.addHandler(sdk.get_logging_handler())
    # Struct's own DEBUG diagnostics go to a handler that fails.
    sdk_logger = logging.getLogger("struct_sdk")
    level = sdk_logger.level
    raising = _RaisingHandler(logging.DEBUG)
    sdk_logger.addHandler(raising)
    sdk_logger.setLevel(logging.DEBUG)
    token = context.attach(baggage.set_baggage("tenant", "acme"))
    try:
        before = context.get_current()
        app_logger.info("payment declined")
        app_logger.info("charge retried")
        assert context.get_current() is before
        assert baggage.get_baggage("tenant") == "acme"
    finally:
        context.detach(token)
        sdk_logger.removeHandler(raising)
        sdk_logger.setLevel(level)
        app_logger.handlers.clear()
        app_logger.propagate = True
    _flush(sdk)

    assert [
        (r.body, r.trace_id, r.span_id)
        for r in captured.log_records()
        if r.body in ("payment declined", "charge retried")
    ] == [("payment declined", 0, 0), ("charge retried", _DD_TRACE_ID, _DD_SPAN_ID)]


@pytest.mark.parametrize(
    "current, enabled",
    [(None, True), (_FakeDdtraceSpan(_DD_TRACE_ID, _DD_SPAN_ID), False), ("raises", True)],
    ids=["no ddtrace span", "ddtrace tracer disabled", "ddtrace read fails"],
)
def test_app_logs_without_a_ddtrace_request_carry_no_ids(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
    current: Any, enabled: bool,
) -> None:
    def broken() -> Any:
        raise RuntimeError("broken")

    _fake_ddtrace_tracer(monkeypatch, broken if current == "raises" else current, enabled=enabled)
    caplog.set_level(logging.DEBUG)
    _init(sdk)
    app_logger = logging.getLogger("tests.app.ddtrace")
    app_logger.setLevel(logging.INFO)

    app_logger.info("payment declined")
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "payment declined")
    assert (record.trace_id, record.span_id) == (0, 0)
    assert _warnings_or_worse(caplog) == []


def test_owned_bridge_queues_scalar_logs_without_rebuilding_them(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    _init(sdk)
    rebuilt = []
    original = core._StructBatchLogRecordProcessor.on_emit

    def on_emit(processor: Any, record: Any) -> None:
        rebuilt.append(record.log_record.body)
        original(processor, record)

    monkeypatch.setattr(core._StructBatchLogRecordProcessor, "on_emit", on_emit)
    log = logging.getLogger("tests.bridge")
    log.setLevel(logging.INFO)
    record = log.makeRecord(
        log.name, logging.INFO, "orders.py", 42, "order %s", (7,), None, func="submit",
        extra={"dd.trace_id": "123", "dd.span_id": "456", "order": 7, "event.name": "order.sent"},
    )
    with trace.get_tracer("test").start_as_current_span("submit") as span:
        log.handle(record)
    record.order = 9
    items = [7]
    log.info("mutable", extra={"items": items})
    items.append(9)
    _flush(sdk)

    assert "order 7" not in rebuilt
    assert "mutable" in rebuilt
    [order, mutable] = [r for r in captured.log_records() if r.body in ("order 7", "mutable")]
    assert order.timestamp == int(record.created * 1e9)
    assert order.observed_timestamp >= order.timestamp
    assert order.event_name == "order.sent"
    assert order.trace_id == span.get_span_context().trace_id
    assert order.span_id == span.get_span_context().span_id
    assert not order.context
    assert order.attributes["dd.trace_id"] == "123"
    assert order.attributes["dd.span_id"] == "456"
    assert order.attributes["order"] == 7
    assert order.attributes["code.function.name"] == "submit"
    assert list(mutable.attributes["items"]) == [7]


def test_owned_bridge_honors_processors_added_after_first_log(sdk: StructSDK, captured: _Captured) -> None:
    from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor

    _init(sdk)
    log = logging.getLogger("tests.late-processor")
    log.warning("before")
    extra = InMemoryLogRecordExporter()
    assert sdk._logger_provider is not None
    sdk._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(extra))
    log.warning("after")
    _flush(sdk)
    bodies = [r.log_record.body for r in extra.get_finished_logs()]
    assert [body for body in bodies if body in ("before", "after")] == ["after"]
    assert [r.body for r in captured.log_records() if r.body in ("before", "after")] == ["before", "after"]


def test_owned_bridge_keeps_otel_limits_and_disabled_logger_policy(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    _init(sdk)
    assert sdk._logger_provider is not None
    app = logging.getLogger("tests.policy")
    app.warning("first")
    logger = _logs.get_logger(app.name, logger_provider=sdk._logger_provider)
    limits = logger._log_record_limits
    monkeypatch.setattr(limits, "max_log_record_attribute_length", 4)
    app.warning("truncated", extra={"label": "longer"})
    monkeypatch.setattr(limits, "max_log_record_attribute_length", None)
    monkeypatch.setattr(logger._logger_config, "is_enabled", False)
    app.warning("disabled")
    _flush(sdk)
    records = [r for r in captured.log_records() if r.body in ("first", "truncated", "disabled")]
    assert [r.body for r in records] == ["first", "truncated"]
    assert records[1].attributes["label"] == "long"


def test_log_bridge_skips_sdk_and_export_path_records(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=True)

    logging.getLogger("opentelemetry.exporter.otlp.proto.http").warning("export failed")
    logging.getLogger("struct_sdk.anthropic").warning("sdk internal")
    token = context.attach(context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True))
    try:
        logging.getLogger("urllib3.connectionpool").warning("retrying export")
    finally:
        context.detach(token)
    logging.getLogger("tests.app").warning("kept")
    _flush(sdk)

    bodies = {r.body for r in captured.log_records()}
    assert "kept" in bodies
    assert not bodies & {"export failed", "sdk internal", "retrying export"}


def test_app_logging_survives_a_failing_log_bridge(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk, auto_instrument=True)
    assert sdk._logger_provider is not None

    def broken_get_logger(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("logger provider broken")

    monkeypatch.setattr(sdk._logger_provider, "get_logger", broken_get_logger)
    caplog.set_level(logging.DEBUG)

    logging.getLogger("tests.app").warning("card declined")

    assert "card declined" in [r.getMessage() for r in caplog.records]
    assert not [
        r for r in caplog.records
        if r.name.startswith("struct_sdk") and r.levelno >= logging.WARNING
    ]


def test_app_logging_works_with_python_313_handler_locking(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Python 3.13's ``Handler.handle`` enters ``with self.lock`` with no None
    check; the bridge runs lock-free, so it must not rely on the base method."""

    def handle_313(self: logging.Handler, record: logging.LogRecord) -> Any:
        rv = self.filter(record)
        if isinstance(rv, logging.LogRecord):
            record = rv
        if rv:
            with self.lock:  # type: ignore[union-attr]
                self.emit(record)
        return rv

    monkeypatch.setattr(logging.Handler, "handle", handle_313)
    _init(sdk, auto_instrument=True)
    app_logger = logging.getLogger("tests.app")
    app_logger.setLevel(logging.INFO)

    app_logger.warning("card declined")
    sdk._logger_provider.force_flush()  # type: ignore[union-attr]

    assert "card declined" in [str(r.body) for r in captured.log_records()]


def test_app_log_extras_of_any_type_export_without_warnings(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)
    request_id = uuid.uuid4()
    app_logger = logging.getLogger("tests.app")
    app_logger.setLevel(logging.INFO)

    app_logger.info(
        "order completed",
        extra={
            "labels": ["foo", 3],
            "request_id": request_id,
            "cart": {"items": 2},
            "attempt": 1,
            "coupon": None,
            "signature": b"\xff",
        },
    )
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "order completed")
    assert record.attributes["labels"] == '["foo", 3]'
    assert record.attributes["request_id"] == str(request_id)
    assert record.attributes["cart"] == '{"items": 2}'
    assert record.attributes["attempt"] == 1
    assert record.attributes["coupon"] == "None"
    assert record.attributes["signature"] == "b'\\xff'"
    host_view = next(r for r in caplog.records if r.getMessage() == "order completed")
    assert host_view.labels == ["foo", 3]  # type: ignore[attr-defined]
    assert host_view.request_id == request_id  # type: ignore[attr-defined]
    assert _warnings_or_worse(caplog) == []


@pytest.mark.parametrize("handler", ["contrib", "sdk_fallback"])
def test_dict_log_messages_with_any_values_export_with_the_rest_of_the_batch(
    sdk: StructSDK,
    real_otlp_export: None,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    handler: str,
) -> None:
    if handler == "sdk_fallback":
        if not hasattr(sys.modules["opentelemetry.sdk._logs"], "LoggingHandler"):
            pytest.skip("OpenTelemetry 1.46.0 removed the SDK's LoggingHandler")
        # Without contrib's handler the bridge uses the SDK's, which keeps a
        # dict message as a structured body.
        monkeypatch.setitem(sys.modules, "opentelemetry.instrumentation.logging.handler", None)
    receiver = _OtlpReceiver()
    caplog.set_level(logging.INFO)
    try:
        sdk.init(ingest_key="pk-test", endpoint=receiver.endpoint)
        app = logging.getLogger("tests.app")
        placed = {"order": 42, "at": datetime.datetime(2026, 10, 20, 9, 30), "coupon": None}
        app.warning(placed)
        app.warning("after")
        _flush(sdk)
    finally:
        receiver.server.shutdown()

    assert "after" in [lr.body.string_value for lr in receiver.logs]
    assert [lr for lr in receiver.logs if "order" in str(lr.body)]
    assert [r for r in caplog.records if r.name.startswith("opentelemetry") and r.levelno >= logging.WARNING] == []
    assert placed["at"] == datetime.datetime(2026, 10, 20, 9, 30)


def test_an_export_that_raises_stays_out_of_host_logs(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    def broken_export(self: Any, batch: Sequence[Any], *a: Any, **k: Any) -> LogRecordExportResult:
        raise ValueError("Invalid type <class 'datetime.datetime'> of value")

    monkeypatch.setattr(core.OTLPLogExporter, "export", broken_export)
    _init(sdk)
    caplog.set_level(logging.DEBUG)

    logging.getLogger("tests.app").warning("card declined")
    _flush(sdk)

    assert _warnings_or_worse(caplog) == [r for r in _warnings_or_worse(caplog) if r.name == "tests.app"]


def test_app_logging_call_with_a_bad_format_string_does_not_raise(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(logging, "raiseExceptions", False)
    _init(sdk, auto_instrument=True)
    app_logger = logging.getLogger("tests.app")
    app_logger.setLevel(logging.INFO)

    app_logger.info("results: %d", "not-an-int")


def test_structlog_events_exported_with_fields_and_trace_context(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=True)

    with trace.get_tracer("host.app").start_as_current_span("charge") as span:
        structlog.get_logger("app.orders").info("order placed", order_id=42)
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "order placed")
    assert record.trace_id == span.get_span_context().trace_id
    assert record.severity_text == "INFO"
    assert record.attributes["order_id"] == 42


def test_structlog_fields_of_any_type_export_without_warnings(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)
    request_id = uuid.uuid4()

    structlog.get_logger("app.orders").info(
        "order placed",
        request_id=request_id,
        labels=["foo", 3],
        cart={"placed_at": datetime.date(2026, 10, 20)},
    )
    _flush(sdk)

    record = next(r for r in captured.log_records() if r.body == "order placed")
    assert record.attributes["request_id"] == str(request_id)
    assert record.attributes["labels"] == '["foo", 3]'
    assert record.attributes["cart"] == '{"placed_at": "2026-10-20"}'
    assert _warnings_or_worse(caplog) == []


def test_structlog_events_from_the_export_path_are_not_exported(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=True)

    token = context.attach(context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True))
    try:
        structlog.get_logger("billing.exporter").warning("export retry")
    finally:
        context.detach(token)
    structlog.get_logger("app.orders").info("order placed")
    _flush(sdk)

    bodies = {r.body for r in captured.log_records()}
    assert "order placed" in bodies
    assert "export retry" not in bodies


def test_structlog_routed_through_stdlib_logging_is_exported_once(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=True)
    structlog.configure(
        processors=[structlog.stdlib.add_log_level, structlog.processors.JSONRenderer()],
        logger_factory=structlog.stdlib.LoggerFactory(),
        wrapper_class=structlog.stdlib.BoundLogger,
    )
    logging.getLogger("app.orders").setLevel(logging.INFO)

    structlog.get_logger("app.orders").info("order placed", order_id=42)
    _flush(sdk)

    assert len([r for r in captured.log_records() if "order placed" in str(r.body)]) == 1


def test_structlog_left_uninstrumented_when_its_processor_cannot_be_guarded(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.instrumentation.structlog import StructlogInstrumentor, StructlogProcessor

    monkeypatch.setattr(_auto, "_guard_structlog_processor", lambda _cls: False)
    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)

    assert not StructlogInstrumentor().is_instrumented_by_opentelemetry
    processors = structlog.get_config()["processors"]
    assert not [p for p in processors if isinstance(p, StructlogProcessor)]
    assert _warnings_or_worse(caplog) == []


def test_app_structlog_call_survives_a_failing_structlog_export(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk, auto_instrument=True)
    assert sdk._logger_provider is not None

    def broken_get_logger(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("logger provider broken")

    monkeypatch.setattr(sdk._logger_provider, "get_logger", broken_get_logger)
    caplog.set_level(logging.DEBUG)

    structlog.get_logger("app.orders").info("order placed")

    assert not [
        r for r in caplog.records
        if r.name.startswith("struct_sdk") and r.levelno >= logging.WARNING
    ]


def test_meter_provider_leaves_exit_to_the_bounded_sdk_shutdown(sdk: StructSDK) -> None:
    _init(sdk, auto_instrument=True)

    assert sdk._meter_provider is not None
    assert sdk._meter_provider._atexit_handler is None


def test_shutdown_detaches_log_bridge(sdk: StructSDK) -> None:
    root_handlers = list(logging.getLogger().handlers)
    _init(sdk, auto_instrument=True)
    assert len(logging.getLogger().handlers) == len(root_handlers) + 1

    sdk._shutdown()

    assert logging.getLogger().handlers == root_handlers
    assert logging.basicConfig is _ORIGINAL_LOGGING_CONFIG[0]


# init() imports the installed GenAI libraries; on Python 3.14 langchain-core
# (installed for the LangGraph suite) warns about its pydantic v1 shim on
# import. These tests check the app's own stderr, not third-party import noise.
_QUIET_THIRD_PARTY_IMPORTS = {
    "PYTHONWARNINGS": "ignore:Core Pydantic V1 functionality:UserWarning",
}


def test_logging_basic_config_after_init_still_configures_the_app(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = logging.getLogger()
    monkeypatch.setattr(root, "handlers", [])
    monkeypatch.setattr(root, "level", logging.WARNING)
    _init(sdk, auto_instrument=True)
    assert sdk._full_app is not None
    bridge = sdk._full_app.log_handler
    console = io.StringIO()

    logging.basicConfig(stream=console, level=logging.INFO, format="%(message)s")
    logging.getLogger("tests.app").info("app configured")

    assert "app configured" in console.getvalue()
    assert root.level == logging.INFO
    assert bridge in root.handlers

    logging.basicConfig(force=True, stream=console)
    assert bridge in root.handlers


@pytest.mark.parametrize(
    "app",
    [
        # Named loggers only: Python prints through logging.lastResort.
        "logging.getLogger('app.db').error('pool exhausted')\n"
        "logging.getLogger('app.db').info('not shown')\n",
        # Module-level configuration happens even when the first record is
        # filtered out. A later named logger still uses that console handler.
        "logging.info('hidden')\n"
        "logging.getLogger().setLevel(logging.INFO)\n"
        "logging.getLogger('app.db').info('reconnected')\n",
        "logging.log(logging.DEBUG, 'hidden')\n"
        "logging.getLogger().setLevel(logging.INFO)\n"
        "logging.getLogger('app.db').info('reconnected')\n",
        # Calling the root Logger directly does not implicitly configure it.
        "logging.getLogger().warning('root without basicConfig')\n"
        "logging.getLogger('app.db').warning('named without basicConfig')\n",
        # Module-level calls: Python runs basicConfig() on the first one.
        "logging.warning('database unavailable')\n"
        "logging.getLogger().setLevel(logging.INFO)\n"
        "logging.info('reconnected')\n"
        "logging.getLogger('app.db').error('pool exhausted')\n",
        # The app configures logging itself.
        "logging.basicConfig(format='%(levelname)s %(message)s')\n"
        "logging.warning('database unavailable')\n",
    ],
)
def test_apps_without_logging_setup_print_what_python_prints_without_struct(app: str) -> None:
    import subprocess

    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    env.update(_QUIET_THIRD_PARTY_IMPORTS)
    init = (
        "from struct_sdk import struct\n"
        "struct.init(ingest_key='pk-test', endpoint='http://127.0.0.1:9', shutdown_timeout_seconds=0.5)\n"
    )

    def stderr(script: str) -> list[str]:
        return subprocess.run(
            [sys.executable, "-c", "import logging\n" + script], env=env, capture_output=True, text=True, timeout=60
        ).stderr.splitlines()

    without_struct = stderr(app)
    assert without_struct
    assert stderr(init + app) == without_struct


def test_concurrent_first_module_logs_configure_one_console_handler() -> None:
    import subprocess
    import textwrap

    script = textwrap.dedent("""
        import json
        import logging
        import threading
        from struct_sdk import struct

        struct.init(ingest_key='pk-test', endpoint='http://127.0.0.1:9', shutdown_timeout_seconds=0.5)
        constructors = threading.Barrier(2)
        callers = threading.Barrier(2)
        original = logging.StreamHandler

        class CoordinatedHandler(original):
            def __init__(self, *args, **kwargs):
                # Force two unprotected installations past their empty-handler
                # checks. Native basicConfig owns logging's RLock, so its one
                # serialized constructor must not wait for a second constructor.
                if not logging._lock._is_owned():
                    constructors.wait(timeout=10)
                super().__init__(*args, **kwargs)

        logging.StreamHandler = CoordinatedHandler
        def first(message):
            callers.wait(timeout=10)
            logging.warning(message)

        threads = [threading.Thread(target=first, args=(message,)) for message in ('first-a', 'first-b')]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=15)
        assert all(not thread.is_alive() for thread in threads)
        logging.warning('after')
        print(json.dumps({'console_handlers': sum(isinstance(h, CoordinatedHandler) for h in logging.getLogger().handlers)}))
        logging.StreamHandler = original
        struct._shutdown()
    """)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    receiver = _OtlpReceiver()
    try:
        script = script.replace("http://127.0.0.1:9", receiver.endpoint)
        result = subprocess.run([sys.executable, "-c", script], env=env, capture_output=True, text=True, timeout=60)
    finally:
        receiver.server.shutdown()
        receiver.server.server_close()
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {"console_handlers": 1}
    assert sorted(result.stderr.splitlines()) == [
        "WARNING:root:after", "WARNING:root:first-a", "WARNING:root:first-b",
    ]
    assert sorted(record.body.string_value for record in receiver.logs
                  if not str(record.event_name or "").startswith("struct.observations.health")) == [
        "after", "first-a", "first-b",
    ]


# The GenAI libraries installed in this suite's environment. A fresh process
# imports none of them until its script does.
_GENAI_MODULES = ("agents", "anthropic", "autogen_ext", "google.genai", "langchain_core", "mcp", "openai", "pydantic_ai")


def _run_against_receiver(
    script: str, *, extra_env: Optional[dict[str, str]] = None
) -> tuple[subprocess.CompletedProcess[str], _OtlpReceiver]:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    if extra_env:
        env.update(extra_env)
    receiver = _OtlpReceiver()
    try:
        script = textwrap.dedent(script).replace("ENDPOINT", receiver.endpoint)
        result = subprocess.run([sys.executable, "-c", script], env=env, capture_output=True, text=True, timeout=60)
    finally:
        receiver.server.shutdown()
        receiver.server.server_close()
    assert result.returncode == 0, result.stderr
    return result, receiver


def test_init_imports_no_genai_library_and_patches_each_when_the_app_imports_it() -> None:
    result, receiver = _run_against_receiver(f"""
        import json, sys
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=2)
        imported_by_init = [m for m in {_GENAI_MODULES!r} if m in sys.modules]
        patched_at_init = sorted(_patched_integrations)
        print('<init returned>', file=sys.stderr, flush=True)

        import httpx
        from openai import OpenAI

        def answer(request):
            return httpx.Response(200, json={{
                'id': 'chatcmpl-1', 'object': 'chat.completion', 'created': 1, 'model': 'gpt-4.1-mini',
                'choices': [{{'index': 0, 'finish_reason': 'stop', 'message': {{'role': 'assistant', 'content': 'hi'}}}}],
                'usage': {{'prompt_tokens': 3, 'completion_tokens': 1, 'total_tokens': 4}},
            }})

        client = OpenAI(api_key='sk-test-not-real', max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(answer)))
        client.chat.completions.create(model='gpt-4.1-mini', messages=[{{'role': 'user', 'content': 'hello'}}])
        from anthropic.resources import Messages
        from langchain_core.callbacks.manager import CallbackManager
        print(json.dumps({{
            'imported_by_init': imported_by_init,
            'patched_at_init': patched_at_init,
            'patched': sorted(_patched_integrations),
            'anthropic_wrapped': getattr(Messages.create, '__struct_wrapped__', False),
        }}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {
        "imported_by_init": [],
        "patched_at_init": [],
        "patched": ["anthropic", "langchain_core", "openai"],
        "anthropic_wrapped": True,
    }
    assert result.stderr.split("<init returned>")[0] == ""
    assert [(s.name, s.kind) for s in receiver.spans if s.name.startswith("chat")] == [("chat gpt-4.1-mini", 3)]


def test_a_library_the_app_imported_before_init_is_patched_at_once() -> None:
    result, _ = _run_against_receiver(f"""
        import json, sys
        import openai
        from openai.resources.chat.completions import Completions
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        before = [m for m in {_GENAI_MODULES!r} if m in sys.modules]
        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        print(json.dumps({{
            'imported_by_init': [m for m in {_GENAI_MODULES!r} if m in sys.modules and m not in before],
            'patched': sorted(_patched_integrations),
            'openai_wrapped': getattr(Completions.create, '__struct_wrapped__', False),
        }}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"imported_by_init": [], "patched": ["openai"], "openai_wrapped": True}
    assert result.stderr == ""


def test_a_patch_that_fails_on_the_apps_import_leaves_the_import_and_the_library_working() -> None:
    result, _ = _run_against_receiver("""
        import json
        import struct_sdk.openai
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        def broken(sdk):
            raise KeyboardInterrupt('instrumentation bug')

        struct_sdk.openai.patch = broken
        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        from openai import OpenAI
        from openai.resources.chat.completions import Completions
        print(json.dumps({
            'client': type(OpenAI(api_key='sk-test-not-real')).__name__,
            'patched': sorted(_patched_integrations),
            'openai_wrapped': getattr(Completions.create, '__struct_wrapped__', False),
        }))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"client": "OpenAI", "patched": [], "openai_wrapped": False}
    assert result.stderr == ""


def test_a_library_turned_off_or_imported_after_shutdown_is_never_patched() -> None:
    result, _ = _run_against_receiver("""
        import json
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        struct.init(
            ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5,
            instrumentation_options={'openai': {'enabled': False}},
        )
        from openai.resources.chat.completions import Completions
        struct.shutdown()
        from anthropic.resources import Messages
        print(json.dumps({
            'patched': sorted(_patched_integrations),
            'openai_wrapped': getattr(Completions.create, '__struct_wrapped__', False),
            'anthropic_wrapped': getattr(Messages.create, '__struct_wrapped__', False),
        }))
    """)
    assert json.loads(result.stdout) == {"patched": [], "openai_wrapped": False, "anthropic_wrapped": False}
    assert result.stderr == ""


@pytest.mark.parametrize("auto_instrument", [True, False])
def test_genai_group_opt_out_disables_all_genai_integrations(auto_instrument: bool) -> None:
    result, _ = _run_against_receiver(f"""
        import json
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations, _pending_integrations

        struct.init(
            ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5,
            auto_instrument={auto_instrument!r},
            observations=False,
            instrumentation_options={{'genai': {{'enabled': False}}}},
        )
        pending_at_init = sorted(_pending_integrations)
        from openai.resources.chat.completions import Completions
        from anthropic.resources import Messages
        from pydantic_ai import Agent
        with struct.agent(name='manual-still-works'):
            pass
        print(json.dumps({{
            'pending_at_init': pending_at_init,
            'patched': sorted(_patched_integrations),
            'openai_wrapped': getattr(Completions.create, '__struct_wrapped__', False),
            'anthropic_wrapped': getattr(Messages.create, '__struct_wrapped__', False),
            'pydantic_default': Agent._instrument_default,
        }}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {
        "pending_at_init": [],
        "patched": [],
        "openai_wrapped": False,
        "anthropic_wrapped": False,
        "pydantic_default": False,
    }
    assert result.stderr == ""


def test_genai_group_opt_out_allows_selective_reenable() -> None:
    result, _ = _run_against_receiver("""
        import json
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        struct.init(
            ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5,
            auto_instrument=False,
            observations=False,
            instrumentation_options={
                'genai': {'enabled': False},
                'openai': {'enabled': True},
            },
        )
        from openai.resources.chat.completions import Completions
        from anthropic.resources import Messages
        print(json.dumps({
            'patched': sorted(_patched_integrations),
            'openai_wrapped': getattr(Completions.create, '__struct_wrapped__', False),
            'anthropic_wrapped': getattr(Messages.create, '__struct_wrapped__', False),
        }))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {
        "patched": ["openai"],
        "openai_wrapped": True,
        "anthropic_wrapped": False,
    }
    assert result.stderr == ""


@pytest.mark.parametrize(
    ("env_disabled", "options", "expected_patched"),
    [
        ("genai", {}, []),
        ("openai, anthropic", {}, ["pydantic_ai"]),
        ("*", {}, []),
        ("genai", {"openai": {"enabled": True}}, ["openai"]),
        ("*", {"openai": {"enabled": True}}, ["openai"]),
        ("openai", {"openai": {"enabled": True}}, ["anthropic", "openai", "pydantic_ai"]),
        ("openai", {"genai": {"enabled": True}}, ["anthropic", "pydantic_ai"]),
    ],
)
def test_otel_disabled_instrumentations_controls_genai_integrations(
    env_disabled: str, options: dict[str, dict[str, Any]], expected_patched: list[str]
) -> None:
    result, _ = _run_against_receiver(
        f"""
        import json
        from struct_sdk import struct
        from struct_sdk.core import _patched_integrations

        struct.init(
            ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5,
            auto_instrument=False,
            observations=False,
            instrumentation_options={options!r},
        )
        from openai.resources.chat.completions import Completions
        from anthropic.resources import Messages
        from pydantic_ai import Agent
        print(json.dumps({{'patched': sorted(_patched_integrations)}}))
        struct.shutdown()
        """,
        extra_env={"OTEL_PYTHON_DISABLED_INSTRUMENTATIONS": env_disabled},
    )
    assert json.loads(result.stdout) == {"patched": expected_patched}
    assert result.stderr == ""


@pytest.mark.parametrize(
    ("first_import", "patched"),
    [
        ("from google import genai", ["google_genai"]),
        ("from autogen_ext.models.openai import OpenAIChatCompletionClient", ["autogen_ext", "openai"]),
        ("from agents import Agent", ["mcp", "openai", "openai_agents"]),
        ("from pydantic_ai import Agent", ["pydantic_ai"]),
        ("from mcp import ClientSession", ["mcp"]),
    ],
)
def test_each_library_is_patched_once_when_the_app_first_imports_it(first_import: str, patched: list[str]) -> None:
    result, _ = _run_against_receiver(f"""
        import importlib, json, sys
        from struct_sdk import struct
        from struct_sdk.core import StructSDK, _patched_integrations

        calls = []
        original = StructSDK._patch_integration
        def counting(self, lib_name, module_path):
            if lib_name not in _patched_integrations:
                calls.append(lib_name)
            original(self, lib_name, module_path)
        StructSDK._patch_integration = counting

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        imported_by_init = [m for m in {_GENAI_MODULES!r} if m in sys.modules]
        calls.clear()
        {first_import}
        for name in list(sys.modules):
            if name.split('.')[0] in ('google', 'autogen_ext', 'agents', 'pydantic_ai', 'mcp', 'openai'):
                importlib.import_module(name)
        print(json.dumps({{'imported_by_init': imported_by_init, 'calls': sorted(calls), 'patched': sorted(_patched_integrations)}}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"imported_by_init": [], "calls": patched, "patched": patched}
    assert result.stderr == ""


def test_an_autogen_call_after_init_records_one_model_span_under_the_agent() -> None:
    result, receiver = _run_against_receiver(f"""
        import asyncio, json, sys
        from struct_sdk import struct

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=2)
        imported_by_init = [m for m in {_GENAI_MODULES!r} if m in sys.modules]

        import httpx, openai
        from autogen_core.models import UserMessage
        from autogen_ext.models.openai import OpenAIChatCompletionClient

        async def answer(request):
            return httpx.Response(200, json={{
                'id': 'chatcmpl-1', 'object': 'chat.completion', 'created': 1, 'model': 'gpt-4.1-mini-2025-04-14',
                'choices': [{{'index': 0, 'finish_reason': 'stop', 'message': {{'role': 'assistant', 'content': 'Rainy.'}}}}],
                'usage': {{'prompt_tokens': 3, 'completion_tokens': 1, 'total_tokens': 4}},
            }})

        client = OpenAIChatCompletionClient(model='gpt-4.1-mini', api_key='test-not-real')
        client._client = openai.AsyncOpenAI(
            api_key='test-not-real', max_retries=0, http_client=httpx.AsyncClient(transport=httpx.MockTransport(answer)),
        )

        async def main():
            async with struct.agent(name='support', session_id='sess-ag'):
                return (await client.create([UserMessage(content='Weather?', source='user')])).content

        print(json.dumps({{'imported_by_init': imported_by_init, 'reply': asyncio.run(main())}}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"imported_by_init": [], "reply": "Rainy."}
    assert result.stderr == ""
    agents = [s for s in receiver.spans if s.name == "invoke_agent support"]
    chats = [s for s in receiver.spans if s.name.startswith("chat")]
    assert len(agents) == 1 and len(chats) == 1
    assert chats[0].parent_span_id == agents[0].span_id
    assert {a.key: a.value.string_value for a in chats[0].attributes}["gen_ai.conversation.id"] == "sess-ag"


@pytest.mark.parametrize("imported_before_init", [True, False])
def test_importing_autogen_ext_alone_loads_no_openai_client(imported_before_init: bool) -> None:
    result, _ = _run_against_receiver(f"""
        import json, sys
        if {imported_before_init!r}:
            import autogen_ext
        from struct_sdk import struct
        import struct_sdk.autogen as integration

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        import autogen_ext
        loaded = [m for m in ('openai', 'tiktoken', 'autogen_ext.models.openai') if m in sys.modules]
        session_processor = integration._processor is not None
        from autogen_ext.models.openai import BaseOpenAIChatCompletionClient
        print(json.dumps({{
            'loaded': loaded,
            'session_processor': session_processor,
            'wrapped': getattr(BaseOpenAIChatCompletionClient.create, '__struct_wrapped__', False),
        }}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"loaded": [], "session_processor": True, "wrapped": True}
    assert result.stderr == ""


@pytest.mark.parametrize("fault", ["shutdown", "unpatch", "register_raises", "wrap_raises", "wrap_raises_base"])
def test_a_cancelled_or_failing_autogen_client_wrap_leaves_the_client_working(fault: str) -> None:
    result, _ = _run_against_receiver(f"""
        import asyncio, json, sys
        import wrapt
        from struct_sdk import struct
        import struct_sdk.autogen as integration

        fault = {fault!r}
        register = wrapt.register_post_import_hook
        if fault == 'register_raises':
            def failing_register(hook, name):
                if name == 'autogen_ext.models.openai':
                    raise RuntimeError('registry bug')
                return register(hook, name)
            wrapt.register_post_import_hook = failing_register
        if fault.startswith('wrap_raises'):
            def broken(sdk):
                raise (KeyboardInterrupt if fault == 'wrap_raises_base' else RuntimeError)('wrap bug')
            integration._wrap_openai_client = broken

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        import autogen_ext
        wrapt.register_post_import_hook = register
        if fault == 'shutdown':
            struct.shutdown()
        if fault == 'unpatch':
            integration.unpatch()

        import httpx, openai
        from autogen_core.models import UserMessage
        from autogen_ext.models.openai import BaseOpenAIChatCompletionClient, OpenAIChatCompletionClient

        async def answer(request):
            return httpx.Response(200, json={{
                'id': 'chatcmpl-1', 'object': 'chat.completion', 'created': 1, 'model': 'gpt-4.1-mini-2025-04-14',
                'choices': [{{'index': 0, 'finish_reason': 'stop', 'message': {{'role': 'assistant', 'content': 'Rainy.'}}}}],
                'usage': {{'prompt_tokens': 3, 'completion_tokens': 1, 'total_tokens': 4}},
            }})

        client = OpenAIChatCompletionClient(model='gpt-4.1-mini', api_key='test-not-real')
        client._client = openai.AsyncOpenAI(
            api_key='test-not-real', max_retries=0, http_client=httpx.AsyncClient(transport=httpx.MockTransport(answer)),
        )
        reply = asyncio.run(client.create([UserMessage(content='Weather?', source='user')])).content
        print(json.dumps({{
            'wrapped': getattr(BaseOpenAIChatCompletionClient.create, '__struct_wrapped__', False),
            'pending': integration._pending_sdk is not None,
            'hook_registered': integration._import_hook_registered,
            'reply': reply,
        }}))
        if fault != 'shutdown':
            struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"wrapped": False, "pending": False, "hook_registered": False, "reply": "Rainy."}
    assert result.stderr == ""


def test_a_failing_library_lookup_or_hook_registration_skips_only_that_library() -> None:
    result, receiver = _run_against_receiver("""
        import importlib.abc, json, sys
        import wrapt
        from struct_sdk import struct
        from struct_sdk.core import _import_hooks, _patched_integrations

        class BrokenFinder(importlib.abc.MetaPathFinder):
            def find_spec(self, name, path=None, target=None):
                if name == 'anthropic':
                    raise RuntimeError('host finder bug')
                return None

        finder = BrokenFinder()
        sys.meta_path.insert(0, finder)
        register = wrapt.register_post_import_hook
        def failing_register(hook, name):
            if name == 'langchain_core':
                raise RuntimeError('registry bug')
            return register(hook, name)
        wrapt.register_post_import_hook = failing_register

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=2)
        sys.meta_path.remove(finder)
        wrapt.register_post_import_hook = register
        hooks = sorted(_import_hooks)

        import httpx
        from openai import OpenAI

        def answer(request):
            return httpx.Response(200, json={
                'id': 'chatcmpl-1', 'object': 'chat.completion', 'created': 1, 'model': 'gpt-4.1-mini',
                'choices': [{'index': 0, 'finish_reason': 'stop', 'message': {'role': 'assistant', 'content': 'hi'}}],
                'usage': {'prompt_tokens': 3, 'completion_tokens': 1, 'total_tokens': 4},
            })

        client = OpenAI(api_key='sk-test-not-real', max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(answer)))
        client.chat.completions.create(model='gpt-4.1-mini', messages=[{'role': 'user', 'content': 'hello'}])
        print(json.dumps({
            'initialized': struct._initialized,
            'anthropic_hooked': 'anthropic' in hooks,
            'langchain_hooked': 'langchain_core' in hooks,
            'openai_hooked': 'openai' in hooks,
            'patched': sorted(_patched_integrations),
        }))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {
        "initialized": True, "anthropic_hooked": False, "langchain_hooked": False,
        "openai_hooked": True, "patched": ["openai"],
    }
    assert result.stderr == ""
    assert [s.name for s in receiver.spans if s.name.startswith("chat")] == ["chat gpt-4.1-mini"]


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_a_child_forked_while_another_thread_holds_the_pending_lock_imports_and_patches() -> None:
    result, _ = _run_against_receiver("""
        import json, os, threading, time, warnings
        warnings.simplefilter('ignore', DeprecationWarning)
        from struct_sdk import struct, core

        struct.init(ingest_key='pk-test', endpoint='ENDPOINT', shutdown_timeout_seconds=0.5)
        held, release = threading.Event(), threading.Event()
        def hold():
            with core._pending_lock:
                held.set()
                release.wait(30)
        threading.Thread(target=hold, daemon=True).start()
        held.wait(10)
        pid = os.fork()
        if pid == 0:
            from openai.resources.chat.completions import Completions
            os._exit(0 if getattr(Completions.create, '__struct_wrapped__', False) else 3)
        deadline = time.monotonic() + 20
        status = None
        while status is None and time.monotonic() < deadline:
            done, code = os.waitpid(pid, os.WNOHANG)
            status = os.waitstatus_to_exitcode(code) if done else None
            time.sleep(0.05)
        if status is None:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        release.set()
        from anthropic.resources import Messages
        print(json.dumps({'child': status, 'parent_anthropic_wrapped': getattr(Messages.create, '__struct_wrapped__', False)}))
        struct.shutdown()
    """)
    assert json.loads(result.stdout) == {"child": 0, "parent_anthropic_wrapped": True}


_CALLER_PROBE = """
import json, logging, sys
records = []
class Capture(logging.Handler):
    def emit(self, record):
        records.append([record.getMessage(), record.funcName, record.lineno])
if sys.argv[1] == "struct":
    from struct_sdk import struct
    struct.init(ingest_key="pk-test", endpoint="http://127.0.0.1:9", shutdown_timeout_seconds=0.2)
logging.getLogger().addHandler(Capture())
method, stacklevel = sys.argv[2], int(sys.argv[3])
def app_function():
    if method == "log":
        logging.log(logging.WARNING, "origin", stacklevel=stacklevel)
    elif method == "exception":
        try:
            raise ValueError("x")
        except ValueError:
            logging.exception("origin", stacklevel=stacklevel)
    else:
        getattr(logging, method)("origin", stacklevel=stacklevel)
def outer():
    app_function()
def outermost():
    outer()
outermost()
print(json.dumps(records))
"""


@pytest.mark.parametrize("stacklevel", [1, 2, 3])
@pytest.mark.parametrize("method", ["warning", "error", "exception", "critical", "log"])
def test_module_logging_attributes_the_caller_as_python_does(method: str, stacklevel: int) -> None:
    """Full-app mode wraps the module-level logging functions. A record must name the
    same function and line as it does without Struct on this interpreter: Python 3.10
    counts stacklevel through every frame and skips logging's own frames only after,
    3.11+ skips them as it counts."""
    import subprocess

    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}

    def records(mode: str) -> list:
        result = subprocess.run(
            [sys.executable, "-c", _CALLER_PROBE, mode, method, str(stacklevel)],
            capture_output=True, text=True, env=env, timeout=60, check=False,
        )
        assert result.returncode == 0, result.stderr
        return [r for r in json.loads(result.stdout.splitlines()[-1]) if r[0] == "origin"]

    plain = records("plain")
    assert len(plain) == 1
    assert records("struct") == plain


def test_process_exit_with_a_dead_collector_stays_within_the_shutdown_budget() -> None:
    import subprocess
    import time

    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    env.update(_QUIET_THIRD_PARTY_IMPORTS)
    app = (
        "import logging, time\n"
        "from struct_sdk import struct\n"
        "struct.init(ingest_key='pk-test', endpoint='http://127.0.0.1:9', shutdown_timeout_seconds=0.5)\n"
        "with struct.agent(name='checkout'):\n"
        "    logging.warning('database unavailable')\n"
        "time.sleep(1.5)\n"  # the batch workers are now retrying the dead endpoint
        "print('exiting', flush=True)\n"
    )
    started = time.monotonic()
    proc = subprocess.Popen(
        [sys.executable, "-c", app], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
    )
    assert proc.stdout is not None
    assert proc.stdout.readline().strip() == "exiting"
    exiting_at = time.monotonic()
    proc.wait(timeout=60)

    assert time.monotonic() - exiting_at < 2.5, f"exit took {time.monotonic() - exiting_at:.1f}s"
    assert exiting_at - started < 30


def test_process_exit_in_attach_mode_stays_within_the_shutdown_budget() -> None:
    import subprocess
    import time
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    released = threading.Event()

    class StalledReceiver(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            released.wait(60)
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *args: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), StalledReceiver)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    app = (
        "from opentelemetry import trace\n"
        "from opentelemetry.sdk.trace import TracerProvider\n"
        "from struct_sdk import struct\n"
        "trace.set_tracer_provider(TracerProvider())\n"
        f"struct.init(ingest_key='pk-test', endpoint='http://127.0.0.1:{server.server_address[1]}',"
        " shutdown_timeout_seconds=0.2)\n"
        "trace.get_tracer('host.app').start_span('checkout').end()\n"
        "print('exiting', flush=True)\n"
    )
    try:
        proc = subprocess.Popen(
            [sys.executable, "-c", app], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
        )
        assert proc.stdout is not None
        assert proc.stdout.readline().strip() == "exiting"
        exiting_at = time.monotonic()
        proc.wait(timeout=60)
        took = time.monotonic() - exiting_at
    finally:
        released.set()
        server.shutdown()

    assert took < 5, f"exit took {took:.1f}s"


def test_logging_config_never_flushes_structs_pipeline(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    import time

    _init(sdk)
    assert sdk._logger_provider is not None
    flushes: list[bool] = []
    monkeypatch.setattr(sdk._logger_provider, "force_flush", lambda *a, **k: flushes.append(True) or True)

    logging.config.dictConfig({"version": 1, "disable_existing_loggers": False})
    time.sleep(0.2)

    assert flushes == []


def test_a_full_struct_log_queue_stays_out_of_host_logs(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    release = threading.Event()

    def blocked_export(self: Any, batch: Sequence[Any], *a: Any, **k: Any) -> LogRecordExportResult:
        release.wait(10)
        return LogRecordExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPLogExporter, "export", blocked_export)
    _init(sdk)
    caplog.set_level(logging.WARNING)
    app = logging.getLogger("tests.app")
    try:
        for i in range(10_300):
            app.warning("order %d", i)
    finally:
        release.set()

    assert [r.getMessage() for r in caplog.records if r.name.startswith("opentelemetry")] == []


def test_shutdown_after_the_host_shut_down_the_meter_provider_is_silent(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk)
    caplog.set_level(logging.DEBUG)

    metrics.get_meter_provider().shutdown()  # type: ignore[attr-defined]
    sdk._shutdown()
    sdk._shutdown()

    assert _warnings_or_worse(caplog) == []


def test_struct_export_failures_stay_out_of_host_logs(
    sdk: StructSDK,
    real_otlp_export: None,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    monkeypatch.setattr(core, "_EXPORT_TIMEOUT_SECONDS", 1.0)
    caplog.set_level(logging.DEBUG)
    sdk.init(
        ingest_key="pk-test",
        service_name="checkout-api",
        endpoint="http://127.0.0.1:9",
        auto_instrument=True,
    )

    with trace.get_tracer("host.app").start_as_current_span("charge"):
        pass
    metrics.get_meter("host.app").create_counter("orders").add(1)
    _flush(sdk)

    assert _warnings_or_worse(caplog) == []
    assert any(
        r.name == "struct_sdk" and r.getMessage().startswith("OTLP exporter:")
        for r in caplog.records
    )


@pytest.mark.parametrize(
    "key",
    ["pk-test", "sk-v1.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.hha7aRkVrxhpz4hF0Vl4x4GlEeixWrGj9eDfZrlEKB8"],
    ids=["legacy", "signed-api"],
)
def test_struct_exports_never_carry_the_hosts_otlp_headers(
    sdk: StructSDK, real_otlp_export: None, monkeypatch: pytest.MonkeyPatch, key: str
) -> None:
    receiver = _OtlpReceiver()
    monkeypatch.setenv(
        "OTEL_EXPORTER_OTLP_HEADERS",
        "x-honeycomb-team=host-secret,Content-Encoding=gzip,Content-Type=text/plain,User-Agent=host-agent",
    )
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "authorization=Bearer host-token")
    try:
        sdk.init(ingest_key=key, service_name="checkout-api", endpoint=receiver.endpoint)
        with trace.get_tracer("host.app").start_as_current_span("charge"):
            logging.getLogger("tests.app").warning("card declined")
        metrics.get_meter("host.app").create_counter("orders").add(1)
        _flush(sdk)
    finally:
        receiver.server.shutdown()

    assert {path for path, _, _ in receiver.requests} >= {"/v1/traces", "/v1/logs", "/v1/metrics"}
    for path, headers, status in receiver.requests:
        assert status == 200, (path, headers)
        assert headers["x-struct-ingest-key"] == key
        assert headers["user-agent"].startswith("OTel-OTLP-Exporter-Python/")
        assert not {"x-honeycomb-team", "authorization"} & set(headers)
        # ddtrace leaves a request with this header untraced.
        assert headers["dd-otlp-export"] == "true"
    assert "charge" in [s.name for s in receiver.spans]
    assert "card declined" in [lr.body.string_value for lr in receiver.logs]
    assert "orders" in receiver.metric_names


@pytest.mark.parametrize("host_compression", ["none", "deflate", "gzip"])
def test_struct_sends_logs_gzipped_and_other_signals_plain_whatever_the_hosts_otlp_compression(
    sdk: StructSDK, real_otlp_export: None, monkeypatch: pytest.MonkeyPatch, host_compression: str
) -> None:
    receiver = _OtlpReceiver()
    for name in ("", "TRACES_", "LOGS_", "METRICS_"):
        monkeypatch.setenv(f"OTEL_EXPORTER_OTLP_{name}COMPRESSION", host_compression)
    try:
        sdk.init(ingest_key="pk-test", service_name="checkout-api", endpoint=receiver.endpoint)
        with trace.get_tracer("host.app").start_as_current_span("charge"):
            logging.getLogger("tests.app").warning("card declined", extra={"order_id": "ord-1"})
        metrics.get_meter("host.app").create_counter("orders").add(1)
        _flush(sdk)
    finally:
        receiver.server.shutdown()

    encodings = {(path, headers.get("content-encoding")) for path, headers, _ in receiver.requests}
    assert encodings == {("/v1/traces", None), ("/v1/logs", "gzip"), ("/v1/metrics", None)}
    assert all(status == 200 for _, _, status in receiver.requests)
    assert "card declined" in [lr.body.string_value for lr in receiver.logs]


@pytest.mark.parametrize("compression", ["gzip", "deflate", "none"])
def test_log_export_uses_its_configured_compression(
    real_otlp_export: None, monkeypatch: pytest.MonkeyPatch, compression: str
) -> None:
    import gzip
    import zlib
    from opentelemetry.exporter.otlp.proto.http import Compression
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
    from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor

    sent = []
    def receive(self: Any, request: requests.PreparedRequest, **kwargs: Any) -> requests.Response:
        sent.append(request)
        response = requests.Response()
        response.status_code = 200
        response._content = b""
        return response

    # Struct's sessions skip Session.send; every request still reaches the adapter.
    monkeypatch.setattr(requests.adapters.HTTPAdapter, "send", receive)
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip" if compression == "none" else "none")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_HEADERS", "Content-Encoding=identity,x-host=example")
    chosen = {"gzip": Compression.Gzip, "deflate": Compression.Deflate, "none": Compression.NoCompression}
    exporter = core._StructLogExporter(
        endpoint="http://127.0.0.1:4318/v1/logs", headers={"x-struct-ingest-key": "rk-synthetic"},
        timeout=5, compression=chosen[compression],
    )
    provider = LoggerProvider(shutdown_on_exit=False)
    try:
        provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
        provider.get_logger("app.orders").emit(event_name="ordinary", body="hello")
    finally:
        provider.shutdown()
    (request,) = sent
    assert "x-host" not in request.headers
    assert request.headers.get("Content-Encoding") == (None if compression == "none" else compression)
    raw = request.body
    if compression == "gzip":
        raw = gzip.decompress(raw)
    elif compression == "deflate":
        raw = zlib.decompress(raw)
    (resource,) = ExportLogsServiceRequest.FromString(raw).resource_logs
    (scope,) = resource.scope_logs
    assert [row.event_name for row in scope.log_records] == ["ordinary"]


class _OtlpReceiver:
    """Local OTLP/HTTP endpoint that decodes what Struct's exporters send and,
    like struct-ingest, answers 415 without a protobuf Content-Type. It reads
    gzip bodies and refuses any other Content-Encoding."""

    def __init__(self) -> None:
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
        from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
        from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

        self.spans: list[Any] = []
        self.logs: list[Any] = []
        self.metric_names: list[str] = []
        self.span_resources: list[dict[str, str]] = []
        self.requests: list[tuple[str, dict[str, str], int]] = []
        receiver = self

        class Handler(BaseHTTPRequestHandler):
            def _answer(self, status: int, headers: dict[str, str]) -> None:
                receiver.requests.append((self.path, headers, status))
                self.send_response(status)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                headers = {k.lower(): v for k, v in self.headers.items()}
                if "application/x-protobuf" not in headers.get("content-type", ""):
                    return self._answer(415, headers)
                if "content-encoding" in headers:
                    import gzip

                    if headers["content-encoding"] != "gzip":
                        return self._answer(400, headers)
                    try:
                        body = gzip.decompress(body)
                    except (OSError, EOFError):
                        return self._answer(400, headers)
                if self.path.endswith("/v1/metrics"):
                    metrics_request: Any = ExportMetricsServiceRequest()
                    metrics_request.ParseFromString(body)
                    receiver.metric_names += [
                        m.name for r in metrics_request.resource_metrics for sm in r.scope_metrics for m in sm.metrics
                    ]
                if self.path.endswith("/v1/traces"):
                    request: Any = ExportTraceServiceRequest()
                    request.ParseFromString(body)
                    receiver.spans += [s for r in request.resource_spans for ss in r.scope_spans for s in ss.spans]
                    receiver.span_resources += [
                        receiver.attributes(r.resource) for r in request.resource_spans
                    ]
                elif self.path.endswith("/v1/logs"):
                    request = ExportLogsServiceRequest()
                    request.ParseFromString(body)
                    receiver.logs += [lr for r in request.resource_logs for sl in r.scope_logs for lr in sl.log_records]
                self._answer(200, headers)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.endpoint = f"http://127.0.0.1:{self.server.server_address[1]}"

    @staticmethod
    def attributes(item: Any) -> dict[str, str]:
        return {a.key: a.value.string_value for a in item.attributes}


def test_redacted_attributes_never_leave_the_process(
    sdk: StructSDK, real_otlp_export: None
) -> None:
    receiver = _OtlpReceiver()
    try:
        sdk.init(
            ingest_key="pk-test",
            service_name="checkout-api",
            endpoint=receiver.endpoint,
            redact_attributes=["http.request.header.authorization", "*.password"],
        )
        with trace.get_tracer("host.app").start_as_current_span(
            "charge",
            attributes={"http.request.header.authorization": "Bearer t0k3n", "http.route": "/pay"},
        ) as span:
            span.add_event("login", {"user.password": "hunter2", "user.id": "u-1"})
            logging.getLogger("tests.app").warning("signup", extra={"account.password": "s3cret"})
        _flush(sdk)
    finally:
        receiver.server.shutdown()

    charge = next(s for s in receiver.spans if s.name == "charge")
    assert receiver.attributes(charge)["http.request.header.authorization"] == "[REDACTED]"
    assert receiver.attributes(charge)["http.route"] == "/pay"
    event = receiver.attributes(charge.events[0])
    assert event == {"user.password": "[REDACTED]", "user.id": "u-1"}
    signup = next(lr for lr in receiver.logs if lr.body.string_value == "signup")
    assert receiver.attributes(signup)["account.password"] == "[REDACTED]"


def test_redaction_never_changes_the_hosts_own_spans(
    sdk: StructSDK, real_otlp_export: None
) -> None:
    host_exporter = _InMemorySpanExporter()
    host_provider = TracerProvider()
    host_provider.add_span_processor(SimpleSpanProcessor(host_exporter))
    trace.set_tracer_provider(host_provider)
    receiver = _OtlpReceiver()
    try:
        sdk.init(
            ingest_key="pk-test", endpoint=receiver.endpoint, redact_attributes=["*.password"]
        )
        host_provider.get_tracer("host.app").start_span(
            "login", attributes={"user.password": "hunter2"}
        ).end()
        _flush(sdk)
        host_provider.force_flush()
    finally:
        receiver.server.shutdown()

    assert host_exporter.spans[0].attributes["user.password"] == "hunter2"
    login = next(s for s in receiver.spans if s.name == "login")
    assert receiver.attributes(login)["user.password"] == "[REDACTED]"


# ---------------------------------------------------------------------------
# Zero-code activation: OTEL_PYTHON_DISTRO=struct opentelemetry-instrument
# ---------------------------------------------------------------------------


def test_opentelemetry_instrument_with_the_struct_distro_runs_full_app_mode() -> None:
    import subprocess

    receiver = _OtlpReceiver()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    env.update(_QUIET_THIRD_PARTY_IMPORTS)
    env.update(
        OTEL_PYTHON_DISTRO="struct",
        OTEL_SERVICE_NAME="zero-code-app",
        STRUCT_INGEST_KEY="pk-test",
        STRUCT_INGEST_URL=receiver.endpoint,
    )
    app = (
        "import logging, sqlite3\n"
        "sqlite3.connect(':memory:').cursor().execute('select 1')\n"
        "logging.getLogger('app').warning('zero-code hello')\n"
    )
    try:
        result = subprocess.run(
            [os.path.join(os.path.dirname(sys.executable), "opentelemetry-instrument"),
             sys.executable, "-c", app],
            env=env, capture_output=True, text=True, timeout=60,
        )
    finally:
        receiver.server.shutdown()

    assert result.returncode == 0, result.stderr
    # The app configured no logging, so Python prints its warning as without Struct.
    assert result.stderr == "zero-code hello\n"
    assert [s.name for s in receiver.spans] == ["select"]
    assert receiver.span_resources[0]["service.name"] == "zero-code-app"
    assert [lr.body.string_value for lr in receiver.logs
            if not str(lr.event_name or "").startswith("struct.observations.health")] == ["zero-code hello"]


def test_struct_distro_is_only_loaded_when_selected(monkeypatch: pytest.MonkeyPatch) -> None:
    from opentelemetry.instrumentation.auto_instrumentation._load import _load_distro

    from struct_sdk._distro import StructDistro

    monkeypatch.delenv("OTEL_PYTHON_DISTRO", raising=False)
    assert not isinstance(_load_distro(), StructDistro)

    monkeypatch.setenv("OTEL_PYTHON_DISTRO", "struct")
    assert isinstance(_load_distro(), StructDistro)


def test_struct_distro_without_an_ingest_key_says_so_and_stays_off(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from struct_sdk import struct
    from struct_sdk._distro import StructDistro

    monkeypatch.delenv("STRUCT_INGEST_KEY", raising=False)
    with caplog.at_level(logging.WARNING, logger="struct_sdk"):
        StructDistro().configure()

    assert not struct._initialized
    assert any("STRUCT_INGEST_KEY" in r.getMessage() for r in caplog.records)


def test_host_otlp_exporter_diagnostics_still_reach_host_logs(
    sdk: StructSDK, real_otlp_export: None, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter

    _init(sdk)
    host_provider = TracerProvider()
    host_provider.add_span_processor(
        SimpleSpanProcessor(OTLPSpanExporter(endpoint="http://127.0.0.1:9/v1/traces", timeout=1))
    )

    host_provider.get_tracer("host.app").start_span("charge").end()

    assert [r for r in _warnings_or_worse(caplog) if r.name.startswith("opentelemetry.exporter")]


# ---------------------------------------------------------------------------
# Coexisting with a host OpenTelemetry setup
# ---------------------------------------------------------------------------


def test_host_sdk_providers_get_struct_exporters_and_no_new_instrumentation(
    sdk: StructSDK, captured: _Captured
) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    host_lp = LoggerProvider()
    _logs.set_logger_provider(host_lp)
    root_handlers = list(logging.getLogger().handlers)

    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is host_tp
    assert _logs.get_logger_provider() is host_lp
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert logging.getLogger().handlers == root_handlers

    host_logger = logging.getLogger("tests.host")
    host_handler = LoggingHandler(logger_provider=host_lp)
    host_logger.addHandler(host_handler)
    try:
        with trace.get_tracer("host.app").start_as_current_span("host-work"):
            host_logger.warning("host log")
    finally:
        host_logger.removeHandler(host_handler)
    host_tp.force_flush()
    host_lp.force_flush()

    assert "host-work" in captured.span_names()
    assert "host log" in {r.body for r in captured.log_records()}


def test_a_failing_struct_processor_on_a_host_provider_never_reaches_customer_code(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    trace.set_tracer_provider(TracerProvider())
    _init(sdk)

    def enqueue_failed(self: Any, *args: Any, **kwargs: Any) -> None:
        raise RuntimeError("enqueue failed")

    monkeypatch.setattr(core._StructBatchSpanProcessor, "on_start", enqueue_failed)
    monkeypatch.setattr(core._StructBatchSpanProcessor, "on_end", enqueue_failed)

    with pytest.raises(ValueError, match="customer failure"):
        with trace.get_tracer("host.app").start_as_current_span("charge"):
            raise ValueError("customer failure")
    assert _warnings_or_worse(caplog) == []


def test_structs_processor_on_a_host_logger_provider_keeps_the_hosts_shutdown_deadline() -> None:
    release = threading.Event()
    started = threading.Event()

    class _StalledExport:
        def shutdown(self) -> None:
            started.set()
            release.wait(10)

    processor = _auto._ExportPathFilteringLogProcessor(_StalledExport(), 5.0)  # type: ignore[arg-type]
    try:
        for timeout_millis in (100, 0):
            started.clear()
            began = time.monotonic()
            processor.shutdown(timeout_millis=timeout_millis)
            assert time.monotonic() - began < timeout_millis / 1000 + 0.5
            assert started.wait(1)
    finally:
        release.set()


def test_host_dict_log_bodies_in_attach_mode_export_with_the_rest_of_the_batch(
    sdk: StructSDK, real_otlp_export: None
) -> None:
    try:
        from opentelemetry.sdk._logs import LoggingHandler as HostLoggingHandler
    except ImportError:
        from opentelemetry.instrumentation.logging.handler import LoggingHandler as HostLoggingHandler

    host_lp = LoggerProvider()
    _logs.set_logger_provider(host_lp)
    receiver = _OtlpReceiver()
    host_logger = logging.getLogger("tests.host")
    try:
        sdk.init(ingest_key="pk-test", endpoint=receiver.endpoint)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", DeprecationWarning)
            host_handler = HostLoggingHandler(logger_provider=host_lp)
        host_logger.addHandler(host_handler)
        host_logger.warning({"order": 42, "at": datetime.datetime(2026, 10, 20, 9, 30), "coupon": None})
        host_logger.warning("after")
        host_lp.force_flush()
    finally:
        host_logger.handlers.clear()
        receiver.server.shutdown()

    assert "after" in [lr.body.string_value for lr in receiver.logs]
    assert [lr for lr in receiver.logs if "order" in str(lr.body)]


def test_a_failing_shutdown_of_structs_attached_processor_prints_nothing(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    unhandled: list[type] = []
    monkeypatch.setattr(threading, "excepthook", lambda args: unhandled.append(args.exc_type))
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    _init(sdk)

    def close_failed(self: Any, *args: Any, **kwargs: Any) -> None:
        raise RuntimeError("session close failed")

    monkeypatch.setattr(core._StructBatchSpanProcessor, "shutdown", close_failed)
    host_tp.shutdown()

    assert unhandled == []


def test_attached_flush_failures_do_not_escape_or_skip_later_host_processors(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.sdk._logs import LogRecordProcessor

    host_tp = TracerProvider()
    host_lp = LoggerProvider()
    trace.set_tracer_provider(host_tp)
    _logs.set_logger_provider(host_lp)
    _init(sdk)
    flushed: list[str] = []

    class HostSpanProcessor(SpanProcessor):
        def force_flush(self, timeout_millis: int = 30000) -> bool:
            flushed.append("span")
            return True

    class HostLogProcessor(LogRecordProcessor):
        def on_emit(self, record: Any) -> None:
            pass

        def shutdown(self) -> None:
            pass

        def force_flush(self, timeout_millis: int = 30000) -> bool:
            flushed.append("log")
            return True

    host_tp.add_span_processor(HostSpanProcessor())
    host_lp.add_log_record_processor(HostLogProcessor())

    def fail(*args: Any, **kwargs: Any) -> bool:
        raise RuntimeError("Struct exporter flush failed")

    assert sdk._full_app is not None
    for processor in sdk._full_app.host_processors:
        monkeypatch.setattr(processor._inner, "force_flush", fail)
    caplog.clear()
    assert host_tp.force_flush(timeout_millis=1000) is False
    assert host_lp.force_flush(timeout_millis=1000) is False
    assert flushed == ["span", "log"]
    assert _warnings_or_worse(caplog) == []


def test_old_contrib_releases_get_a_clear_note_instead_of_silent_failures(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setattr(_auto, "_contrib_version", lambda: "0.48b0")
    caplog.set_level(logging.DEBUG)

    _init(sdk)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    notes = [r.getMessage() for r in caplog.records if r.name == "struct_sdk.auto" and r.levelno == logging.INFO]
    assert any("0.48b0" in n and "0.49b0" in n for n in notes)
    assert _warnings_or_worse(caplog) == []


def test_turning_logging_off_also_stops_host_log_copies_in_attach_mode(
    sdk: StructSDK, captured: _Captured
) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    host_lp = LoggerProvider()
    _logs.set_logger_provider(host_lp)

    _init(sdk, instrumentation_options={"logging": {"enabled": False}})

    host_logger = logging.getLogger("tests.host")
    host_handler = LoggingHandler(logger_provider=host_lp)
    host_logger.addHandler(host_handler)
    try:
        with trace.get_tracer("host.app").start_as_current_span("host-work"):
            host_logger.warning("host log")
    finally:
        host_logger.removeHandler(host_handler)
    host_tp.force_flush()
    host_lp.force_flush()

    assert "host-work" in captured.span_names()
    assert "host log" not in {r.body for r in captured.log_records()}


def test_host_attached_log_export_skips_export_path_records(
    sdk: StructSDK, captured: _Captured
) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    host_lp = LoggerProvider()
    _logs.set_logger_provider(host_lp)
    _init(sdk, auto_instrument=True)

    root = logging.getLogger()
    host_handler = LoggingHandler(logger_provider=host_lp)
    root.addHandler(host_handler)
    try:
        logging.getLogger("opentelemetry.exporter.otlp.proto.http._log_exporter").warning(
            "Struct log export failed"
        )
        logging.getLogger("struct_sdk.auto").warning("sdk internal")
        token = context.attach(context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True))
        try:
            logging.getLogger("urllib3.connectionpool").warning("retrying export")
        finally:
            context.detach(token)
        logging.getLogger("tests.host").warning("host log")
    finally:
        root.removeHandler(host_handler)
    host_lp.force_flush()

    bodies = {r.body for r in captured.log_records()}
    assert "host log" in bodies
    assert not bodies & {"Struct log export failed", "sdk internal", "retrying export"}


@pytest.mark.parametrize("host_signal", ["metrics", "logs"])
def test_a_host_provider_keeps_its_signal_and_struct_installs_the_rest(
    sdk: StructSDK, host_signal: str
) -> None:
    """Each signal is decided on its own: the one the host set stays the host's, and
    Struct's providers take the others. Struct instruments only for signals that are its own."""
    from opentelemetry.sdk.metrics import MeterProvider

    if host_signal == "metrics":
        host_mp = MeterProvider()
        metrics.set_meter_provider(host_mp)
    else:
        host_lp = LoggerProvider()
        _logs.set_logger_provider(host_lp)
    root_handlers = list(logging.getLogger().handlers)

    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert RequestsInstrumentor().is_instrumented_by_opentelemetry
    if host_signal == "metrics":
        assert metrics.get_meter_provider() is host_mp
        assert sdk._meter_provider is None
        assert _logs.get_logger_provider() is sdk._logger_provider
        assert len(logging.getLogger().handlers) == len(root_handlers) + 1
    else:
        assert _logs.get_logger_provider() is host_lp
        assert metrics.get_meter_provider() is sdk._meter_provider
        assert logging.getLogger().handlers == root_handlers


def test_host_tracer_and_meter_providers_get_struct_span_and_metric_export(
    sdk: StructSDK, captured: _Captured
) -> None:
    from opentelemetry.sdk.metrics import MeterProvider

    from struct_sdk import _metrics

    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    host_mp = MeterProvider()
    metrics.set_meter_provider(host_mp)
    root_handlers = list(logging.getLogger().handlers)

    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is host_tp
    assert metrics.get_meter_provider() is host_mp
    assert _logs.get_logger_provider() is sdk._logger_provider
    assert sdk._meter_provider is None
    assert [r for r in _metrics.provider_readers(host_mp) if _metrics.exports_to_struct(r)] == [
        sdk._full_app.host_metric_reader
    ]
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert len(logging.getLogger().handlers) == len(root_handlers) + 1
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    host_tp.force_flush()
    assert "host-work" in captured.span_names()


def test_non_sdk_host_tracer_provider_gets_no_exporter_and_struct_takes_the_rest(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    """A vendor tracer provider can't take a Struct exporter: Struct's GenAI spans stay on its own
    provider and no library is instrumented, while the unset metrics and logs are Struct's."""
    class _VendorTracerProvider(trace.TracerProvider):
        def get_tracer(self, *args: Any, **kwargs: Any) -> trace.Tracer:
            return trace.NoOpTracer()

    vendor = _VendorTracerProvider()
    trace.set_tracer_provider(vendor)
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is vendor
    assert sdk.ai_tracer_provider is sdk._tracer_provider
    assert metrics.get_meter_provider() is sdk._meter_provider
    assert _logs.get_logger_provider() is sdk._logger_provider
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert _warnings_or_worse(caplog) == []
    with sdk.agent(name="still-traced"):
        pass
    _flush(sdk)
    assert "invoke_agent still-traced" in captured.span_names()


def test_vendor_providers_for_every_signal_attach_nothing_and_say_so(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    class _VendorTracerProvider(trace.TracerProvider):
        def get_tracer(self, *args: Any, **kwargs: Any) -> trace.Tracer:
            return trace.NoOpTracer()

    trace.set_tracer_provider(_VendorTracerProvider())
    metrics.set_meter_provider(metrics.NoOpMeterProvider())
    _logs.set_logger_provider(_logs.NoOpLoggerProvider())
    root_handlers = list(logging.getLogger().handlers)
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)

    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert logging.getLogger().handlers == root_handlers
    assert _warnings_or_worse(caplog) == []
    assert [
        r for r in caplog.records
        if r.name == "struct_sdk.auto" and r.levelno == logging.INFO and "attached nothing" in r.getMessage()
    ]


def test_a_host_with_a_tracer_only_sends_its_app_logs_through_structs_provider(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    caplog.set_level(logging.INFO)

    _init(sdk, auto_instrument=True)

    assert trace.get_tracer_provider() is host_tp
    assert _logs.get_logger_provider() is sdk._logger_provider
    assert metrics.get_meter_provider() is sdk._meter_provider
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    with trace.get_tracer("host.app").start_as_current_span("host-work") as span:
        logging.getLogger("tests.app").warning("payment declined")
    sdk._logger_provider.force_flush()
    records = [r for r in captured.log_records() if r.body == "payment declined"]
    assert len(records) == 1
    assert records[0].trace_id == span.get_span_context().trace_id
    assert [
        r for r in caplog.records
        if r.name == "struct_sdk.auto" and "installed its provider for logs, metrics" in r.getMessage()
    ]


def test_a_struct_instrumentor_records_its_metrics_on_the_global_meter_provider(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A host with only a meter provider: libraries are instrumented, and their metrics use the
    host's meter provider, as any instrumentor's do. Struct's reader on it sends a copy."""
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.metrics.export import InMemoryMetricReader

    host = MeterProvider(metric_readers=[InMemoryMetricReader()])
    metrics.set_meter_provider(host)
    used: list[Any] = []
    monkeypatch.setattr(
        _auto,
        "_instrument_one",
        lambda entry_point, tracer_provider, meter_provider, kwargs, quiet=False: used.append(
            (entry_point.name, tracer_provider, meter_provider)
        ) or True,
    )

    _init(sdk, auto_instrument=True)

    assert used
    assert all(tracer is sdk._tracer_provider for _, tracer, _ in used)
    assert all(meter is host for _, _, meter in used)
    assert not {name for name, _, _ in used} & {"system_metrics"}


def _host_with_memory_exporter(**kwargs: Any) -> tuple[TracerProvider, Any]:
    from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

    exporter = InMemorySpanExporter()
    provider = TracerProvider(**kwargs)
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    trace.set_tracer_provider(provider)
    return provider, exporter


def test_ai_spans_use_the_hosts_provider_and_reach_both_backends_once(sdk: StructSDK, captured: _Captured) -> None:
    host, exporter = _host_with_memory_exporter()

    _init(sdk, auto_instrument=True)

    assert sdk.ai_tracer_provider is host
    with trace.get_tracer("host.app").start_as_current_span("request") as request:
        with sdk.agent(name="refund"):
            with trace.get_tracer("host.http").start_as_current_span("POST /v1/messages"):
                pass
    host.force_flush()
    spans = {span.name: span for span in exporter.get_finished_spans()}
    agent = spans["invoke_agent refund"]
    assert agent.parent.span_id == request.get_span_context().span_id
    # The HTTP call's parent is a span the host's backend received: no hole in its trace.
    assert spans["POST /v1/messages"].parent.span_id == agent.context.span_id
    assert captured.span_names().count("invoke_agent refund") == 1


def test_a_hosts_sampler_decides_ai_spans(sdk: StructSDK, captured: _Captured) -> None:
    from opentelemetry.sdk.trace.sampling import ParentBased, TraceIdRatioBased

    host, exporter = _host_with_memory_exporter(sampler=ParentBased(TraceIdRatioBased(0)))

    _init(sdk, auto_instrument=True)

    with sdk.agent(name="background-run"):
        pass
    host.force_flush()
    assert exporter.get_finished_spans() == ()
    assert "invoke_agent background-run" not in captured.span_names()


def test_ai_only_mode_leaves_the_hosts_provider_alone(sdk: StructSDK, captured: _Captured) -> None:
    host, exporter = _host_with_memory_exporter()
    processors = len(host._active_span_processor._span_processors)

    _init(sdk, auto_instrument=False)

    assert sdk.ai_tracer_provider is sdk._tracer_provider
    assert len(host._active_span_processor._span_processors) == processors
    with sdk.agent(name="ai-only"):
        pass
    _flush(sdk)
    assert exporter.get_finished_spans() == ()
    assert "invoke_agent ai-only" in captured.span_names()


def test_an_ai_span_on_a_hosts_provider_carries_the_hosts_resource(sdk: StructSDK, monkeypatch: pytest.MonkeyPatch) -> None:
    """A provider has one resource, and Struct's copy is a copy."""
    from opentelemetry.sdk.resources import Resource

    host, exporter = _host_with_memory_exporter(resource=Resource({"service.name": "host-svc"}))
    sent: list[Any] = []
    monkeypatch.setattr(
        core.OTLPSpanExporter,
        "export",
        lambda self, spans, *a, **k: sent.extend(spans) or SpanExportResult.SUCCESS,
    )

    sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318", service_name="checkout-agent")

    with sdk.agent(name="refund"):
        pass
    host.force_flush()
    for spans in (sent, exporter.get_finished_spans()):
        agent = next(span for span in spans if span.name == "invoke_agent refund")
        assert agent.resource.attributes["service.name"] == "host-svc"


def test_agent_metadata_reaches_the_hosts_spans_inside_the_agent(sdk: StructSDK, captured: _Captured) -> None:
    host, exporter = _host_with_memory_exporter()

    _init(sdk, auto_instrument=True)

    with sdk.agent(name="refund", metadata={"tenant_id": "t_demo123"}):
        with trace.get_tracer("host.app").start_as_current_span("host-work"):
            pass
    host.force_flush()
    spans = {span.name: span for span in exporter.get_finished_spans()}
    assert spans["host-work"].attributes["struct.metadata.tenant_id"] == "t_demo123"


def test_a_failing_ai_processor_on_a_hosts_provider_never_reaches_customer_code(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    host, exporter = _host_with_memory_exporter()
    _init(sdk, auto_instrument=True)
    monkeypatch.setattr(
        core._MetadataSpanProcessor, "on_start", lambda self, span, parent_context=None: 1 / 0
    )

    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    host.force_flush()
    assert [span.name for span in exporter.get_finished_spans()] == ["host-work"]
    assert _warnings_or_worse(caplog) == []


def test_captured_content_doesnt_change_which_provider_ai_spans_use(sdk: StructSDK, captured: _Captured) -> None:
    host, exporter = _host_with_memory_exporter()

    _init(sdk, auto_instrument=True, content_capture="event_only")

    assert sdk.ai_tracer_provider is host
    with sdk.agent(name="refund"):
        pass
    host.force_flush()
    assert [span.name for span in exporter.get_finished_spans()] == ["invoke_agent refund"]
    assert captured.span_names().count("invoke_agent refund") == 1


def test_temporal_traces_on_the_provider_ai_spans_use(sdk: StructSDK, captured: _Captured) -> None:
    host, exporter = _host_with_memory_exporter()
    _init(sdk, auto_instrument=True)

    tracer = struct_temporal.tracing_interceptor(sdk=sdk).tracer
    with tracer.start_as_current_span("RunWorkflow:refund"):
        pass
    host.force_flush()
    assert [span.name for span in exporter.get_finished_spans()] == ["RunWorkflow:refund"]
    assert captured.span_names().count("RunWorkflow:refund") == 1


def test_opted_out_signals_stay_unset_next_to_a_host_provider(sdk: StructSDK) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    root_handlers = list(logging.getLogger().handlers)

    _init(
        sdk,
        auto_instrument=True,
        instrumentation_options={"metrics": {"enabled": False}, "logging": {"enabled": False}},
    )

    assert _auto._is_unset(metrics.get_meter_provider())
    assert _auto._is_unset(_logs.get_logger_provider())
    assert sdk._meter_provider is None
    assert logging.getLogger().handlers == root_handlers


def test_a_provider_set_up_while_struct_patches_still_gets_structs_exporter(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Importing a GenAI library can install a provider between attaching and full-app setup."""
    host = TracerProvider()
    original = StructSDK._auto_instrument

    def install_then_patch(self: StructSDK, options: Any = None) -> None:
        trace.set_tracer_provider(host)
        original(self, options)

    monkeypatch.setattr(StructSDK, "_auto_instrument", install_then_patch)
    _init(sdk, auto_instrument=True)

    assert sdk.ai_tracer_provider is sdk._tracer_provider
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    with sdk.agent(name="on-structs-provider"):
        pass
    host.force_flush()
    _flush(sdk)
    assert {"host-work", "invoke_agent on-structs-provider"} <= set(captured.span_names())


def _recording_shutdowns(monkeypatch: pytest.MonkeyPatch, factory: str) -> tuple[list[Any], list[Any]]:
    """The exporting processors ``_auto``'s factory makes, and those shut down."""
    made: list[Any] = []
    closed: list[Any] = []
    real_factory = getattr(_auto, factory)

    def recording(*args: Any, **kwargs: Any) -> Any:
        processor = real_factory(*args, **kwargs)
        real_shutdown = processor.shutdown

        def shutdown() -> None:
            closed.append(processor)
            real_shutdown()

        processor.shutdown = shutdown
        made.append(processor)
        return processor

    monkeypatch.setattr(_auto, factory, recording)
    return made, closed


def test_a_failed_host_attach_leaves_ai_spans_on_structs_provider(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    host, _ = _host_with_memory_exporter()

    def refuse(processor: Any) -> None:
        raise RuntimeError("injected")

    monkeypatch.setattr(host, "add_span_processor", refuse)
    made, closed = _recording_shutdowns(monkeypatch, "_span_processor")
    _init(sdk, auto_instrument=True)

    assert sdk.ai_tracer_provider is sdk._tracer_provider
    # Each attempt that started an exporter's worker closed it: none stays running.
    assert made and all(processor in closed for processor in made)
    with sdk.agent(name="still-traced"):
        pass
    _flush(sdk)
    assert "invoke_agent still-traced" in captured.span_names()


def test_a_host_that_refuses_only_the_exporter_doesnt_count_as_reaching_struct(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Struct's enrichment processors on a host's provider send nothing to Struct, so a pydantic-ai
    span there must not silence the provider span Struct would send."""
    from struct_sdk.pydantic_ai import _reaches_struct

    host, _ = _host_with_memory_exporter()
    real_add = host.add_span_processor

    def refuse_exporters(processor: Any) -> None:
        if processor.exports:
            raise RuntimeError("injected")
        real_add(processor)

    monkeypatch.setattr(host, "add_span_processor", refuse_exporters)
    _init(sdk, auto_instrument=True)

    assert sdk.ai_tracer_provider is sdk._tracer_provider
    span = host.get_tracer("pydantic-ai").start_span("chat")
    assert not _reaches_struct(span)
    span.end()


def test_a_host_log_provider_that_refuses_struct_leaves_no_exporter_running(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    host = LoggerProvider()

    def refuse(processor: Any) -> None:
        raise RuntimeError("injected")

    monkeypatch.setattr(host, "add_log_record_processor", refuse)
    _logs.set_logger_provider(host)
    made, closed = _recording_shutdowns(monkeypatch, "_log_processor")
    _init(sdk, auto_instrument=True)

    assert made and all(processor in closed for processor in made)


@pytest.mark.parametrize(
    ("hosts_own_settings", "conversation_id"),
    [(True, "host-conversation"), (False, "struct-session")],
    ids=["the-hosts-settings", "structs-settings"],
)
def test_a_hosts_own_pydantic_ai_instrumentation_keeps_its_conversation_id(
    sdk: StructSDK, hosts_own_settings: bool, conversation_id: str
) -> None:
    """On a shared provider: inside a struct.agent() session, the spans of Struct's
    settings get the session, and the spans of the host's own settings keep their conversation id."""
    from pydantic_ai import Agent
    from pydantic_ai.models.instrumented import InstrumentationSettings
    from pydantic_ai.models.test import TestModel

    host, exporter = _host_with_memory_exporter()
    if hosts_own_settings:
        Agent.instrument_all(InstrumentationSettings(tracer_provider=host))
    try:
        _init(sdk, auto_instrument=True)
        assert sdk.ai_tracer_provider is host

        async def run() -> None:
            with sdk.agent(name="support", session_id="struct-session"):
                await Agent(TestModel(), name="assistant").run("hi", conversation_id="host-conversation")

        asyncio.run(run())

        ours = [s for s in exporter.get_finished_spans() if s.instrumentation_scope.name == "pydantic-ai"]
        assert ours and {s.attributes.get("gen_ai.conversation.id") for s in ours} == {conversation_id}
    finally:
        from struct_sdk import pydantic_ai as struct_pydantic_ai

        struct_pydantic_ai.unpatch()
        Agent.instrument_all(False)


def _fake_ddtrace(monkeypatch: pytest.MonkeyPatch, patched: set[str]) -> None:
    ddtrace = types.ModuleType("ddtrace")
    monkey = types.ModuleType("ddtrace._monkey")
    monkey._get_patched_modules = lambda: set(patched)  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "ddtrace", ddtrace)
    monkeypatch.setitem(sys.modules, "ddtrace._monkey", monkey)


def test_libraries_ddtrace_instruments_are_left_to_it(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.instrumentation.starlette import StarletteInstrumentor

    # ddtrace lists integrations it will patch on import, installed or not.
    _with_extra_entry_points(
        monkeypatch,
        _FakeEntryPoint(
            "django",
            _FakeDist(['struct-test-absent-django >= 1.0; extra == "instruments"']),
            lambda: object,
        ),
    )
    _fake_ddtrace(monkeypatch, {"requests", "fastapi", "django"})
    caplog.set_level(logging.DEBUG)

    _init(sdk)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert not FastAPIInstrumentor().is_instrumented_by_opentelemetry
    assert StarletteInstrumentor().is_instrumented_by_opentelemetry
    notes = [r.getMessage() for r in caplog.records if r.name == "struct_sdk.auto" and r.levelno == logging.INFO]
    assert [n for n in notes if "ddtrace" in n] == [
        "Struct left fastapi, requests, urllib3 to Datadog ddtrace, which instruments them or the "
        "clients above them, to avoid duplicate spans and conflicting trace headers."
    ]
    assert _warnings_or_worse(caplog) == []


@pytest.mark.parametrize("full_app", [True, False])
def test_genai_libraries_left_to_ddtrace_are_named_in_one_warning(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture, full_app: bool
) -> None:
    # ddtrace lists integrations it would patch, installed or not; only installed
    # ones are named. They get no Struct model spans, so this is a WARNING, once.
    _fake_ddtrace(monkeypatch, {"openai", "anthropic", "crewai"})
    monkeypatch.setattr(_auto, "_genai_installed", lambda name: name != "crewai")
    caplog.set_level(logging.DEBUG)
    import anthropic  # noqa: F401 — the app imported both, so AI-only mode patches them at init
    import openai  # noqa: F401

    _init(sdk, auto_instrument=full_app)

    loud = [r.getMessage() for r in _warnings_or_worse(caplog)]
    if full_app:
        assert "openai" not in _patched_integrations and "anthropic" not in _patched_integrations
        assert loud == [
            "Struct left anthropic, openai to Datadog ddtrace: in full-app mode Struct records no model "
            "spans for them. Pass auto_instrument=False to keep Struct's AI spans alongside ddtrace."
        ]
    else:
        # AI-only mode keeps every GenAI patch, so there is nothing to warn about.
        assert {"openai", "anthropic"} <= _patched_integrations
        assert loud == []


def test_ddtrace_ownership_covers_transports_beneath_and_tells_kafka_clients_apart(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    loaded: list[str] = []

    def loads(name: str) -> Any:
        def target() -> Any:
            loaded.append(name)
            return object

        return target

    _with_extra_entry_points(
        monkeypatch,
        _FakeEntryPoint("urllib3", _FakeDist([]), loads("urllib3")),
        _FakeEntryPoint("kafka", _FakeDist([]), loads("kafka")),
        _FakeEntryPoint("confluent_kafka", _FakeDist([]), loads("confluent_kafka")),
    )
    _fake_ddtrace(monkeypatch, {"requests", "kafka"})
    caplog.set_level(logging.DEBUG)

    _init(sdk)

    # urllib3 carries requests' calls, so instrumenting it would overwrite the
    # traceparent ddtrace wrote; ddtrace's "kafka" is confluent-kafka, while
    # OpenTelemetry's "kafka" is kafka-python, which ddtrace leaves alone.
    assert loaded == ["kafka"]
    assert _warnings_or_worse(caplog) == []


def test_ddtrace_imported_without_patching_changes_nothing(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_ddtrace(monkeypatch, set())

    _init(sdk)

    assert RequestsInstrumentor().is_instrumented_by_opentelemetry


def _ddtrace_bootstrapping(monkeypatch: pytest.MonkeyPatch, patched: set[str]) -> Any:
    """ddtrace-run's bootstrap while it imports the next sitecustomize (opentelemetry-instrument's,
    which starts Struct): nothing is patched yet and the bootstrap module has no ``loaded``.
    The returned function is ddtrace's post-preload step: it patches, then runs what was registered."""
    _fake_ddtrace(monkeypatch, patched)
    patched_now: set[str] = set()
    sys.modules["ddtrace._monkey"]._get_patched_modules = lambda: set(patched_now)  # type: ignore[attr-defined]
    bootstrap = types.ModuleType("ddtrace.bootstrap.sitecustomize")
    preload = types.ModuleType("ddtrace.bootstrap.preload")
    post_preload: list[Any] = []
    preload.register_post_preload = post_preload.append  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "ddtrace.bootstrap.sitecustomize", bootstrap)
    monkeypatch.setitem(sys.modules, "ddtrace.bootstrap.preload", preload)

    def finish_bootstrap() -> None:
        patched_now.update(patched)
        bootstrap.loaded = True  # type: ignore[attr-defined]
        for run in post_preload:
            run()

    return finish_bootstrap


def test_a_start_inside_ddtrace_run_bootstrap_leaves_what_ddtrace_patches_after_it(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.instrumentation.starlette import StarletteInstrumentor

    # `opentelemetry-instrument ddtrace-run app` starts Struct before ddtrace patches anything.
    finish_bootstrap = _ddtrace_bootstrapping(monkeypatch, {"requests", "fastapi", "openai"})
    monkeypatch.setattr(_auto, "_genai_installed", lambda name: name == "openai")
    caplog.set_level(logging.DEBUG)
    import openai  # noqa: F401 — imported by the app, so an owned GenAI patch would apply at once

    _init(sdk)

    assert trace.get_tracer_provider() is sdk._tracer_provider
    assert not StarletteInstrumentor().is_instrumented_by_opentelemetry
    assert "openai" not in _patched_integrations

    finish_bootstrap()

    assert not RequestsInstrumentor().is_instrumented_by_opentelemetry
    assert not FastAPIInstrumentor().is_instrumented_by_opentelemetry
    assert StarletteInstrumentor().is_instrumented_by_opentelemetry
    assert "openai" not in _patched_integrations
    notes = [r.getMessage() for r in caplog.records if r.name == "struct_sdk.auto" and r.levelno == logging.INFO]
    assert [n for n in notes if "left" in n and "ddtrace" in n] == [
        "Struct left fastapi, requests, urllib3 to Datadog ddtrace, which instruments them or the "
        "clients above them, to avoid duplicate spans and conflicting trace headers."
    ]
    assert [r.getMessage() for r in _warnings_or_worse(caplog)] == [
        "Struct left openai to Datadog ddtrace: in full-app mode Struct records no model spans for them. "
        "Pass auto_instrument=False to keep Struct's AI spans alongside ddtrace."
    ]


def test_an_unowned_ai_library_imported_before_init_inside_ddtrace_run_bootstrap_is_patched_after_it(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.sdk.trace.export import SimpleSpanProcessor
    from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

    import struct_sdk.openai as struct_openai

    from ._loopback import LoopbackServer

    # ddtrace will patch requests, not openai; the app imported openai before Struct started.
    finish_bootstrap = _ddtrace_bootstrapping(monkeypatch, {"requests"})
    caplog.set_level(logging.DEBUG)
    import openai

    struct_openai.unpatch()  # an earlier test's SDK may have wrapped it

    later: list[str] = []
    _init(sdk)
    sys.modules["ddtrace.bootstrap.preload"].register_post_preload(lambda: later.append("ddtrace's next step"))  # type: ignore[attr-defined]
    create = lambda: openai.resources.chat.completions.Completions.create  # noqa: E731
    assert "openai" not in _patched_integrations
    assert not getattr(create(), "__struct_wrapped__", False)

    finish_bootstrap()

    assert "openai" in _patched_integrations
    assert getattr(create(), "__struct_wrapped__", False)
    assert not getattr(getattr(create(), "__wrapped__", None), "__struct_wrapped__", False)
    assert later == ["ddtrace's next step"]
    assert sdk._tracer_provider is not None
    exporter = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))
    reply = json.dumps(
        {
            "id": "chatcmpl-synthetic", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4},
        }
    ).encode()
    server = LoopbackServer(answer=reply)
    try:
        client = openai.OpenAI(base_url=server.url, api_key="sk-test", max_retries=0)
        with sdk._tracer_provider.get_tracer("tests.app").start_as_current_span("app.work") as app_span:
            response = client.chat.completions.create(
                model="gpt-4o-mini", messages=[{"role": "user", "content": "synthetic ping"}]
            )
    finally:
        server.close()
        struct_openai.unpatch()

    assert response.choices[0].message.content == "pong"
    [chat] = [s for s in exporter.get_finished_spans() if s.name != "app.work"]
    assert chat.name == "chat gpt-4o-mini"
    assert chat.parent is not None and chat.parent.span_id == app_span.get_span_context().span_id
    attributes = dict(chat.attributes or {})
    assert attributes["gen_ai.provider.name"] == "openai"
    assert not {"gen_ai.input.messages", "gen_ai.output.messages"} & set(attributes)
    assert _warnings_or_worse(caplog) == []


def test_ai_only_mode_inside_ddtrace_run_bootstrap_patches_at_init(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
) -> None:
    _ddtrace_bootstrapping(monkeypatch, {"openai"})
    import openai  # noqa: F401

    _init(sdk, auto_instrument=False)

    assert "openai" in _patched_integrations


def test_shutting_down_inside_ddtrace_run_bootstrap_leaves_nothing_patched_after_it(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.instrumentation.starlette import StarletteInstrumentor

    # A sitecustomize starts Struct and shuts it down; then a library ddtrace does not own is
    # imported, all before ddtrace's post-preload step.
    finish_bootstrap = _ddtrace_bootstrapping(monkeypatch, {"requests"})
    caplog.set_level(logging.DEBUG)
    later: list[str] = []
    _init(sdk)
    sys.modules["ddtrace.bootstrap.preload"].register_post_preload(lambda: later.append("ddtrace's next step"))  # type: ignore[attr-defined]
    sdk.shutdown()
    import anthropic  # noqa: F401 — loaded, so a GenAI patch would apply at once

    finish_bootstrap()

    assert "anthropic" not in _patched_integrations
    assert not StarletteInstrumentor().is_instrumented_by_opentelemetry
    assert later == ["ddtrace's next step"]
    assert _warnings_or_worse(caplog) == []


class _RaisingHandler(logging.Handler):
    def emit(self, record: logging.LogRecord) -> None:
        raise RuntimeError("the app's log handler failed")


@pytest.mark.parametrize("error", [RuntimeError, SystemExit, KeyboardInterrupt])
@pytest.mark.parametrize("log_handler_fails", [False, True], ids=["logs", "log-handler-fails"])
def test_a_failure_after_ddtrace_run_bootstrap_stays_out_of_ddtrace(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
    error: type[BaseException], log_handler_fails: bool,
) -> None:
    # ddtrace runs the post-preload steps inside its bootstrap: an exception there would make it
    # log "error configuring Datadog tracing" and skip the steps after Struct's.
    finish_bootstrap = _ddtrace_bootstrapping(monkeypatch, {"requests"})
    later: list[str] = []

    def broken(*args: Any, **kwargs: Any) -> None:
        raise error("broken")

    monkeypatch.setattr(_auto, "_instrument_libraries", broken)
    monkeypatch.setattr(StructSDK, "_patch_genai", broken)
    caplog.set_level(logging.DEBUG)

    _init(sdk)
    sys.modules["ddtrace.bootstrap.preload"].register_post_preload(lambda: later.append("ddtrace's next step"))  # type: ignore[attr-defined]
    raising = _RaisingHandler()
    if log_handler_fails:
        logging.getLogger("struct_sdk").addHandler(raising)
    try:
        finish_bootstrap()
    finally:
        logging.getLogger("struct_sdk").removeHandler(raising)

    assert later == ["ddtrace's next step"]
    assert _warnings_or_worse(caplog) == []


def _ddtrace_set_up_otel(monkeypatch: pytest.MonkeyPatch, logs: bool, metrics_: bool) -> tuple[LoggerProvider, Any]:
    """Global SDK logger and meter providers, with ddtrace's own record of which it installed
    (DD_LOGS_OTEL_ENABLED, DD_METRICS_OTEL_ENABLED), as ddtrace's preload leaves them."""
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.metrics.export import InMemoryMetricReader

    monkeypatch.delenv("STRUCT_COPY_DDTRACE_OTEL", raising=False)
    _fake_ddtrace(monkeypatch, set())
    for name, flag, value in (
        ("logs", "DD_LOGS_PROVIDER_CONFIGURED", logs),
        ("metrics", "DD_METRICS_PROVIDER_CONFIGURED", metrics_),
    ):
        module = types.ModuleType(f"ddtrace.internal.opentelemetry.{name}")
        setattr(module, flag, value)
        monkeypatch.setitem(sys.modules, module.__name__, module)
    host_lp = LoggerProvider()
    _logs.set_logger_provider(host_lp)
    host_mp = MeterProvider(metric_readers=[InMemoryMetricReader()])
    metrics.set_meter_provider(host_mp)
    return host_lp, host_mp


def _app_logs_and_counts(sdk: StructSDK, host_lp: LoggerProvider) -> None:
    """The app's Python logs through the host's root handler, as ddtrace installs it, and a counter
    on the global meter provider."""
    handler = LoggingHandler(logger_provider=host_lp)
    logging.getLogger().addHandler(handler)
    try:
        logging.getLogger("tests.app").warning("app log")
    finally:
        logging.getLogger().removeHandler(handler)
    metrics.get_meter("tests.app").create_counter("work.calls").add(3)
    host_lp.force_flush()
    state = sdk._full_app
    assert state is not None
    if state.host_metric_reader is not None:
        state.host_metric_reader.force_flush()


def _copied(captured: _Captured) -> tuple[bool, bool]:
    return (
        "app log" in {r.body for r in captured.log_records()},
        "work.calls" in {m.name for m in captured.metric_items()},
    )


def test_ddtrace_otel_logs_and_metrics_are_not_copied_by_default(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    host_lp, host_mp = _ddtrace_set_up_otel(monkeypatch, logs=True, metrics_=True)
    caplog.set_level(logging.DEBUG)

    _init(sdk)
    _app_logs_and_counts(sdk, host_lp)

    assert _copied(captured) == (False, False)
    state = sdk._full_app
    assert state is not None
    assert state.host_processors == [] and state.host_metric_reader is None
    # Struct's own instruments still run on its own provider.
    assert state.struct_meter_provider is not None
    assert _logs.get_logger_provider() is host_lp and metrics.get_meter_provider() is host_mp
    notes = [r.getMessage() for r in caplog.records if r.name == "struct_sdk.auto" and r.levelno == logging.INFO]
    assert [n for n in notes if "copy" in n] == [
        "Struct sends no copy of the OpenTelemetry metrics and logs that ddtrace exports to Datadog. "
        "Pass copy_ddtrace_otel=True to struct.init() or set STRUCT_COPY_DDTRACE_OTEL=true to send Struct a copy."
    ]
    assert not [n for n in notes if "attached nothing" in n]
    assert [r for r in _warnings_or_worse(caplog) if r.name != "tests.app"] == []


@pytest.mark.parametrize(
    ("argument", "env", "copies"),
    [
        (True, None, True),
        (None, "true", True),
        (None, "1", True),
        (None, "false", False),
        (False, "true", False),
    ],
    ids=["argument", "env-true", "env-1", "env-false", "argument-wins"],
)
def test_copy_ddtrace_otel_sends_struct_a_copy_and_the_argument_wins(
    sdk: StructSDK,
    captured: _Captured,
    monkeypatch: pytest.MonkeyPatch,
    argument: Optional[bool],
    env: Optional[str],
    copies: bool,
) -> None:
    host_lp, _ = _ddtrace_set_up_otel(monkeypatch, logs=True, metrics_=True)
    if env is not None:
        monkeypatch.setenv("STRUCT_COPY_DDTRACE_OTEL", env)

    _init(sdk, **({} if argument is None else {"copy_ddtrace_otel": argument}))
    _app_logs_and_counts(sdk, host_lp)

    assert _copied(captured) == (copies, copies)


def test_shutdown_sends_the_last_logs_and_spans_although_metrics_and_the_log_handler_fail(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, failing_log_handler: Callable[..., None]
) -> None:
    """Metrics shut down first, and Struct reports their failure to the app's handler."""
    _init(sdk)
    logging.getLogger("app").warning("the last line")
    trace.get_tracer("app").start_span("the last work").end()
    providers = (sdk._meter_provider, sdk._logger_provider, sdk._tracer_provider)
    shutdowns = [Mock(side_effect=RuntimeError("a reader failed")), *(Mock(wraps=each.shutdown) for each in providers[1:])]
    for provider, shutdown in zip(providers, shutdowns):
        monkeypatch.setattr(provider, "shutdown", shutdown)
    failing_log_handler("struct_sdk")

    sdk.shutdown()

    assert [shutdown.call_count for shutdown in shutdowns] == [1, 1, 1]
    assert ([r.body for r in captured.log_records()], captured.span_names()) == (["the last line"], ["the last work"])


def test_copy_ddtrace_otel_is_kept_until_a_deferred_start(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    _init(sdk, defer_start=True, copy_ddtrace_otel=True)
    host_lp, _ = _ddtrace_set_up_otel(monkeypatch, logs=True, metrics_=True)

    sdk.start()
    _app_logs_and_counts(sdk, host_lp)

    assert _copied(captured) == (True, True)


def test_only_the_provider_ddtrace_installed_is_left_uncopied(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    # DD_LOGS_OTEL_ENABLED only: the app's own meter provider still gets Struct's reader.
    host_lp, _ = _ddtrace_set_up_otel(monkeypatch, logs=True, metrics_=False)
    caplog.set_level(logging.INFO)

    _init(sdk)
    _app_logs_and_counts(sdk, host_lp)

    assert _copied(captured) == (False, True)
    assert [r.getMessage() for r in caplog.records if "sends no copy" in r.getMessage()] == [
        "Struct sends no copy of the OpenTelemetry logs that ddtrace exports to Datadog. "
        "Pass copy_ddtrace_otel=True to struct.init() or set STRUCT_COPY_DDTRACE_OTEL=true to send Struct a copy."
    ]


def test_a_host_provider_set_next_to_a_ddtrace_without_otel_logs_or_metrics_is_still_copied(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    host_lp, _ = _ddtrace_set_up_otel(monkeypatch, logs=False, metrics_=False)
    caplog.set_level(logging.INFO)

    _init(sdk)
    _app_logs_and_counts(sdk, host_lp)

    assert _copied(captured) == (True, True)
    assert not [r for r in caplog.records if "sends no copy" in r.getMessage()]


def test_with_ddtrace_but_no_host_providers_the_apps_logs_reach_struct(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch
) -> None:
    # ddtrace's defaults set no OpenTelemetry provider: Struct owns logs and bridges Python logging.
    _fake_ddtrace(monkeypatch, set())

    _init(sdk)
    logging.getLogger("tests.app").warning("app log")
    _flush(sdk)

    assert _logs.get_logger_provider() is sdk._logger_provider
    assert "app log" in {r.body for r in captured.log_records()}


def test_shutdown_flushes_host_attached_exporters_without_shutting_them_down(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    _init(sdk, auto_instrument=True)
    tracer = trace.get_tracer("host.app")

    with tracer.start_as_current_span("before-struct-shutdown"):
        pass
    sdk._shutdown()
    assert "before-struct-shutdown" in captured.span_names()

    caplog.set_level(logging.DEBUG)
    with tracer.start_as_current_span("after-struct-shutdown"):
        pass
    host_tp.force_flush()
    assert not [r for r in caplog.records if "Shutdown called" in r.getMessage()]


def test_library_already_instrumented_by_host_is_left_alone(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    host_tp = TracerProvider()
    host_exporter = _InMemorySpanExporter()
    host_tp.add_span_processor(SimpleSpanProcessor(host_exporter))
    RequestsInstrumentor().instrument(tracer_provider=host_tp)
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)
    _get("http://payments.test/charge")
    _flush(sdk)

    assert _warnings_or_worse(caplog) == []
    assert [s.kind for s in host_exporter.spans] == [SpanKind.CLIENT]
    assert not [s for s in captured.spans if s.kind == SpanKind.CLIENT]


# ---------------------------------------------------------------------------
# Fault isolation
# ---------------------------------------------------------------------------


class _FakeDist:
    def __init__(self, requires: list[str]) -> None:
        self.requires = requires


class _FakeEntryPoint:
    def __init__(self, name: str, dist: _FakeDist, target: Any) -> None:
        self.name = name
        self.dist = dist
        self._target = target

    def load(self) -> Any:
        return self._target()


def _with_extra_entry_points(monkeypatch: pytest.MonkeyPatch, *extra: _FakeEntryPoint) -> None:
    real = list(entry_points(group="opentelemetry_instrumentor"))
    monkeypatch.setattr(_auto, "_instrumentor_entry_points", lambda: [*real, *extra])


def test_instrumentor_for_missing_library_is_skipped_silently(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    loaded: list[bool] = []

    def record_load() -> Any:
        loaded.append(True)
        return object

    _with_extra_entry_points(
        monkeypatch,
        _FakeEntryPoint(
            "django",
            _FakeDist(['struct-test-absent-django >= 1.0; extra == "instruments"']),
            record_load,
        ),
    )
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)

    assert loaded == []
    assert _warnings_or_worse(caplog) == []
    assert RequestsInstrumentor().is_instrumented_by_opentelemetry


def test_failing_instrumentor_never_breaks_init_or_other_libraries(
    sdk: StructSDK,
    captured: _Captured,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    class _Exploding:
        is_instrumented_by_opentelemetry = False

        def instrument(self, **kwargs: Any) -> None:
            raise RuntimeError("instrumentor bug")

    _with_extra_entry_points(
        monkeypatch,
        _FakeEntryPoint("redis", _FakeDist([]), lambda: _Exploding),
    )
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)

    assert sdk._initialized
    assert _warnings_or_worse(caplog) == []
    _get("http://payments.test/charge")
    _flush(sdk)
    assert [s for s in captured.spans if s.kind == SpanKind.CLIENT]


def test_full_app_setup_failure_keeps_genai_sdk_working(
    sdk: StructSDK,
    captured: _Captured,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    def broken(*args: Any, **kwargs: Any) -> None:
        raise RuntimeError("provider install failed")

    monkeypatch.setattr(trace, "set_tracer_provider", broken)
    caplog.set_level(logging.DEBUG)

    _init(sdk, auto_instrument=True)

    assert sdk._initialized
    assert _warnings_or_worse(caplog) == []
    with sdk.agent(name="refund"):
        pass
    _flush(sdk)
    assert "invoke_agent refund" in captured.span_names()


# ---------------------------------------------------------------------------
# Serving model: a FastAPI request is one span, its HTTP messages on request
# ---------------------------------------------------------------------------


def _add_routes(app: Any) -> Any:
    from fastapi.responses import StreamingResponse

    @app.post("/orders/{order_id}")
    async def order(order_id: int, body: dict[str, Any]) -> dict[str, Any]:
        return body

    @app.get("/parts")
    async def parts() -> Any:
        async def numbers() -> AsyncIterator[str]:
            for i in range(3):
                yield str(i)

        return StreamingResponse(numbers())

    @app.get("/fails")
    async def fails() -> None:
        raise ValueError("card declined")

    @app.websocket("/echo")
    async def echo(socket: WebSocket) -> None:
        await socket.accept()
        await socket.send_text(await socket.receive_text())
        await socket.close()

    return app


def _call_every_route(app: Any) -> None:
    from fastapi.testclient import TestClient

    with TestClient(app, raise_server_exceptions=False) as client:
        assert client.post("/orders/7", json={"item": "tea"}).json() == {"item": "tea"}
        assert client.get("/parts").text == "012"
        assert client.get("/fails").status_code == 500
        with client.websocket_connect("/echo") as socket:
            socket.send_text("hello")
            assert socket.receive_text() == "hello"


def _message_kinds(captured: _Captured) -> set[str]:
    """Which ASGI messages have spans: ``http receive``, ``websocket send`` and so on."""
    return {" ".join(s.name.split()[-2:]) for s in captured.spans if s.kind != SpanKind.SERVER}


_HTTP = {"http receive", "http send"}
_WEBSOCKET = {"websocket receive", "websocket send"}


def test_a_fastapi_request_is_the_span_opentelemetry_records_without_its_message_spans(
    sdk: StructSDK, captured: _Captured
) -> None:
    import fastapi

    by_hand = _add_routes(fastapi.FastAPI())
    _init(sdk)
    FastAPIInstrumentor.instrument_app(by_hand)
    automatic = _add_routes(fastapi.FastAPI())

    def requests_of(app: Any) -> list[tuple[Any, ...]]:
        captured.spans.clear()
        _call_every_route(app)
        _flush(sdk)
        return [
            (s.name, dict(s.attributes or {}), s.status.status_code, s.status.description,
             [(e.name, (e.attributes or {}).get("exception.message")) for e in s.events])
            for s in captured.spans if s.kind == SpanKind.SERVER
        ]

    expected = requests_of(by_hand)
    assert _message_kinds(captured) == _HTTP | _WEBSOCKET
    assert requests_of(automatic) == expected
    assert _message_kinds(captured) == _WEBSOCKET
    assert [name for name, *_ in expected] == ["POST /orders/{order_id}", "GET /parts", "GET /fails", "HTTP /echo"]


@pytest.mark.parametrize(
    ("options", "variable", "kinds"),
    [
        ({"excluded_urls": "health", "server_request_hook": lambda span, scope: None}, None, _WEBSOCKET),
        ({"exclude_spans": []}, None, _HTTP | _WEBSOCKET),
        ({"exclude_spans": None}, None, _HTTP | _WEBSOCKET),
        ({"exclude_spans": ["send"]}, None, {"http receive", "websocket receive"}),
        ({}, "none", _HTTP | _WEBSOCKET),
        ({}, "receive, send", set()),
        ({}, "receive", {"http send", "websocket send"}),
        ({}, "", _WEBSOCKET),
        ({"exclude_spans": []}, "receive,send", _HTTP | _WEBSOCKET),
    ],
)
def test_fastapi_message_spans_follow_the_apps_own_setting(
    sdk: StructSDK, captured: _Captured, monkeypatch: pytest.MonkeyPatch,
    options: dict[str, Any], variable: Optional[str], kinds: set[str],
) -> None:
    import fastapi

    if variable is None:
        monkeypatch.delenv("OTEL_PYTHON_ASGI_EXCLUDE_SPANS", raising=False)
    else:
        monkeypatch.setenv("OTEL_PYTHON_ASGI_EXCLUDE_SPANS", variable)
    _init(sdk, instrumentation_options={"fastapi": options})
    _call_every_route(_add_routes(fastapi.FastAPI()))
    _flush(sdk)

    assert _message_kinds(captured) == kinds
    assert [s.kind for s in captured.spans].count(SpanKind.SERVER) == 4


@pytest.mark.parametrize(
    ("hook", "kept"), [("client_request_hook", "receive"), ("client_response_hook", "send")]
)
def test_fastapi_message_spans_an_app_hook_works_on_are_kept(
    sdk: StructSDK, captured: _Captured, hook: str, kept: str
) -> None:
    import fastapi

    def note(span: Any, scope: Any, message: Any) -> None:
        span.set_attribute("app.message", message["type"])

    _init(sdk, instrumentation_options={"fastapi": {hook: note}})
    _call_every_route(_add_routes(fastapi.FastAPI()))
    _flush(sdk)

    assert _message_kinds(captured) == {f"http {kept}"} | _WEBSOCKET
    noted = [s for s in captured.spans if s.name.endswith(kept)]
    assert noted and all("app.message" in (s.attributes or {}) for s in noted)


def test_other_frameworks_keep_their_message_spans(sdk: StructSDK, captured: _Captured) -> None:
    import starlette.applications
    from starlette.testclient import TestClient

    _init(sdk)
    app = starlette.applications.Starlette()
    with TestClient(app) as client:
        assert client.get("/missing").status_code == 404
    _flush(sdk)

    assert _message_kinds(captured) == {"http send"}


# ---------------------------------------------------------------------------
# Serving model: SSE stream with a mid-stream client disconnect
# ---------------------------------------------------------------------------


async def _stream_until_disconnect(app: Any, path: str, chunks_before_disconnect: int) -> None:
    """Drive the ASGI app like a server whose client goes away mid-stream:
    after N body chunks, ``receive`` reports ``http.disconnect``."""
    disconnected = asyncio.Event()
    request_delivered = False
    body_chunks = 0

    async def receive() -> dict[str, Any]:
        nonlocal request_delivered
        if not request_delivered:
            request_delivered = True
            return {"type": "http.request", "body": b"", "more_body": False}
        await disconnected.wait()
        return {"type": "http.disconnect"}

    async def send(message: dict[str, Any]) -> None:
        nonlocal body_chunks
        if message["type"] == "http.response.body" and message.get("body"):
            body_chunks += 1
            if body_chunks >= chunks_before_disconnect:
                disconnected.set()

    scope = {
        "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1",
        "method": "GET", "scheme": "http", "path": path, "raw_path": path.encode(),
        "root_path": "", "query_string": b"", "headers": [(b"host", b"test")],
        "client": ("127.0.0.1", 50000), "server": ("test", 80),
    }
    await asyncio.wait_for(app(scope, receive, send), timeout=10)


def _sse_app(fastapi_module: Any, sdk: StructSDK) -> Any:
    from fastapi.responses import StreamingResponse

    app = fastapi_module.FastAPI()

    @app.get("/stream")
    async def stream() -> Any:
        async def events() -> AsyncIterator[str]:
            async with sdk.agent(name="streamer", session_id="sse-full-app"):
                for i in range(10_000):
                    await asyncio.sleep(0.002)
                    yield f"data: {i}\n\n"

        return StreamingResponse(events(), media_type="text/event-stream")

    return app


def _detach_errors(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        r.getMessage() for r in caplog.records
        if r.name == "opentelemetry.context" and "detach" in r.getMessage().lower()
    ]


@pytest.mark.asyncio
async def test_sse_disconnect_in_owned_mode_ends_every_span_once(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    import fastapi

    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)
    app = _sse_app(fastapi, sdk)

    await _stream_until_disconnect(app, "/stream", chunks_before_disconnect=3)
    _flush(sdk)

    assert _detach_errors(caplog) == []
    assert [s.kind for s in captured.spans].count(SpanKind.SERVER) == 1
    assert captured.span_names().count("invoke_agent streamer") == 1
    assert not [r for r in caplog.records if r.name.startswith("struct_sdk") and r.levelno >= logging.WARNING]


@pytest.mark.asyncio
async def test_sse_disconnect_under_a_host_tracer_ends_every_span_once(
    sdk: StructSDK, captured: _Captured, caplog: pytest.LogCaptureFixture
) -> None:
    import fastapi

    host_tp = TracerProvider()
    trace.set_tracer_provider(host_tp)
    FastAPIInstrumentor().instrument(tracer_provider=host_tp)
    caplog.set_level(logging.DEBUG)
    _init(sdk, auto_instrument=True)
    app = _sse_app(fastapi, sdk)

    await _stream_until_disconnect(app, "/stream", chunks_before_disconnect=3)
    host_tp.force_flush()
    _flush(sdk)

    assert _detach_errors(caplog) == []
    assert [s.kind for s in captured.spans].count(SpanKind.SERVER) == 1
    assert captured.span_names().count("invoke_agent streamer") == 1


# ---------------------------------------------------------------------------
# Pre-fork servers: init once per worker
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires os.fork")
def test_init_in_each_forked_worker_gives_distinct_identity_and_process_metrics() -> None:
    from opentelemetry.instrumentation.system_metrics import SystemMetricsInstrumentor

    def run_worker(write_fd: int) -> None:
        try:
            _patched_integrations.clear()
            worker = StructSDK()
            _init(worker, auto_instrument=True)
            assert worker._tracer_provider is not None
            instrumentor = SystemMetricsInstrumentor.__new__(SystemMetricsInstrumentor)
            report = {
                "pid": os.getpid(),
                "instance": worker._tracer_provider.resource.attributes["service.instance.id"],
                "metrics_pid": instrumentor._proc.pid,
            }
            os.write(write_fd, json.dumps(report).encode())
        finally:
            os._exit(0)

    reports = []
    for _ in range(2):
        read_fd, write_fd = os.pipe()
        child = os.fork()
        if child == 0:
            os.close(read_fd)
            run_worker(write_fd)
        os.close(write_fd)
        ready, _, _ = select.select([read_fd], [], [], 30)
        data = os.read(read_fd, 65536) if ready else b""
        os.close(read_fd)
        if not ready:
            os.kill(child, signal.SIGKILL)
        os.waitpid(child, 0)
        assert data, "forked worker produced no report"
        reports.append(json.loads(data))

    assert reports[0]["instance"] != reports[1]["instance"]
    for report in reports:
        assert report["metrics_pid"] == report["pid"]


def test_exporting_from_a_process_forked_after_init_logs_one_hint(sdk: StructSDK) -> None:
    _init(sdk, auto_instrument=False)

    read_fd, write_fd = os.pipe()
    child = os.fork()
    if child == 0:
        try:
            os.close(read_fd)
            hints: list[str] = []

            class _Collect(logging.Handler):
                def emit(self, record: logging.LogRecord) -> None:
                    if record.name.startswith("struct_sdk") and record.levelno == logging.INFO:
                        hints.append(record.getMessage())

            handler = _Collect()
            logging.getLogger("struct_sdk").addHandler(handler)
            logging.getLogger("struct_sdk").setLevel(logging.INFO)
            # The hint is once per process; another test's leftover batch
            # processor may already have exported in this child.
            core._fork_hint_logged = False
            for _ in range(2):
                with sdk.get_tracer().start_as_current_span("inherited-provider-export"):
                    pass
                assert sdk._tracer_provider is not None
                sdk._tracer_provider.force_flush()
            os.write(write_fd, json.dumps({"hints": [h for h in hints if "post_fork" in h]}).encode())
        except BaseException:
            import traceback

            os.write(write_fd, json.dumps({"error": traceback.format_exc()}).encode())
        finally:
            os._exit(0)
    os.close(write_fd)
    ready, _, _ = select.select([read_fd], [], [], 30)
    data = os.read(read_fd, 65536) if ready else b""
    os.close(read_fd)
    if not ready:
        os.kill(child, signal.SIGKILL)
    os.waitpid(child, 0)

    report = json.loads(data or b"{}")
    assert "error" not in report, report.get("error")
    assert len(report["hints"]) == 1
    assert str(os.getpid()) in report["hints"][0]


# ---------------------------------------------------------------------------
# Temporal
# ---------------------------------------------------------------------------


def test_temporal_telemetry_config_routes_core_metrics_to_struct(sdk: StructSDK) -> None:
    from temporalio.runtime import OpenTelemetryConfig, OpenTelemetryMetricTemporality

    sdk.init(
        ingest_key="pk-live",
        service_name="billing-worker",
        environment="production",
        endpoint="https://ingest.example/",
    )

    config = struct_temporal.telemetry_config(sdk=sdk, global_tags={"region": "wus"})

    assert isinstance(config.metrics, OpenTelemetryConfig)
    assert config.metrics.url == "https://ingest.example/v1/metrics"
    assert config.metrics.headers == {"x-struct-ingest-key": "pk-live"}
    assert config.metrics.http is True
    assert config.metrics.durations_as_seconds is True
    assert config.metrics.metric_temporality == OpenTelemetryMetricTemporality.DELTA
    instance_id = sdk._tracer_provider.resource.attributes["service.instance.id"]  # type: ignore[union-attr]
    assert dict(config.global_tags) == {
        "service.name": "billing-worker",
        "deployment.environment": "production",
        "deployment.environment.name": "production",
        "service.instance.id": instance_id,
        "region": "wus",
    }
    assert config.attach_service_name is False


@pytest.mark.parametrize(
    ("given", "standard", "deprecated"),
    [
        ({"deployment.environment": "staging"}, "staging", "staging"),
        ({"deployment.environment.name": "staging"}, "staging", "staging"),
        ({"deployment.environment.name": "staging", "deployment.environment": "prod"}, "staging", "prod"),
        ({"deployment.environment.name": "", "deployment.environment": "staging"}, "staging", "staging"),
        ({"deployment.environment.name": "staging", "deployment.environment": ""}, "staging", "staging"),
        ({"deployment.environment.name": "", "deployment.environment": ""}, "production", "production"),
    ],
)
def test_temporal_tags_let_a_callers_environment_fill_the_other_key(
    sdk: StructSDK, given: dict[str, str], standard: str, deprecated: str
) -> None:
    """Conditions read the standard key first, so the SDK's own environment beside a caller's
    override would be what they see."""
    pytest.importorskip("temporalio")
    sdk.init(ingest_key="pk-live", service_name="billing-worker", environment="production", endpoint="https://ingest.example/")

    tags = dict(struct_temporal.telemetry_config(sdk=sdk, global_tags=given).global_tags)

    assert tags["deployment.environment.name"] == standard
    assert tags["deployment.environment"] == deprecated


def test_temporal_telemetry_config_before_init_leaves_metrics_off(sdk: StructSDK) -> None:
    assert struct_temporal.telemetry_config(sdk=sdk).metrics is None


def test_temporal_core_keeps_failed_metric_exports_off_the_console(sdk: StructSDK) -> None:
    from temporalio.runtime import LoggingConfig

    _init(sdk)

    config = struct_temporal.telemetry_config(sdk=sdk)

    assert config.logging is not None
    log_filter = config.logging.filter
    assert isinstance(log_filter, str)
    default_filter = LoggingConfig.default.filter
    assert log_filter.startswith(
        default_filter if isinstance(default_filter, str) else default_filter.formatted()
    )
    assert "temporalio_common::telemetry::otel::metric_export=off" in log_filter
    assert "temporal_sdk_core::telemetry::otel=off" in log_filter


def test_temporal_core_logs_go_to_the_temporalio_core_logger(sdk: StructSDK) -> None:
    _init(sdk)

    config = struct_temporal.telemetry_config(sdk=sdk)

    assert config.logging is not None and config.logging.forwarding is not None
    assert config.logging.forwarding.logger is logging.getLogger("temporalio.core")


def test_turning_core_log_forwarding_off_keeps_core_logs_on_the_console(sdk: StructSDK) -> None:
    _init(sdk)

    config = struct_temporal.telemetry_config(sdk=sdk, forward_core_logs=False)

    assert config.logging is not None and config.logging.forwarding is None
    assert isinstance(config.logging.filter, str)
    assert "temporalio_common::telemetry::otel::metric_export=off" in config.logging.filter


def test_temporal_logging_config_works_without_init_for_a_hosts_own_telemetry_config(sdk: StructSDK) -> None:
    core_logger = logging.getLogger("struct.test.host_core")

    config = struct_temporal.logging_config(core_logger=core_logger)

    assert config.forwarding is not None and config.forwarding.logger is core_logger
    assert isinstance(config.filter, str)
    assert "temporalio_common::telemetry::otel::metric_export=off" in config.filter


class _ListHandler(logging.Handler):
    def __init__(self, records: list[logging.LogRecord]) -> None:
        super().__init__()
        self.records = records

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)


def test_a_forwarded_core_log_reaches_python_logging_without_cores_object(sdk: StructSDK) -> None:
    import dataclasses
    import time

    from temporalio.runtime import Runtime

    _init(sdk)
    records: list[logging.LogRecord] = []
    core_logger = logging.getLogger("struct.test.temporal_core")
    core_logger.setLevel(logging.INFO)
    handler = _ListHandler(records)
    core_logger.addHandler(handler)
    config = struct_temporal.telemetry_config(sdk=sdk, core_logger=core_logger)
    assert config.logging is not None
    # Core's test hook writes at INFO, below the default WARN: let INFO through
    # for this check, with metrics off so nothing is exported.
    runtime = Runtime(
        telemetry=dataclasses.replace(config, logging=dataclasses.replace(config.logging, filter="INFO"), metrics=None)
    )
    try:
        runtime._core_runtime.write_test_info_log("info log", "extra")
        deadline = time.monotonic() + 10
        while not any("info log" in r.getMessage() for r in records) and time.monotonic() < deadline:
            time.sleep(0.05)
    finally:
        core_logger.removeHandler(handler)

    [record] = [r for r in records if "info log" in r.getMessage()]
    assert record.name == "struct.test.temporal_core"
    assert record.getMessage().startswith("[sdk_core::")
    assert "temporal_log" not in record.__dict__


def test_a_forwarded_core_log_reaches_the_apps_handler_once_without_a_stderr_copy(
    sdk: StructSDK, capsys: pytest.CaptureFixture[str]
) -> None:
    import time

    _init(sdk)  # owned mode: Struct's bridge is the root logger's only handler
    records: list[logging.LogRecord] = []
    core_logger = logging.getLogger("temporalio.core")
    handler = _ListHandler(records)
    core_logger.addHandler(handler)
    config = struct_temporal.telemetry_config(sdk=sdk)
    assert config.logging is not None and config.logging.forwarding is not None
    # The entry Core's log buffer hands Temporal's forwarder, at WARN: the level
    # at which logging's own stderr fallback would print.
    entry = types.SimpleNamespace(
        level=logging.WARNING,
        target="temporalio_sdk_core::worker::workflow",
        message="Failing workflow task",
        fields={"run_id": "r1"},
        time=time.time(),
    )
    try:
        config.logging.forwarding._on_logs([entry])
    finally:
        core_logger.removeHandler(handler)

    assert [r.name for r in records] == ["temporalio.core"]
    assert records[0].getMessage().startswith("[sdk_core::temporalio_sdk_core::worker::workflow] Failing workflow task")
    assert "Failing workflow task" not in capsys.readouterr().err


class _RaisingSpanProcessor(SpanProcessor):
    def on_start(self, span: Any, parent_context: Any = None) -> None:
        raise RuntimeError("host span processor on_start")

    def on_end(self, span: Any) -> None:
        raise RuntimeError("host span processor on_end")


class _NextClientInterceptor:
    def __init__(self, error: Optional[Exception] = None) -> None:
        self.error = error
        self.calls = 0

    async def start_workflow(self, input: Any) -> str:
        self.calls += 1
        if self.error is not None:
            raise self.error
        return "workflow-handle"


@pytest.mark.asyncio
async def test_temporal_calls_survive_a_failing_span_processor(
    sdk: StructSDK, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk, auto_instrument=True)
    assert sdk._tracer_provider is not None
    sdk._tracer_provider.add_span_processor(_RaisingSpanProcessor())
    interceptor = struct_temporal.tracing_interceptor(sdk=sdk)
    caplog.set_level(logging.DEBUG)

    def start_input() -> Any:
        return types.SimpleNamespace(workflow="Charge", id="wf-1", start_signal=None, headers={})

    ok = _NextClientInterceptor()
    assert await interceptor.intercept_client(ok).start_workflow(start_input()) == "workflow-handle"  # type: ignore[arg-type]
    assert ok.calls == 1

    declined = _NextClientInterceptor(error=ValueError("card declined"))
    with pytest.raises(ValueError, match="card declined"):
        await interceptor.intercept_client(declined).start_workflow(start_input())  # type: ignore[arg-type]
    assert declined.calls == 1
    assert _warnings_or_worse(caplog) == []


def test_temporal_tracing_interceptor_emits_on_struct_provider(
    sdk: StructSDK, captured: _Captured
) -> None:
    _init(sdk, auto_instrument=False)

    interceptor = struct_temporal.tracing_interceptor(sdk=sdk)
    with interceptor.tracer.start_as_current_span("RunActivity:charge_card"):
        pass
    _flush(sdk)

    assert "RunActivity:charge_card" in captured.span_names()
    assert isinstance(trace.get_tracer_provider(), trace.ProxyTracerProvider)


def test_temporal_tracing_interceptor_before_init_is_noop(sdk: StructSDK) -> None:
    interceptor = struct_temporal.tracing_interceptor(sdk=sdk)

    assert isinstance(interceptor.tracer, trace.NoOpTracer)
