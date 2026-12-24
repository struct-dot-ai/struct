"""Google Cloud client operations (``struct_sdk.gcp``).

Real Google clients against in-process fake services, so the clients' own
transports, retry wrappers and native OpenTelemetry code all run:

* gRPC (GAPIC) clients — Cloud Monitoring here; Cloud Logging, Secret Manager
  and Pub/Sub share the same generated transport — talk TLS to a local
  ``grpc.server`` through ``google.api_core.grpc_helpers.create_channel``, the
  production channel path. Released GAPIC clients emit no OpenTelemetry spans
  of their own, so ``gcp.instrument()`` adds one CLIENT span per unary RPC
  attempt with Struct's own interceptor; streaming RPCs pass through untouched.
* BigQuery (REST) talks HTTP to a local server. google-cloud-bigquery emits
  its own operation spans whenever ``opentelemetry-instrumentation`` is
  importable; Struct adds nothing to it.

Contracts covered here:

* Attach mode (host providers, the default for Struct's own server) traces no
  GAPIC call until the app calls ``gcp.instrument()``; afterwards each attempt
  is one CLIENT span under the caller's span, on the host's provider, copied
  to Struct, with the W3C trace context sent to the service.
* Retries are sibling attempt spans; Google's exceptions reach the caller
  unchanged; deadlines and asyncio cancellation end every span once.
* Exactly one span per attempt whether contrib's gRPC instrumentation (owned
  mode's ``grpc_client``) was turned on before or after ``gcp.instrument()``.
* Opt-outs: OTEL_PYTHON_DISABLED_INSTRUMENTATIONS=gcp,
  OTEL_PYTHON_GRPC_EXCLUDED_SERVICES, an explicit transport channel, ddtrace.
* Broken telemetry (span start, the host's propagator) never raises into the
  call, which runs exactly once with the app's metadata, repeated keys
  included; the host's propagator decides the headers. Missing packages never
  raise or log at WARNING or above; a dead Struct endpoint changes neither the
  app's result nor the host's own export.
* Serving model: a FastAPI SSE stream disconnected mid-stream ends every span.
* BigQuery: Google's operation spans wrap the HTTP attempt spans beneath them
  and carry no query text.
"""

from __future__ import annotations

import asyncio
import datetime
import json
import logging
import sys
import threading
import time
from concurrent import futures
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Iterator, Optional, Sequence

import grpc
import pytest
from google.api_core import exceptions as google_exceptions
from google.api_core import grpc_helpers, grpc_helpers_async
from google.auth.credentials import AnonymousCredentials
from google.cloud import bigquery, monitoring_v3
from google.cloud.monitoring_v3.services.metric_service import transports
from opentelemetry import trace
from opentelemetry.instrumentation.grpc import GrpcAioInstrumentorClient, GrpcInstrumentorClient
from opentelemetry.instrumentation.requests import RequestsInstrumentor
from opentelemetry.propagators.textmap import TextMapPropagator
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

from struct_sdk import core
from struct_sdk.core import StructSDK, _patched_integrations

_PROJECT = "projects/acme-prod"
# Semantic-convention span names ({rpc.service}/{rpc.method}); contrib's own
# instrumentor, which owned mode turns on, keeps a leading slash.
_LIST_TIME_SERIES = "google.monitoring.v3.MetricService/ListTimeSeries"
_GET_DESCRIPTOR = "google.monitoring.v3.MetricService/GetMetricDescriptor"
_CONTRIB_LIST_TIME_SERIES = "/" + _LIST_TIME_SERIES


# --------------------------------------------------------------------- setup


@pytest.fixture(autouse=True)
def _repatch_ai_integrations_per_test() -> None:
    _patched_integrations.clear()


@pytest.fixture()
def gcp() -> Iterator[Any]:
    """``struct_sdk.gcp``, imported per test and undone afterwards."""
    from struct_sdk import gcp as module

    yield module
    module.uninstrument()


@pytest.fixture(autouse=True)
def _undo_grpc_instrumentation() -> Iterator[None]:
    yield
    for instrumentor in (GrpcInstrumentorClient, GrpcAioInstrumentorClient):
        shared = instrumentor.__new__(instrumentor)
        if shared.is_instrumented_by_opentelemetry:
            shared.uninstrument()
    try:
        from struct_sdk import gcp as module
    except ImportError:
        return
    module.uninstrument()


class _Spans(SpanExporter):
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.spans: list[ReadableSpan] = []

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self.lock:
            self.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def named(self, name: str) -> list[ReadableSpan]:
        with self.lock:
            return [s for s in self.spans if s.name == name]

    def grpc(self) -> list[ReadableSpan]:
        with self.lock:
            return [
                s for s in self.spans if s.kind == SpanKind.CLIENT and s.attributes.get("rpc.system") == "grpc"
            ]

    def get(self, name: str) -> ReadableSpan:
        (span,) = self.named(name)
        return span


@pytest.fixture()
def host() -> tuple[TracerProvider, _Spans]:
    """The host's own OpenTelemetry setup, as Azure Monitor's distro leaves it."""
    exporter = _Spans()
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    trace.set_tracer_provider(provider)
    return provider, exporter


@pytest.fixture()
def struct_spans(monkeypatch: pytest.MonkeyPatch) -> _Spans:
    """What Struct's OTLP span exporter was asked to send."""
    sent = _Spans()
    monkeypatch.setattr(
        core.OTLPSpanExporter, "export", lambda self, spans, *a, **k: sent.export(spans)
    )
    return sent


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(
        ingest_key="pk-test",
        service_name="monitor-worker",
        environment="test",
        endpoint="http://localhost:4318",
        **kwargs,
    )


def _flush(sdk: StructSDK) -> None:
    for provider in (sdk._tracer_provider, trace.get_tracer_provider()):
        flush = getattr(provider, "force_flush", None)
        if flush is not None:
            flush()


def _warnings_or_worse(caplog: pytest.LogCaptureFixture) -> list[logging.LogRecord]:
    return [r for r in caplog.records if r.levelno >= logging.WARNING]


# ------------------------------------------------------- fake Cloud Monitoring


@pytest.fixture(scope="session")
def tls() -> tuple[bytes, bytes]:
    return _self_signed_localhost()


