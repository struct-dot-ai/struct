"""The Anthropic package's own spans (``anthropic`` 1.14.0 and later) next to Struct's: both arrive, and
only one has the labels that Struct counts model calls and tokens by.

Drives the real client over a mocked HTTP transport. Skips with an older ``anthropic``, such as the
locked one. test_anthropic_versions.py runs it on two releases that make these spans.
"""

from __future__ import annotations

import asyncio
import contextlib
import gc
import inspect
import itertools
import json
import os
import sys
import threading
import weakref
from typing import Any, AsyncIterator, Callable, Iterator, Optional, Sequence

import anthropic
import httpx
import pytest
from anthropic import _base_client
from anthropic.resources.beta.messages import messages as beta_messages
from langchain_core.callbacks import BaseCallbackHandler
from langchain_core.language_models import BaseChatModel
from langchain_core.messages import AIMessage, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExportResult
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.trace.sampling import Decision, StaticSampler
from opentelemetry.trace import StatusCode

from struct_sdk import _anthropic_spans, core
from struct_sdk import anthropic as struct_anthropic
from struct_sdk.core import StructSDK, _patched_integrations
from struct_sdk.pydantic_ai import _GuardedTracer

PACKAGE = pytest.importorskip("anthropic._tracing", reason="this release makes no spans").INSTRUMENTATION_SCOPE

# Anthropic 2.x uses httpx2; older releases use httpx.
native_http: Any = getattr(_base_client, "httpx2", httpx)

