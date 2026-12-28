"""AWS client-operation telemetry: real boto3/botocore and aiobotocore clients.

Every call goes over real HTTP to ``fake_aws.FakeAws`` on 127.0.0.1, so the
clients' own serializers, SigV4 signing, retry handler and parsers run, and
OpenTelemetry contrib's botocore instrumentor runs as installed by full-app
mode. Contracts covered here:

* Owned mode: one CLIENT span per API operation, named ``{service}.{operation}``,
  with rpc.system/service/method, region, endpoint, request id and status,
  nested under the caller's span. The transport beneath it (urllib3, or
  aiohttp-client for aiobotocore) is instrumented but suppressed, so there is
  no duplicate HTTP span.
* Every request on the wire, retries included, carries an X-Ray header naming
  its operation span and trace, and no ``traceparent``.
* Retries stay inside one span (``retry_attempts`` counts retries, not the
  first attempt); terminal errors, a bodiless HEAD 404 included, mark it ERROR
  with the service's error text and reach the caller unchanged.
* aiobotocore: concurrent operations each nest under their caller; a call
  cancelled while its request is in flight ends its span exactly once without
  context-detach errors.
* Clients created before ``init()`` are traced; a repeated ``init()`` adds no
  second span.
* Opt-outs: per-library options, OTEL_PYTHON_DISABLED_INSTRUMENTATIONS and
  ``auto_instrument=False``. With the AWS instrumentors off, only a generic
  transport span is left (urllib3 for botocore, aiohttp-client for
  aiobotocore), which carries no AWS operation identity.
* Attach mode instruments nothing; AWS operation spans reach Struct only when
  the host instruments botocore itself, once, without changing the host's copy.
* No credential, secret value or request/response body reaches the OTLP wire;
  identifiers the instrumentor records can be redacted.
* Bedrock Runtime is the exception: contrib's GenAI events carry prompt and
  completion text in their log bodies when
  OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true, whatever Struct's
  ``content_capture`` says, and ``redact_attributes`` does not reach bodies.
* Under ddtrace, Struct still records botocore and aiobotocore operations but
  propagates nothing: no trace header, and no traceparent written into SNS
  message attributes or Lambda payloads, so Datadog's context stays the only one
  the request carries; urllib3 is left to ddtrace. Without ddtrace, contrib's
  message propagation is unchanged.
"""

from __future__ import annotations

import asyncio
import functools
import gc
import json
import logging
import os
import threading
import time
import types
from typing import Any, Callable, Iterator, Optional, Sequence
from urllib.parse import parse_qs

import boto3
import pytest
from aiobotocore.session import get_session
from botocore.config import Config
from botocore.eventstream import ChecksumMismatch
from botocore.exceptions import ClientError, EndpointConnectionError, EventStreamError
from langchain_core.language_models import LLM, BaseChatModel
from langchain_core.messages import AIMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from opentelemetry import trace
from opentelemetry.instrumentation.aiohttp_client import AioHttpClientInstrumentor
from opentelemetry.instrumentation.botocore import AiobotocoreInstrumentor, BotocoreInstrumentor
from opentelemetry.instrumentation.urllib3 import URLLib3Instrumentor
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode
from pydantic_ai import Agent
from pydantic_ai.models.bedrock import BedrockConverseModel
from pydantic_ai.providers.bedrock import BedrockProvider

from struct_sdk import _bedrock, core
from struct_sdk import pydantic_ai as struct_pai
from struct_sdk._otel_logs import LogRecordExportResult
from struct_sdk.core import StructSDK, _patched_integrations

from . import fake_aws
from .fake_aws import FakeAws

REGION = "us-west-2"


@pytest.fixture(autouse=True)
def _no_real_aws(monkeypatch: pytest.MonkeyPatch) -> None:
    """Only the explicit synthetic credentials and local endpoint below; no
    profile, environment credential, container or instance metadata lookup."""
    for name in list(os.environ):
        if name.startswith("AWS_"):
            monkeypatch.delenv(name)
    monkeypatch.setenv("AWS_EC2_METADATA_DISABLED", "true")
    monkeypatch.setenv("AWS_CONFIG_FILE", os.devnull)
    monkeypatch.setenv("AWS_SHARED_CREDENTIALS_FILE", os.devnull)
    struct_pai.unpatch()
    _patched_integrations.clear()


@pytest.fixture()
def aws() -> Iterator[FakeAws]:
    with FakeAws() as fake:
        yield fake


@pytest.fixture()
def sdk() -> StructSDK:
    return StructSDK()


class _Captured:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.spans: list[ReadableSpan] = []
        self.logs: list[Any] = []

    def aws_spans(self) -> list[ReadableSpan]:
        with self.lock:
            return [s for s in self.spans if s.attributes and s.attributes.get("rpc.system") == "aws-api"]

    def named(self, name: str) -> list[ReadableSpan]:
        with self.lock:
            return [s for s in self.spans if s.name == name]


@pytest.fixture()
def captured(monkeypatch: pytest.MonkeyPatch) -> _Captured:
    cap = _Captured()

    def export(self: Any, spans: Sequence[ReadableSpan], *a: Any, **k: Any) -> SpanExportResult:
        with cap.lock:
            cap.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def log_export(self: Any, batch: Sequence[Any], *a: Any, **k: Any) -> LogRecordExportResult:
        # Struct's own Observation health records take this logs path while no native queue runs.
        # They are not what these tests export.
        records = (getattr(item, "log_record", item) for item in batch)
        with cap.lock:
            cap.logs.extend(
                r for r in records if not str(getattr(r, "event_name", "") or "").startswith("struct.observations.")
            )
        return LogRecordExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPSpanExporter, "export", export)
    monkeypatch.setattr(core.OTLPLogExporter, "export", log_export)
    return cap


class _InMemorySpanExporter(SpanExporter):
    def __init__(self) -> None:
        self.spans: list[ReadableSpan] = []

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        self.spans.extend(spans)
        return SpanExportResult.SUCCESS


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(ingest_key="pk-test", service_name="journal-writer", endpoint="http://localhost:4318", **kwargs)


def _flush(sdk: StructSDK) -> None:
    assert sdk._tracer_provider is not None and sdk._logger_provider is not None
    sdk._tracer_provider.force_flush()
    sdk._logger_provider.force_flush()


def _config(total_attempts: int = 3) -> Config:
    # botocore's "max_attempts" counts retries; "total_max_attempts" counts
    # the first attempt too.
    return Config(
        s3={"addressing_style": "path"},
        retries={"mode": "standard", "total_max_attempts": total_attempts},
        connect_timeout=2,
        read_timeout=5,
    )


def _session() -> boto3.Session:
    return boto3.Session(
        aws_access_key_id=fake_aws.ACCESS_KEY_ID,
        aws_secret_access_key=fake_aws.SECRET_ACCESS_KEY,
        aws_session_token=fake_aws.SESSION_TOKEN,
        region_name=REGION,
    )


def _client(service: str, endpoint: str, total_attempts: int = 3) -> Any:
    return _session().client(service, endpoint_url=endpoint, config=_config(total_attempts))


def _call_each_service(aws: FakeAws) -> None:
    """The operations Struct's server makes, one per protocol family it uses."""
    s3 = _client("s3", aws.endpoint)
    s3.put_object(Bucket="journals", Key="journals/run-1.json", Body=fake_aws.OBJECT_BODY)
    assert s3.get_object(Bucket="journals", Key="journals/run-1.json")["Body"].read() == fake_aws.OBJECT_BODY
    s3.list_objects_v2(Bucket="journals", Prefix="journals/")
    secret = _client("secretsmanager", aws.endpoint).get_secret_value(SecretId="struct/sample-fixture")
    assert secret["SecretString"] == fake_aws.SECRET_STRING
    _client("sts", aws.endpoint).assume_role(
        RoleArn="arn:aws:iam::000000000000:role/struct", RoleSessionName="struct-fixture", ExternalId="ext-fixture"
    )
    _client("dynamodb", aws.endpoint).describe_table(TableName="fixture-table")
    _client("sqs", aws.endpoint).send_message(QueueUrl=fake_aws.QUEUE_URL, MessageBody="sample-message-body-never-exported")
    _client("logs", aws.endpoint).filter_log_events(logGroupName="/struct/sample", filterPattern="ERROR")


_EXPECTED_OPERATIONS = [
    ("S3", "PutObject"),
    ("S3", "GetObject"),
    ("S3", "ListObjectsV2"),
    ("Secrets Manager", "GetSecretValue"),
    ("STS", "AssumeRole"),
    ("DynamoDB", "DescribeTable"),
    ("SQS", "SendMessage"),
    ("CloudWatch Logs", "FilterLogEvents"),
]


def _xray(span: ReadableSpan) -> tuple[str, str]:
    trace_id = f"{span.context.trace_id:032x}"
    return f"1-{trace_id[:8]}-{trace_id[8:]}", f"{span.context.span_id:016x}"


# ---------------------------------------------------------------------------
# Owned mode: Struct instruments the installed clients
# ---------------------------------------------------------------------------


def test_each_operation_is_one_client_span_nested_under_the_caller(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)
    assert BotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert URLLib3Instrumentor().is_instrumented_by_opentelemetry

    with trace.get_tracer("app").start_as_current_span("sync-journals") as parent:
        _call_each_service(aws)
    _flush(sdk)

    spans = captured.aws_spans()
    assert [(s.attributes["rpc.service"], s.attributes["rpc.method"]) for s in spans] == _EXPECTED_OPERATIONS
    port = int(aws.endpoint.rsplit(":", 1)[1])
    for span, request in zip(spans, aws.requests):
        attributes = span.attributes
        assert span.name == f"{attributes['rpc.service']}.{attributes['rpc.method']}"
        assert span.kind is SpanKind.CLIENT
        assert span.status.status_code is StatusCode.UNSET
        assert span.parent is not None and span.parent.span_id == parent.get_span_context().span_id
        assert span.context.trace_id == parent.get_span_context().trace_id
        assert attributes["cloud.region"] == REGION
        assert (attributes["server.address"], attributes["server.port"]) == ("127.0.0.1", port)
        assert attributes["http.status_code"] == 200
        assert attributes["retry_attempts"] == 0
        assert attributes["aws.request_id"]
        assert span.end_time is not None and span.start_time is not None and span.end_time > span.start_time
        # The X-Ray header is the only one AWS propagates; it names this span.
        root, parent_id = _xray(span)
        assert request.headers["x-amzn-trace-id"] == f"Root={root};Parent={parent_id};Sampled=1"
        assert "traceparent" not in request.headers
    # urllib3 is instrumented, but botocore suppresses HTTP instrumentation
    # inside its operation span: no duplicate transport span.
    assert [s for s in captured.spans if s.instrumentation_scope.name.endswith("urllib3")] == []
    assert len(captured.spans) == len(_EXPECTED_OPERATIONS) + 1


