"""The Anthropic package's own spans (``anthropic`` 1.14.0 and later) next to Struct's.

From 1.14.0 the package makes an OpenTelemetry span for each API call. Struct receives it and the ``chat``
span that covers the call, each under its own ID, and only one of the two has the labels that Struct counts
model calls and tokens by. The host's own exporters receive every span as its creator wrote it.

Drives the real client over a mocked HTTP transport. The module skips with an older ``anthropic``;
``STRUCT_ANTHROPIC_SPANS_REQUIRED=1`` (CI, with ``--with anthropic==...``) turns the skip into a failure.
"""

from __future__ import annotations

import asyncio
import gc
import inspect
import itertools
import json
import os
import sys
import threading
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
from struct_sdk.core import StructSDK, _patched_integrations

try:
    from anthropic._tracing import INSTRUMENTATION_SCOPE as PACKAGE
except ImportError:
    if os.environ.get("STRUCT_ANTHROPIC_SPANS_REQUIRED"):
        raise
    pytest.skip("this anthropic release makes no spans of its own", allow_module_level=True)

# Anthropic 2.x uses httpx2; older releases use httpx.
native_http: Any = getattr(_base_client, "httpx2", httpx)

STRUCT = "struct-sdk-anthropic"
MODEL = "claude-sonnet-5"
CALL: dict[str, Any] = {"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}
CHAT = {"gen_ai.operation.name": "chat", "gen_ai.request.model": MODEL}
LABELS = {"gen_ai.operation.name", "gen_ai.provider.name", "gen_ai.request.model", "gen_ai.response.model"}
USAGE = {"input_tokens": 20, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40, "output_tokens": 7}
INPUT, OUTPUT = "gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"
TOKENS = {
    INPUT: 360, OUTPUT: 7,
    "gen_ai.usage.cache_read.input_tokens": 300, "gen_ai.usage.cache_creation.input_tokens": 40,
}


def _message(**changes: Any) -> dict[str, Any]:
    return {
        "id": "msg_1", "type": "message", "role": "assistant", "model": MODEL,
        "content": [{"type": "text", "text": "7"}], "stop_reason": "end_turn", "stop_sequence": None,
        "usage": USAGE, **changes,
    }


# As the API's documentation shows a stream: its last count has output tokens only.
EVENTS: list[dict[str, Any]] = [
    {"type": "message_start", "message": _message(content=[], stop_reason=None, usage={**USAGE, "output_tokens": 1})},
    {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
    {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "7"}},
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
    return native_http.Response(200, headers={"content-type": "text/event-stream"}, stream=_Unread(body))


def _answer(request: Any) -> Any:
    """What the API answers, inside the span an HTTP client's instrumentation makes."""
    with trace.get_tracer("http").start_as_current_span("POST"):
        body = json.loads(request.content)
        if "refused" in body.get("model", ""):
            error = {"type": "error", "error": {"type": "invalid_request_error", "message": "no"}}
            return native_http.Response(400, json=error)
        return _stream() if body.get("stream") else native_http.Response(200, json=_message())


def _client(answer: Callable[[Any], Any] = _answer, kind: Any = anthropic.Anthropic, **options: Any) -> Any:
    http = native_http.AsyncClient if kind.__name__.startswith("Async") else native_http.Client
    if not options.get("region") and not options.get("aws_region"):
        options["api_key"] = "test-not-real"
    return kind(max_retries=0, http_client=http(transport=native_http.MockTransport(answer)), **options)


class _Backends:
    """What each of an app's two backends received: the host's own, and Struct."""

    def __init__(self, sdk: StructSDK, host: InMemorySpanExporter, received: list[ReadableSpan]) -> None:
        self.sdk, self._received, self._host = sdk, received, host

    def host(self) -> Sequence[ReadableSpan]:
        return self._host.get_finished_spans()

    def struct(self) -> list[ReadableSpan]:
        assert self.sdk._full_app is not None and self.sdk._tracer_provider is not None
        for pipeline in (*self.sdk._full_app.host_processors, self.sdk._tracer_provider):
            pipeline.force_flush()
        return self._received


@pytest.fixture()
def connect(monkeypatch: pytest.MonkeyPatch) -> Iterator[Callable[..., _Backends]]:
    """Starts Struct in an app, with a backend of its own unless ``host=False``."""

    def start(host: bool = True) -> _Backends:
        received: list[ReadableSpan] = []
        monkeypatch.setattr(
            core.OTLPSpanExporter, "export", lambda self, spans, *a, **k: received.extend(spans) or SpanExportResult.SUCCESS
        )
        exporter = InMemorySpanExporter()
        if host:
            provider = TracerProvider()
            provider.add_span_processor(SimpleSpanProcessor(exporter))
            trace.set_tracer_provider(provider)
        sdk = StructSDK()
        sdk.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318", observations=False)
        return _Backends(sdk, exporter, received)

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


def _tokens(span: ReadableSpan) -> dict[str, Any]:
    return {key: value for key, value in (span.attributes or {}).items() if key in TOKENS}


def _one_counted(backends: _Backends, by: str, tokens: dict[str, Any] = TOKENS) -> ReadableSpan:
    """The span of scope ``by``, the only one that Struct counts. Struct has each span that the host's
    backend has, in the same place, and one that doesn't count has everything except the labels."""
    received = {span.context.span_id: span for span in backends.struct()}
    [record] = _calls(list(received.values()))
    assert (_scope(record), _tokens(record)) == (by, tokens)

    def place(span: ReadableSpan) -> tuple[Any, ...]:
        events = [(event.name, event.attributes) for event in span.events]
        return span.name, span.context, span.parent, span.status, span.start_time, span.end_time, events

    for made in _calls(backends.host()):
        sent = received[made.context.span_id]
        assert place(sent) == place(made)
        if sent is not record:
            kept = {k: v for k, v in (made.attributes or {}).items() if k not in LABELS and not k.startswith("gen_ai.usage.")}
            assert dict(sent.attributes or {}) == kept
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


FORMS: dict[str, tuple[Callable[[Any], Any], str]] = {
    "ordinary": (lambda client: client.messages.create(**CALL), STRUCT),
    "streamed": (lambda client: list(client.messages.create(stream=True, **CALL)), STRUCT),
    "stream helper": (_helper, STRUCT),
    "raw response": (lambda client: client.messages.with_raw_response.create(**CALL).parse(), STRUCT),
    "raw response streamed": (
        lambda client: list(client.messages.with_raw_response.create(stream=True, **CALL).parse()), PACKAGE,
    ),
    "beta": (lambda client: client.beta.messages.create(**CALL), STRUCT),
}
ASYNC_FORMS: dict[str, tuple[Callable[[Any], Any], str]] = {
    "ordinary": (lambda client: client.messages.create(**CALL), STRUCT),
    "streamed": (_async_streamed, STRUCT),
    "stream helper": (_async_helper, STRUCT),
    "raw response streamed": (_async_raw_streamed, PACKAGE),
}


@pytest.mark.parametrize(("call", "by"), FORMS.values(), ids=FORMS)
def test_every_form_of_call_counts_once(backends: _Backends, call: Callable[[Any], Any], by: str) -> None:
    with backends.sdk.agent(name="support", session_id="s-1"):
        call(_client())
    assert (_one_counted(backends, by).attributes or {})["gen_ai.conversation.id"] == "s-1"


@pytest.mark.parametrize(("call", "by"), ASYNC_FORMS.values(), ids=ASYNC_FORMS)
def test_every_form_of_async_call_counts_once(backends: _Backends, call: Callable[[Any], Any], by: str) -> None:
    asyncio.run(call(_client(kind=anthropic.AsyncAnthropic)))
    _one_counted(backends, by)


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
def test_a_platform_clients_call_counts_once(
    backends: _Backends, kind: Any, options: dict[str, Any], provider: str
) -> None:
    _client(kind=kind, **options).messages.create(**CALL)
    assert (_one_counted(backends, STRUCT).attributes or {})["gen_ai.provider.name"] == provider


def test_an_app_without_opentelemetry_of_its_own_counts_a_call_once(connect: Callable[..., _Backends]) -> None:
    backends = connect(host=False)
    _client().messages.create(**CALL)
    _one_counted(backends, STRUCT)


def test_the_hosts_backend_has_both_spans_as_they_were_made(backends: _Backends) -> None:
    _client().messages.with_raw_response.create(**CALL).parse()
    _one_counted(backends, STRUCT)
    package, chat = _calls(backends.host())
    assert (_scope(package), _tokens(package)[INPUT]) == (PACKAGE, 360)
    assert (_scope(chat), _tokens(chat)) == (STRUCT, {})


def test_a_call_struct_does_not_trace_keeps_the_packages_span(backends: _Backends) -> None:
    with backends.sdk.agent(name="support"):
        _client().messages.parse(**CALL, output_format=int)
    [record], [made] = _calls(backends.struct()), _calls(backends.host())
    assert (_scope(record), record.attributes) == (PACKAGE, made.attributes)


@pytest.mark.parametrize("call", [FORMS["ordinary"][0], _helper], ids=["ordinary", "stream helper"])
def test_a_refused_call_is_one_failed_call(
    backends: _Backends, call: Callable[[Any], Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setitem(CALL, "model", "claude-refused")
    with pytest.raises(anthropic.BadRequestError):
        call(_client())
    assert _one_counted(backends, STRUCT, tokens={}).status.status_code is StatusCode.ERROR


def test_a_stream_the_server_cuts_short_fails_on_the_packages_span(backends: _Backends) -> None:
    """The app sees no error, so only the package's span has the failure."""
    list(_client(lambda request: _stream(EVENTS[:3])).messages.create(stream=True, **CALL))
    record = _one_counted(backends, STRUCT, tokens={**TOKENS, OUTPUT: 1})
    [package] = [span for span in backends.struct() if _scope(span) == PACKAGE]
    assert (record.status.status_code, package.status.status_code) == (StatusCode.OK, StatusCode.ERROR)


def test_a_raw_stream_the_app_drops_counts_once(backends: _Backends) -> None:
    _client().messages.with_raw_response.create(stream=True, **CALL)
    gc.collect()
    _one_counted(backends, PACKAGE, tokens={})


@pytest.mark.parametrize("named", [None, MODEL, f"fallback:other-model,{MODEL}"])
def test_a_frameworks_current_chat_span_covers_the_call(backends: _Backends, named: Optional[str]) -> None:
    """AG2 names the model once it has answered, and a pydantic-ai fallback lists its models until then."""
    with trace.get_tracer("framework").start_as_current_span("chat") as chat:
        chat.set_attributes({"gen_ai.operation.name": "chat", **({"gen_ai.request.model": named} if named else {})})
        _client().messages.parse(**CALL, output_format=int)
    _one_counted(backends, "framework")


@pytest.mark.parametrize("current", [True, False])
def test_calls_under_one_chat_span_count_once_with_all_their_tokens(backends: _Backends, current: bool) -> None:
    """A framework that tries again, after a refusal or not. LangChain's chat span is not the current one."""
    chat = trace.get_tracer("framework").start_span(
        "chat", attributes={**CHAT, "gen_ai.request.model": f"fallback:claude-refused,{MODEL}", INPUT: 360, OUTPUT: 7}
    )
    window = None if current else core.suppress_genai_token(chat)
    with trace.use_span(chat if current else trace.INVALID_SPAN):
        with pytest.raises(anthropic.BadRequestError):
            _client().messages.parse(**{**CALL, "model": "claude-refused"}, output_format=int)
        for _ in range(2):
            _client().messages.parse(**CALL, output_format=int)
    core.reset_genai(window)
    chat.end()
    _one_counted(backends, "framework", tokens={key: 2 * value for key, value in TOKENS.items()})


def test_a_larger_count_on_the_chat_span_is_kept(backends: _Backends) -> None:
    """Before 2.22.0 the package's counts leave out an attempt that a first model declined."""
    with trace.get_tracer("framework").start_as_current_span("chat", attributes={**CHAT, INPUT: 500, OUTPUT: "?"}):
        _client().messages.parse(**CALL, output_format=int)
    _one_counted(backends, "framework", tokens={**TOKENS, INPUT: 500})


def test_a_stream_that_outlives_its_chat_span_counts_by_itself(backends: _Backends) -> None:
    """The chat span has the tokens of the first stream only."""
    chat = trace.get_tracer("framework").start_span("chat", attributes=CHAT)
    window = core.suppress_genai_token(chat)
    first, second = (_client().messages.create(stream=True, **CALL) for _ in range(2))
    core.reset_genai(window)
    list(first)
    chat.end()
    list(second)
    assert [(_scope(span), _tokens(span)) for span in _calls(backends.struct())] == [("framework", TOKENS), (PACKAGE, TOKENS)]


def test_another_models_call_under_a_chat_span_counts_by_itself(backends: _Backends) -> None:
    attributes = {**CHAT, "gen_ai.request.model": "other-model", INPUT: 5}
    with trace.get_tracer("framework").start_as_current_span("chat", attributes=attributes):
        _client().messages.parse(**CALL, output_format=int)
    assert sorted((_scope(span), (span.attributes or {})[INPUT]) for span in _calls(backends.struct())) == [
        (PACKAGE, 360), ("framework", 5)]


def test_a_chat_span_struct_does_not_receive_hides_nothing(backends: _Backends) -> None:
    with TracerProvider().get_tracer("framework").start_as_current_span("chat", attributes=CHAT):
        _client().messages.parse(**CALL, output_format=int)
    [record] = _calls(backends.struct())
    assert _scope(record) == PACKAGE


def test_spans_on_two_providers_count_once(connect: Callable[..., _Backends], monkeypatch: pytest.MonkeyPatch) -> None:
    """A library the app imports can set up OpenTelemetry after Struct has its own tracers."""
    patch = struct_anthropic.patch

    def patch_then_set_up(sdk: StructSDK) -> None:
        patch(sdk)
        trace.set_tracer_provider(TracerProvider())

    monkeypatch.setattr(struct_anthropic, "patch", patch_then_set_up)
    backends = connect(host=False)
    assert trace.get_tracer_provider() is not backends.sdk.ai_tracer_provider
    _client().messages.create(**CALL)
    _one_counted(backends, STRUCT)


@pytest.mark.parametrize("own", [{}, {INPUT: 360, OUTPUT: 7}], ids=["no tokens", "its own tokens"])
@pytest.mark.parametrize("first", ["chat", "package"])
def test_spans_that_two_threads_end_at_once_count_once(backends: _Backends, first: str, own: dict[str, Any]) -> None:
    """One thread ends a span, and at each line in turn the other thread ends the other span."""
    reached = True
    for step in itertools.count():
        if not reached:
            break
        chat = trace.get_tracer("framework").start_span("chat", attributes=CHAT)
        with trace.use_span(chat):
            package = trace.get_tracer(PACKAGE).start_span("anthropic.messages.create", attributes=CHAT)
        chat.set_attributes(own)
        package.set_attributes({INPUT: 360, OUTPUT: 7})
        spans = {"chat": chat, "package": package}
        ending = spans.pop(first)
        other = threading.Thread(target=spans.popitem()[1].end)
        lines = itertools.count()

        def at_line(frame: Any, event: str, arg: Any) -> Any:
            if event == "line" and next(lines) == step:
                other.start()
                other.join()
            return at_line

        previous = sys.gettrace()
        sys.settrace(lambda frame, event, arg: at_line if frame.f_code is _anthropic_spans.sent.__code__ else None)
        try:
            ending.end()
        finally:
            sys.settrace(previous)
        reached = other.ident is not None
        if not reached:
            other.start()
            other.join()
        [record] = _calls(backends.struct())
        assert (_tokens(record), len(backends.struct())) == ({INPUT: 360, OUTPUT: 7}, 2), f"at line {step}"
        backends.struct().clear()
    assert step > 10


def test_a_call_that_never_ends_is_forgotten(backends: _Backends) -> None:
    chat = trace.get_tracer("framework").start_span("chat", attributes=CHAT)
    with trace.use_span(chat):
        package = trace.get_tracer(PACKAGE).start_span("anthropic.messages.create", attributes=CHAT)
    assert {chat.get_span_context().span_id, package.get_span_context().span_id} <= set(_anthropic_spans._calls)
    del chat, package
    gc.collect()
    assert not _anthropic_spans._calls