_Do = Callable[[Any], Any]
_Connect = Callable[..., Any]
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
FAILS_PARTWAY = [*EVENTS[:3], {"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}]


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


def _client(answer: _Do = _answer, kind: Any = anthropic.Anthropic, **options: Any) -> Any:
    http = native_http.AsyncClient if kind.__name__.startswith("Async") else native_http.Client
    if "region" not in options:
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
def connect(monkeypatch: pytest.MonkeyPatch) -> Iterator[_Connect]:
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
def backends(connect: _Connect) -> _Backends:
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


async def _async_ordinary(client: Any) -> None:
    await client.messages.create(**CALL)


async def _async_helper(client: Any) -> None:
    async with client.messages.stream(**CALL) as stream:
        await stream.until_done()


async def _async_raw_streamed(client: Any) -> None:
    parsed = (await client.messages.with_raw_response.create(stream=True, **CALL)).parse()
    async for _ in await parsed if inspect.isawaitable(parsed) else parsed:
        pass


FORMS: dict[str, tuple[_Do, str]] = {
    "ordinary": (lambda client: client.messages.create(**CALL), STRUCT),
    "streamed": (lambda client: list(client.messages.create(stream=True, **CALL)), STRUCT),
    "stream helper": (_helper, STRUCT),
    "raw response": (lambda client: client.messages.with_raw_response.create(**CALL).parse(), STRUCT),
    "raw response streamed": (
        lambda client: list(client.messages.with_raw_response.create(stream=True, **CALL).parse()), PACKAGE,
    ),
    "beta": (lambda client: client.beta.messages.create(**CALL), STRUCT),
    "async": (_async_ordinary, STRUCT),
    "async stream helper": (_async_helper, STRUCT),
    "async raw response streamed": (_async_raw_streamed, PACKAGE),
}


@pytest.mark.parametrize(("call", "by"), FORMS.values(), ids=FORMS)
def test_every_form_of_call_counts_once(backends: _Backends, call: _Do, by: str) -> None:
    with backends.sdk.agent(name="support", session_id="s-1"):
        if inspect.iscoroutinefunction(call):
            asyncio.run(call(_client(kind=anthropic.AsyncAnthropic)))
        else:
            call(_client())
    assert (_one_counted(backends, by).attributes or {})["gen_ai.conversation.id"] == "s-1"


def test_a_platform_clients_call_counts_once(backends: _Backends) -> None:
    vertex: dict[str, Any] = {"region": "us-east5", "project_id": "test", "access_token": "test-not-real"}
    _client(kind=anthropic.AnthropicVertex, **vertex).messages.create(**CALL)
    assert (_one_counted(backends, STRUCT).attributes or {})["gen_ai.provider.name"] == "gcp.vertex_ai"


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
def test_a_refused_call_is_one_failed_call(backends: _Backends, call: _Do, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(CALL, "model", "claude-refused")
    with pytest.raises(anthropic.BadRequestError):
        call(_client())
    assert _one_counted(backends, STRUCT, tokens={}).status.status_code is StatusCode.ERROR


def test_a_stream_the_server_cuts_short_is_one_failed_call(backends: _Backends) -> None:
    """The app sees no error, so only the package's span has the failure."""
    list(_client(lambda request: _stream(EVENTS[:3])).messages.create(stream=True, **CALL))
    [record], [made] = _calls(backends.struct()), [span for span in backends.host() if _scope(span) == STRUCT]
    assert (record.context, _tokens(record)) == (made.context, {**TOKENS, OUTPUT: 1})
    assert (made.status.status_code, record.status.status_code) == (StatusCode.OK, StatusCode.ERROR)
    assert (record.attributes or {})["error.type"] == "api_error"


def test_a_stream_that_fails_in_the_app_keeps_the_error_the_app_saw(backends: _Backends) -> None:
    with pytest.raises(anthropic.APIStatusError):
        list(_client(lambda request: _stream(FAILS_PARTWAY)).messages.create(stream=True, **CALL))
    record = _one_counted(backends, STRUCT, tokens={**TOKENS, OUTPUT: 1})
    [made] = [span for span in backends.host() if _scope(span) == STRUCT]
    assert (record.attributes or {})["error.type"] == (made.attributes or {})["error.type"]


@pytest.mark.parametrize("ends_first", ["the call", "the chat span"])
def test_a_frameworks_stream_that_fails_partway_keeps_the_tokens_it_used(backends: _Backends, ends_first: str) -> None:
    """LangChain's and LlamaIndex's chat spans have no token counts then."""
    chat = trace.get_tracer("framework").start_span("chat", attributes=CHAT)
    window = core.suppress_genai_token(owner=chat)
    stream = _client(lambda request: _stream(FAILS_PARTWAY)).messages.create(stream=True, **CALL)
    core.reset_genai(window)
    chat.set_status(StatusCode.ERROR)
    if ends_first == "the chat span":
        chat.end()
    with pytest.raises(anthropic.APIStatusError):
        list(stream)
    chat.end()
    counted_on = "framework" if ends_first == "the call" else PACKAGE
    record = _one_counted(backends, counted_on, tokens={key: value for key, value in TOKENS.items() if key != OUTPUT})
    assert record.status.status_code is StatusCode.ERROR


@pytest.mark.parametrize("attempts", [["cut", MODEL], [MODEL, "claude-refused"]], ids=["cut, answered", "answered, refused"])
def test_a_framework_that_got_its_answer_has_no_failed_call(backends: _Backends, attempts: list[str]) -> None:
    chat = trace.get_tracer("framework").start_span("chat", attributes={"gen_ai.operation.name": "chat"})
    window = core.suppress_genai_token(owner=chat)
    for model in attempts:
        client = _client(lambda request: _stream(EVENTS[:3])) if model == "cut" else _client()
        with contextlib.suppress(anthropic.BadRequestError):
            list(client.messages.create(stream=True, **{**CALL, "model": model}))
    core.reset_genai(window)
    chat.end()
    assert [(_scope(span), span.status.status_code) for span in _calls(backends.struct())] == [("framework", StatusCode.UNSET)]


def test_a_raw_stream_the_app_drops_counts_once(backends: _Backends) -> None:
    _client().messages.with_raw_response.create(stream=True, **CALL)
    gc.collect()
    _one_counted(backends, PACKAGE, tokens={})


@pytest.mark.parametrize("named", [None, MODEL, f"fallback:other-model,{MODEL}"])
def test_a_frameworks_current_chat_span_covers_the_call(backends: _Backends, named: Optional[str]) -> None:
    """AG2 names the model once it has answered, and a pydantic-ai fallback lists its models until then."""
    tracer = trace.get_tracer("framework")
    with (_GuardedTracer(tracer) if named and "," in named else tracer).start_as_current_span("chat") as chat:
        chat.set_attributes({"gen_ai.operation.name": "chat", **({"gen_ai.request.model": named} if named else {})})
        _client().messages.parse(**CALL, output_format=int)
    _one_counted(backends, "framework")


@pytest.mark.parametrize("current", [True, False])
def test_calls_under_one_chat_span_count_once_with_all_their_tokens(backends: _Backends, current: bool) -> None:
    """A framework that tries again, after a refusal or not. LangChain's chat span is not the current one."""
    chat = trace.get_tracer("framework").start_span("chat", attributes={"gen_ai.operation.name": "chat", INPUT: 360, OUTPUT: 7})
    window = None if current else core.suppress_genai_token(owner=chat)
    with trace.use_span(chat if current else trace.INVALID_SPAN):
        with pytest.raises(anthropic.BadRequestError):
            _client().messages.parse(**{**CALL, "model": "claude-refused"}, output_format=int)
        for _ in range(2):
            _client().messages.parse(**CALL, output_format=int)
    core.reset_genai(window)
    chat.end()
    _one_counted(backends, "framework", tokens={key: 2 * value for key, value in TOKENS.items()})


class _LangChain(BaseChatModel):
    """A LangChain chat model on the package's client."""

    @property
    def _llm_type(self) -> str:
        return "anthropic"

    @property
    def _identifying_params(self) -> dict[str, Any]:
        return {"model": MODEL}

    def _generate(self, *args: Any, **kwargs: Any) -> ChatResult:
        answer = _client().messages.create(**CALL)
        return ChatResult(generations=[ChatGeneration(message=AIMessage(answer.content[0].text))])


def test_calls_from_an_apps_langchain_callbacks_count_by_themselves(backends: _Backends) -> None:
    """They ask for the same model as the LangChain call they are made in."""

    def app(event: str) -> Any:
        call = {event: lambda self, *args, **kwargs: _client().messages.create(**CALL)}
        return type("App", (BaseCallbackHandler,), call)()

    _LangChain(callbacks=[app("on_chat_model_start")]).invoke("hi", {"callbacks": [app("on_llm_end")]})
    counted = [(_scope(span), _tokens(span)) for span in _calls(backends.struct())]
    assert sorted(scope for scope, _ in counted) == [STRUCT, STRUCT, "struct-sdk-langchain"]
    assert [tokens for _, tokens in counted] == [TOKENS] * 3


@pytest.mark.parametrize("prompt_is_known", [True, False])
def test_each_prompt_of_a_langchain_call_counts_its_own_tokens(backends: _Backends, prompt_is_known: bool) -> None:
    """On a task of its own, a request doesn't show which prompt it is for. LangChain's counts stand then."""

    def answer(request: Any) -> Any:
        size = int(json.loads(request.content)["messages"][0]["content"])
        return native_http.Response(200, json=_message(usage={"input_tokens": size, "output_tokens": 1}))

    class Model(_LangChain):
        async def _agenerate(self, messages: Any, *args: Any, **kwargs: Any) -> ChatResult:
            call = {**CALL, "messages": [{"role": "user", "content": messages[0].content}]}
            request = _client(answer, anthropic.AsyncAnthropic).messages.create(**call)
            if prompt_is_known:
                await request
                return ChatResult(generations=[ChatGeneration(message=AIMessage("7"))])
            used = (await asyncio.create_task(request)).usage.input_tokens
            message = AIMessage("7", usage_metadata={"input_tokens": used, "output_tokens": 1, "total_tokens": used + 1})
            return ChatResult(generations=[ChatGeneration(message=message)])

    asyncio.run(Model().agenerate([[HumanMessage(size)] for size in ("100", "200", "300")]))
    counted = sorted((_tokens(span)[INPUT], _scope(span)) for span in _calls(backends.struct()))
    assert counted == [(size, "struct-sdk-langchain") for size in (100, 200, 300)]


@pytest.mark.parametrize(
    ("tries", "outcome", "counted"),
    [
        (["claude-refused", MODEL], {INPUT: 360}, [(PACKAGE, {}), ("framework", TOKENS)]),
        (["claude-refused"], {"gen_ai.request.model": "other-model", INPUT: 5}, [(PACKAGE, {}), ("framework", {INPUT: 5})]),
        (["claude-refused"], {"gen_ai.request.model": "other-model"}, [(PACKAGE, {}), ("framework", {})]),
        (["claude-refused", "claude-refused-too"], None, [(PACKAGE, {}), (PACKAGE, {})]),
    ],
    ids=["claude answers", "another model answers", "another model answers without counts", "no model answers"],
)
def test_a_failed_try_before_a_frameworks_next_model_counts_by_itself(
    backends: _Backends, tries: list[str], outcome: Optional[dict[str, Any]], counted: list[Any]
) -> None:
    """pydantic-ai has one chat span for all of its fallback model's tries."""
    models = f"fallback:claude-refused,claude-refused-too,{MODEL},other-model"
    attributes = {**CHAT, "gen_ai.request.model": models, "gen_ai.conversation.id": "s-1"}
    with trace.get_tracer("framework").start_as_current_span("chat", attributes=attributes) as chat:
        for model in tries:
            with contextlib.suppress(anthropic.BadRequestError):
                _client().messages.parse(**{**CALL, "model": model}, output_format=int)
        chat.set_attributes(outcome or {})
        chat.set_status(StatusCode.UNSET if outcome else StatusCode.ERROR)
    records = _calls(backends.struct())
    assert [(_scope(span), _tokens(span)) for span in records] == counted
    assert [span.status.status_code is StatusCode.ERROR for span in records] == [scope == PACKAGE for scope, _ in counted]
    assert {(span.attributes or {})["gen_ai.conversation.id"] for span in records} == {"s-1"}


def test_a_larger_count_on_the_chat_span_is_kept(backends: _Backends) -> None:
    """Before 2.22.0 the package's counts leave out an attempt that a first model declined."""
    with trace.get_tracer("framework").start_as_current_span("chat", attributes={**CHAT, INPUT: 500, OUTPUT: "?"}):
        _client().messages.parse(**CALL, output_format=int)
    _one_counted(backends, "framework", tokens={**TOKENS, INPUT: 500})


def test_a_stream_that_outlives_its_chat_span_counts_by_itself(backends: _Backends) -> None:
    """The chat span has the tokens of the first stream only."""
    chat = trace.get_tracer("framework").start_span("chat", attributes=CHAT)
    window = core.suppress_genai_token(owner=chat)
    first, second = (_client().messages.create(stream=True, **CALL) for _ in range(2))
    core.reset_genai(window)
    list(first)
    chat.end()
    list(second)
    assert [(_scope(span), _tokens(span)) for span in _calls(backends.struct())] == [("framework", TOKENS), (PACKAGE, TOKENS)]


@pytest.mark.parametrize("model", ["other-model", MODEL], ids=["another model's", "one that ended"])
def test_a_call_its_current_chat_span_does_not_cover_counts_by_itself(backends: _Backends, model: str) -> None:
    """A task that was started under a chat span still has it as the current one after its end."""
    chat = trace.get_tracer("framework").start_span("chat", attributes={**CHAT, "gen_ai.request.model": model, INPUT: 5})
    if model == MODEL:
        chat.end()
    with trace.use_span(chat):
        _client().messages.parse(**CALL, output_format=int)
    chat.end()
    counted = [(_scope(span), (span.attributes or {})[INPUT]) for span in _calls(backends.struct())]
    assert sorted(counted) == [(PACKAGE, 360), ("framework", 5)]


@pytest.mark.parametrize("decision", [Decision.RECORD_AND_SAMPLE, Decision.RECORD_ONLY], ids=["another provider's", "not sampled"])
def test_a_chat_span_struct_does_not_receive_hides_nothing(backends: _Backends, decision: Decision) -> None:
    provider = TracerProvider(sampler=StaticSampler(decision))
    if decision is Decision.RECORD_ONLY:
        provider.add_span_processor(core._span_processor("http://localhost:4318", {}))
    window = core.suppress_genai_token(owner=provider.get_tracer("framework").start_span("chat", attributes=CHAT))
    _client().messages.create(**CALL)
    core.reset_genai(window)
    assert [_scope(span) for span in _calls(backends.struct())] == [PACKAGE]


@pytest.mark.parametrize("is_async", [False, True])
def test_a_call_inside_a_stream_block_counts_by_itself(backends: _Backends, is_async: bool) -> None:
    async def run(client: Any) -> None:
        async with client.messages.stream(**CALL) as stream:
            await client.messages.create(**CALL)
            await stream.until_done()

    if is_async:
        asyncio.run(run(_client(kind=anthropic.AsyncAnthropic)))
    else:
        with _client().messages.stream(**CALL) as stream:
            _client().messages.create(**CALL)
            stream.until_done()
    assert [(_scope(span), _tokens(span)) for span in _calls(backends.struct())] == [(STRUCT, TOKENS)] * 2


def test_the_packages_other_spans_keep_their_fields(backends: _Backends) -> None:
    with trace.get_tracer("framework").start_as_current_span("chat", attributes=CHAT):
        _client().messages.count_tokens(model=MODEL, messages=CALL["messages"])
    [counting] = [span for span in backends.struct() if _scope(span) == PACKAGE]
    assert (counting.attributes or {})["gen_ai.request.model"] == MODEL


def test_spans_on_two_providers_count_once(connect: _Connect, monkeypatch: pytest.MonkeyPatch) -> None:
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


def _open_call(provider: Optional[TracerProvider] = None) -> tuple[TracerProvider, Any, Any]:
    if provider is None:
        provider = TracerProvider(shutdown_on_exit=False)
        provider.add_span_processor(core._span_processor("http://localhost:4318", {}))
    chat = provider.get_tracer("framework").start_span("chat", attributes=CHAT)
    with trace.use_span(chat):
        package = provider.get_tracer(PACKAGE).start_span("anthropic.messages.create", attributes=CHAT)
    package.set_attributes({INPUT: 360, OUTPUT: 7})
    return provider, chat, package


def _during(act: Callable[[], Any], step: int, meanwhile: Callable[[], Any]) -> bool:
    """Do ``act``. At that line of the pairing another thread does ``meanwhile``: False if there were fewer."""
    other, lines, files = threading.Thread(target=meanwhile), itertools.count(), (_anthropic_spans.__file__, weakref.__file__)

    def at_line(frame: Any, event: str, arg: Any) -> Any:
        if event == "line" and next(lines) == step:
            other.start()
            other.join()
        return at_line

    previous = sys.gettrace()
    sys.settrace(lambda frame, event, arg: at_line if frame.f_code.co_filename in files else None)
    try:
        act()
    finally:
        sys.settrace(previous)
    return other.ident is not None


@pytest.mark.parametrize("own", [{}, {INPUT: 360, OUTPUT: 7}], ids=["no tokens", "its own tokens"])
@pytest.mark.parametrize("meanwhile", ["the other ends", "shutdown before the other ends", "shutdown after the other ended"])
@pytest.mark.parametrize("ending", ["chat", "package"])
def test_a_call_counts_once_whatever_happens_while_a_span_ends(
    backends: _Backends, ending: str, meanwhile: str, own: dict[str, Any]
) -> None:
    """One thread ends a span, and at each line in turn another thread does the rest."""
    for step in itertools.count():
        provider, chat, package = _open_call()
        chat.set_attributes(own)
        span, other = (chat, package) if ending == "chat" else (package, chat)
        if meanwhile == "shutdown after the other ended":
            other.end()
        reached = _during(span.end, step, other.end if meanwhile == "the other ends" else provider.shutdown)
        both = meanwhile == "the other ends"
        if both and not reached:
            other.end()
        assert not both or not list(_anthropic_spans.unfinished()), f"at line {step}"
        provider.shutdown()
        other.end()
        counted = [_tokens(record) for record in _calls(backends._received)]
        assert counted == [{INPUT: 360, OUTPUT: 7}] or (not counted and reached and not both), f"at line {step}"
        assert not both or len(backends._received) == 2, f"at line {step}"
        backends._received.clear()
        if not reached:
            break
    assert step > 10


def test_a_call_that_starts_during_a_shutdown_hides_no_other(backends: _Backends) -> None:
    for step in itertools.count():
        provider, _, package = _open_call()
        package.end()
        if not _during(provider.shutdown, step, lambda: _open_call(provider)):
            break
    assert [_tokens(record) for record in _calls(backends._received)] == [{INPUT: 360, OUTPUT: 7}] * (step + 1)


def _open_after_its_answer(client: Any) -> Any:
    manager = client.messages.stream(**CALL)
    manager.__enter__().until_done()
    return manager


def _open_stream(create: Callable[..., Any], parse: _Do) -> Any:
    stream = parse(create(stream=True, **CALL))
    next(iter(stream))
    return stream


@pytest.mark.parametrize("host", [True, False], ids=["the app's provider", "struct's provider"])
@pytest.mark.parametrize(
    ("leave_open", "counted"),
    [
        (_open_after_its_answer, [(STRUCT, TOKENS)]),
        (lambda client: _open_stream(client.messages.with_raw_response.create, lambda raw: raw.parse()), [(PACKAGE, {})]),
    ],
    ids=["one span ended: the package's", "one span ended: the chat span"],
)
def test_a_shutdown_counts_a_call_that_struct_has_one_span_of(
    connect: _Connect, leave_open: _Do, counted: list[Any], host: bool
) -> None:
    backends = connect(host=host)
    unanswered = _open_stream(_client().messages.create, lambda stream: stream)
    left = leave_open(_client())
    trace.get_tracer_provider().shutdown() if host else backends.sdk.shutdown()  # ty: ignore[missing-attribute]
    assert all(span.end_time for span in backends.struct())
    left.close() if hasattr(left, "close") else left.__exit__(None, None, None)
    unanswered.close()
    assert sum(_scope(span) in (STRUCT, PACKAGE) for span in backends.struct()) == 2 * len(counted)
    assert [(_scope(span), _tokens(span)) for span in _calls(backends.struct())] == counted


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_childs_shutdown_leaves_the_parents_open_call(backends: _Backends) -> None:
    left = _open_after_its_answer(_client())
    child = os.fork()
    if not child:
        trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
        os._exit(len(_calls(backends._received)))
    assert os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]) == 0
    left.__exit__(None, None, None)
    _one_counted(backends, STRUCT)


def test_a_call_counts_once_after_struct_starts_again(connect: _Connect) -> None:
    """The second start finds the first one's provider, which still has the closed processor."""
    connect(host=False).sdk.shutdown()
    _patched_integrations.clear()
    struct_anthropic.unpatch()
    backends = connect(host=False)
    _client().messages.with_raw_response.create(**CALL).parse()
    assert [(_scope(span), _tokens(span)) for span in _calls(backends.struct())] == [(STRUCT, TOKENS)]


def test_a_fault_in_the_pairing_loses_no_record(backends: _Backends, monkeypatch: pytest.MonkeyPatch) -> None:
    def fail(*_: Any) -> None:
        raise TypeError("a later OpenTelemetry changed this")

    monkeypatch.setattr(_anthropic_spans, "_with", fail)
    assert _client().messages.create(**CALL).content[0].text == "7"
    assert [_scope(span) for span in _calls(backends.struct())] == [PACKAGE, STRUCT]


def test_a_call_that_never_ends_is_forgotten(backends: _Backends) -> None:
    _, chat, package = _open_call()
    assert {chat.get_span_context().span_id, package.get_span_context().span_id} <= set(_anthropic_spans._spans)
    del chat, package
    gc.collect()
    assert not _anthropic_spans._spans
