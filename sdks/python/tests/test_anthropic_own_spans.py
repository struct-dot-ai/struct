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
from typing import Any, Callable, ClassVar, Iterator, NamedTuple, Sequence

import anthropic
import httpx
import pytest
from anthropic import _base_client
from anthropic.resources.beta.messages import messages as beta_messages
from langchain_core.language_models import BaseChatModel
from langchain_core.messages import AIMessage, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from langchain_core.tools import StructuredTool
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExportResult
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.trace.sampling import Decision, StaticSampler
from opentelemetry.trace import StatusCode

from struct_sdk import _anthropic_spans, core
from struct_sdk import anthropic as struct_anthropic
from struct_sdk._genai_content import AG2_SCOPE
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
VERTEX: dict[str, Any] = {"region": "us-east5", "project_id": "test", "access_token": "test-not-real"}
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


def _stream(events: Sequence[dict[str, Any]] = EVENTS) -> Any:
    """With ``stream=`` the body is still on the connection when the call returns."""
    body = b"".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode() for event in events)
    return native_http.Response(200, headers={"content-type": "text/event-stream"}, stream=native_http.ByteStream(body))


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


class _Backends(NamedTuple):
    """What each of an app's two backends received: the host's own, and Struct."""

    sdk: Any
    host: Callable[[], Sequence[ReadableSpan]]
    struct: Callable[[], list[ReadableSpan]]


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
        sdk: Any = StructSDK()
        sdk.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318", observations=False)

        def struct() -> list[ReadableSpan]:
            for pipeline in (*sdk._full_app.host_processors, sdk._tracer_provider):
                pipeline.force_flush()
            return received

        return _Backends(sdk, exporter.get_finished_spans, struct)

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


def _counted(backends: _Backends) -> list[tuple[str, Any, Any]]:
    """The scope, input tokens and output tokens of each span that Struct counts."""
    return [(_scope(span), _tokens(span).get(INPUT), _tokens(span).get(OUTPUT)) for span in _calls(backends.struct())]


def _one_counted(backends: _Backends, by: str, tokens: dict[str, Any] = TOKENS) -> ReadableSpan:
    """The span of scope ``by``, the only one that Struct counts. Struct has each span that the host's
    backend has, and one that doesn't count has everything except the labels."""
    received = {span.context.span_id: span for span in backends.struct()}
    [record] = _calls(list(received.values()))
    assert (_scope(record), _tokens(record)) == (by, tokens)
    for made in _calls(backends.host()):
        sent = received[made.context.span_id]
        assert {**vars(sent), "_attributes": {}} == {**vars(made), "_attributes": {}}
        if sent is not record:
            kept = {k: v for k, v in (made.attributes or {}).items() if k not in LABELS and not k.startswith("gen_ai.usage.")}
            assert dict(sent.attributes or {}) == kept
    return record


def _chat(attributes: dict[str, Any] = CHAT) -> Any:
    return trace.get_tracer("framework").start_span("chat", attributes=attributes)


@contextlib.contextmanager
def _made_for(chat: Any, current: bool = True) -> Iterator[None]:
    """What a framework calls for its ``chat`` span. LangChain's isn't the current one."""
    window = core.suppress_genai_token(owner=None if current else chat)
    try:
        with trace.use_span(chat if current else trace.INVALID_SPAN):
            yield
    finally:
        core.reset_genai(window)


def _helper(client: Any) -> None:
    with client.messages.stream(**CALL) as stream:
        stream.until_done()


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
    "platform client": (lambda _: _client(kind=anthropic.AnthropicVertex, **VERTEX).messages.create(**CALL), STRUCT),
    "async": (lambda client: client.messages.create(**CALL), STRUCT),
    "async stream helper": (_async_helper, STRUCT),
    "async raw response streamed": (_async_raw_streamed, PACKAGE),
}


@pytest.mark.parametrize("form", FORMS)
def test_every_form_of_call_counts_once(backends: _Backends, form: str) -> None:
    call, by = FORMS[form]
    with backends.sdk.agent(name="support", session_id="s-1"):
        if form.startswith("async"):
            asyncio.run(call(_client(kind=anthropic.AsyncAnthropic)))
        else:
            call(_client())
    record = _one_counted(backends, by).attributes or {}
    assert record["gen_ai.conversation.id"] == "s-1"
    assert record["gen_ai.provider.name"] == ("gcp.vertex_ai" if form == "platform client" else "anthropic")
    assert len(_calls(backends.host())) == 2  # both, as they were made
    gc.collect()
    assert not _anthropic_spans._spans  # nothing is kept