def _self_signed_localhost() -> tuple[bytes, bytes]:
    """A throwaway self-signed certificate for localhost (cert, key)."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(minutes=5))
        .not_valid_after(now + datetime.timedelta(hours=1))
        .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost")]), critical=False)
        .sign(key, hashes.SHA256())
    )
    return (
        cert.public_bytes(serialization.Encoding.PEM),
        key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        ),
    )


class _FakeMonitoring:
    """Cloud Monitoring's MetricService on a local TLS gRPC server.

    ``ListTimeSeries`` plays the scripted outcomes in ``outcomes`` (then OK);
    ``GetMetricDescriptor`` always answers NOT_FOUND.
    """

    def __init__(self, cert: bytes, key: bytes) -> None:
        self.cert = cert
        self.outcomes: list[Any] = []
        self.metadata: list[dict[str, str]] = []
        self.raw_metadata: list[list[tuple[str, str]]] = []
        self.released = threading.Event()
        self.cancelled_by_client = threading.Event()
        self.server = grpc.server(futures.ThreadPoolExecutor(max_workers=8))
        handlers = {
            "ListTimeSeries": grpc.unary_unary_rpc_method_handler(
                self._list_time_series,
                request_deserializer=monitoring_v3.ListTimeSeriesRequest.deserialize,
                response_serializer=monitoring_v3.ListTimeSeriesResponse.serialize,
            ),
            "GetMetricDescriptor": grpc.unary_unary_rpc_method_handler(
                self._get_metric_descriptor,
                request_deserializer=monitoring_v3.GetMetricDescriptorRequest.deserialize,
                response_serializer=lambda m: b"",
            ),
        }
        watch = {
            "Watch": grpc.unary_stream_rpc_method_handler(
                self._watch, request_deserializer=bytes, response_serializer=bytes
            )
        }
        self.server.add_generic_rpc_handlers(
            (
                grpc.method_handlers_generic_handler("google.monitoring.v3.MetricService", handlers),
                grpc.method_handlers_generic_handler("google.example.v1.Streams", watch),
            )
        )
        port = self.server.add_secure_port(
            "localhost:0", grpc.ssl_server_credentials([(key, cert)])
        )
        self.target = f"localhost:{port}"
        self.server.start()

    def _record(self, context: grpc.ServicerContext) -> None:
        received = [(item.key, item.value) for item in context.invocation_metadata()]
        self.raw_metadata.append(received)
        self.metadata.append(dict(received))

    def _list_time_series(self, request: Any, context: grpc.ServicerContext) -> Any:
        self._record(context)
        outcome = self.outcomes.pop(0) if self.outcomes else "ok"
        if outcome == "hang":
            deadline = time.monotonic() + 5
            while not self.released.wait(0.01) and time.monotonic() < deadline:
                if not context.is_active():
                    self.cancelled_by_client.set()
                    break
        elif isinstance(outcome, grpc.StatusCode):
            context.abort(outcome, f"scripted {outcome.name}")
        series = monitoring_v3.TimeSeries(metric={"type": "custom.googleapis.com/queue_depth"})
        return monitoring_v3.ListTimeSeriesResponse(time_series=[series])

    def _get_metric_descriptor(self, request: Any, context: grpc.ServicerContext) -> Any:
        self._record(context)
        context.abort(grpc.StatusCode.NOT_FOUND, "Could not find descriptor for queue_depth")

    def _watch(self, request: bytes, context: grpc.ServicerContext) -> Iterator[bytes]:
        self._record(context)
        for i in range(3):
            yield f"event-{i}".encode()
            if self.released.wait(0.05):
                return

    def transport(self) -> transports.MetricServiceGrpcTransport:
        return transports.MetricServiceGrpcTransport(
            host=self.target,
            credentials=AnonymousCredentials(),
            ssl_channel_credentials=grpc.ssl_channel_credentials(root_certificates=self.cert),
        )

    def client(self) -> monitoring_v3.MetricServiceClient:
        return monitoring_v3.MetricServiceClient(transport=self.transport())

    def async_client(self) -> monitoring_v3.MetricServiceAsyncClient:
        transport = transports.MetricServiceGrpcAsyncIOTransport(
            host=self.target,
            credentials=AnonymousCredentials(),
            ssl_channel_credentials=grpc.ssl_channel_credentials(root_certificates=self.cert),
        )
        return monitoring_v3.MetricServiceAsyncClient(transport=transport)

    def stop(self) -> None:
        self.released.set()
        self.server.stop(grace=None)


@pytest.fixture()
def monitoring(tls: tuple[bytes, bytes]) -> Iterator[_FakeMonitoring]:
    fake = _FakeMonitoring(*tls)
    yield fake
    fake.stop()
    _clients.clear()


def _list_time_series(client: monitoring_v3.MetricServiceClient, **kwargs: Any) -> list[str]:
    """The call Struct's GCP monitor provider makes, materialized like it does."""
    pager = client.list_time_series(
        request={
            "name": _PROJECT,
            "filter": 'metric.type = "custom.googleapis.com/queue_depth"',
            "interval": {"end_time": {"seconds": int(time.time())}},
            "view": monitoring_v3.ListTimeSeriesRequest.TimeSeriesView.FULL,
        },
        **kwargs,
    )
    return [series.metric.type for series in pager]


def _fast_retry() -> Any:
    from google.api_core import retry

    return retry.Retry(
        predicate=retry.if_exception_type(google_exceptions.ServiceUnavailable),
        initial=0.01,
        maximum=0.02,
        timeout=5,
    )


def _assert_attempt_span(span: ReadableSpan, status_code: int) -> None:
    assert span.kind == SpanKind.CLIENT
    assert span.attributes["rpc.system"] == "grpc"
    assert span.attributes["rpc.service"] == "google.monitoring.v3.MetricService"
    assert span.attributes["rpc.method"] == "ListTimeSeries"
    assert span.attributes["rpc.grpc.status_code"] == status_code


# ----------------------------------------------- gRPC: the attach-mode gap


def test_attach_mode_alone_traces_no_gapic_call(
    host: tuple[TracerProvider, _Spans], struct_spans: _Spans, monitoring: _FakeMonitoring
) -> None:
    """The gap gcp.instrument() closes: with the host owning the providers,
    struct.init() instruments nothing and released GAPIC clients
    emit no spans of their own."""
    sdk = StructSDK()
    _init(sdk)
    _, host_spans = host

    assert _list_time_series(monitoring.client()) == ["custom.googleapis.com/queue_depth"]
    _flush(sdk)

    assert host_spans.grpc() == []
    assert struct_spans.grpc() == []


def test_attach_mode_gapic_call_is_one_client_span_under_the_callers_span(
    gcp: Any, host: tuple[TracerProvider, _Spans], struct_spans: _Spans, monitoring: _FakeMonitoring
) -> None:
    sdk = StructSDK()
    _init(sdk)
    _, host_spans = host
    assert gcp.instrument() is True
    client = monitoring.client()

    async def evaluate_monitor() -> list[str]:
        with trace.get_tracer("monitor.app").start_as_current_span("evaluate-monitor"):
            # Struct's server runs the sync clients exactly like this.
            return await asyncio.to_thread(_list_time_series, client)

    assert asyncio.run(evaluate_monitor()) == ["custom.googleapis.com/queue_depth"]
    _flush(sdk)

    (attempt,) = host_spans.grpc()
    assert attempt.name == _LIST_TIME_SERIES
    _assert_attempt_span(attempt, status_code=0)
    assert attempt.attributes["server.address"] == "localhost"
    assert attempt.attributes["server.port"] == int(monitoring.target.rsplit(":", 1)[1])
    assert attempt.instrumentation_scope is not None
    assert attempt.instrumentation_scope.name == "struct_sdk.gcp"
    assert attempt.status.status_code == StatusCode.UNSET
    parent = host_spans.get("evaluate-monitor")
    assert attempt.parent is not None and attempt.parent.span_id == parent.context.span_id
    assert attempt.context.trace_id == parent.context.trace_id
    # The host's provider owns the span; Struct gets the same span.
    assert [s.context.span_id for s in struct_spans.grpc()] == [attempt.context.span_id]
    # The service receives the attempt's W3C trace context.
    (sent,) = monitoring.metadata
    assert sent["traceparent"].split("-")[2] == f"{attempt.context.span_id:016x}"
    # Nothing from the request or response payload is recorded.
    recorded = json.dumps({k: str(v) for k, v in attempt.attributes.items()})
    assert "queue_depth" not in recorded and "acme-prod" not in recorded


