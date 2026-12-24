"""The Anthropic package's own spans (``anthropic`` 1.14.0 and later) next to Struct's.

From 1.14.0 the package makes an OpenTelemetry span for each API call. Struct receives one record of a
call: the ``chat`` span that covers it, with the package's token counts, other fields and ID. The host's
own exporters still receive every span as its creator wrote it, and a call that no ``chat`` span covers
keeps the package's.

Drives the real client over a mocked HTTP transport. The module skips with an older ``anthropic``;
``STRUCT_ANTHROPIC_SPANS_REQUIRED=1`` (CI, with ``--with anthropic==...``) turns the skip into a failure.
"""

from __future__ import annotations

import asyncio
import gc
import inspect
import json
import os
from typing import Any, AsyncIterator, Callable, Iterator, Optional, Sequence

import anthropic
import httpx
import pytest
from anthropic import _base_client
from anthropic.resources.beta.messages import messages as beta_messages
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExportResult
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import StatusCode

from struct_sdk import _anthropic_spans, core
from struct_sdk import anthropic as struct_anthropic
from struct_sdk._otel_logs import LogRecordExportResult
from struct_sdk.core import StructSDK, _patched_integrations

try:
    from anthropic._tracing import INSTRUMENTATION_SCOPE as PACKAGE_SCOPE
except ImportError:
    if os.environ.get("STRUCT_ANTHROPIC_SPANS_REQUIRED"):
        raise
    pytest.skip("this anthropic release makes no spans of its own", allow_module_level=True)

# Anthropic 2.x uses httpx2; older releases use httpx.
native_http: Any = getattr(_base_client, "httpx2", httpx)