def test_what_no_chat_span_covers_keeps_its_fields(backends: _Backends) -> None:
    StructuredTool.from_function(lambda: _client().messages.parse(**CALL, output_format=int), name="ask", description="Asks").invoke({})
    with _made_for(_chat()):
        _client().messages.count_tokens(model=MODEL, messages=CALL["messages"])
    sent, made = ([span.attributes for span in at if _scope(span) == PACKAGE] for at in (backends.struct(), backends.host()))
    assert len(sent) == 2 and sent == made


@pytest.mark.parametrize("call", [FORMS["ordinary"][0], _helper], ids=["ordinary", "stream helper"])
def test_a_refused_call_is_one_failed_call(backends: _Backends, call: _Do, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(CALL, "model", "claude-refused")
    with pytest.raises(anthropic.BadRequestError):
        call(_client())
    assert _one_counted(backends, STRUCT, tokens={}).status.status_code is StatusCode.ERROR


@pytest.mark.parametrize("app_sees_it", [False, True])
def test_a_stream_that_fails_partway_is_one_failed_call(backends: _Backends, app_sees_it: bool) -> None:
    """If the server just cuts it short, the app sees no error, so only the package's span has the failure."""
    client = _client(lambda request: _stream(FAILS_PARTWAY if app_sees_it else EVENTS[:3]))
    with pytest.raises(anthropic.APIStatusError) if app_sees_it else contextlib.nullcontext():
        list(client.messages.create(stream=True, **CALL))
    [record], [made] = _calls(backends.struct()), [span for span in backends.host() if _scope(span) == STRUCT]
    assert (record.context, _tokens(record)) == (made.context, {**TOKENS, OUTPUT: 1})
    assert (made.status.status_code is StatusCode.ERROR, record.status.status_code) == (app_sees_it, StatusCode.ERROR)
    assert (record.attributes or {})["error.type"] == (made.attributes or {}).get("error.type", "api_error")


def test_a_raw_stream_the_app_drops_counts_once(backends: _Backends) -> None:
    _client().messages.with_raw_response.create(stream=True, **CALL)
    gc.collect()
    _one_counted(backends, PACKAGE, tokens={})


def test_ag2s_current_chat_span_covers_the_call(backends: _Backends) -> None:
    """AG2's own tracing says nothing to Struct, and names the model once it has answered."""
    with trace.get_tracer(AG2_SCOPE).start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat"}):
        _client().messages.parse(**CALL, output_format=int)
    _one_counted(backends, AG2_SCOPE)


@pytest.mark.parametrize("named", [MODEL, f"fallback:other-model,{MODEL}"])
def test_a_frameworks_current_chat_span_covers_only_its_own_calls(backends: _Backends, named: str) -> None:
    """pydantic-ai's is still current for a call that the app makes between the pieces of the stream.
    Its fallback model lists its models until one answers."""
    tracer = _GuardedTracer(trace.get_tracer("framework"))
    with tracer.start_as_current_span("chat", attributes={**CHAT, "gen_ai.request.model": named}) as chat:
        with _made_for(chat):
            stream = _client().messages.create(stream=True, **CALL)
        _client().messages.parse(**CALL, output_format=int)
        list(stream)
    assert _counted(backends) == [(PACKAGE, 360, 7), ("framework", 360, 7)]


@pytest.mark.parametrize("current", [True, False])
@pytest.mark.parametrize(
    ("asks", "own", "late", "counted"),
    [
        (["refused", "answered", "answered"], {INPUT: 360, OUTPUT: 7}, [], [("framework", 720, 14)]),
        (["cut short", "answered"], {INPUT: 999, OUTPUT: "?"}, [], [("framework", 999, 7)]),
        (["answered", "refused"], {}, [], [("framework", 360, 7)]),
        (["failing"], {}, [], [("framework", 360, None)]),
        ([], {}, ["failing"], [(PACKAGE, 360, None)]),
        ([], {INPUT: 20, OUTPUT: 7}, ["answered"], [("framework", 20, 7)]),
        (["refused"], {INPUT: 20, OUTPUT: 7}, ["answered"], [("framework", 20, 7)]),
        (["answered"], {}, ["answered"], [("framework", 360, 7), (PACKAGE, 360, 7)]),
        (["answered"], {INPUT: 360, OUTPUT: 7}, ["answered"], [("framework", 360, 7), (PACKAGE, 360, 7)]),
        (["answered"], {INPUT: 720, OUTPUT: 14}, ["answered"], [("framework", 720, 14)]),
    ],
)
def test_requests_under_one_chat_span_are_one_call(
    backends: _Backends, asks: list[str], own: dict[str, Any], late: list[str], counted: list[Any], current: bool
) -> None:
    """With all their tokens, or with the framework's own count if that is larger: before 2.22.0 the package's
    leave out an attempt that a first model declined. An answer read after the chat span's end (``late``) is
    a call of its own, unless the framework's count includes it. The call failed only if its last answer did."""
    bodies = {"cut short": EVENTS[:3], "failing": FAILS_PARTWAY}

    def ask(how: str) -> Any:
        client = _client(lambda request: _stream(bodies[how])) if how in bodies else _client()
        return client.messages.create(stream=True, **{**CALL, "model": "claude-refused" if how == "refused" else MODEL})

    chat = _chat({"gen_ai.operation.name": "chat", **own})
    with _made_for(chat, current):
        still_open = [ask(how) for how in late]
        for how in asks:
            with contextlib.suppress(anthropic.APIStatusError):
                list(ask(how))
    chat.end()
    for stream in still_open:
        with contextlib.suppress(anthropic.APIStatusError):
            list(stream)
    assert _counted(backends) == counted
    failed = [span.status.status_code is StatusCode.ERROR for span in _calls(backends.struct())]
    assert failed == ["failing" in [*asks, *late]] * len(counted)


@pytest.mark.parametrize("prompt_is_known", [True, False])
def test_each_prompt_of_a_langchain_call_counts_its_own_tokens(backends: _Backends, prompt_is_known: bool) -> None:
    """On a task of its own, a request doesn't show which prompt it is for. LangChain's counts stand then."""

    def answer(request: Any) -> Any:
        size = int(json.loads(request.content)["messages"][0]["content"])
        return native_http.Response(200, json=_message(usage={"input_tokens": size, "output_tokens": 1}))

    class Model(BaseChatModel):
        _llm_type: ClassVar[str] = "anthropic"
        _identifying_params: ClassVar[dict[str, Any]] = {"model": MODEL}
        _generate: ClassVar[Any] = None

        async def _agenerate(self, messages: Any, *args: Any, **kwargs: Any) -> ChatResult:
            call = {**CALL, "messages": [{"role": "user", "content": messages[0].content}]}
            request = _client(answer, anthropic.AsyncAnthropic).messages.create(**call)
            used = (await (request if prompt_is_known else asyncio.create_task(request))).usage.input_tokens
            usage: Any = {"input_tokens": used, "output_tokens": 1, "total_tokens": used + 1}
            message = AIMessage("7", usage_metadata=None if prompt_is_known else usage)
            return ChatResult(generations=[ChatGeneration(message=message)])

    asyncio.run(Model().agenerate([[HumanMessage(size)] for size in ("100", "200", "300")]))
    assert sorted(_counted(backends)) == [("struct-sdk-langchain", size, 1) for size in (100, 200, 300)]


@pytest.mark.parametrize(
    ("tries", "outcome", "counted"),
    [
        (["claude-refused", MODEL], {INPUT: 360}, [(PACKAGE, None, None), ("framework", 360, 7)]),
        (["claude-refused"], {"gen_ai.request.model": "other-model", INPUT: 5}, [(PACKAGE, None, None), ("framework", 5, None)]),
        (["claude-refused"], {"gen_ai.request.model": "other-model"}, [(PACKAGE, None, None), ("framework", None, None)]),
        (["claude-refused", "claude-refused-too"], {}, [(PACKAGE, None, None)] * 2),
    ],
    ids=["claude answers", "another model answers", "another model answers without counts", "no model answers"],
)
def test_a_failed_try_before_a_frameworks_next_model_counts_by_itself(
    backends: _Backends, tries: list[str], outcome: dict[str, Any], counted: list[Any]
) -> None:
    """pydantic-ai has one chat span for all of its fallback model's tries."""
    models = f"fallback:claude-refused,claude-refused-too,{MODEL},other-model"
    chat = _chat({**CHAT, "gen_ai.request.model": models, "gen_ai.conversation.id": "s-1"})
    with _made_for(chat):
        for model in tries:
            with contextlib.suppress(anthropic.BadRequestError):
                _client().messages.parse(**{**CALL, "model": model}, output_format=int)
    chat.set_attributes(outcome)
    chat.set_status(StatusCode.UNSET if outcome else StatusCode.ERROR)
    chat.end()
    assert _counted(backends) == counted
    records = _calls(backends.struct())
    assert [span.status.status_code is StatusCode.ERROR for span in records] == [scope == PACKAGE for scope, *_ in counted]
    assert {(span.attributes or {})["gen_ai.conversation.id"] for span in records} == {"s-1"}


@pytest.mark.parametrize("chat_span", ["another model's", "ended", "another provider's", "not sampled"])
def test_a_chat_span_that_does_not_cover_the_call_hides_nothing(backends: _Backends, chat_span: str) -> None:
    """A task that was started under a chat span still has it as the current one after its end."""
    provider: Any = trace.get_tracer_provider()
    if chat_span in ("another provider's", "not sampled"):
        provider = TracerProvider(StaticSampler(Decision.RECORD_ONLY if chat_span == "not sampled" else Decision.RECORD_AND_SAMPLE))
        if chat_span == "not sampled":
            provider.add_span_processor(core._span_processor("http://localhost:4318", {}))
    attributes = {**CHAT, "gen_ai.request.model": "other-model"} if chat_span == "another model's" else CHAT
    chat = provider.get_tracer("framework").start_span("chat", attributes=attributes)
    if chat_span == "ended":
        chat.end()
    with _made_for(chat, current=chat_span != "not sampled"):
        _client().messages.create(**CALL)
    assert _counted(backends)[-1:] == [(PACKAGE, 360, 7)]


def test_a_call_inside_a_stream_block_counts_by_itself(backends: _Backends) -> None:
    async def run(client: Any) -> None:
        async with client.messages.stream(**CALL) as stream:
            await client.messages.create(**CALL)
            await stream.until_done()

    with _client().messages.stream(**CALL) as stream:
        _client().messages.create(**CALL)
        stream.until_done()
    asyncio.run(run(_client(kind=anthropic.AsyncAnthropic)))
    assert _counted(backends) == [(STRUCT, 360, 7)] * 4


def _open_call(ending: str = "package", own: dict[str, Any] = {}, provider: Any = None) -> tuple[Any, Any, Any]:
    """A provider with Struct's processor, the span that is ``ending`` and the other one."""
    if provider is None:
        provider = TracerProvider(shutdown_on_exit=False)
        provider.add_span_processor(core._span_processor("http://localhost:4318", {}))
    chat = provider.get_tracer("framework").start_span("chat", attributes={**CHAT, **own})
    with _made_for(chat):
        package = provider.get_tracer(PACKAGE).start_span("anthropic.messages.create", attributes=CHAT)
    package.set_attributes({INPUT: 360, OUTPUT: 7})
    return (provider, chat, package) if ending == "chat" else (provider, package, chat)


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


# For a call's two spans: if the other one has ended, what then happens to this one, and what another thread does meanwhile.
RACES: dict[str, _Do] = {
    "the other ends": lambda provider, span, other: (False, span.end, other.end),
    "a shutdown before the other ends": lambda provider, span, other: (False, span.end, provider.shutdown),
    "a shutdown after the other ended": lambda provider, span, other: (True, span.end, provider.shutdown),
    "it ends during a shutdown": lambda provider, span, other: (True, provider.shutdown, span.end),
    "a call starts during a shutdown": lambda provider, span, other: (True, provider.shutdown, lambda: _open_call(provider=provider)),
}


@pytest.mark.parametrize("own", [{}, {INPUT: 360, OUTPUT: 7}], ids=["no tokens", "its own tokens"])
@pytest.mark.parametrize("ending", ["chat", "package"])
@pytest.mark.parametrize("race", RACES)
def test_a_call_counts_once_whatever_happens_meanwhile(backends: _Backends, race: str, ending: str, own: dict[str, Any]) -> None:
    """At each line in turn, another thread does the rest. A shutdown that comes first can miss the call."""
    for step in itertools.count():
        provider, span, other = _open_call(ending, own)
        other_ended, act, meanwhile = RACES[race](provider, span, other)
        if other_ended:
            other.end()
        reached = _during(act, step, meanwhile)
        if race == "the other ends":
            other.end()
        provider.shutdown()
        counted = _counted(backends)
        missed = not counted and reached and meanwhile == provider.shutdown
        assert missed or [tokens for _, *tokens in counted] == [[360, 7]], f"at line {step}"
        assert len(backends.struct()) == 2 or race.startswith("a shutdown"), f"at line {step}"
        backends.struct().clear()
        if not reached:
            break
    assert step > 10


def _open_after_its_answer(client: Any) -> Any:
    manager = client.messages.stream(**CALL)
    manager.__enter__().until_done()
    return manager


def _open_raw_stream(client: Any) -> Any:
    stream = client.messages.with_raw_response.create(stream=True, **CALL).parse()
    next(iter(stream))
    return stream


def _start_again(connect: _Connect) -> _Backends:
    """The second start finds the first one's provider, which still has the closed processor."""
    connect(host=False).sdk.shutdown()
    _patched_integrations.clear()
    struct_anthropic.unpatch()
    return connect(host=False)


def _start_before_the_app(connect: _Connect) -> _Backends:
    """A library the app imports can set up OpenTelemetry after Struct has its own tracers. The two spans
    of a call are then on two providers."""
    patch = struct_anthropic.patch
    with pytest.MonkeyPatch.context() as patched:
        patched.setattr(struct_anthropic, "patch", lambda sdk: (patch(sdk), trace.set_tracer_provider(TracerProvider())))
        return connect(host=False)


@pytest.mark.parametrize("start", [lambda connect: connect(), lambda connect: connect(host=False), _start_again, _start_before_the_app],
                         ids=["after the app", "alone", "again", "before the app"])
@pytest.mark.parametrize(("leave_open", "counted"), [(_open_after_its_answer, (STRUCT, 360, 7)), (_open_raw_stream, (PACKAGE, None, None))],
                         ids=["the package's span ended", "the chat span ended"])
def test_a_shutdown_counts_a_call_that_struct_has_one_span_of(connect: _Connect, start: _Do, leave_open: _Do, counted: Any) -> None:
    backends = start(connect)
    _client().messages.with_raw_response.create(**CALL).parse()
    unanswered = [_client().messages.create(stream=True, **CALL)]
    left, chat = leave_open(_client()), _chat()
    with _made_for(chat, current=False):
        _client().messages.create(**CALL)
        unanswered.append(_client().messages.create(stream=True, **CALL))
    backends.sdk.shutdown()
    trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
    assert all(span.end_time for span in backends.struct())
    left.close() if hasattr(left, "close") else left.__exit__(None, None, None)
    for stream in unanswered:
        stream.close()
    chat.end()
    assert sum(_scope(span) in (STRUCT, PACKAGE) for span in backends.struct()) == 5
    assert sorted(_counted(backends), key=str) == sorted([(STRUCT, 360, 7), counted, ("framework", 360, 7)], key=str)


@pytest.mark.parametrize("raw", [False, True], ids=["the chat span is open", "the package's span is open"])
def test_a_call_that_outlives_structs_shutdown_counts_once(backends: _Backends, raw: bool) -> None:
    """The app's own provider still works after ``struct.shutdown()``."""
    left = (_open_raw_stream if raw else _open_after_its_answer)(_client())
    backends.sdk.shutdown()
    list(left) if raw else left.__exit__(None, None, None)
    _one_counted(backends, PACKAGE if raw else STRUCT)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_childs_shutdown_leaves_the_parents_open_call(backends: _Backends) -> None:
    left = _open_after_its_answer(_client())
    child = os.fork()
    if not child:
        trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
        os._exit(len(_calls(backends.struct())))
    assert os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]) == 0
    left.__exit__(None, None, None)
    _one_counted(backends, STRUCT)


def test_a_fault_in_the_pairing_loses_no_record(backends: _Backends, monkeypatch: pytest.MonkeyPatch) -> None:
    def fail(*_: Any) -> None:
        raise TypeError("a later OpenTelemetry changed this")

    monkeypatch.setattr(_anthropic_spans, "_with", fail)
    assert _client().messages.create(**CALL).content[0].text == "7"
    assert [_scope(span) for span in _calls(backends.struct())] == [PACKAGE, STRUCT]


def test_a_call_that_never_ends_is_forgotten(backends: _Backends) -> None:
    _, package, chat = _open_call()
    assert {chat.get_span_context().span_id, package.get_span_context().span_id} <= set(_anthropic_spans._spans)
    del chat, package
    gc.collect()
    assert not _anthropic_spans._spans