def test_service_extensions_add_their_standard_identifiers(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)

    _call_each_service(aws)
    _flush(sdk)

    by_method = {s.attributes["rpc.method"]: s.attributes for s in captured.aws_spans()}
    assert by_method["GetSecretValue"]["aws.secretsmanager.secret.arn"] == fake_aws.SECRET_ARN
    assert by_method["DescribeTable"]["aws.dynamodb.table_names"] == ("fixture-table",)
    assert by_method["SendMessage"]["messaging.system"] == "aws.sqs"
    assert by_method["SendMessage"]["messaging.message.id"] == "fixture-message-id"


def test_retries_stay_in_one_span_and_terminal_errors_mark_it(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)
    s3 = _client("s3", aws.endpoint, total_attempts=3)
    secrets = _client("secretsmanager", aws.endpoint)

    aws.fail("GetObject", 500, 503)
    s3.get_object(Bucket="journals", Key="journals/run-1.json")
    aws.fail("PutObject", 500, 500, 500)
    with pytest.raises(ClientError) as exhausted:
        s3.put_object(Bucket="journals", Key="journals/run-2.json", Body=b"{}")
    aws.fail("GetSecretValue", 400, code="ResourceNotFoundException")
    with pytest.raises(ClientError) as missing:
        secrets.get_secret_value(SecretId="struct/missing")
    _flush(sdk)

    assert aws.operations() == ["GetObject"] * 3 + ["PutObject"] * 3 + ["GetSecretValue"]
    get, put, secret = captured.aws_spans()
    assert get.attributes["retry_attempts"] == 2
    assert get.status.status_code is StatusCode.UNSET
    get_requests = [r for r in aws.requests if r.operation == "GetObject"]
    assert len(get_requests) == 3
    assert [r.headers["x-amzn-trace-id"] for r in get_requests] == [
        f"Root={_xray(get)[0]};Parent={_xray(get)[1]};Sampled=1"
    ] * 3
    assert not [r for r in aws.requests if "traceparent" in r.headers]
    # The caller sees botocore's own exception, after its own retries.
    assert exhausted.value.response["Error"]["Code"] == "InternalError"
    assert exhausted.value.response["ResponseMetadata"]["RetryAttempts"] == 2
    assert put.attributes["retry_attempts"] == 2
    assert put.attributes["http.status_code"] == 500
    assert put.status.status_code is StatusCode.ERROR
    assert missing.value.response["Error"]["Code"] == "ResourceNotFoundException"
    assert secret.attributes["http.status_code"] == 400
    assert secret.status.status_code is StatusCode.ERROR
    # The service's own error text is exported, in the status and the event.
    assert secret.status.description is not None
    assert "fixture ResourceNotFoundException" in secret.status.description
    # The modeled exception class botocore raised, recorded as-is.
    assert type(missing.value).__name__ == "ResourceNotFoundException"
    assert [e.attributes["exception.type"] for e in secret.events] == [
        "botocore.errorfactory.ResourceNotFoundException"
    ]


def test_transport_failure_ends_the_span_as_an_error(sdk: StructSDK, captured: _Captured) -> None:
    _init(sdk)
    with FakeAws() as closed:
        endpoint = closed.endpoint
    client = _client("secretsmanager", endpoint, total_attempts=1)

    with pytest.raises(EndpointConnectionError):
        client.get_secret_value(SecretId="struct/sample-fixture")
    _flush(sdk)

    (span,) = captured.aws_spans()
    assert span.name == "Secrets Manager.GetSecretValue"
    assert span.status.status_code is StatusCode.ERROR
    assert "http.status_code" not in span.attributes