MODEL = "claude-sonnet-5"
CALL: dict[str, Any] = {"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}
USAGE = {
    "input_tokens": 20, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40, "output_tokens": 7,
    "cache_creation": {"ephemeral_5m_input_tokens": 30, "ephemeral_1h_input_tokens": 10},
}
TOKENS = {
    "gen_ai.usage.input_tokens": 360,
    "gen_ai.usage.output_tokens": 7,
    "gen_ai.usage.cache_read.input_tokens": 300,
    "gen_ai.usage.cache_creation.input_tokens": 40,
}


def _message(**changes: Any) -> dict[str, Any]:
    return {
        "id": "msg_1", "type": "message", "role": "assistant", "model": MODEL,
        "content": [{"type": "text", "text": "hello"}], "stop_reason": "end_turn", "stop_sequence": None,
        "usage": USAGE, **changes,
    }


# As the API's documentation shows a stream: its last count has output tokens only.
EVENTS: list[dict[str, Any]] = [
    {"type": "message_start", "message": _message(content=[], stop_reason=None, usage={**USAGE, "output_tokens": 1})},
    {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
    {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hello"}},
    {"type": "content_block_stop", "index": 0},
    {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 7}},
    {"type": "message_stop"},
]


class _Unread(native_http.SyncByteStream, native_http.AsyncByteStream):
    """A body that is still on the connection when the call returns."""

    def __init__(self, body: bytes) -> None:
        self._body = body

    def __iter__(self) -> Iterator[bytes]:
        yield self._body

    async def __aiter__(self) -> AsyncIterator[bytes]:
        yield self._body


def _stream(events: Sequence[dict[str, Any]] = EVENTS) -> Any:
    body = b"".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode() for event in events)
    headers = {"content-type": "text/event-stream", "request-id": "req_1"}
    return native_http.Response(200, headers=headers, stream=_Unread(body))


def _answer(request: Any) -> Any:
    """What the API answers, inside the span an HTTP client's instrumentation makes."""
    with trace.get_tracer("http").start_as_current_span("POST"):
        body = json.loads(request.content)
        if "refused" in body.get("model", ""):
            error = {"type": "error", "error": {"type": "invalid_request_error", "message": "no"}}
            return native_http.Response(400, headers={"request-id": "req_1"}, json=error)
        if body.get("stream"):
            return _stream()
        return native_http.Response(200, headers={"request-id": "req_1"}, json=_message())


def _client(answer: Callable[[Any], Any] = _answer, kind: Any = anthropic.Anthropic, **options: Any) -> Any:
    http = native_http.AsyncClient if kind.__name__.startswith("Async") else native_http.Client
    if not options.get("region") and not options.get("aws_region"):
        options["api_key"] = "test-not-real"
    return kind(max_retries=0, http_client=http(transport=native_http.MockTransport(answer)), **options)


class _Backends:
    """What each of an app's two backends received: the host's own, and Struct."""

    def __init__(self, sdk: StructSDK, host: InMemorySpanExporter, received: list[ReadableSpan], logs: list[Any]) -> None:
        self.sdk, self.received, self.logs, self._host = sdk, received, logs, host

    def host(self) -> Sequence[ReadableSpan]:
        return self._host.get_finished_spans()

    def struct(self) -> list[ReadableSpan]:
        assert self.sdk._full_app is not None and self.sdk._tracer_provider is not None
        for pipeline in (*self.sdk._full_app.host_processors, self.sdk._tracer_provider, self.sdk._logger_provider):
            pipeline.force_flush()
        return self.received


@pytest.fixture()
def connect(monkeypatch: pytest.MonkeyPatch) -> Iterator[Callable[..., _Backends]]:
    """Starts Struct in an app, with a backend of its own unless ``host=False``."""

    def start(host: bool = True, **options: Any) -> _Backends:
        received: list[ReadableSpan] = []
        logs: list[Any] = []
        monkeypatch.setattr(
            core.OTLPSpanExporter, "export", lambda self, spans, *a, **k: received.extend(spans) or SpanExportResult.SUCCESS
        )
        monkeypatch.setattr(
            core.OTLPLogExporter, "export", lambda self, batch, *a, **k: logs.extend(batch) or LogRecordExportResult.SUCCESS
        )
        exporter = InMemorySpanExporter()
        if host:
            provider = TracerProvider()
            provider.add_span_processor(SimpleSpanProcessor(exporter))
            trace.set_tracer_provider(provider)
        sdk = StructSDK()
        sdk.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318", observations=False, **options)
        return _Backends(sdk, exporter, received, logs)

    def unpatch() -> None:
        struct_anthropic.unpatch()
        _patched_integrations.clear()

    # unpatch() leaves the beta classes, whose patch would keep an earlier test's tracer.
    for cls in (beta_messages.Messages, beta_messages.AsyncMessages):
        for name in ("create", "stream"):
            method = getattr(cls, name)
            monkeypatch.setattr(cls, name, getattr(method, "__struct_original__", method))
    unpatch()
    yield start
    unpatch()


@pytest.fixture()
def backends(connect: Callable[..., _Backends]) -> _Backends:
    return connect()


def _calls(spans: Sequence[ReadableSpan]) -> list[ReadableSpan]:
    return [span for span in spans if (span.attributes or {}).get("gen_ai.operation.name") == "chat"]


def _scope(span: ReadableSpan) -> str:
    return span.instrumentation_scope.name if span.instrumentation_scope else ""


def _named(spans: Sequence[ReadableSpan], name: str) -> ReadableSpan:
    [span] = [span for span in spans if span.name == name]
    return span


def _one_record(backends: _Backends) -> ReadableSpan:
    """Struct's record of the one call made: all its tokens, and the HTTP request still under it."""
    spans = backends.struct()
    [record] = _calls(spans)
    assert TOKENS.items() <= dict(record.attributes or {}).items()
    assert record.name == f"chat {MODEL}"
    assert record.status.status_code is StatusCode.OK
    assert _named(spans, "POST").parent == record.context
    return record


def _helper(client: Any) -> None:
    with client.messages.stream(**CALL) as stream:
        stream.until_done()


async def _async_streamed(client: Any) -> None:
    async for _ in await client.messages.create(stream=True, **CALL):
        pass


async def _async_helper(client: Any) -> None:
    async with client.messages.stream(**CALL) as stream:
        await stream.until_done()


async def _async_raw_streamed(client: Any) -> None:
    parsed = (await client.messages.with_raw_response.create(stream=True, **CALL)).parse()
    async for _ in await parsed if inspect.isawaitable(parsed) else parsed:
        pass


FORMS: dict[str, Callable[[Any], Any]] = {
    "ordinary": lambda client: client.messages.create(**CALL),
    "streamed": lambda client: list(client.messages.create(stream=True, **CALL)),
    "stream helper": _helper,
    "raw response": lambda client: client.messages.with_raw_response.create(**CALL).parse(),
    "raw response streamed": lambda client: list(client.messages.with_raw_response.create(stream=True, **CALL).parse()),
    "beta": lambda client: client.beta.messages.create(**CALL),
}
ASYNC_FORMS: dict[str, Callable[[Any], Any]] = {
    "ordinary": lambda client: client.messages.create(**CALL),
    "streamed": _async_streamed,
    "stream helper": _async_helper,
    "raw response streamed": _async_raw_streamed,
}


def test_struct_receives_one_record_and_the_hosts_backend_both(backends: _Backends) -> None:
    _client().messages.create(**CALL)

    record = _one_record(backends)
    package, struct = _calls(backends.host())
    assert (_scope(package), _scope(struct), _scope(record)) == (PACKAGE_SCOPE, *["struct-sdk-anthropic"] * 2)
    assert package.parent == struct.context
    assert _named(backends.host(), "POST").parent == package.context
    assert "gen_ai.usage.cache_write.input_tokens" not in (struct.attributes or {})


@pytest.mark.parametrize("agent", [True, False], ids=["in an agent", "on its own"])
@pytest.mark.parametrize("call", FORMS.values(), ids=FORMS)
def test_every_form_of_call_is_one_record(backends: _Backends, call: Callable[[Any], Any], agent: bool) -> None:
    if agent:
        with backends.sdk.agent(name="support"):
            call(_client())
        assert _one_record(backends).parent == _named(backends.struct(), "invoke_agent support").context
    else:
        call(_client())
        assert _one_record(backends).parent is None


@pytest.mark.parametrize("call", ASYNC_FORMS.values(), ids=ASYNC_FORMS)
def test_every_form_of_async_call_is_one_record(backends: _Backends, call: Callable[[Any], Any]) -> None:
    asyncio.run(call(_client(kind=anthropic.AsyncAnthropic)))
    _one_record(backends)


@pytest.mark.parametrize(
    ("kind", "options", "provider"),
    [
        (
            anthropic.AnthropicBedrock,
            {"aws_region": "us-east-1", "aws_access_key": "test-not-real", "aws_secret_key": "test-not-real"},
            "aws.bedrock",
        ),
        (
            anthropic.AnthropicVertex,
            {"region": "us-east5", "project_id": "test", "access_token": "test-not-real"},
            "gcp.vertex_ai",
        ),
    ],
    ids=["bedrock", "vertex"],
)
def test_a_platform_clients_call_is_one_record(
    backends: _Backends, kind: Any, options: dict[str, Any], provider: str
) -> None:
    _client(kind=kind, **options).messages.create(**CALL)
    assert (_one_record(backends).attributes or {})["gen_ai.provider.name"] == provider


def test_an_app_without_opentelemetry_of_its_own_gets_one_record(connect: Callable[..., _Backends]) -> None:
    backends = connect(host=False)
    _client().messages.create(**CALL)
    _one_record(backends)


def test_the_record_has_the_packages_fields_but_not_its_content_or_web_request(
    connect: Callable[..., _Backends], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("ANTHROPIC_OPEN_TELEMETRY_TRACES_CONTENT_MODE", "content")
    backends = connect()

    def answer(request: Any) -> Any:
        trace.get_current_span().set_attribute("app.tenant", "acme")
        trace.get_current_span().add_event("app.checked")
        return _answer(request)

    _client(answer).messages.create(**CALL)

    record = _one_record(backends)
    attributes = dict(record.attributes or {})
    assert attributes["anthropic.request.id"] == "req_1"
    assert attributes["anthropic.usage.cache_creation.ephemeral_1h_input_tokens"] == 10
    assert attributes["server.address"] == "api.anthropic.com"
    assert attributes["app.tenant"] == "acme"
    assert [event.name for event in record.events] == ["app.checked"]
    package = _calls(backends.host())[0]
    left_out = {"gen_ai.input.messages", "gen_ai.output.messages", "http.request.method", "http.response.status_code",
                "http.route", "url.full", "url.path", "url.scheme"}
    assert left_out <= set(package.attributes or {})
    assert not left_out & set(attributes)


def test_the_calls_content_record_is_linked_to_the_record_struct_receives(connect: Callable[..., _Backends]) -> None:
    with pytest.warns(UserWarning, match="content capture is enabled"):
        backends = connect(content_capture="event_only")
    _client().messages.create(**CALL)

    record = _one_record(backends)
    [content] = [log.log_record for log in backends.logs if "operation.details" in str(log.log_record.body)]
    assert (content.trace_id, content.span_id) == (record.context.trace_id, record.context.span_id)


def test_a_call_struct_does_not_trace_keeps_the_packages_span(backends: _Backends) -> None:
    client = _client(lambda request: native_http.Response(200, json=_message(content=[{"type": "text", "text": "7"}])))
    with backends.sdk.agent(name="support"):
        client.messages.parse(**CALL, output_format=int)
    [record] = _calls(backends.struct())
    assert _scope(record) == PACKAGE_SCOPE


@pytest.mark.parametrize("call", [FORMS["ordinary"], _helper], ids=["ordinary", "stream helper"])
def test_a_refused_call_is_one_failed_record(
    backends: _Backends, call: Callable[[Any], Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setitem(CALL, "model", "claude-refused")
    with pytest.raises(anthropic.BadRequestError):
        call(_client())
    [record] = _calls(backends.struct())
    assert record.status.status_code is StatusCode.ERROR
    assert (record.attributes or {})["error.type"] == "BadRequestError"


def test_a_stream_the_server_cuts_short_is_a_failed_record(backends: _Backends) -> None:
    """The app sees no error, so only the package's span has the failure."""
    list(_client(lambda request: _stream(EVENTS[:3])).messages.create(stream=True, **CALL))
    [record] = _calls(backends.struct())
    assert record.status.status_code is StatusCode.ERROR
    assert (record.attributes or {})["error.type"] == "api_error"


def test_a_flush_sends_an_answered_call_whose_stream_is_still_open(backends: _Backends) -> None:
    stream = _client().messages.create(stream=True, **CALL)
    while next(stream).type != "message_stop":
        pass
    assert _calls(backends.host())  # Struct's span has ended, and the package's has not
    record = _one_record(backends)
    stream.close()
    assert _calls(backends.struct()) == [record]


def test_a_raw_stream_waits_for_its_tokens(backends: _Backends) -> None:
    stream = _client().messages.with_raw_response.create(stream=True, **CALL).parse()
    assert _calls(backends.host())  # Struct's span has ended, and a flush has no tokens to send yet
    assert _calls(backends.struct()) == []
    list(stream)
    assert _one_record(backends).end_time == _calls(backends.host())[-1].end_time


def test_a_stream_the_app_drops_unread_is_one_record(backends: _Backends) -> None:
    _client().messages.with_raw_response.create(stream=True, **CALL)
    gc.collect()
    [record] = _calls(backends.struct())
    assert _scope(record) == "struct-sdk-anthropic"


def test_past_the_limit_the_oldest_waiting_call_is_two_records(
    backends: _Backends, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(_anthropic_spans, "_MAX_OPEN_SPANS", 2)
    streams = [_client().messages.with_raw_response.create(stream=True, **CALL).parse() for _ in range(2)]
    for stream in streams:
        list(stream)
    records = [(_scope(span), "gen_ai.usage.input_tokens" in (span.attributes or {})) for span in _calls(backends.struct())]
    assert records == [("struct-sdk-anthropic", False), (PACKAGE_SCOPE, True), ("struct-sdk-anthropic", True)]


def test_spans_that_cannot_be_merged_are_two_records(backends: _Backends, monkeypatch: pytest.MonkeyPatch) -> None:
    """As without the pairing. A later OpenTelemetry could change how a span is made."""
    monkeypatch.setattr(_anthropic_spans, "ReadableSpan", None)
    _client().messages.create(**CALL)
    stream = _client().messages.create(stream=True, **CALL)
    while next(stream).type != "message_stop":
        pass
    assert len(_calls(backends.struct())) == 3  # the flush sends the answered chat span
    stream.close()
    assert sorted(_scope(span) for span in _calls(backends.struct())) == [PACKAGE_SCOPE] * 2 + ["struct-sdk-anthropic"] * 2


def test_shutdown_sends_a_call_whose_other_span_is_still_open(backends: _Backends) -> None:
    unread = _client().messages.with_raw_response.create(stream=True, **CALL)
    chat = trace.get_tracer("framework").start_span("chat", attributes={"gen_ai.operation.name": "chat"})
    with trace.use_span(chat):
        _client().messages.parse(**CALL)
    backends.sdk.shutdown()
    assert [_scope(record) for record in _calls(backends.received)] == ["struct-sdk-anthropic", PACKAGE_SCOPE]
    unread.http_response.close()


@pytest.mark.parametrize("named", [None, MODEL, f"fallback:other-model,{MODEL}"])
def test_a_frameworks_current_chat_span_covers_the_call(backends: _Backends, named: Optional[str]) -> None:
    """AG2 names the model once it has answered, and a pydantic-ai fallback lists its models until then."""
    with trace.get_tracer("framework").start_as_current_span(f"chat {MODEL}") as chat:
        chat.set_attributes({"gen_ai.operation.name": "chat", **({"gen_ai.request.model": named} if named else {})})
        _client().messages.parse(**CALL)
        chat.set_attribute("gen_ai.request.model", MODEL)
        chat.set_status(StatusCode.OK)
    assert _scope(_one_record(backends)) == "framework"


@pytest.mark.parametrize("answers", ["other-model", MODEL])
def test_a_failed_attempt_keeps_its_own_record(backends: _Backends, answers: str) -> None:
    models = f"fallback:claude-refused,{answers}"
    with trace.get_tracer("framework").start_as_current_span("chat") as chat:
        chat.set_attributes({"gen_ai.operation.name": "chat", "gen_ai.request.model": models})
        with pytest.raises(anthropic.BadRequestError):
            _client().messages.parse(**{**CALL, "model": "claude-refused"})
        if answers == MODEL:
            _client().messages.parse(**CALL)
        chat.set_attribute("gen_ai.request.model", answers)
    spans = backends.struct()
    records = {(span.attributes or {})["gen_ai.request.model"]: span for span in _calls(spans)}
    assert set(records) == {"claude-refused", answers}
    assert records["claude-refused"].parent == records[answers].context
    assert {span.parent.span_id for span in spans if span.parent} <= {span.context.span_id for span in spans}
    assert records["claude-refused"].status.status_code is StatusCode.ERROR
    assert records[answers].status.status_code is not StatusCode.ERROR
    assert ("gen_ai.usage.input_tokens" in (records[answers].attributes or {})) is (answers == MODEL)


@pytest.mark.parametrize("model", [MODEL, "other-model"])
def test_an_apps_own_call_during_a_frameworks_stream_keeps_its_record(backends: _Backends, model: str) -> None:
    """LangChain names its chat span without making it current, and the app's code runs between chunks."""
    chat = trace.get_tracer("framework").start_span(f"chat {model}")
    chat.set_attributes({"gen_ai.operation.name": "chat", "gen_ai.request.model": model})
    window = core.suppress_genai_token(chat)
    if model == MODEL:
        _client().messages.create(**CALL)
    _client().messages.create(**CALL)
    core.reset_genai(window)
    chat.end()
    assert sorted(_scope(span) for span in _calls(backends.struct())) == [PACKAGE_SCOPE, "framework"]


def test_a_chat_span_struct_does_not_receive_hides_nothing(backends: _Backends) -> None:
    elsewhere = TracerProvider()
    attributes = {"gen_ai.operation.name": "chat", "gen_ai.request.model": MODEL}
    with elsewhere.get_tracer("framework").start_as_current_span("chat", attributes=attributes):
        _client().messages.parse(**CALL)
    [record] = _calls(backends.struct())
    assert _scope(record) == PACKAGE_SCOPE


def test_spans_on_two_providers_are_one_record(connect: Callable[..., _Backends], monkeypatch: pytest.MonkeyPatch) -> None:
    """A library the app imports can set up OpenTelemetry after Struct has its own tracers."""
    patch = struct_anthropic.patch

    def patch_then_set_up(sdk: StructSDK) -> None:
        patch(sdk)
        trace.set_tracer_provider(TracerProvider())

    monkeypatch.setattr(struct_anthropic, "patch", patch_then_set_up)
    backends = connect(host=False)
    assert trace.get_tracer_provider() is not backends.sdk.ai_tracer_provider
    _client().messages.create(**CALL)
    _one_record(backends)