def test_retried_attempts_are_sibling_spans_and_the_result_is_unchanged(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    gcp.instrument()
    client = monitoring.client()
    monitoring.outcomes = [grpc.StatusCode.UNAVAILABLE]

    with trace.get_tracer("monitor.app").start_as_current_span("evaluate-monitor") as parent:
        result = _list_time_series(client, retry=_fast_retry())

    assert result == ["custom.googleapis.com/queue_depth"]
    failed, succeeded = sorted(host_spans.grpc(), key=lambda s: s.start_time or 0)
    _assert_attempt_span(failed, status_code=grpc.StatusCode.UNAVAILABLE.value[0])
    assert failed.status.status_code == StatusCode.ERROR
    _assert_attempt_span(succeeded, status_code=0)
    for attempt in (failed, succeeded):
        assert attempt.parent is not None
        assert attempt.parent.span_id == parent.get_span_context().span_id
    assert len(monitoring.metadata) == 2


def test_google_errors_reach_the_caller_unchanged(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _, host_spans = host
    client = monitoring.client()
    with pytest.raises(google_exceptions.NotFound) as untraced:
        client.get_metric_descriptor(name=f"{_PROJECT}/metricDescriptors/queue_depth")

    gcp.instrument()
    client = monitoring.client()
    with caplog.at_level(logging.DEBUG):
        with pytest.raises(google_exceptions.NotFound) as traced:
            client.get_metric_descriptor(name=f"{_PROJECT}/metricDescriptors/queue_depth")

    assert type(traced.value) is type(untraced.value)
    assert traced.value.message == untraced.value.message
    (attempt,) = host_spans.grpc()
    assert attempt.name == _GET_DESCRIPTOR
    assert attempt.attributes["rpc.grpc.status_code"] == grpc.StatusCode.NOT_FOUND.value[0]
    assert attempt.status.status_code == StatusCode.ERROR
    assert attempt.end_time is not None
    assert _warnings_or_worse(caplog) == []


def test_a_deadline_ends_the_attempt_span_and_raises_unchanged(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    gcp.instrument()
    client = monitoring.client()
    monitoring.outcomes = ["hang"]

    with pytest.raises(google_exceptions.DeadlineExceeded):
        _list_time_series(client, retry=None, timeout=0.2)

    (attempt,) = host_spans.grpc()
    assert attempt.attributes["rpc.grpc.status_code"] == grpc.StatusCode.DEADLINE_EXCEEDED.value[0]
    assert attempt.status.status_code == StatusCode.ERROR


def test_concurrent_calls_keep_their_own_parents(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    gcp.instrument()
    client = monitoring.client()
    tracer = trace.get_tracer("monitor.app")

    async def evaluate(name: str) -> None:
        with tracer.start_as_current_span(name):
            await asyncio.to_thread(_list_time_series, client)

    async def both() -> None:
        await asyncio.gather(*(evaluate(f"monitor-{i}") for i in range(6)))

    asyncio.run(both())

    attempts = host_spans.grpc()
    assert len(attempts) == 6
    parents = {host_spans.get(f"monitor-{i}").context.span_id: f"monitor-{i}" for i in range(6)}
    assert sorted(parents[a.parent.span_id] for a in attempts if a.parent) == sorted(parents.values())


# ------------------------------------------------- gRPC: asyncio clients


def test_async_gapic_client_is_traced_under_the_awaiting_span(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    gcp.instrument()

    async def evaluate() -> list[str]:
        client = monitoring.async_client()
        with trace.get_tracer("monitor.app").start_as_current_span("evaluate-monitor"):
            pager = await client.list_time_series(
                request={
                    "name": _PROJECT,
                    "filter": 'metric.type = "custom.googleapis.com/queue_depth"',
                    "interval": {"end_time": {"seconds": int(time.time())}},
                }
            )
            return [series.metric.type async for series in pager]

    assert asyncio.run(evaluate()) == ["custom.googleapis.com/queue_depth"]

    (attempt,) = host_spans.grpc()
    _assert_attempt_span(attempt, status_code=0)
    assert attempt.parent is not None
    assert attempt.parent.span_id == host_spans.get("evaluate-monitor").context.span_id


def _cancel_mid_call(monitoring: _FakeMonitoring, caller: Optional[str] = None) -> None:
    """Cancel an async ListTimeSeries while the service is still answering."""
    monitoring.outcomes = ["hang"]

    async def call_then_cancel() -> None:
        client = monitoring.async_client()

        async def evaluate() -> None:
            request = {"name": _PROJECT, "filter": "x", "interval": {"end_time": {"seconds": 1}}}
            if caller is None:
                await client.list_time_series(request=request, retry=None)
                return
            with trace.get_tracer("monitor.app").start_as_current_span(caller):
                await client.list_time_series(request=request, retry=None)

        task = asyncio.ensure_future(evaluate())
        while not monitoring.metadata:
            await asyncio.sleep(0.01)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        # The service sees the cancellation itself, before it is released, as it
        # does without Struct.
        assert await asyncio.to_thread(monitoring.cancelled_by_client.wait, 3)
        monitoring.released.set()
        await asyncio.sleep(0.05)

    asyncio.run(call_then_cancel())


def test_cancelling_an_async_call_ends_its_span_once(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Contrib's grpc.aio interceptor (through 0.66b1) never ends a cancelled
    call's span; Struct's interceptor must."""
    _, host_spans = host
    gcp.instrument()

    # Not DEBUG: that turns on GAPIC's own logging interceptor, which awaits the
    # call itself and keeps a cancelled call running at the service, with or
    # without Struct.
    with caplog.at_level(logging.WARNING):
        _cancel_mid_call(monitoring, caller="evaluate-monitor")

    (attempt,) = host_spans.grpc()
    assert attempt.attributes["rpc.grpc.status_code"] == grpc.StatusCode.CANCELLED.value[0]
    assert attempt.status.status_code == StatusCode.ERROR
    caller = host_spans.get("evaluate-monitor")
    assert attempt.parent is not None and attempt.parent.span_id == caller.context.span_id
    # The caller's span is the caller's: ended by its own context manager.
    assert caller.attributes.get("rpc.grpc.status_code") is None
    assert not [r for r in caplog.records if "Failed to detach context" in r.getMessage()]
    # A second end() would log "Calling end() on an ended span" at WARNING.
    assert _warnings_or_worse(caplog) == []


def test_cancelling_an_untraced_async_call_leaves_the_callers_span_alone(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _, host_spans = host
    monkeypatch.setenv("OTEL_PYTHON_GRPC_EXCLUDED_SERVICES", "google.monitoring.v3.MetricService")
    gcp.instrument()

    with caplog.at_level(logging.WARNING):
        _cancel_mid_call(monitoring, caller="evaluate-monitor")

    assert host_spans.grpc() == []
    caller = host_spans.get("evaluate-monitor")
    assert caller.attributes.get("rpc.grpc.status_code") is None
    assert caller.status.description != "CancelledError"
    assert _warnings_or_worse(caplog) == []


def test_a_cancelled_request_awaiting_a_threaded_call_still_ends_the_span_once(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Struct's server pattern: a client disconnect cancels the task awaiting
    asyncio.to_thread(sync GAPIC call); the thread's call runs to completion."""
    _, host_spans = host
    gcp.instrument()
    client = monitoring.client()
    monitoring.outcomes = ["hang"]
    finished = threading.Event()

    def call() -> None:
        try:
            _list_time_series(client, retry=None)
        finally:
            finished.set()

    async def disconnect_mid_call() -> None:
        with trace.get_tracer("monitor.app").start_as_current_span("preview-request"):
            task = asyncio.ensure_future(asyncio.to_thread(call))
            while not monitoring.metadata:
                await asyncio.sleep(0.01)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        monitoring.released.set()

    with caplog.at_level(logging.DEBUG):
        asyncio.run(disconnect_mid_call())
        assert finished.wait(5)

    (attempt,) = host_spans.grpc()
    _assert_attempt_span(attempt, status_code=0)
    assert attempt.parent is not None
    assert attempt.parent.span_id == host_spans.get("preview-request").context.span_id
    assert _warnings_or_worse(caplog) == []


# ------------------------------------- gRPC: one span with other instrumentation


@pytest.mark.parametrize("generic_first", [True, False], ids=["generic-first", "gcp-first"])
def test_one_span_per_attempt_with_contribs_grpc_instrumentation_in_either_order(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring, generic_first: bool
) -> None:
    _, host_spans = host
    if generic_first:
        GrpcInstrumentorClient().instrument()
        gcp.instrument()
    else:
        gcp.instrument()
        GrpcInstrumentorClient().instrument()

    _list_time_series(monitoring.client())

    (attempt,) = host_spans.grpc()
    _assert_attempt_span(attempt, status_code=0)


def test_owned_mode_traces_gapic_calls_once_with_or_without_the_helper(
    gcp: Any, struct_spans: _Spans, monitoring: _FakeMonitoring
) -> None:
    """Owned mode turns on contrib's grpc_client for every channel;
    gcp.instrument() then adds nothing on top."""
    sdk = StructSDK()
    _init(sdk)
    assert GrpcInstrumentorClient.__new__(GrpcInstrumentorClient).is_instrumented_by_opentelemetry
    _list_time_series(monitoring.client())
    gcp.instrument()
    _list_time_series(monitoring.client())
    _flush(sdk)

    # Both calls are contrib's spans: the helper leaves channels to it.
    attempts = struct_spans.grpc()
    assert [a.name for a in attempts] == [_CONTRIB_LIST_TIME_SERIES, _CONTRIB_LIST_TIME_SERIES]


def test_a_second_instrument_call_adds_nothing_and_uninstrument_restores_google(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    originals = (grpc_helpers.create_channel, grpc_helpers_async.create_channel)
    assert gcp.instrument() is True
    assert gcp.instrument() is True

    _list_time_series(monitoring.client())
    assert len(host_spans.grpc()) == 1

    gcp.uninstrument()
    assert (grpc_helpers.create_channel, grpc_helpers_async.create_channel) == originals
    _list_time_series(monitoring.client())
    assert len(host_spans.grpc()) == 1


def test_instrument_still_reports_on_with_a_log_handler_that_raises(
    gcp: Any, failing_log_handler: Callable[..., None]
) -> None:
    failing_log_handler("struct_sdk", level=logging.INFO)  # It says at INFO that it is on.

    assert gcp.instrument() is True


def test_an_explicit_tracer_provider_gets_the_spans(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    own = _Spans()
    own_provider = TracerProvider()
    own_provider.add_span_processor(SimpleSpanProcessor(own))

    gcp.instrument(tracer_provider=own_provider)
    _list_time_series(monitoring.client())

    assert host_spans.grpc() == []
    assert [s.name for s in own.grpc()] == [_LIST_TIME_SERIES]


# ----------------------------------------------------------------- opt-outs


def test_otel_disabled_instrumentations_turns_the_helper_off(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _, host_spans = host
    monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", "requests, gcp")
    originals = (grpc_helpers.create_channel, grpc_helpers_async.create_channel)

    with caplog.at_level(logging.DEBUG):
        assert gcp.instrument() is False

    assert (grpc_helpers.create_channel, grpc_helpers_async.create_channel) == originals
    _list_time_series(monitoring.client())
    assert host_spans.grpc() == []
    assert [r for r in caplog.records if r.levelno >= logging.INFO] == []


def test_otel_disabled_instrumentations_wildcard_turns_the_helper_off(
    gcp: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", "*")
    assert gcp.instrument() is False


def test_excluded_grpc_services_are_not_traced(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, host_spans = host
    monkeypatch.setenv(
        "OTEL_PYTHON_GRPC_EXCLUDED_SERVICES", "google.logging.v2.LoggingServiceV2, google.monitoring.v3.MetricService"
    )
    gcp.instrument()

    assert _list_time_series(monitoring.client()) == ["custom.googleapis.com/queue_depth"]
    assert host_spans.grpc() == []
    assert len(monitoring.metadata) == 1


def test_a_transport_given_its_own_channel_is_left_alone(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    """Explicit client configuration wins: the helper traces the channels
    Google's own create_channel builds, never one the app passes in."""
    _, host_spans = host
    gcp.instrument()
    channel = grpc.secure_channel(
        monitoring.target, grpc.ssl_channel_credentials(root_certificates=monitoring.cert)
    )
    client = monitoring_v3.MetricServiceClient(
        transport=transports.MetricServiceGrpcTransport(channel=channel)
    )

    assert _list_time_series(client) == ["custom.googleapis.com/queue_depth"]
    assert host_spans.grpc() == []


def _fake_ddtrace(monkeypatch: pytest.MonkeyPatch, patched: set[str]) -> None:
    import types

    ddtrace = types.ModuleType("ddtrace")
    monkey = types.ModuleType("ddtrace._monkey")
    monkey._get_patched_modules = lambda: sorted(patched)  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "ddtrace", ddtrace)
    monkeypatch.setitem(sys.modules, "ddtrace._monkey", monkey)


def test_grpc_left_to_ddtrace_when_it_patches_grpc(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _, host_spans = host
    _fake_ddtrace(monkeypatch, {"grpc", "requests"})

    with caplog.at_level(logging.INFO, logger="struct_sdk"):
        assert gcp.instrument() is False

    _list_time_series(monitoring.client())
    assert host_spans.grpc() == []
    notes = [r.getMessage() for r in caplog.records if r.name.startswith("struct_sdk")]
    assert notes == [
        "Struct left Google Cloud gRPC clients to Datadog ddtrace, which instruments grpc, "
        "to avoid duplicate spans and conflicting trace headers."
    ]


def test_ddtrace_patching_grpc_after_the_helper_takes_the_new_channels(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """ddtrace.patch(grpc=True) after gcp.instrument(): channels created from
    then on are left to ddtrace, so no call gets two tracers' spans and headers."""
    _, host_spans = host
    assert gcp.instrument() is True
    _list_time_series(monitoring.client())
    assert len(host_spans.grpc()) == 1

    _fake_ddtrace(monkeypatch, {"grpc"})
    with caplog.at_level(logging.DEBUG):
        _list_time_series(monitoring.client())
        _list_time_series(monitoring.client())

    assert len(host_spans.grpc()) == 1
    assert [r for r in caplog.records if r.levelno >= logging.INFO and r.name.startswith("struct_sdk")] == []


# ---------------------------------------------- missing packages and faults


def test_contribs_grpc_instrumentation_is_not_needed(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _, host_spans = host
    monkeypatch.setitem(sys.modules, "opentelemetry.instrumentation.grpc", None)

    with caplog.at_level(logging.DEBUG):
        assert gcp.instrument() is True
        _list_time_series(monitoring.client())

    assert [s.name for s in host_spans.grpc()] == [_LIST_TIME_SERIES]
    assert _warnings_or_worse(caplog) == []


def test_the_module_imports_and_reports_off_without_grpc_installed() -> None:
    import subprocess

    probe = (
        "import sys; sys.modules['grpc'] = None; sys.modules['google.api_core.grpc_helpers'] = None\n"
        "from struct_sdk import gcp\n"
        "print(gcp.instrument())"
    )
    result = subprocess.run([sys.executable, "-c", probe], capture_output=True, text=True, timeout=60)
    assert (result.returncode, result.stdout.strip(), result.stderr) == (0, "False", "")


def test_without_google_api_core_grpc_support_the_helper_is_not_applicable(
    gcp: Any, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setitem(sys.modules, "google.api_core.grpc_helpers", None)

    with caplog.at_level(logging.DEBUG):
        assert gcp.instrument() is False

    assert [r for r in caplog.records if r.levelno >= logging.INFO] == []


def _call_sync_and_async(monitoring: _FakeMonitoring) -> None:
    assert _list_time_series(monitoring.client()) == ["custom.googleapis.com/queue_depth"]

    async def async_call() -> int:
        pager = await monitoring.async_client().list_time_series(
            request={"name": _PROJECT, "filter": "x", "interval": {"end_time": {"seconds": 1}}}
        )
        return len([s async for s in pager])

    assert asyncio.run(async_call()) == 1


def _use_propagator(monkeypatch: pytest.MonkeyPatch, propagator: Any) -> None:
    """The host's global propagator, restored after the test."""
    from opentelemetry import propagate

    monkeypatch.setattr(propagate, "get_global_textmap", lambda: propagator)


def test_a_failing_propagator_never_reaches_the_call(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The host's propagator raising while trace context is injected: each
    call still goes out exactly once, and its span still ends."""
    class Broken(TextMapPropagator):
        def inject(self, carrier: Any, context: Any = None, setter: Any = None) -> None:
            raise RuntimeError("propagator bug")

        def extract(self, carrier: Any, context: Any = None, getter: Any = None) -> Any:
            return context

        @property
        def fields(self) -> set[str]:
            return set()

    _use_propagator(monkeypatch, Broken())
    _, host_spans = host
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        _call_sync_and_async(monitoring)

    assert len(monitoring.metadata) == 2
    assert all("traceparent" not in sent for sent in monitoring.metadata)
    assert [s.attributes["rpc.grpc.status_code"] for s in host_spans.grpc()] == [0, 0]
    assert _warnings_or_worse(caplog) == []


def test_a_failing_span_start_never_reaches_the_call(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    from opentelemetry.sdk.trace import Tracer

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("tracer bug")

    monkeypatch.setattr(Tracer, "start_span", broken)
    _, host_spans = host
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        _call_sync_and_async(monitoring)

    assert len(monitoring.metadata) == 2
    assert host_spans.grpc() == []
    assert _warnings_or_worse(caplog) == []


def test_repeated_metadata_keys_reach_the_service(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    gcp.instrument()
    custom = [("x-custom", "one"), ("x-custom", "two")]

    _list_time_series(monitoring.client(), metadata=custom)

    async def async_call() -> None:
        pager = await monitoring.async_client().list_time_series(
            request={"name": _PROJECT, "filter": "x", "interval": {"end_time": {"seconds": 1}}},
            metadata=custom,
        )
        [s async for s in pager]

    asyncio.run(async_call())

    for received in monitoring.raw_metadata:
        assert [pair for pair in received if pair[0] == "x-custom"] == custom
        assert len([key for key, _ in received if key == "traceparent"]) == 1


def test_the_hosts_propagator_decides_the_headers(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from opentelemetry import trace as trace_api

    class B3Like(TextMapPropagator):
        def inject(self, carrier: Any, context: Any = None, setter: Any = None) -> None:
            span_context = trace_api.get_current_span(context).get_span_context()
            carrier["x-b3-spanid"] = f"{span_context.span_id:016x}"

        def extract(self, carrier: Any, context: Any = None, getter: Any = None) -> Any:
            return context

        @property
        def fields(self) -> set[str]:
            return {"x-b3-spanid"}

    _use_propagator(monkeypatch, B3Like())
    _, host_spans = host
    gcp.instrument()

    _list_time_series(monitoring.client())

    (sent,) = monitoring.metadata
    (attempt,) = host_spans.grpc()
    assert "traceparent" not in sent
    assert sent["x-b3-spanid"] == f"{attempt.context.span_id:016x}"


_clients: list[Any] = []


def _transport_call(monitoring: _FakeMonitoring, **kwargs: Any) -> Any:
    """A raw grpc.aio call from the GAPIC transport's own stub. The client is
    kept alive: a collected GAPIC client closes its channel."""
    client = monitoring.async_client()
    _clients.append(client)
    request = monitoring_v3.ListTimeSeriesRequest(name=_PROJECT, filter="x")
    return client._client._transport.list_time_series(request, **kwargs)


def test_a_timed_out_status_wait_leaves_the_rpc_running(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    """Waiting on the call with a timeout is the caller's business: as without
    Struct, the RPC keeps running and its span ends when it does."""
    _, host_spans = host
    gcp.instrument()
    monitoring.outcomes = ["hang"]

    async def wait_briefly_then_finish() -> Any:
        call = _transport_call(monitoring)
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(call.code(), 0.05)
        assert not monitoring.cancelled_by_client.is_set()
        monitoring.released.set()
        response = await call
        await asyncio.sleep(0.05)
        return response

    response = asyncio.run(wait_briefly_then_finish())

    assert [s.metric.type for s in response.time_series] == ["custom.googleapis.com/queue_depth"]
    (attempt,) = host_spans.grpc()
    assert attempt.attributes["rpc.grpc.status_code"] == 0


def test_an_app_cancelling_its_call_cancels_the_rpc_and_ends_the_span(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    _, host_spans = host
    gcp.instrument()
    monitoring.outcomes = ["hang"]

    async def cancel_the_call() -> None:
        call = _transport_call(monitoring)
        while not monitoring.metadata:
            await asyncio.sleep(0.01)
        assert call.cancel()
        assert await asyncio.to_thread(monitoring.cancelled_by_client.wait, 3)
        monitoring.released.set()
        await asyncio.sleep(0.05)

    asyncio.run(cancel_the_call())

    (attempt,) = host_spans.grpc()
    assert attempt.attributes["rpc.grpc.status_code"] == grpc.StatusCode.CANCELLED.value[0]


def test_time_remaining_on_gapic_calls_is_unchanged(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    """GAPIC's own logging interceptor already makes every async transport call
    an intercepted call, which has no time_remaining(); Struct changes nothing."""

    def remaining() -> str:
        async def read() -> str:
            call = _transport_call(monitoring, timeout=5)
            try:
                return f"{call.time_remaining():.0f}"
            except NotImplementedError:
                return "NotImplementedError"
            finally:
                call.cancel()

        return asyncio.run(read())

    without = remaining()
    gcp.instrument()
    assert remaining() == without


def test_invalid_propagator_fields_are_dropped_and_the_call_still_goes_out(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Valid HTTP but not gRPC: gRPC would fail the whole call with INTERNAL."""

    class Odd(TextMapPropagator):
        def inject(self, carrier: Any, context: Any = None, setter: Any = None) -> None:
            carrier["x-trace!"] = "a"
            carrier["grpc-reserved"] = "b"
            carrier["x-unicode"] = "caf\u00e9"
            carrier["x-control"] = "a\nb"
            carrier["x-good"] = "ok"

        def extract(self, carrier: Any, context: Any = None, getter: Any = None) -> Any:
            return context

        @property
        def fields(self) -> set[str]:
            return {"x-trace!", "grpc-reserved", "x-unicode", "x-control", "x-good"}

    _use_propagator(monkeypatch, Odd())
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        _call_sync_and_async(monitoring)

    assert len(monitoring.metadata) == 2
    for sent in monitoring.metadata:
        assert sent["x-good"] == "ok"
        assert not {"x-trace!", "grpc-reserved", "x-unicode", "x-control"} & set(sent)
    assert _warnings_or_worse(caplog) == []


def test_the_propagators_fields_replace_an_app_supplied_copy(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A caller that injected its own context into the metadata would otherwise
    have the service extract the caller's span, not this attempt's."""
    from opentelemetry import trace as trace_api

    class B3Like(TextMapPropagator):
        def inject(self, carrier: Any, context: Any = None, setter: Any = None) -> None:
            carrier["X-B3-SpanId"] = f"{trace_api.get_current_span(context).get_span_context().span_id:016x}"

        def extract(self, carrier: Any, context: Any = None, getter: Any = None) -> Any:
            return context

        @property
        def fields(self) -> set[str]:
            return {"X-B3-SpanId"}

    _use_propagator(monkeypatch, B3Like())
    _, host_spans = host
    gcp.instrument()

    _list_time_series(
        monitoring.client(),
        metadata=[("x-b3-spanid", "caller-span"), ("x-custom", "one"), ("x-custom", "two")],
    )

    (received,) = monitoring.raw_metadata
    (attempt,) = host_spans.grpc()
    assert [v for k, v in received if k == "x-b3-spanid"] == [f"{attempt.context.span_id:016x}"]
    assert [v for k, v in received if k == "x-custom"] == ["one", "two"]


def test_a_host_wrapper_installed_after_the_helper_survives_uninstrument(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    import functools

    _, host_spans = host
    original = grpc_helpers.create_channel
    gcp.instrument()
    calls: list[str] = []
    struct_layer = grpc_helpers.create_channel

    @functools.wraps(struct_layer)
    def host_wrapper(*args: Any, **kwargs: Any) -> Any:
        calls.append("host")
        return struct_layer(*args, **kwargs)

    grpc_helpers.create_channel = host_wrapper
    try:
        gcp.uninstrument()
        assert grpc_helpers.create_channel is host_wrapper
        _list_time_series(monitoring.client())
        assert calls == ["host"] and host_spans.grpc() == []

        assert gcp.instrument() is True  # re-enables Struct's layer, adds none
        _list_time_series(monitoring.client())
        assert calls == ["host", "host"] and len(host_spans.grpc()) == 1
    finally:
        gcp.uninstrument()
        grpc_helpers.create_channel = original


def _extracted_span_id(propagator: Any, received: list[tuple[str, str]]) -> int:
    """The parent a service using ``propagator`` would extract."""
    from opentelemetry import trace as trace_api

    carrier: dict[str, str] = {}
    for key, value in received:
        carrier.setdefault(key, value)
    return trace_api.get_current_span(propagator.extract(carrier)).get_span_context().span_id


@pytest.mark.parametrize("aio", [False, True], ids=["sync", "aio"])
def test_a_real_b3_propagator_replaces_the_callers_whole_b3_context(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    aio: bool,
) -> None:
    """B3 multi-header writes x-b3-* but reads the single b3 header first, and a
    stale x-b3-flags overrides x-b3-sampled: every B3 header the caller sent goes."""
    from opentelemetry.propagators.b3 import B3MultiFormat

    propagator = B3MultiFormat()
    _use_propagator(monkeypatch, propagator)
    _, host_spans = host
    gcp.instrument()
    stale = [
        ("b3", "80f198ee56343ba864fe8b2a57d3eff7-e457b5a2e4d86bd1-1"),
        ("x-b3-flags", "1"),
        ("x-custom", "one"),
        ("x-custom", "two"),
    ]

    if aio:
        async def call() -> None:
            pager = await monitoring.async_client().list_time_series(
                request={"name": _PROJECT, "filter": "x", "interval": {"end_time": {"seconds": 1}}},
                metadata=stale,
            )
            [s async for s in pager]

        asyncio.run(call())
    else:
        _list_time_series(monitoring.client(), metadata=stale)

    (received,) = monitoring.raw_metadata
    (attempt,) = host_spans.grpc()
    keys = [key for key, _ in received]
    assert "b3" not in keys and "x-b3-flags" not in keys
    assert [v for k, v in received if k == "x-custom"] == ["one", "two"]
    assert _extracted_span_id(propagator, received) == attempt.context.span_id


def test_a_stale_tracestate_is_dropped_when_the_attempt_has_none(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    gcp.instrument()

    _list_time_series(monitoring.client(), metadata=[("tracestate", "vendor=stale"), ("x-custom", "kept")])

    (sent,) = monitoring.metadata
    assert "tracestate" not in sent and sent["x-custom"] == "kept"
    (attempt,) = host[1].grpc()
    assert sent["traceparent"].split("-")[2] == f"{attempt.context.span_id:016x}"


def test_instrument_again_over_an_opaque_host_wrapper_traces_once_and_stops_on_uninstrument(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    """A host wrapper that closes over Struct's layer without exposing __wrapped__."""
    _, host_spans = host
    original = grpc_helpers.create_channel
    gcp.instrument()
    struct_layer = grpc_helpers.create_channel

    def opaque_host_wrapper(*args: Any, **kwargs: Any) -> Any:
        return struct_layer(*args, **kwargs)

    grpc_helpers.create_channel = opaque_host_wrapper
    try:
        gcp.instrument()
        _list_time_series(monitoring.client())
        assert len(host_spans.grpc()) == 1

        gcp.uninstrument()
        _list_time_series(monitoring.client())
        assert len(host_spans.grpc()) == 1
    finally:
        gcp.uninstrument()
        grpc_helpers.create_channel = original


def test_a_call_a_host_interceptor_already_awaited_still_ends_its_span(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    """grpc hands back a finished response wrapper, which takes no callbacks."""
    _, host_spans = host
    gcp.instrument()

    class AwaitingHostInterceptor(grpc.aio.UnaryUnaryClientInterceptor):
        async def intercept_unary_unary(self, continuation: Any, details: Any, request: Any) -> Any:
            call = await continuation(details, request)
            return await call

    async def call() -> Any:
        channel = grpc_helpers_async.create_channel(
            monitoring.target,
            credentials=AnonymousCredentials(),
            ssl_credentials=grpc.ssl_channel_credentials(root_certificates=monitoring.cert),
            interceptors=[AwaitingHostInterceptor()],
        )
        stub = channel.unary_unary(
            "/google.monitoring.v3.MetricService/ListTimeSeries",
            request_serializer=monitoring_v3.ListTimeSeriesRequest.serialize,
            response_deserializer=monitoring_v3.ListTimeSeriesResponse.deserialize,
        )
        response = await stub(monitoring_v3.ListTimeSeriesRequest(name=_PROJECT, filter="x"))
        await asyncio.sleep(0.05)
        await channel.close()
        return response

    assert len(asyncio.run(call()).time_series) == 1
    (attempt,) = host_spans.grpc()
    assert attempt.attributes["rpc.grpc.status_code"] == 0


def test_closing_a_loop_right_after_a_call_leaves_no_task_behind(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring
) -> None:
    import gc

    gcp.instrument()

    async def cancel_a_call() -> None:
        client = monitoring.async_client()
        started = len(monitoring.metadata)
        call = client._client._transport.list_time_series(
            monitoring_v3.ListTimeSeriesRequest(name=_PROJECT, filter="x")
        )
        while len(monitoring.metadata) == started:
            await asyncio.sleep(0.01)
        call.cancel()
        await client.transport.close()

    for _ in range(6):
        monitoring.outcomes.append("hang")
        loop = asyncio.new_event_loop()
        try:
            loop.run_until_complete(cancel_a_call())
        finally:
            loop.close()
    gc.collect()

    assert len(host[1].grpc()) == 6
    assert gcp._finishing == set()
    assert all(s.end_time is not None for s in host[1].grpc())


def test_upper_case_propagator_keys_are_sent_lower_case(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """AWS X-Ray's propagator writes X-Amzn-Trace-Id; gRPC rejects upper-case
    metadata keys, which would fail the call with INTERNAL."""

    class XRayLike(TextMapPropagator):
        def inject(self, carrier: Any, context: Any = None, setter: Any = None) -> None:
            carrier["X-Amzn-Trace-Id"] = "Root=1-00000000-000000000000000000000000"

        def extract(self, carrier: Any, context: Any = None, getter: Any = None) -> Any:
            return context

        @property
        def fields(self) -> set[str]:
            return {"X-Amzn-Trace-Id"}

    _use_propagator(monkeypatch, XRayLike())
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        _call_sync_and_async(monitoring)

    assert all(sent["x-amzn-trace-id"].startswith("Root=") for sent in monitoring.metadata)
    assert len(monitoring.metadata) == 2
    assert _warnings_or_worse(caplog) == []


def test_a_failing_status_annotation_still_ends_the_span(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    from opentelemetry.sdk.trace import Span as SdkSpan

    original = SdkSpan.set_attribute

    def broken(self: Any, key: str, value: Any) -> None:
        if key == "rpc.grpc.status_code":
            raise RuntimeError("attribute bug")
        original(self, key, value)

    monkeypatch.setattr(SdkSpan, "set_attribute", broken)
    _, host_spans = host
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        with pytest.raises(google_exceptions.NotFound):
            monitoring.client().get_metric_descriptor(name=f"{_PROJECT}/metricDescriptors/x")

    (attempt,) = host_spans.grpc()
    assert attempt.end_time is not None
    assert attempt.status.status_code == StatusCode.ERROR
    assert _warnings_or_worse(caplog) == []


def test_streaming_rpcs_pass_through_untouched(
    gcp: Any, host: tuple[TracerProvider, _Spans], monitoring: _FakeMonitoring, caplog: pytest.LogCaptureFixture
) -> None:
    """Streams keep grpc's own call object (cancel, code, metadata) and the
    caller's context; no span is made for them."""
    _, host_spans = host
    gcp.instrument()
    credentials = grpc.ssl_channel_credentials(root_certificates=monitoring.cert)
    tracer = trace.get_tracer("monitor.app")

    channel = grpc_helpers.create_channel(
        monitoring.target, credentials=AnonymousCredentials(), ssl_credentials=credentials
    )
    watch = channel.unary_stream("/google.example.v1.Streams/Watch")
    with caplog.at_level(logging.DEBUG):
        with tracer.start_as_current_span("tail") as caller:
            stream = watch(b"")
            assert trace.get_current_span() is caller
            assert next(stream) == b"event-0"
            stream.cancel()
            assert stream.code() == grpc.StatusCode.CANCELLED

        async def aio_tail() -> None:
            aio_channel = grpc_helpers_async.create_channel(
                monitoring.target, credentials=AnonymousCredentials(), ssl_credentials=credentials
            )
            call = aio_channel.unary_stream("/google.example.v1.Streams/Watch")(b"")
            assert [chunk async for chunk in call][:1] == [b"event-0"]
            await aio_channel.close()

        asyncio.run(aio_tail())
    channel.close()

    assert host_spans.grpc() == []
    assert not [r for r in caplog.records if "Failed to detach context" in r.getMessage()]
    assert _warnings_or_worse(caplog) == []


def test_a_dead_struct_endpoint_changes_neither_the_call_nor_the_hosts_export(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    monitoring: _FakeMonitoring,
    real_otlp_export: None,
    caplog: pytest.LogCaptureFixture,
) -> None:
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test",
        service_name="monitor-worker",
        endpoint="http://127.0.0.1:9",  # nothing listens
        shutdown_timeout_seconds=1.0,
    )
    _, host_spans = host
    gcp.instrument()

    with caplog.at_level(logging.DEBUG):
        assert _list_time_series(monitoring.client()) == ["custom.googleapis.com/queue_depth"]
        with pytest.raises(google_exceptions.NotFound):
            monitoring.client().get_metric_descriptor(name=f"{_PROJECT}/metricDescriptors/x")
        started = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - started

    assert [s.name for s in host_spans.grpc()] == [_LIST_TIME_SERIES, _GET_DESCRIPTOR]
    assert elapsed < 3.0
    assert _warnings_or_worse(caplog) == []


# ----------------------------------------------------- serving model


def test_fastapi_request_nests_its_gapic_call_under_the_server_span(
    gcp: Any, host: tuple[TracerProvider, _Spans], struct_spans: _Spans, monitoring: _FakeMonitoring
) -> None:
    """Struct's own server topology: Azure-style host providers, FastAPI
    instrumented by the host, a route that runs a sync GAPIC call in a thread."""
    import fastapi
    from fastapi.testclient import TestClient
    from opentelemetry.instrumentation.fastapi import FastAPIInstrumentor

    sdk = StructSDK()
    _init(sdk)
    gcp.instrument()
    _, host_spans = host
    app = fastapi.FastAPI()

    @app.get("/monitors/{monitor_id}/preview")
    async def preview(monitor_id: str) -> dict[str, int]:
        series = await asyncio.to_thread(_list_time_series, monitoring.client())
        return {"series": len(series)}

    FastAPIInstrumentor.instrument_app(app)
    try:
        with TestClient(app) as http:
            assert http.get("/monitors/m-1/preview").json() == {"series": 1}
    finally:
        FastAPIInstrumentor.uninstrument_app(app)
    _flush(sdk)

    (server,) = [s for s in host_spans.spans if s.kind == SpanKind.SERVER]
    (attempt,) = host_spans.grpc()
    assert attempt.parent is not None and attempt.parent.span_id == server.context.span_id
    assert attempt.context.span_id in {s.context.span_id for s in struct_spans.spans}


def test_an_sse_stream_disconnected_mid_stream_ends_every_span(
    gcp: Any,
    host: tuple[TracerProvider, _Spans],
    struct_spans: _Spans,
    monitoring: _FakeMonitoring,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A StreamingResponse that queries Monitoring for every event, cut off by
    the client after the first: the app's generator closes, each attempt span
    ended once under the SERVER span, no teardown errors."""
    import fastapi
    from fastapi.responses import StreamingResponse
    from opentelemetry.instrumentation.fastapi import FastAPIInstrumentor

    from tests.asgi_disconnect import stream_until_disconnect

    sdk = StructSDK()
    _init(sdk)
    gcp.instrument()
    _, host_spans = host
    app = fastapi.FastAPI()
    closed = threading.Event()

    @app.get("/monitors/live")
    async def live() -> StreamingResponse:
        client = monitoring.client()

        async def events() -> Any:
            try:
                for _ in range(20):
                    series = await asyncio.to_thread(_list_time_series, client)
                    yield f"data: {len(series)}\n\n"
                    await asyncio.sleep(0.01)
            finally:
                closed.set()

        return StreamingResponse(events(), media_type="text/event-stream")

    FastAPIInstrumentor.instrument_app(app)
    try:
        with caplog.at_level(logging.DEBUG):
            sent = asyncio.run(stream_until_disconnect(app, "/monitors/live", chunks_before_disconnect=1))
    finally:
        FastAPIInstrumentor.uninstrument_app(app)
    _flush(sdk)

    assert sent >= 1 and closed.is_set()
    (server,) = [s for s in host_spans.spans if s.kind == SpanKind.SERVER]
    attempts = host_spans.grpc()
    assert 1 <= len(attempts) < 20
    assert len({a.context.span_id for a in attempts}) == len(attempts)
    for attempt in attempts:
        assert attempt.end_time is not None
        assert attempt.parent is not None and attempt.parent.span_id == server.context.span_id
    assert {a.context.span_id for a in attempts} <= {s.context.span_id for s in struct_spans.spans}
    assert not [r for r in caplog.records if "Failed to detach context" in r.getMessage()]
    assert _warnings_or_worse(caplog) == []


# ------------------------------------------------------------- BigQuery REST


class _FakeBigQuery:
    """The BigQuery REST endpoints Struct's BigQuery client calls."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.scripted: list[int] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args: Any) -> None:
                pass

            def _answer(self) -> None:
                length = int(self.headers.get("content-length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                path = self.path.split("?")[0].removeprefix("/bigquery/v2")
                fake.calls.append((self.command, path))
                status, payload = fake.respond(self.command, path, body)
                data = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = _answer

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.endpoint = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def respond(self, method: str, path: str, body: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        if self.scripted:
            status = self.scripted.pop(0)
            reason = "backendError" if status >= 500 else "notFound"
            return status, {"error": {"code": status, "message": "scripted", "errors": [{"reason": reason}]}}
        ref = {"projectId": "acme-prod", "datasetId": "events", "tableId": "orders"}
        schema = {"fields": [{"name": "n", "type": "INTEGER"}]}
        if method == "POST" and path == "/projects/acme-prod/queries":
            return 200, {
                "kind": "bigquery#queryResponse",
                "jobComplete": True,
                "jobReference": {"projectId": "acme-prod", "jobId": "job-1", "location": "US"},
                "schema": schema,
                "rows": [{"f": [{"v": "1"}]}],
                "totalRows": "1",
            }
        if path == "/projects/acme-prod/datasets/events/tables":
            return 200, {"tables": [{"tableReference": ref, "type": "TABLE"}]}
        if path == "/projects/acme-prod/datasets/events/tables/orders":
            return 200, {"tableReference": ref, "schema": schema}
        return 404, {"error": {"code": 404, "message": f"no route {path}"}}

    def client(self) -> bigquery.Client:
        return bigquery.Client(
            project="acme-prod",
            credentials=AnonymousCredentials(),
            client_options={"api_endpoint": self.endpoint},
        )

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture()
def bq() -> Iterator[_FakeBigQuery]:
    fake = _FakeBigQuery()
    yield fake
    fake.stop()


@pytest.fixture()
def host_requests(host: tuple[TracerProvider, _Spans]) -> Iterator[None]:
    """The host instruments requests itself, as Azure Monitor's distro does."""
    RequestsInstrumentor().instrument(tracer_provider=host[0])
    yield
    RequestsInstrumentor().uninstrument()


def _http_children(spans: _Spans, parent: ReadableSpan) -> list[ReadableSpan]:
    return [
        s
        for s in spans.spans
        if s.kind == SpanKind.CLIENT and s.parent is not None and s.parent.span_id == parent.context.span_id
    ]


def _bq_retry() -> Any:
    from google.cloud.bigquery.retry import DEFAULT_RETRY

    return DEFAULT_RETRY.with_delay(initial=0.01, maximum=0.02)


def test_bigquery_operations_have_googles_own_spans_over_the_http_attempts(
    host: tuple[TracerProvider, _Spans], host_requests: None, struct_spans: _Spans, bq: _FakeBigQuery
) -> None:
    """Characterizes Google's native BigQuery tracing in attach mode: no Struct
    setup, one operation span per call wrapping one HTTP span per attempt."""
    sdk = StructSDK()
    _init(sdk)
    _, host_spans = host
    client = bq.client()
    bq.scripted = [503]
    sql = "SELECT COUNT(*) AS n FROM `acme-prod.events.orders` WHERE customer = 'secret-customer'"

    with trace.get_tracer("query.app").start_as_current_span("run-query") as root:
        tables = [t.table_id for t in client.list_tables("acme-prod.events", retry=_bq_retry())]
        rows = list(client.query_and_wait(sql, retry=_bq_retry()))
    _flush(sdk)

    assert tables == ["orders"] and rows[0]["n"] == 1
    list_span = host_spans.get("BigQuery.listTables")
    query_span = host_spans.get("BigQuery.query")
    for operation in (list_span, query_span):
        assert operation.parent is not None
        assert operation.parent.span_id == root.get_span_context().span_id
        assert operation.attributes["db.system"] == "BigQuery"
    # The 503 and the retry are two HTTP attempts beneath one operation span.
    assert [s.attributes.get("http.status_code", s.attributes.get("http.response.status_code"))
            for s in sorted(_http_children(host_spans, list_span), key=lambda s: s.start_time or 0)] == [503, 200]
    assert len(_http_children(host_spans, query_span)) == 1
    assert list_span.status.status_code != StatusCode.ERROR
    for span in (list_span, query_span):
        assert span.context.span_id in {s.context.span_id for s in struct_spans.spans}
    recorded = json.dumps([{k: str(v) for k, v in s.attributes.items()} for s in host_spans.spans])
    assert "secret-customer" not in recorded and "COUNT(*)" not in recorded


def test_bigquery_not_found_reaches_the_caller_unchanged(
    host: tuple[TracerProvider, _Spans], bq: _FakeBigQuery
) -> None:
    _, host_spans = host
    bq.scripted = [404]

    with pytest.raises(google_exceptions.NotFound):
        bq.client().get_table("acme-prod.events.orders")

    span = host_spans.get("BigQuery.getTable")
    assert span.status.status_code == StatusCode.ERROR
    assert span.end_time is not None


def test_owned_mode_bigquery_spans_reach_struct(struct_spans: _Spans, bq: _FakeBigQuery) -> None:
    sdk = StructSDK()
    _init(sdk)

    table = bq.client().get_table("acme-prod.events.orders")
    _flush(sdk)

    assert table.table_id == "orders"
    operation = struct_spans.get("BigQuery.getTable")
    assert len(_http_children(struct_spans, operation)) == 1


# Ported verbatim from #4814 (1b976cad29, SDK integration owner): host
# exceptions and futures whose status inspection itself raises.
@pytest.mark.parametrize('asynchronous', [False, True])
def test_host_exception_with_broken_code_property_is_preserved_and_attempt_ended(host, gcp, asynchronous):
    from types import SimpleNamespace
    class OriginalError(Exception):
        @property
        def code(self):
            raise RuntimeError('broken status inspection')
    original = OriginalError('host failure')
    sync_type, async_type, _ = gcp._interceptor_classes()
    interceptor = (async_type if asynchronous else sync_type)(gcp._Attempts(host[0], frozenset()), {})
    details = SimpleNamespace(method=b'/google.monitoring.v3.MetricService/ListTimeSeries', timeout=1,
                              metadata=[], credentials=None, wait_for_ready=False, compression=None)
    def continuation(*args):
        raise original
    async def async_continuation(*args):
        raise original
    with pytest.raises(OriginalError) as caught:
        if asynchronous:
            asyncio.run(interceptor.intercept_unary_unary(async_continuation, details, object()))
        else:
            interceptor.intercept_unary_unary(continuation, details, object())
    assert caught.value is original
    (span,) = host[1].grpc()
    assert span.attributes['rpc.grpc.status_code'] == grpc.StatusCode.UNKNOWN.value[0]


def test_future_status_inspection_failure_still_ends_attempt(host, gcp):
    from types import SimpleNamespace
    class Future:
        @property
        def code(self):
            raise RuntimeError('broken status property')
        def add_done_callback(self, callback):
            callback(self)
    details = SimpleNamespace(method=b'/google.monitoring.v3.MetricService/ListTimeSeries', timeout=1,
                              metadata=[], credentials=None, wait_for_ready=False, compression=None)
    interceptor = gcp._interceptor_classes()[0](gcp._Attempts(host[0], frozenset()), {})
    future = Future()
    assert interceptor.intercept_unary_unary(lambda *a: future, details, object()) is future
    (span,) = host[1].grpc()
    assert span.attributes['rpc.grpc.status_code'] == grpc.StatusCode.UNKNOWN.value[0]


def test_an_async_call_whose_completion_cannot_be_observed_still_ends_its_span(host: Any, gcp: Any) -> None:
    from types import SimpleNamespace

    class Call:
        def done(self) -> bool:
            raise RuntimeError("broken call object")

        def add_done_callback(self, callback: Any) -> None:
            raise RuntimeError("broken call object")

    details = SimpleNamespace(method=b"/google.monitoring.v3.MetricService/ListTimeSeries", timeout=1,
                              metadata=[], credentials=None, wait_for_ready=False)
    interceptor = gcp._interceptor_classes()[1](gcp._Attempts(host[0], frozenset()), {})
    call = Call()

    async def continuation(*args: Any) -> Any:
        return call

    assert asyncio.run(interceptor.intercept_unary_unary(continuation, details, object())) is call
    (span,) = host[1].grpc()
    assert span.attributes["rpc.grpc.status_code"] == grpc.StatusCode.UNKNOWN.value[0]