def test_bodiless_head_404_marks_the_span_error(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    _init(sdk)
    aws.fail("HeadObject", 404, code="NotFound")

    with pytest.raises(ClientError) as missing:
        _client("s3", aws.endpoint).head_object(Bucket="journals", Key="journals/missing.json")
    _flush(sdk)

    # HEAD responses have no body: botocore names the error from the status.
    assert missing.value.response["Error"]["Code"] == "404"
    assert [r.operation for r in aws.requests] == ["HeadObject"]
    (span,) = captured.aws_spans()
    assert span.name == "S3.HeadObject"
    assert span.attributes["http.status_code"] == 404
    assert span.attributes["retry_attempts"] == 0
    assert span.status.status_code is StatusCode.ERROR
    assert [e.attributes["exception.type"] for e in span.events] == ["botocore.exceptions.ClientError"]


def test_duration_covers_the_wire_call(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    _init(sdk)
    aws.delay_seconds["GetSecretValue"] = 0.25

    _client("secretsmanager", aws.endpoint).get_secret_value(SecretId="struct/sample-fixture")
    _flush(sdk)

    (span,) = captured.aws_spans()
    assert span.end_time is not None and span.start_time is not None
    assert span.end_time - span.start_time >= 250_000_000


# ---------------------------------------------------------------------------
# aiobotocore
# ---------------------------------------------------------------------------


def _async_client(endpoint: str) -> Any:
    def create(service: str) -> Any:
        return get_session().create_client(
            service,
            region_name=REGION,
            endpoint_url=endpoint,
            aws_access_key_id=fake_aws.ACCESS_KEY_ID,
            aws_secret_access_key=fake_aws.SECRET_ACCESS_KEY,
            aws_session_token=fake_aws.SESSION_TOKEN,
            config=_config(),
        )

    return create


def test_async_operations_nest_under_their_caller_concurrently(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)
    assert AiobotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert AioHttpClientInstrumentor().is_instrumented_by_opentelemetry
    create = _async_client(aws.endpoint)
    tracer = trace.get_tracer("app")
    aws.fail("GetObject", 500)

    async def main() -> dict[str, int]:
        async with create("s3") as s3, create("secretsmanager") as secrets:

            async def batch(name: str) -> int:
                with tracer.start_as_current_span(name) as span:
                    await asyncio.gather(
                        *(s3.put_object(Bucket="journals", Key=f"{name}/{i}.json", Body=b"{}") for i in range(3)),
                        secrets.get_secret_value(SecretId=fake_aws.SECRET_ARN),
                    )
                    return span.get_span_context().span_id

            first, second = await asyncio.gather(batch("tenant-a"), batch("tenant-b"))
            with tracer.start_as_current_span("retrying") as span:
                await s3.get_object(Bucket="journals", Key="journals/run-1.json")
                retrying = span.get_span_context().span_id
            return {"tenant-a": first, "tenant-b": second, "retrying": retrying}

    parents = asyncio.run(main())
    _flush(sdk)

    spans = captured.aws_spans()
    assert len(spans) == 9
    children: dict[int, list[str]] = {}
    for span in spans:
        assert span.parent is not None
        children.setdefault(span.parent.span_id, []).append(span.name)
    for name in ("tenant-a", "tenant-b"):
        assert sorted(children[parents[name]]) == ["S3.PutObject"] * 3 + ["Secrets Manager.GetSecretValue"]
    (get,) = [s for s in spans if s.name == "S3.GetObject"]
    assert children[parents["retrying"]] == ["S3.GetObject"]
    assert get.attributes["retry_attempts"] == 1
    # Every request, the retried GetObject's two included, names its operation span.
    by_span_id = {_xray(span)[1]: span for span in spans}
    assert len(aws.requests) == 10
    for request in aws.requests:
        assert "traceparent" not in request.headers
        root, parent_id = request.headers["x-amzn-trace-id"].removesuffix(";Sampled=1").split(";")
        span = by_span_id[parent_id.removeprefix("Parent=")]
        assert root == f"Root={_xray(span)[0]}"
        assert request.operation == span.attributes["rpc.method"]
    assert [s for s in captured.spans if s.instrumentation_scope.name.endswith("aiohttp_client")] == []


def test_cancelled_async_call_ends_its_span_once_and_keeps_context(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk)
    create = _async_client(aws.endpoint)
    tracer = trace.get_tracer("app")
    arrived = aws.hold("ListObjectsV2")
    caplog.set_level(logging.DEBUG)

    async def main() -> Optional[int]:
        async with create("s3") as s3:
            with tracer.start_as_current_span("caller") as caller:
                task = asyncio.ensure_future(s3.list_objects_v2(Bucket="journals"))
                # Cancel only once the request is on the server, not during setup.
                assert await asyncio.to_thread(arrived.wait, 10)
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
                aws.release()
                assert trace.get_current_span() is caller
                await s3.put_object(Bucket="journals", Key="after-cancel.json", Body=b"{}")
                return caller.get_span_context().span_id

    caller_id = asyncio.run(main())
    _flush(sdk)

    listed, put = captured.aws_spans()
    assert listed.name == "S3.ListObjectsV2" and put.name == "S3.PutObject"
    assert listed.parent is not None and put.parent is not None
    assert listed.parent.span_id == put.parent.span_id == caller_id
    # OpenTelemetry records only Exception subclasses, so cancellation leaves
    # the status unset and adds no exception event.
    assert listed.status.status_code is StatusCode.UNSET and listed.events == ()
    assert len(captured.named("S3.ListObjectsV2")) == 1
    assert not [r for r in caplog.records if "detach" in r.getMessage().lower()]


# ---------------------------------------------------------------------------
# Initialization order and opt-outs
# ---------------------------------------------------------------------------


def test_clients_created_before_init_are_traced_and_repeat_init_adds_nothing(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    early = _client("s3", aws.endpoint)

    _init(sdk)
    _init(sdk)
    early.put_object(Bucket="journals", Key="early.json", Body=b"{}")
    _flush(sdk)

    assert [s.name for s in captured.aws_spans()] == ["S3.PutObject"]


@pytest.mark.parametrize(
    "opt_out",
    [
        {"instrumentation_options": {"botocore": {"enabled": False}, "aiobotocore": {"enabled": False}}},
        {"env": "botocore,aiobotocore"},
    ],
    ids=["instrumentation_options", "OTEL_PYTHON_DISABLED_INSTRUMENTATIONS"],
)
def test_opting_out_leaves_only_a_generic_http_span(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, opt_out: dict[str, Any]
) -> None:
    if "env" in opt_out:
        monkeypatch.setenv("OTEL_PYTHON_DISABLED_INSTRUMENTATIONS", opt_out["env"])
    _init(sdk, **{k: v for k, v in opt_out.items() if k != "env"})

    _client("secretsmanager", aws.endpoint).get_secret_value(SecretId="struct/sample-fixture")
    _flush(sdk)

    assert not BotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert not AiobotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert captured.aws_spans() == []
    # The transport span says POST to an address; nothing names the service
    # or operation, so it is not AWS client-operation coverage.
    (http,) = captured.spans
    assert http.instrumentation_scope.name.endswith("urllib3")
    assert http.name == "POST"
    assert not {k for k in http.attributes if k.startswith(("rpc.", "aws.", "cloud."))}


def test_async_opt_out_leaves_only_a_generic_aiohttp_span(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk, instrumentation_options={"botocore": {"enabled": False}, "aiobotocore": {"enabled": False}})

    async def main() -> None:
        async with _async_client(aws.endpoint)("s3") as s3:
            await s3.put_object(Bucket="journals", Key="k.json", Body=b"{}")

    asyncio.run(main())
    _flush(sdk)

    assert captured.aws_spans() == []
    (http,) = captured.spans
    assert http.instrumentation_scope.name.endswith("aiohttp_client")
    assert http.name == "PUT"
    assert not {k for k in http.attributes if k.startswith(("rpc.", "aws.", "cloud."))}


def test_ai_only_mode_traces_no_aws_operations(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    _init(sdk, auto_instrument=False)

    _client("s3", aws.endpoint).put_object(Bucket="journals", Key="k.json", Body=b"{}")
    _flush(sdk)

    assert not BotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert captured.spans == []
    assert "x-amzn-trace-id" not in aws.requests[0].headers


# ---------------------------------------------------------------------------
# Attach mode: the host owns instrumentation
# ---------------------------------------------------------------------------


def _host_provider() -> tuple[TracerProvider, _InMemorySpanExporter]:
    exporter = _InMemorySpanExporter()
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    trace.set_tracer_provider(provider)
    return provider, exporter


def test_attach_mode_adds_no_aws_instrumentation(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    provider, host = _host_provider()
    _init(sdk)

    with provider.get_tracer("host").start_as_current_span("host-request"):
        _client("s3", aws.endpoint).put_object(Bucket="journals", Key="k.json", Body=b"{}")
    provider.force_flush()

    assert not BotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert [s.name for s in captured.spans] == ["host-request"]
    assert [s.name for s in host.spans] == ["host-request"]


def test_attach_mode_copies_aws_spans_the_host_instruments_once(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    provider, host = _host_provider()
    BotocoreInstrumentor().instrument(tracer_provider=provider)
    try:
        _init(sdk)
        _client("secretsmanager", aws.endpoint).get_secret_value(SecretId="struct/sample-fixture")
        provider.force_flush()
    finally:
        BotocoreInstrumentor().uninstrument()

    (copy,) = captured.aws_spans()
    (original,) = [s for s in host.spans if s.attributes and s.attributes.get("rpc.system") == "aws-api"]
    assert copy.name == original.name == "Secrets Manager.GetSecretValue"
    assert copy.context.span_id == original.context.span_id
    # Struct's copy keeps the host's resource and adds only its own export identity.
    assert dict(original.resource.attributes).items() <= dict(copy.resource.attributes).items()


# ---------------------------------------------------------------------------
# Data safety
# ---------------------------------------------------------------------------


class _WireReceiver:
    """Keeps the raw OTLP request bodies Struct's exporter sends."""

    def __init__(self) -> None:
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

        self.bodies: list[bytes] = []
        self.spans: list[Any] = []
        receiver = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                if self.path.endswith("/v1/traces"):
                    receiver.bodies.append(body)
                    request: Any = ExportTraceServiceRequest()
                    request.ParseFromString(body)
                    receiver.spans += [s for r in request.resource_spans for ss in r.scope_spans for s in ss.spans]
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.endpoint = f"http://127.0.0.1:{self.server.server_address[1]}"

    @staticmethod
    def attributes(span: Any) -> dict[str, Any]:
        return {a.key: a.value.string_value or a.value.int_value for a in span.attributes}


def test_no_credentials_secrets_or_bodies_reach_the_wire(
    sdk: StructSDK, aws: FakeAws, real_otlp_export: None
) -> None:
    receiver = _WireReceiver()
    try:
        sdk.init(ingest_key="pk-test", endpoint=receiver.endpoint)
        _call_each_service(aws)
        aws.fail("GetSecretValue", 400, code="AccessDeniedException")
        with pytest.raises(ClientError):
            _client("secretsmanager", aws.endpoint).get_secret_value(SecretId="struct/denied")
        _flush(sdk)
    finally:
        receiver.server.shutdown()
        receiver.server.server_close()

    wire = b"".join(receiver.bodies)
    assert len([s for s in receiver.spans if s.name.startswith(("S3.", "Secrets Manager.", "STS."))]) == 6
    # Signed requests carried every one of these; none is exported.
    for value in (*fake_aws.SENSITIVE_VALUES, fake_aws.ACCESS_KEY_ID, "ext-fixture", "AWS4-HMAC-SHA256"):
        assert value.encode() not in wire, value


def test_recorded_aws_identifiers_can_be_redacted_on_the_wire(
    sdk: StructSDK, aws: FakeAws, real_otlp_export: None
) -> None:
    receiver = _WireReceiver()
    redacted = ["aws.secretsmanager.secret.arn", "aws.queue_url", "messaging.url", "messaging.destination"]
    try:
        sdk.init(ingest_key="pk-test", endpoint=receiver.endpoint, redact_attributes=redacted)
        _call_each_service(aws)
        _flush(sdk)
    finally:
        receiver.server.shutdown()
        receiver.server.server_close()

    by_name = {s.name: receiver.attributes(s) for s in receiver.spans}
    assert by_name["Secrets Manager.GetSecretValue"]["aws.secretsmanager.secret.arn"] == "[REDACTED]"
    assert {by_name["SQS.SendMessage"][k] for k in redacted[1:]} == {"[REDACTED]"}
    assert by_name["SQS.SendMessage"]["rpc.method"] == "SendMessage"
    assert b"sample-fixture-queue" not in b"".join(receiver.bodies)


def _converse(endpoint: str) -> str:
    response = _client("bedrock-runtime", endpoint).converse(
        modelId="anthropic.claude-fixture",
        messages=[{"role": "user", "content": [{"text": fake_aws.PROMPT}]}],
    )
    return str(response["output"]["message"]["content"][0]["text"])


def test_bedrock_events_carry_no_content_by_default(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)

    assert _converse(aws.endpoint) == fake_aws.COMPLETION
    _flush(sdk)

    # Bedrock Runtime follows the GenAI span name, not {service}.{operation}.
    (span,) = captured.aws_spans()
    assert span.name == "chat anthropic.claude-fixture"
    assert span.attributes["rpc.method"] == "Converse"
    assert span.attributes["gen_ai.operation.name"] == "chat"
    assert sorted(r.event_name for r in captured.logs) == ["gen_ai.choice", "gen_ai.user.message"]
    exported = repr([(r.body, dict(r.attributes or {})) for r in captured.logs]) + repr(dict(span.attributes))
    assert fake_aws.PROMPT not in exported and fake_aws.COMPLETION not in exported


def test_bedrock_content_follows_contribs_flag_not_struct_redaction(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", "true")
    # Struct's content_capture is "none" by default; redaction covers attributes.
    _init(sdk, redact_attributes=["gen_ai.*"])

    _converse(aws.endpoint)
    _flush(sdk)

    bodies = {r.event_name: r.body for r in captured.logs}
    assert bodies["gen_ai.user.message"] == {"content": [{"text": fake_aws.PROMPT}]}
    assert bodies["gen_ai.choice"]["message"]["content"] == [{"text": fake_aws.COMPLETION}]
    assert {dict(r.attributes or {})["gen_ai.system"] for r in captured.logs} == {"[REDACTED]"}


# ---------------------------------------------------------------------------
# A framework's Bedrock call: its chat span and botocore's span are one call
# ---------------------------------------------------------------------------

_CLAUDE, _LLAMA, _TITAN, _MISTRAL = "anthropic.claude-fixture", "meta.llama-fixture", "amazon.titan-fixture", "mistral.mistral-fixture"
_PROFILE = "arn:aws:bedrock:us-west-2:000000000000:application-inference-profile/fixture"
_BOTOCORE = "opentelemetry.instrumentation.botocore.bedrock-runtime"
_TOKENS = (7, 3)
_LABELS = {"gen_ai.operation.name", "gen_ai.provider.name", "gen_ai.system", "gen_ai.request.model", "gen_ai.response.model"}

_Do = Callable[..., Any]


def _ask(model: str) -> dict[str, Any]:
    return {"modelId": model, "messages": [{"role": "user", "content": [{"text": fake_aws.PROMPT}]}]}


def _body(model: str) -> dict[str, Any]:
    return {"modelId": model, "body": json.dumps(dict.fromkeys(("prompt", "message", "inputText"), fake_aws.PROMPT))}


# What a framework does with a client, the model it calls, and the scope of the span that counts the call.
_BEDROCK_CALLS: dict[str, tuple[_Do, Optional[str], str]] = {
    "ordinary": (lambda client: client.converse(**_ask(_CLAUDE)), _CLAUDE, "framework"),
    "streamed": (lambda client: list(client.converse_stream(**_ask(_CLAUDE))["stream"]), _CLAUDE, "framework"),
    "stream that is dropped": (lambda client: next(iter(client.converse_stream(**_ask(_CLAUDE))["stream"])), _CLAUDE, _BOTOCORE),
    "stream whose span nothing ends": (lambda client: list(client.invoke_model_with_response_stream(**_body(_LLAMA))["body"]), _LLAMA, "framework"),
    "a model's own format": (lambda client: client.invoke_model(**_body(_LLAMA))["body"].read(), _LLAMA, "framework"),
    "text completion": (lambda client: client.invoke_model(**_body(_TITAN))["body"].read(), _TITAN, "framework"),
    "tokens that botocore guesses otherwise": (lambda client: client.converse(**_ask(_MISTRAL)), _MISTRAL, "framework"),
    "inference profile": (lambda client: client.converse(**_ask(_PROFILE)), _CLAUDE, "framework"),
    "inference profile, stream that is dropped": (lambda client: next(iter(client.converse_stream(**_ask(_PROFILE))["stream"])), _CLAUDE, _BOTOCORE),
    "framework that names no model": (lambda client: client.converse(**_ask(_CLAUDE)), None, "framework"),
    "framework that names no model, stream that is dropped": (lambda client: next(iter(client.converse_stream(**_ask(_CLAUDE))["stream"])), None, _BOTOCORE),
}


def _in_module(name: str, call: _Do) -> Any:
    """``call()`` from a function of the module ``name``."""
    return eval("lambda call: call()", {"__name__": name})(call)


def _in_a_window(call: _Do) -> None:
    """As CrewAI, LlamaIndex and AG2 make their calls."""
    window = core.suppress_genai_token()
    try:
        call()
    finally:
        core.reset_genai(window)


def _counted(spans: Sequence[ReadableSpan]) -> list[tuple[str, Any, Any]]:
    """The scope and the tokens of each span that Struct counts as a model call. The others have none of the labels."""
    found = []
    for span in spans:
        attributes, scope = span.attributes or {}, span.instrumentation_scope
        if attributes.get("gen_ai.operation.name") in ("chat", "text_completion"):
            tokens = [attributes.get(f"gen_ai.usage.{kind}_tokens") for kind in ("input", "output")]
            found.append((scope.name if scope else "", *tokens))
        elif attributes.get("gen_ai.operation.name") is None:
            assert not [key for key in attributes if key in _LABELS or key.startswith("gen_ai.usage.")]
    return found


@pytest.mark.parametrize("make", [
    _in_a_window,
    functools.partial(_in_module, "strands.models.bedrock"),
    functools.partial(_in_module, "strands.event_loop.streaming"),  # an app's own model class
], ids=["a window", "Strands Agents", "Strands Agents, the app's model"])
@pytest.mark.parametrize(("call", "model", "counted_by"), _BEDROCK_CALLS.values(), ids=_BEDROCK_CALLS)
def test_a_frameworks_bedrock_call_counts_once(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, call: _Do, model: Optional[str], counted_by: str, make: _Do
) -> None:
    _init(sdk)
    client = _client("bedrock-runtime", aws.endpoint)
    names = {"gen_ai.provider.name": "as the framework names it", "gen_ai.request.model": model, "gen_ai.response.model": "answered"} if model else {}
    with trace.get_tracer("framework").start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat", **names}):
        make(lambda: call(client))
    gc.collect()
    _flush(sdk)

    tokens = (None, None) if counted_by == _BOTOCORE else _TOKENS  # its span has none of an answer that wasn't read to its end
    assert _counted(captured.spans) == [(counted_by, *tokens)]
    [labels] = [labels for span in captured.spans if "gen_ai.operation.name" in (labels := span.attributes or {})]
    assert {name: labels[name] for name in labels if name in _LABELS - {"gen_ai.operation.name", "gen_ai.system"}} == (
        names or {"gen_ai.provider.name": "aws.bedrock", "gen_ai.request.model": _CLAUDE}  # as the request has them
    )
    assert len(captured.spans) == 2 and len(captured.aws_spans()) == 1


def test_a_bedrock_stream_that_the_app_stops_is_one_failed_call(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    """Nothing ends botocore's span then, and only the framework's shows the failure."""
    _init(sdk)
    client = _client("bedrock-runtime", aws.endpoint)
    chat = {"gen_ai.operation.name": "chat", "error.type": "blocked"}
    with pytest.raises(ValueError), trace.get_tracer("framework").start_as_current_span("chat", attributes=chat):
        _in_a_window(lambda: next(iter(client.converse_stream(**_ask(_CLAUDE))["stream"])))
        raise ValueError("the app blocks the answer")
    gc.collect()
    _flush(sdk)

    assert _counted(captured.spans) == [(_BOTOCORE, None, None)]
    [record] = [span for span in captured.spans if "gen_ai.operation.name" in (span.attributes or {})]
    assert record.status.status_code is StatusCode.ERROR and (record.attributes or {})["error.type"] == "blocked"


@pytest.mark.parametrize("own", [{}, {"error.type": "_OTHER"}], ids=["AG2", "CrewAI"])
def test_a_refused_bedrock_call_keeps_its_kind_of_error(sdk: StructSDK, captured: _Captured, aws: FakeAws, own: dict[str, Any]) -> None:
    """These frameworks' spans say that a call failed, but not why. botocore's does."""
    _init(sdk)
    aws.fail("Converse", 400, code="AccessDeniedException")
    client = _client("bedrock-runtime", aws.endpoint)
    with pytest.raises(ClientError), trace.get_tracer("framework").start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat", **own}):
        _in_a_window(lambda: client.converse(**_ask(_CLAUDE)))
    _flush(sdk)

    assert _counted(captured.spans) == [("framework", None, None)]
    [record] = [span for span in captured.spans if "gen_ai.operation.name" in (span.attributes or {})]
    assert record.status.status_code is StatusCode.ERROR and (record.attributes or {})["error.type"] == "AccessDeniedException"


def test_an_apps_bedrock_call_inside_a_strands_agent_counts_by_itself(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)
    client = _client("bedrock-runtime", aws.endpoint)
    with trace.get_tracer("strands.telemetry.tracer").start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat", "gen_ai.request.model": _CLAUDE}):
        _in_module("strands.models.bedrock", lambda: client.converse(**_ask(_CLAUDE)))
        _in_module("strands.event_loop.streaming", lambda: _in_module("strands.hooks.registry", lambda: client.converse(**_ask(_CLAUDE))))
    _flush(sdk)

    assert sorted(_counted(captured.spans)) == [(_BOTOCORE, *_TOKENS), ("strands.telemetry.tracer", *_TOKENS)]


@pytest.mark.parametrize("model", [_MISTRAL, "cohere.command-r-fixture", "cohere.command-fixture"])
def test_botocores_guess_of_the_tokens_does_not_replace_a_frameworks_count(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, model: str
) -> None:
    _init(sdk)
    client = _client("bedrock-runtime", aws.endpoint)
    counts = {"gen_ai.usage.input_tokens": 1, "gen_ai.usage.output_tokens": 2}
    with trace.get_tracer("framework").start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat", "gen_ai.request.model": model}) as chat:
        _in_a_window(lambda: client.invoke_model(**_body(model))["body"].read())
        chat.set_attributes(counts)
    _flush(sdk)

    assert _counted(captured.spans) == [("framework", 1, 2)]


_NOVA = "amazon.nova-fixture"
_COUNTS = {  # what (51, 7, 300, 40) comes to: Bedrock's input count leaves out the tokens it read from its cache or wrote to it
    "gen_ai.usage.input_tokens": 391, "gen_ai.usage.output_tokens": 7,
    "gen_ai.usage.cache_read.input_tokens": 300, "gen_ai.usage.cache_creation.input_tokens": 40,
}
_COUNTED_ANSWERS: dict[str, _Do] = {
    "converse": lambda client: client.converse(**_ask(_CLAUDE))["output"],
    "converse_stream": lambda client: list(client.converse_stream(**_ask(_CLAUDE))["stream"]),
    "invoke_model": lambda client: client.invoke_model(**_body(_CLAUDE))["body"].read(),
    "invoke_model, tokens that botocore guesses": lambda client: client.invoke_model(**_body(_MISTRAL))["body"].read(),
    "invoke_model, inference profile": lambda client: client.invoke_model(**_body(_PROFILE))["body"].read(),
    "invoke_model stream": lambda client: list(client.invoke_model_with_response_stream(**_body(_CLAUDE))["body"]),
    "invoke_model stream, 0 in the metrics": lambda client: list(client.invoke_model_with_response_stream(**_body(_NOVA))["body"]),
}


def _usage(span: ReadableSpan) -> dict[str, Any]:
    return {key: value for key, value in (span.attributes or {}).items() if key.startswith("gen_ai.usage.")}


@pytest.mark.parametrize("call", _COUNTED_ANSWERS.values(), ids=_COUNTED_ANSWERS)
def test_an_apps_own_bedrock_call_has_its_provider_and_the_tokens_that_bedrock_counted(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, call: _Do
) -> None:
    _init(sdk)
    others = _InMemorySpanExporter()
    assert sdk._tracer_provider is not None
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(others))
    aws.bedrock_tokens = (51, 7, 300, 40)
    call(_client("bedrock-runtime", aws.endpoint))
    _flush(sdk)

    ([record], [original]) = (captured.aws_spans(), others.spans)
    added = {"gen_ai.provider.name": "aws.bedrock", **_COUNTS}
    assert dict(record.attributes or {}) == {**(original.attributes or {}), **added}
    # The app's other exporters get the span as the instrumentation made it.
    assert "gen_ai.provider.name" not in (original.attributes or {}) and _usage(original).get("gen_ai.usage.input_tokens") != 391


@pytest.mark.parametrize("own", [
    {}, {"gen_ai.usage.input_tokens": 51, "gen_ai.usage.output_tokens": 7}, _COUNTS,
], ids=["none", "without cached ones", "all"])
@pytest.mark.parametrize("call", _COUNTED_ANSWERS.values(), ids=_COUNTED_ANSWERS)
def test_a_frameworks_bedrock_call_has_all_its_tokens_once(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, call: _Do, own: dict[str, Any]
) -> None:
    _init(sdk)
    aws.bedrock_tokens = (51, 7, 300, 40)
    with trace.get_tracer("framework").start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat"}) as chat:
        _in_a_window(lambda: call(_client("bedrock-runtime", aws.endpoint)))
        chat.set_attributes(own)
    _flush(sdk)

    assert _counted(captured.spans) == [("framework", 391, 7)]
    assert [_COUNTS.items() <= usage.items() for span in captured.spans if (usage := _usage(span))] == [True]


@pytest.mark.parametrize(("release", "tokens"), [(None, 391), ("99.0", 51)], ids=["installed release", "one that Struct doesn't know"])
def test_cached_tokens_count_in_an_apps_own_opentelemetry_setup(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, release: Optional[str], tokens: int
) -> None:
    """If this fails for a new release of the instrumentation, see whether its input count has the cached tokens now.
    If it doesn't, add the release to ``_package_spans._WITHOUT_CACHED``."""
    if release:
        monkeypatch.setattr("opentelemetry.instrumentation.botocore.extensions.registry.__version__", release)
    provider, host = _host_provider()
    BotocoreInstrumentor().instrument(tracer_provider=provider)
    try:
        _init(sdk)
        aws.bedrock_tokens = (51, 7, 300, 40)
        for call in ("converse", "converse_stream"):
            _COUNTED_ANSWERS[call](_client("bedrock-runtime", aws.endpoint))
        provider.force_flush()
    finally:
        BotocoreInstrumentor().uninstrument()

    assert [_usage(span) for span in captured.aws_spans()] == [{**_COUNTS, "gen_ai.usage.input_tokens": tokens}] * 2
    assert [(span.attributes or {})["gen_ai.provider.name"] for span in captured.aws_spans()] == ["aws.bedrock"] * 2
    assert [_usage(span)["gen_ai.usage.input_tokens"] for span in host.spans] == [51] * 2


def _stream(client: Any, model: str = _LLAMA) -> Any:
    return client.invoke_model_with_response_stream(**_body(model))["body"]


def _read(stream: Any, close: bool = False) -> Any:
    list(stream)
    if close:
        stream.close()
    return stream


def _read_on(stream: Any) -> Any:
    next(iter(stream))
    return _read(stream)


def _fail(error: type[Exception], stream: _Do, close: bool = False) -> Any:
    with pytest.raises(error) as raised:
        answer = stream()
        try:
            list(answer)
        finally:
            if close:
                answer.close()
    return raised


# What an app does with a stream whose span the AWS instrumentation leaves open, and the kind of error that Struct has.
_OWN_STREAMS: dict[str, tuple[_Do, str | None]] = {
    "read": (lambda client: _read(_stream(client)), None),
    "read, inference profile": (lambda client: _read(_stream(client, _PROFILE)), None),
    "read, then closed": (lambda client: _read(_stream(client), close=True), None),
    "left, then read on": (lambda client: _read_on(_stream(client)), None),
    "an error event": (lambda client: _fail(EventStreamError, lambda: _stream(client, "meta.llama-failing")), "EventStreamError"),
    "a damaged event": (lambda client: _fail(ChecksumMismatch, lambda: _stream(client, "meta.llama-damaged")), "ChecksumMismatch"),
    "a damaged event, then closed": (lambda client: _fail(ChecksumMismatch, lambda: _stream(client, "meta.llama-damaged"), close=True), "ChecksumMismatch"),
    "no connection": (lambda client: _fail(EndpointConnectionError, lambda: _stream(_client("bedrock-runtime", "http://127.0.0.1:9", 1))), "EndpointConnectionError"),
    "no connection, without a stream": (
        lambda client: _fail(EndpointConnectionError, lambda: _client("bedrock-runtime", "http://127.0.0.1:9", 1).converse(**_ask(_CLAUDE))),
        "EndpointConnectionError"),
}


@pytest.mark.parametrize(("ask", "error"), _OWN_STREAMS.values(), ids=_OWN_STREAMS)
def test_an_apps_own_bedrock_stream_counts_once_when_it_is_over(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, caplog: pytest.LogCaptureFixture, ask: _Do, error: str | None
) -> None:
    _init(sdk)
    aws.bedrock_tokens = (51, 7, 300, 40)
    answer = ask(_client("bedrock-runtime", aws.endpoint))
    _flush(sdk)
    [record] = captured.aws_spans()  # while the app still has the answer
    del answer
    gc.collect()
    _flush(sdk)

    assert captured.aws_spans() == [record] and record.name.startswith("chat ")
    assert _usage(record) == ({} if error else _COUNTS) and (record.attributes or {})["gen_ai.provider.name"] == "aws.bedrock"
    assert ((record.attributes or {}).get("error.type"), record.status.status_code) == (error, StatusCode.ERROR if error else StatusCode.UNSET)
    assert not [log for log in caplog.records if log.levelno >= logging.WARNING]


@pytest.mark.parametrize("shut_down", [False, True], ids=["dropped", "open at a shutdown"])
@pytest.mark.parametrize("ask", [
    _stream, lambda client: client.converse_stream(**_ask(_CLAUDE))["stream"],
], ids=["invoke_model", "converse"])
def test_an_apps_own_bedrock_stream_that_it_leaves_counts_once(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, ask: _Do, shut_down: bool
) -> None:
    _init(sdk)
    stream = ask(_client("bedrock-runtime", aws.endpoint))
    for _ in stream:
        break
    left = time.time_ns()
    time.sleep(0.2)
    _flush(sdk)
    assert not captured.aws_spans()  # the app can still read on
    if shut_down:
        sdk.shutdown()
    del stream
    gc.collect()
    if not shut_down:
        _flush(sdk)

    [record] = captured.aws_spans()
    assert (record.attributes or {})["gen_ai.operation.name"] == "chat" and record.status.status_code is StatusCode.UNSET
    assert record.end_time is not None and record.end_time <= left


@pytest.mark.parametrize(("ask", "status"), [
    (_OWN_STREAMS["read"][0], StatusCode.UNSET),
    (lambda client: next(iter(_stream(client))), StatusCode.UNSET),
    (lambda client: _fail(EndpointConnectionError, lambda: _stream(
        _client("bedrock-runtime", "http://127.0.0.1:9", 1),
    )), StatusCode.ERROR),
], ids=["read", "left", "no connection"])
def test_a_bedrock_stream_counts_once_in_an_apps_own_opentelemetry_setup(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, ask: _Do, status: StatusCode
) -> None:
    provider, host = _host_provider()

    def hook(span: Any, *args: Any) -> None:
        span.app_reference = span

    BotocoreInstrumentor().instrument(tracer_provider=provider, request_hook=hook)
    try:
        _init(sdk)
        ask(_client("bedrock-runtime", aws.endpoint))
        gc.collect()
        provider.force_flush()
    finally:
        BotocoreInstrumentor().uninstrument()

    [record] = captured.aws_spans()
    assert record.name.startswith("chat ") and record.end_time and record.status.status_code is status
    assert (record.attributes or {})["gen_ai.provider.name"] == "aws.bedrock"
    assert not host.spans  # the instrumentation never ends it


def test_a_bedrock_stream_without_a_response_keeps_the_frameworks_error_kind(
    sdk: StructSDK, captured: _Captured
) -> None:
    provider, host = _host_provider()
    BotocoreInstrumentor().instrument(tracer_provider=provider)
    try:
        _init(sdk)
        client = _client("bedrock-runtime", "http://127.0.0.1:9", 1)
        names = {"gen_ai.operation.name": "chat", "error.type": "EndpointConnectionError"}
        with pytest.raises(EndpointConnectionError), provider.get_tracer("framework").start_as_current_span("chat", attributes=names):
            _in_a_window(lambda: client.converse_stream(**_ask(_CLAUDE)))
        gc.collect()
        provider.force_flush()
    finally:
        BotocoreInstrumentor().uninstrument()

    [record] = [span for span in captured.spans if (span.attributes or {}).get("gen_ai.operation.name") == "chat"]
    assert record.status.status_code is StatusCode.ERROR
    assert (record.attributes or {})["error.type"] == "EndpointConnectionError"
    assert len(host.spans) == 1


def test_a_converse_stream_isnt_recreated_without_a_hook_or_a_framework_owner(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    provider, host = _host_provider()
    BotocoreInstrumentor().instrument(tracer_provider=provider)
    try:
        _init(sdk)
        stream = _client("bedrock-runtime", aws.endpoint).converse_stream(**_ask(_CLAUDE))["stream"]
        next(iter(stream))
        del stream
        gc.collect()
        provider.force_flush()
    finally:
        BotocoreInstrumentor().uninstrument()

    assert not host.spans and not captured.spans


@pytest.mark.parametrize("method", ["converse", "invoke_model", "converse_stream", "invoke_model_with_response_stream"])
@pytest.mark.parametrize("paired", [False, True], ids=["direct", "framework"])
def test_aiobotocore_bedrock_counts_once_with_bedrocks_usage(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, method: str, paired: bool
) -> None:
    _init(sdk)
    host = _InMemorySpanExporter()
    assert sdk._tracer_provider is not None
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(host))
    aws.bedrock_tokens = (51, 7, 300, 40)
    create = _async_client(aws.endpoint)
    invoke = method.startswith("invoke")
    model = _LLAMA if invoke else _CLAUDE
    body = "body" if invoke else "stream"

    async def call() -> None:
        async with create("bedrock-runtime") as client:
            response = await getattr(client, method)(**(_body(model) if invoke else _ask(model)))
            if method.endswith("stream"):
                _flush(sdk)
                assert not captured.aws_spans()
                assert len(host.spans) == 1  # the app's exporter gets the AWS request as soon as it is answered
                assert [event async for event in response[body]]
            elif invoke:
                await response[body].read()

    async def main() -> None:
        if not paired:
            await call()
            return
        attributes = {"gen_ai.operation.name": "chat", "gen_ai.provider.name": "aws.bedrock", "gen_ai.request.model": model}
        with trace.get_tracer("framework").start_as_current_span("chat", attributes=attributes):
            window = core.suppress_genai_token()
            try:
                await call()
            finally:
                core.reset_genai(window)

    asyncio.run(main())
    _flush(sdk)
    [aws_span] = captured.aws_spans()
    [host_aws] = [span for span in host.spans if (span.attributes or {}).get("rpc.service") == "Bedrock Runtime"]
    assert aws_span.context == host_aws.context
    assert host_aws.name.startswith("Bedrock Runtime.") and not any(k.startswith("gen_ai.") for k in host_aws.attributes or {})
    [record] = [span for span in captured.spans if (span.attributes or {}).get("gen_ai.operation.name") == "chat"]
    assert record is (captured.named("chat")[0] if paired else aws_span)
    assert _usage(record) == ({**_COUNTS, "gen_ai.usage.cache_write.input_tokens": 40} if paired else _COUNTS)
    assert (record.attributes or {})["gen_ai.provider.name"] == "aws.bedrock"
    assert (record.attributes or {})["gen_ai.request.model"] == model


@pytest.mark.parametrize("finish", ["drop", "close", "shutdown", "fault", "cancel"])
def test_aiobotocore_bedrock_stream_that_does_not_finish_counts_once(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, finish: str
) -> None:
    _init(sdk)
    aws.bedrock_tokens = (51, 7, 300, 40)
    create = _async_client(aws.endpoint)

    async def main() -> None:
        async with create("bedrock-runtime") as client:
            model = "meta.llama-damaged" if finish == "fault" else _LLAMA
            stream = (await client.invoke_model_with_response_stream(**_body(model)))["body"]
            if finish == "fault":
                with pytest.raises(ChecksumMismatch):
                    async for _ in stream:
                        pass
                return
            reading = aiter(stream)
            await anext(reading)
            if finish == "cancel":
                with pytest.raises(asyncio.CancelledError, match="stop"):
                    await reading.athrow(asyncio.CancelledError("stop"))
                return
            await reading.aclose()
            _flush(sdk)
            assert not captured.aws_spans()  # it is still possible to read on
            if finish == "shutdown":
                sdk.shutdown()
            elif finish == "close":
                stream.close()
                _flush(sdk)
                assert len(captured.aws_spans()) == 1  # while the app still has the stream

    asyncio.run(main())
    gc.collect()
    if finish != "shutdown":
        _flush(sdk)

    [record] = captured.aws_spans()
    error = {"fault": "ChecksumMismatch", "cancel": "CancelledError"}.get(finish)
    assert record.status.status_code is (StatusCode.ERROR if error else StatusCode.UNSET)
    if finish == "cancel":
        assert record.status.description == "CancelledError"
    assert (record.attributes or {}).get("error.type") == error
    assert _usage(record) == {}


@pytest.mark.parametrize("connected", [True, False], ids=["refused", "no connection"])
def test_async_aws_instrumentation_keeps_the_apps_hooks_and_failure(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, connected: bool
) -> None:
    seen: list[Any] = []

    def request(span: Any, service: str, operation: str, params: dict[str, Any]) -> None:
        seen.append((service, operation, params["modelId"]))

    def response(span: Any, service: str, operation: str, result: dict[str, Any] | None) -> None:
        seen.append((service, operation, result["Error"]["Code"] if result else None))
        span.set_attribute("app.answered", True)

    _init(sdk, instrumentation_options={"aiobotocore": {"request_hook": request, "response_hook": response}})
    aws.fail("ConverseStream", 403, code="AccessDeniedException")
    create = _async_client(aws.endpoint if connected else "http://127.0.0.1:9")

    async def main() -> None:
        async with create("bedrock-runtime") as client:
            with pytest.raises(client.exceptions.AccessDeniedException if connected else EndpointConnectionError):
                await client.converse_stream(**_ask(_CLAUDE))

    asyncio.run(main())
    _flush(sdk)
    answer = "AccessDeniedException" if connected else None
    assert seen == [("bedrock-runtime", "ConverseStream", _CLAUDE), ("bedrock-runtime", "ConverseStream", answer)]
    [record] = captured.aws_spans()
    assert record.status.status_code is StatusCode.ERROR
    assert (record.attributes or {})["error.type"] == (answer or "EndpointConnectionError")
    assert (record.attributes or {})["gen_ai.provider.name"] == "aws.bedrock"
    assert (record.attributes or {})["app.answered"] is True


def test_an_apps_own_aiobotocore_instrumentation_keeps_its_aws_span(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    provider, host = _host_provider()
    AiobotocoreInstrumentor().instrument(tracer_provider=provider)
    create = _async_client(aws.endpoint)

    async def main() -> None:
        async with create("bedrock-runtime") as client:
            await client.converse(**_ask(_CLAUDE))

    try:
        _init(sdk)
        asyncio.run(main())
        provider.force_flush()
    finally:
        AiobotocoreInstrumentor().uninstrument()

    [record] = captured.aws_spans()
    [original] = host.spans
    assert record.context == original.context and record.name == original.name == "Bedrock Runtime.Converse"
    assert not any(key.startswith("gen_ai.") for key in record.attributes or {})


def test_an_apps_hooks_on_the_aws_instrumentation_still_run(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    seen: list[Any] = []

    def request_hook(span: Any, service: str, operation: str, params: dict[str, Any]) -> None:
        seen.append((service, operation, params["modelId"]))

    def response_hook(span: Any, service: str, operation: str, result: dict[str, Any]) -> None:
        span.set_attribute("app.answered", True)
        seen.append((service, operation, result["usage"]["inputTokens"]))
        if len(seen) > 2:
            raise ValueError("the app's hook")

    _init(sdk, instrumentation_options={"botocore": {"request_hook": request_hook, "response_hook": response_hook}})
    aws.bedrock_tokens = (51, 7, 300, 40)
    client = _client("bedrock-runtime", aws.endpoint)
    client.converse(**_ask(_CLAUDE))
    with pytest.raises(ValueError, match="the app's hook"):  # as without Struct
        client.converse(**_ask(_CLAUDE))
    _flush(sdk)

    assert seen == [("bedrock-runtime", "Converse", _CLAUDE), ("bedrock-runtime", "Converse", 51)] * 2
    assert [((span.attributes or {})["app.answered"], _usage(span)) for span in captured.aws_spans()] == [(True, _COUNTS)] * 2


@pytest.mark.parametrize("call", _COUNTED_ANSWERS.values(), ids=_COUNTED_ANSWERS)
def test_an_answer_that_struct_cannot_read_still_reaches_the_app(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, call: _Do
) -> None:
    def fail(*args: Any) -> None:
        raise RuntimeError("a fault in Struct")

    monkeypatch.setattr(_bedrock, "_keep", fail)
    aws.bedrock_tokens = (51, 7, 300, 40)
    client = _client("bedrock-runtime", aws.endpoint)
    untraced = call(client)
    _init(sdk)

    assert call(client) == untraced
    _flush(sdk)
    assert len(captured.aws_spans()) == 1


def test_pydantic_ais_bedrock_call_counts_once_and_a_tools_own_by_itself(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)
    client = _client("bedrock-runtime", aws.endpoint)
    agent = Agent(BedrockConverseModel(_CLAUDE, provider=BedrockProvider(bedrock_client=client)))

    async def streamed() -> None:
        async with agent.run_stream("hi") as result:
            assert await result.get_output() == fake_aws.COMPLETION
            client.converse(**_ask(_CLAUDE))  # the app's own, while pydantic-ai's chat span is the current one

    assert agent.run_sync("hi").output == fake_aws.COMPLETION
    asyncio.run(streamed())
    _flush(sdk)

    assert sorted(_counted(captured.spans)) == [(_BOTOCORE, *_TOKENS), ("pydantic-ai", *_TOKENS), ("pydantic-ai", *_TOKENS)]


class _Bedrock(BaseChatModel):
    """As langchain-aws calls Bedrock. LangChain's metadata names the model, or another one if the parameters do."""

    client: Any
    model: str = _CLAUDE
    named: bool = True

    @property
    def _llm_type(self) -> str:
        return "bedrock"

    @property
    def _identifying_params(self) -> dict[str, Any]:
        return {"model": self.model} if self.named else {}

    def _get_ls_params(self, *args: Any, **kwargs: Any) -> Any:
        return {**super()._get_ls_params(*args, **kwargs), **({"ls_model_name": "base model"} if self.named else {})}

    def _generate(self, messages: Any, *args: Any, **kwargs: Any) -> ChatResult:
        answer = self.client.converse(**_ask(self.model))["output"]["message"]["content"][0]["text"]
        return ChatResult(generations=[ChatGeneration(message=AIMessage(answer))])


@pytest.mark.parametrize("named", [True, False], ids=["names its model", "in metadata only"])
def test_langchains_bedrock_call_counts_once(sdk: StructSDK, captured: _Captured, aws: FakeAws, named: bool) -> None:
    _init(sdk)
    model = _Bedrock(client=_client("bedrock-runtime", aws.endpoint), named=named)

    assert [answer.content for answer in (model.invoke("hi"), asyncio.run(model.ainvoke("hi")))] == [fake_aws.COMPLETION] * 2
    model.client.converse(**_ask(_CLAUDE))  # the app's own
    _flush(sdk)

    assert sorted(_counted(captured.spans)) == [(_BOTOCORE, *_TOKENS), ("struct-sdk-langchain", *_TOKENS), ("struct-sdk-langchain", *_TOKENS)]


class BedrockLLM(LLM):
    """As langchain-aws's class of this name. The name is all that tells Struct the provider."""

    client: Any
    model: str = _TITAN

    @property
    def _llm_type(self) -> str:
        return "bedrock"

    @property
    def _identifying_params(self) -> dict[str, Any]:
        return {"model": self.model}

    def _call(self, *args: Any, **kwargs: Any) -> str:
        return json.loads(self.client.invoke_model(**_body(self.model))["body"].read())["results"][0]["outputText"]


def test_langchains_bedrock_text_model_counts_once_under_bedrock(sdk: StructSDK, captured: _Captured, aws: FakeAws) -> None:
    _init(sdk)

    assert BedrockLLM(client=_client("bedrock-runtime", aws.endpoint)).invoke("hi") == fake_aws.COMPLETION
    _flush(sdk)

    assert _counted(captured.spans) == [("struct-sdk-langchain", *_TOKENS)]
    assert [span.attributes["gen_ai.provider.name"] for span in captured.spans if span.name.startswith("chat ") and "gen_ai.provider.name" in span.attributes] == ["aws.bedrock"]


# ---------------------------------------------------------------------------
# Datadog ddtrace owns botocore
# ---------------------------------------------------------------------------


def _fake_ddtrace(monkeypatch: pytest.MonkeyPatch, patched: set[str]) -> None:
    ddtrace = types.ModuleType("ddtrace")
    monkey = types.ModuleType("ddtrace._monkey")
    monkey._get_patched_modules = lambda: patched  # type: ignore[attr-defined]
    monkeypatch.setitem(__import__("sys").modules, "ddtrace", ddtrace)
    monkeypatch.setitem(__import__("sys").modules, "ddtrace._monkey", monkey)


@pytest.mark.parametrize("patched", [{"botocore"}, {"aiobotocore"}, {"*"}], ids=["botocore", "aiobotocore", "unknown"])
def test_ddtrace_owned_aws_calls_still_reach_struct_without_struct_headers(
    sdk: StructSDK,
    captured: _Captured,
    aws: FakeAws,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    patched: set[str],
) -> None:
    # ddtrace 4.16 patches botocore by default and leaves aiobotocore off.
    if patched == {"*"}:
        monkeypatch.setitem(__import__("sys").modules, "ddtrace.bootstrap.sitecustomize", types.ModuleType("s"))
        monkeypatch.setitem(__import__("sys").modules, "ddtrace", types.ModuleType("ddtrace"))
        # Real ddtrace's pytest plugin preloads this submodule; an empty one
        # makes Struct's ownership query fail as it would under an unknown ddtrace.
        monkeypatch.setitem(__import__("sys").modules, "ddtrace._monkey", types.ModuleType("ddtrace._monkey"))
    else:
        _fake_ddtrace(monkeypatch, patched)
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")

    _init(sdk)
    with trace.get_tracer("app").start_as_current_span("request") as request:
        _client("s3", aws.endpoint).put_object(Bucket="journals", Key="dd.json", Body=b"{}")

        async def main() -> None:
            async with _async_client(aws.endpoint)("s3") as s3:
                await s3.put_object(Bucket="journals", Key="dd-async.json", Body=b"{}")

        asyncio.run(main())
    _flush(sdk)

    assert BotocoreInstrumentor().is_instrumented_by_opentelemetry
    assert AiobotocoreInstrumentor().is_instrumented_by_opentelemetry
    # urllib3 sits beneath botocore, not aiobotocore (which uses aiohttp).
    assert URLLib3Instrumentor().is_instrumented_by_opentelemetry is (patched == {"aiobotocore"})
    spans = captured.aws_spans()
    assert [s.name for s in spans] == ["S3.PutObject", "S3.PutObject"]
    assert all(s.parent is not None and s.parent.span_id == request.get_span_context().span_id for s in spans)
    # Datadog owns propagation: Struct adds no header to either request.
    assert [r.operation for r in aws.requests] == ["PutObject", "PutObject"]
    assert not [r for r in aws.requests if {"x-amzn-trace-id", "traceparent"} & set(r.headers)]
    notes = [r.getMessage() for r in caplog.records if "alongside Datadog ddtrace" in r.getMessage()]
    assert notes == [
        "Struct traces aiobotocore, botocore alongside Datadog ddtrace without propagating its trace "
        "context (HTTP headers, SNS message attributes, Lambda payloads); a propagator in "
        "instrumentation_options turns it back on."
    ]


def test_an_explicit_propagator_option_wins_under_ddtrace(
    sdk: StructSDK,
    captured: _Captured,
    aws: FakeAws,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    from opentelemetry.propagators.aws.aws_xray_propagator import AwsXRayPropagator

    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")
    _init(sdk, instrumentation_options={"botocore": {"propagator": AwsXRayPropagator()}})

    _client("s3", aws.endpoint).put_object(Bucket="journals", Key="k.json", Body=b"{}")
    _flush(sdk)

    assert "x-amzn-trace-id" in aws.requests[0].headers
    # Only aiobotocore, which kept Struct's default, is reported as quiet.
    assert [r.getMessage().split(" alongside")[0] for r in caplog.records if "alongside Datadog" in r.getMessage()] == [
        "Struct traces aiobotocore"
    ]


CALLER_TRACEPARENT = "00-11111111111111111111111111111111-2222222222222222-01"


def _traceparents(request: Any) -> list[Optional[str]]:
    """The traceparent message attribute of each SNS message in a form body,
    None for a message without one."""
    form = {k: v[0] for k, v in parse_qs(request.body.decode()).items()}
    batch = sorted({k.split(".Id")[0] + "." for k in form if k.startswith("PublishBatchRequestEntries.member.")
                    and k.endswith(".Id")})
    values = []
    for prefix in batch or [""]:
        names = {k: v for k, v in form.items() if k.startswith(f"{prefix}MessageAttributes.entry.") and k.endswith(".Name")}
        key = next((k for k, v in names.items() if v == "traceparent"), None)
        values.append(form[key.removesuffix(".Name") + ".Value.StringValue"] if key else None)
    return values


def _publish_and_invoke(aws: FakeAws) -> None:
    sns = _client("sns", aws.endpoint)
    attributes = {"traceparent": {"DataType": "String", "StringValue": CALLER_TRACEPARENT}}
    topic = "arn:aws:sns:us-west-2:000000000000:sample-fixture"
    sns.publish(TopicArn=topic, Message="m", MessageAttributes=attributes)
    sns.publish_batch(TopicArn=topic, PublishBatchRequestEntries=[
        {"Id": "a", "Message": "m", "MessageAttributes": attributes},
        {"Id": "b", "Message": "m"},
    ])
    _client("lambda", aws.endpoint).invoke(
        FunctionName="sample-fixture", Payload=json.dumps({"headers": {"traceparent": CALLER_TRACEPARENT}})
    )


def test_ddtrace_mode_writes_no_struct_context_into_messages_or_payloads(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)

    with trace.get_tracer("app").start_as_current_span("request"):
        _publish_and_invoke(aws)
    _flush(sdk)

    assert [s.attributes["rpc.method"] for s in captured.aws_spans()] == ["Publish", "PublishBatch", "Invoke"]
    publish, batch, invoke = aws.requests
    # The caller's own context is kept; Struct adds none, not even where the
    # caller set nothing.
    assert _traceparents(publish) == [CALLER_TRACEPARENT]
    assert _traceparents(batch) == [CALLER_TRACEPARENT, None]
    assert json.loads(invoke.body) == {"headers": {"traceparent": CALLER_TRACEPARENT}}


def test_without_ddtrace_contrib_still_propagates_into_messages_and_payloads(
    sdk: StructSDK, captured: _Captured, aws: FakeAws
) -> None:
    _init(sdk)

    _publish_and_invoke(aws)
    _flush(sdk)

    publish_span, batch_span, invoke_span = captured.aws_spans()
    publish, batch, invoke = aws.requests

    def ids(traceparent: Optional[str]) -> tuple[str, str]:
        assert traceparent is not None
        _, trace_id, span_id, _ = traceparent.split("-")
        return trace_id, span_id

    def ours(span: ReadableSpan) -> tuple[str, str]:
        return f"{span.context.trace_id:032x}", f"{span.context.span_id:016x}"

    assert [ids(t) for t in _traceparents(publish)] == [ours(publish_span)]
    assert [ids(t) for t in _traceparents(batch)] == [ours(batch_span)] * 2
    assert ids(json.loads(invoke.body)["headers"]["traceparent"]) == ours(invoke_span)


@pytest.mark.parametrize("payload", ['{"value": 1}', "[1, 2]"], ids=["no-headers", "array"])
def test_ddtrace_mode_sends_lambda_payloads_byte_for_byte(
    sdk: StructSDK,
    captured: _Captured,
    aws: FakeAws,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    payload: str,
) -> None:
    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.DEBUG)
    _init(sdk)

    _client("lambda", aws.endpoint).invoke(FunctionName="sample-fixture", Payload=payload)
    _flush(sdk)

    # contrib would parse the payload and add "headers" (or log an ERROR for an
    # array); a quiet instrumentor must not touch it at all.
    assert aws.requests[0].body == payload.encode()
    assert [s.attributes["rpc.method"] for s in captured.aws_spans()] == ["Invoke"]
    assert [r for r in caplog.records if r.name.startswith("opentelemetry.instrumentation.botocore")
            and r.levelno >= logging.WARNING] == []


def test_ddtrace_mode_logs_nothing_for_messages_at_the_attribute_limit(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.DEBUG)
    _init(sdk)
    attributes = {f"a{i}": {"DataType": "String", "StringValue": "v"} for i in range(8)}

    for _ in range(2):
        _client("sns", aws.endpoint).publish(
            TopicArn="arn:aws:sns:us-west-2:000000000000:sample-fixture", Message="m", MessageAttributes=attributes
        )

    assert [r for r in caplog.records if r.levelno >= logging.WARNING] == []
    assert _traceparents(aws.requests[0]) == [None]


@pytest.mark.parametrize("explicit", ["botocore", "aiobotocore"])
def test_an_explicit_propagator_keeps_its_own_clients_message_propagation(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, explicit: str
) -> None:
    from opentelemetry.propagators.aws.aws_xray_propagator import AwsXRayPropagator

    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk, instrumentation_options={explicit: {"propagator": AwsXRayPropagator()}})
    topic = "arn:aws:sns:us-west-2:000000000000:sample-fixture"

    _client("sns", aws.endpoint).publish(TopicArn=topic, Message="sync")

    async def main() -> None:
        async with _async_client(aws.endpoint)("sns") as sns:
            await sns.publish(TopicArn=topic, Message="async")

    asyncio.run(main())
    _flush(sdk)

    sync_request, async_request = aws.requests
    sync_span, async_span = captured.aws_spans()
    propagated = {
        "botocore": (sync_request, sync_span, async_request),
        "aiobotocore": (async_request, async_span, sync_request),
    }
    request, span, quiet = propagated[explicit]
    # The app's choice covers its own client only; the other stays quiet.
    (traceparent,) = _traceparents(request)
    assert traceparent is not None and traceparent.split("-")[1:3] == [
        f"{span.context.trace_id:032x}", f"{span.context.span_id:016x}"
    ]
    assert _traceparents(quiet) == [None]


def test_removing_structs_quiet_instrumentation_restores_contribs_default(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    # contrib's instrumentors are singletons that keep their propagator through
    # uninstrument() and re-construction.
    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)
    for instrumentor in (BotocoreInstrumentor(), AiobotocoreInstrumentor()):
        instrumentor.uninstrument()

    host = TracerProvider()
    BotocoreInstrumentor().instrument(tracer_provider=host)
    AiobotocoreInstrumentor().instrument(tracer_provider=host)
    try:
        with host.get_tracer("host").start_as_current_span("host-request"):
            _client("s3", aws.endpoint).put_object(Bucket="journals", Key="sync.json", Body=b"{}")
            _client("sns", aws.endpoint).publish(TopicArn="arn:aws:sns:us-west-2:000000000000:t", Message="m")

            async def main() -> None:
                async with _async_client(aws.endpoint)("s3") as s3:
                    await s3.put_object(Bucket="journals", Key="async.json", Body=b"{}")

            asyncio.run(main())
    finally:
        BotocoreInstrumentor().uninstrument()
        AiobotocoreInstrumentor().uninstrument()

    put, publish, async_put = aws.requests
    # The host's own default instrumentation propagates as contrib does.
    assert "x-amzn-trace-id" in put.headers and "x-amzn-trace-id" in async_put.headers
    assert _traceparents(publish) != [None]


def test_removing_one_quiet_aws_instrumentor_keeps_the_other_client_working_and_quiet(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    # contrib stacks both instrumentors' hooks on botocore's shared
    # Endpoint.prepare_request, and uninstrument() removes the outermost one.
    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)

    BotocoreInstrumentor().uninstrument()

    async def main() -> None:
        async with _async_client(aws.endpoint)("s3") as s3:
            await s3.put_object(Bucket="journals", Key="async.json", Body=b"{}")

    asyncio.run(main())
    AiobotocoreInstrumentor().uninstrument()
    _client("s3", aws.endpoint).put_object(Bucket="journals", Key="sync.json", Body=b"{}")
    _flush(sdk)

    # The remaining quiet client still records its call and propagates nothing.
    assert [s.name for s in captured.aws_spans()] == ["S3.PutObject"]
    assert [r.operation for r in aws.requests] == ["PutObject", "PutObject"]
    assert not [r for r in aws.requests if "x-amzn-trace-id" in r.headers]


def test_removing_quiet_aiobotocore_alone_keeps_sync_calls_working_and_quiet(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)

    AiobotocoreInstrumentor().uninstrument()
    _client("s3", aws.endpoint).put_object(Bucket="journals", Key="sync.json", Body=b"{}")
    _flush(sdk)

    assert [s.name for s in captured.aws_spans()] == ["S3.PutObject"]
    assert "x-amzn-trace-id" not in aws.requests[0].headers


def test_a_host_owned_aws_instrumentor_is_not_reported_as_quiet(
    sdk: StructSDK, captured: _Captured, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")
    host = TracerProvider()
    BotocoreInstrumentor().instrument(tracer_provider=host)
    try:
        _init(sdk)
        _client("s3", aws.endpoint).put_object(Bucket="journals", Key="k.json", Body=b"{}")

        async def main() -> None:
            async with _async_client(aws.endpoint)("s3") as s3:
                await s3.put_object(Bucket="journals", Key="async.json", Body=b"{}")

        asyncio.run(main())
        _flush(sdk)
    finally:
        BotocoreInstrumentor().uninstrument()

    # The host's own instrumentation is kept as it was, propagator included.
    sync_request, async_request = aws.requests
    assert "x-amzn-trace-id" in sync_request.headers
    assert [s.name for s in captured.aws_spans()] == ["S3.PutObject"]
    # Its hook is shared with aiobotocore, so the quiet client's HTTP requests
    # still carry X-Ray headers, naming Struct's span, and the note says so.
    (async_span,) = captured.aws_spans()
    assert async_request.headers["x-amzn-trace-id"].endswith(f"Parent={_xray(async_span)[1]};Sampled=1")
    notes = [r.getMessage() for r in caplog.records if "alongside Datadog ddtrace" in r.getMessage()]
    assert notes == [
        "Struct traces aiobotocore alongside Datadog ddtrace without writing its trace context into SNS "
        "message attributes or Lambda payloads; its HTTP requests carry the headers botocore's "
        "instrumentor writes through the request hook they share."
    ]


@pytest.mark.parametrize("explicit", ["botocore", "aiobotocore"])
def test_an_explicit_propagator_reaches_the_other_clients_http_requests(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture, explicit: str
) -> None:
    from opentelemetry.propagators.aws.aws_xray_propagator import AwsXRayPropagator

    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")
    _init(sdk, instrumentation_options={explicit: {"propagator": AwsXRayPropagator()}})

    _client("s3", aws.endpoint).put_object(Bucket="journals", Key="sync.json", Body=b"{}")

    async def main() -> None:
        async with _async_client(aws.endpoint)("s3") as s3:
            await s3.put_object(Bucket="journals", Key="async.json", Body=b"{}")

    asyncio.run(main())

    # contrib's two instrumentors share botocore's request hook, so the app's
    # propagator writes both clients' HTTP headers, and the note says so.
    assert all("x-amzn-trace-id" in r.headers for r in aws.requests)
    quiet = "aiobotocore" if explicit == "botocore" else "botocore"
    notes = [r.getMessage() for r in caplog.records if "alongside Datadog ddtrace" in r.getMessage()]
    assert notes == [
        f"Struct traces {quiet} alongside Datadog ddtrace without writing its trace context into SNS "
        f"message attributes or Lambda payloads; its HTTP requests carry the headers {explicit}'s "
        f"instrumentor writes through the request hook they share."
    ]


def test_removing_a_quiet_aws_instrumentor_keeps_foreign_hooks_as_they_were(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    import wrapt
    from botocore.endpoint import Endpoint

    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)

    def host_hook(wrapped: Any, instance: Any, args: Any, kwargs: Any) -> Any:
        args[0].headers["x-host-hook"] = "ran"
        return wrapped(*args, **kwargs)

    # A host hook outside Struct's, switched off. contrib's uninstrument()
    # removes the outermost hook, which is this one.
    beneath = Endpoint.__dict__["prepare_request"]
    dormant = wrapt.FunctionWrapper(beneath, host_hook, enabled=False)
    Endpoint.prepare_request = dormant
    try:
        BotocoreInstrumentor().uninstrument()
        assert Endpoint.__dict__["prepare_request"] is dormant

        async def main() -> None:
            async with _async_client(aws.endpoint)("s3") as s3:
                await s3.put_object(Bucket="journals", Key="async.json", Body=b"{}")

        asyncio.run(main())
    finally:
        Endpoint.prepare_request = dormant.__wrapped__

    # Still dormant, and the remaining quiet client still propagates nothing.
    assert not {"x-host-hook", "x-amzn-trace-id"} & set(aws.requests[0].headers)


def test_a_request_in_flight_during_teardown_still_completes_quietly(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    import wrapt
    from botocore.endpoint import Endpoint

    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)
    entered, resume = threading.Event(), threading.Event()

    def pausing_host_hook(wrapped: Any, instance: Any, args: Any, kwargs: Any) -> Any:
        entered.set()
        resume.wait(10)
        return wrapped(*args, **kwargs)

    beneath = Endpoint.__dict__["prepare_request"]
    Endpoint.prepare_request = wrapt.FunctionWrapper(beneath, pausing_host_hook)
    errors: list[BaseException] = []

    def call() -> None:
        try:
            _client("s3", aws.endpoint).put_object(Bucket="journals", Key="in-flight.json", Body=b"{}")
        except BaseException as error:  # noqa: BLE001 - recorded for the assertion
            errors.append(error)

    worker = threading.Thread(target=call)
    try:
        worker.start()
        assert entered.wait(10)
        BotocoreInstrumentor().uninstrument()
        resume.set()
        worker.join(10)
    finally:
        resume.set()
        Endpoint.prepare_request = beneath

    assert errors == []
    assert [r.operation for r in aws.requests] == ["PutObject"]
    assert "x-amzn-trace-id" not in aws.requests[0].headers


def test_a_plain_host_decorator_over_the_hooks_survives_teardown(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch
) -> None:
    from botocore.endpoint import Endpoint

    _fake_ddtrace(monkeypatch, {"botocore"})
    _init(sdk)
    beneath = Endpoint.__dict__["prepare_request"]

    def host_decorator(self: Any, request: Any) -> Any:
        return beneath.__get__(self, type(self))(request)

    Endpoint.prepare_request = host_decorator
    try:
        BotocoreInstrumentor().uninstrument()
        _client("s3", aws.endpoint).put_object(Bucket="journals", Key="decorated.json", Body=b"{}")
    finally:
        Endpoint.prepare_request = beneath

    assert [r.operation for r in aws.requests] == ["PutObject"]
    assert "x-amzn-trace-id" not in aws.requests[0].headers


def test_a_host_peer_whose_propagator_writes_nothing_is_not_reported_as_propagating(
    sdk: StructSDK, aws: FakeAws, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    from opentelemetry.propagators.composite import CompositePropagator

    _fake_ddtrace(monkeypatch, {"botocore"})
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")
    BotocoreInstrumentor().instrument(tracer_provider=TracerProvider(), propagator=CompositePropagator([]))
    try:
        _init(sdk)
    finally:
        BotocoreInstrumentor().uninstrument()

    notes = [r.getMessage() for r in caplog.records if "alongside Datadog ddtrace" in r.getMessage()]
    assert notes == [
        "Struct traces aiobotocore alongside Datadog ddtrace without propagating its trace context "
        "(HTTP headers, SNS message attributes, Lambda payloads); a propagator in "
        "instrumentation_options turns it back on."
    ]
