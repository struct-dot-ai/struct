"""The Anthropic package's own spans (``anthropic`` 1.14.0 and later) next to Struct's, from the real client over
a mocked HTTP transport. Both arrive, and only one has the labels that Struct counts model calls and tokens by.

The locked ``anthropic`` makes none. test_anthropic_versions.py runs this on two releases that do."""

from __future__ import annotations

import asyncio
import contextlib
import functools
import gc
import inspect
import itertools
import json
import os
import pickle
import sys
import threading
from typing import Any, Callable, ClassVar, Iterator, Optional, Sequence, cast
from unittest import mock

import anthropic
import pytest
from anthropic import _base_client
from anthropic.resources.beta.messages import messages as beta_messages
from langchain_core.callbacks import BaseCallbackHandler
from langchain_core.language_models import BaseChatModel
from langchain_core.messages import AIMessage, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from langchain_core.tools import StructuredTool
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.trace.sampling import Decision, StaticSampler
from opentelemetry.trace import StatusCode

from struct_sdk import _package_spans, core
from struct_sdk import anthropic as struct_anthropic
from struct_sdk._package_spans import _scope
from struct_sdk._genai_content import AG2_SCOPE
from struct_sdk.pydantic_ai import _GuardedTracer

PACKAGE = pytest.importorskip("anthropic._tracing", reason="this release makes no spans").INSTRUMENTATION_SCOPE
http: Any = getattr(_base_client, "httpx2", None) or _base_client.httpx  # 2.x uses httpx2
_Do = Callable[..., Any]
STRUCT, MODEL = "struct-sdk-anthropic", "claude-sonnet-5"
CALL: dict[str, Any] = {"model": MODEL, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}
CHAT = {"gen_ai.operation.name": "chat", "gen_ai.request.model": MODEL}
FALLBACK = {"gen_ai.request.model": f"fallback:refused,refused-too,empty,{MODEL},other-model"}  # as pydantic-ai has it until one answers
LABELS = {"gen_ai.operation.name", "gen_ai.provider.name", "gen_ai.request.model", "gen_ai.response.model"}
USAGE = {"input_tokens": 20, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40, "output_tokens": 7}
INPUT, OUTPUT = "gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"
TOKENS = {INPUT: 360, OUTPUT: 7, "gen_ai.usage.cache_read.input_tokens": 300, "gen_ai.usage.cache_creation.input_tokens": 40}
MESSAGE: dict[str, Any] = {
    "id": "msg_1", "type": "message", "role": "assistant", "model": MODEL, "usage": USAGE,
    "content": [{"type": "text", "text": "7"}], "stop_reason": "end_turn", "stop_sequence": None,
}


def _stream(usage: dict[str, int], model: str) -> Any:
    """Its last count has output tokens only. The body is still on the connection when the call returns."""
    events: list[dict[str, Any]] = [
        {"type": "message_start", "message": {**MESSAGE, "content": [], "stop_reason": None, "usage": {**usage, "output_tokens": 1}}},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 7}},
        {"type": "message_stop"},
    ]
    if model in (early := ("empty", "cut-short", "failing")):
        events = [events[0], {"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}][: early.index(model)]
    body = b"".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode() for event in events)
    return http.Response(200, headers={"content-type": "text/event-stream"}, stream=http.ByteStream(body))


def _answer(request: Any) -> Any:
    """What the API answers, inside a span of an HTTP client's own. A prompt can be the number of its tokens."""
    with trace.get_tracer("http").start_as_current_span("POST"):
        body = json.loads(request.content)
        model, prompt = body.get("model", ""), body["messages"][0]["content"]
        usage = {"input_tokens": int(prompt), "output_tokens": 7} if prompt.isdigit() else USAGE
        if "refused" in model:
            return http.Response(400, json={"type": "error", "error": {"type": "invalid_request_error", "message": "no"}})
        return _stream(usage, model) if body.get("stream") else http.Response(200, json={**MESSAGE, "usage": usage})


def _client(answer: _Do = _answer, kind: Any = anthropic.Anthropic) -> Any:
    client = http.AsyncClient if kind.__name__.startswith("Async") else http.Client
    options = {"region": "us-east5", "project_id": "test", "access_token": "x"} if "Vertex" in kind.__name__ else {"api_key": "x"}
    return kind(max_retries=0, http_client=client(transport=http.MockTransport(answer)), **options)


def _calls(spans: Sequence[ReadableSpan]) -> list[ReadableSpan]:
    return [span for span in spans if (span.attributes or {}).get("gen_ai.operation.name") == "chat"]


def _tokens(span: ReadableSpan) -> dict[str, Any]:
    return {key: value for key, value in (span.attributes or {}).items() if key in TOKENS}


class _Backends:
    """An app that starts Struct, and what its backends receive: its own, unless ``host=False``, and Struct."""

    def __init__(self, monkeypatch: pytest.MonkeyPatch, host: bool = True) -> None:
        own, self.received = InMemorySpanExporter(), InMemorySpanExporter()
        monkeypatch.setattr(core.OTLPSpanExporter, "export", lambda _, spans, *args, **kwargs: self.received.export(spans))
        if host:
            provider = TracerProvider()
            provider.add_span_processor(SimpleSpanProcessor(own))
            trace.set_tracer_provider(provider)
        self.host, self.sdk = own.get_finished_spans, cast(Any, core.StructSDK())
        self.sdk.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318", observations=False)

    def struct(self) -> Sequence[ReadableSpan]:
        for provider in (cast(Any, trace.get_tracer_provider()), self.sdk._tracer_provider):
            provider.force_flush()
        return self.received.get_finished_spans()

    def counted(self) -> list[tuple[Any, ...]]:
        """Each span that Struct counts: its scope, input tokens, output tokens, and its error type if the call failed."""
        records = [(_scope(span), span.attributes or {}, span.status.status_code is StatusCode.ERROR) for span in _calls(self.struct())]
        return [(scope, found.get(INPUT), found.get(OUTPUT), *[found.get("error.type")] * failed) for scope, found, failed in records]

    def one_counted(self, by: Optional[str], tokens: dict[str, Any] = TOKENS) -> ReadableSpan:
        """The span of scope ``by``, if that is known, and the only one that Struct counts. Struct has each span
        that the host's backend has, once. One that doesn't count has everything except the labels, and the one
        that counts has them all, with the framework's names if the two differ."""
        received = {span.context.span_id: span for span in self.struct()}
        [record] = _calls(self.struct())
        assert (_scope(record), _tokens(record), len(received)) == (by or _scope(record), tokens, len(self.struct()))
        for made in _calls(self.host()):
            sent = received[made.context.span_id]
            assert {**vars(sent), "_attributes": {}} == {**vars(made), "_attributes": {}}
            if sent is not record:
                kept = {k: v for k, v in (made.attributes or {}).items() if k not in LABELS and not k.startswith("gen_ai.usage.")}
                assert dict(sent.attributes or {}) == kept
                labels = {k: v for k, v in (made.attributes or {}).items() if k in LABELS}
                assert labels.keys() <= (found := record.attributes or {}).keys()
                assert _scope(made) == PACKAGE or labels.items() <= found.items()
        return record


@pytest.fixture()
def connect(monkeypatch: pytest.MonkeyPatch) -> Iterator[_Do]:
    def unpatch() -> None:
        struct_anthropic.unpatch()
        core._patched_integrations.clear()

    # unpatch() leaves the beta classes, whose patch would keep an earlier test's tracer.
    for cls, name in itertools.product((beta_messages.Messages, beta_messages.AsyncMessages), ("create", "stream")):
        method = getattr(cls, name)
        monkeypatch.setattr(cls, name, getattr(method, "__struct_original__", method))
    unpatch()
    yield functools.partial(_Backends, monkeypatch)
    unpatch()


@pytest.fixture()
def backends(connect: _Do) -> _Backends:
    return connect()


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


def _open_after_its_answer(client: Any) -> Any:
    manager = client.messages.stream(**CALL)
    manager.__enter__().until_done()
    return manager


async def _async_helper(client: Any) -> None:
    async with client.messages.stream(**CALL) as stream:
        await stream.until_done()


async def _async_raw_streamed(client: Any) -> None:
    parsed = (await client.messages.with_raw_response.create(stream=True, **CALL)).parse()
    [event async for event in (await parsed if inspect.isawaitable(parsed) else parsed)]


FORMS: dict[str, tuple[_Do, Optional[str]]] = {
    "ordinary": (lambda client: client.messages.create(**CALL), STRUCT),
    "streamed": (lambda client: list(client.messages.create(stream=True, **CALL)), STRUCT),
    "stream helper": (lambda client: _open_after_its_answer(client).__exit__(None, None, None), STRUCT),
    "raw response": (lambda client: client.messages.with_raw_response.create(**CALL).parse(), STRUCT),
    "raw response streamed": (lambda client: list(client.messages.with_raw_response.create(stream=True, **CALL).parse()), PACKAGE),
    "raw stream that the app drops": (lambda client: client.messages.with_raw_response.create(stream=True, **CALL), PACKAGE),
    "stream that the app drops": (lambda client: client.messages.create(stream=True, **CALL), PACKAGE),
    # The garbage collector ends its two spans in any order, after it has cleared the weak references to them.
    "stream that the app drops in a reference cycle": (lambda client: setattr(stream := client.messages.create(stream=True, **CALL), "itself", stream), None),
    "stream block that the app never leaves": (_open_after_its_answer, STRUCT),
    "beta": (lambda client: client.beta.messages.create(**CALL), STRUCT),
    "platform client": (lambda _: _client(kind=anthropic.AnthropicVertex).messages.create(**CALL), STRUCT),
    "async": (lambda client: client.messages.create(**CALL), STRUCT),
    "async stream helper": (_async_helper, STRUCT),
    "async raw response streamed": (_async_raw_streamed, PACKAGE),
}


@pytest.mark.parametrize("form", FORMS)
def test_every_form_of_call_counts_once(backends: _Backends, form: str) -> None:
    call, by = FORMS[form]
    with backends.sdk.agent(name="support", session_id="s-1"):
        asyncio.run(call(_client(kind=anthropic.AsyncAnthropic))) if form.startswith("async") else call(_client())
    gc.collect()
    record = backends.one_counted(by, {} if "drops" in form else TOKENS).attributes or {}
    assert record["gen_ai.conversation.id"] == "s-1"
    assert record["gen_ai.provider.name"] == ("gcp.vertex_ai" if form == "platform client" else "anthropic")
    assert len(_calls(backends.host())) == 2 - ("never" in form)  # both, as they were made
    assert not _package_spans._open  # nothing is kept
    assert b"struct_sdk" not in pickle.dumps([span.context for span in backends.host()])  # for a process without Struct


def test_two_clients_each_count_an_unfinished_call_once(connect: _Do) -> None:
    _, backends = connect(), connect()  # the second one's backend gets what both send
    _open_after_its_answer(_client())
    gc.collect()
    left = _open_after_its_answer(_client())
    trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
    left.__exit__(None, None, None)
    assert backends.counted() == [(STRUCT, 360, 7)] * 4


def test_what_no_chat_span_covers_keeps_its_fields(backends: _Backends) -> None:
    StructuredTool.from_function(lambda: _client().messages.parse(**CALL, output_format=int), name="ask", description="Asks").invoke({})
    with _made_for(_chat()):
        _client().messages.count_tokens(model=MODEL, messages=CALL["messages"])
    sent, made = ([span.attributes for span in at if _scope(span) == PACKAGE] for at in (backends.struct(), backends.host()))
    assert len(sent) == 2 and sent == made


@pytest.mark.parametrize("form", ["ordinary", "stream helper"])
def test_a_refused_call_is_one_failed_call(backends: _Backends, form: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(CALL, "model", "refused")
    with pytest.raises(anthropic.BadRequestError):
        FORMS[form][0](_client())
    assert backends.one_counted(STRUCT, tokens={}).status.status_code is StatusCode.ERROR


@pytest.mark.parametrize(("answer", "tokens"), [("failing", {**TOKENS, OUTPUT: 1}), ("cut-short", {**TOKENS, OUTPUT: 1}), ("empty", {})])
def test_a_stream_that_fails_partway_is_one_failed_call(backends: _Backends, answer: str, tokens: dict[str, Any]) -> None:
    """If the server just cuts it short, the app sees no error, so only the package's span has the failure."""
    with pytest.raises(anthropic.APIStatusError) if (app_sees_it := answer == "failing") else contextlib.nullcontext():
        list(_client().messages.create(stream=True, **{**CALL, "model": answer}))
    [record], [made] = _calls(backends.struct()), [span for span in backends.host() if _scope(span) == STRUCT]
    assert (record.context, _tokens(record)) == (made.context, tokens)
    assert (made.status.status_code is StatusCode.ERROR, record.status.status_code) == (app_sees_it, StatusCode.ERROR)
    assert (record.attributes or {})["error.type"] == (made.attributes or {}).get("error.type", "api_error")


@pytest.mark.parametrize("model", [MODEL, "refused"])
def test_ag2s_current_chat_span_covers_the_call(backends: _Backends, model: str) -> None:
    """AG2's own tracing says nothing to Struct. If the call fails, its span says neither which model nor why."""
    with contextlib.suppress(anthropic.BadRequestError), trace.get_tracer(AG2_SCOPE).start_as_current_span("chat", attributes={"gen_ai.operation.name": "chat"}):
        _client().messages.parse(**{**CALL, "model": model}, output_format=int)
    record = backends.one_counted(AG2_SCOPE, tokens={} if model == "refused" else TOKENS)
    assert (record.attributes or {}).get("error.type") == ("invalid_request_error" if model == "refused" else None)


def test_a_frameworks_current_chat_span_covers_only_its_own_calls(backends: _Backends) -> None:
    """pydantic-ai's is still current for a call that the app makes between the pieces of the stream."""
    with _GuardedTracer(trace.get_tracer("framework")).start_as_current_span("chat", attributes=CHAT) as chat:
        with _made_for(chat):
            stream = _client().messages.create(stream=True, **CALL)
        _client().messages.parse(**CALL, output_format=int)
        list(stream)
    assert backends.counted() == [(PACKAGE, 360, 7), ("framework", 360, 7)]


@pytest.mark.parametrize("chat_span", ["current", "not current", "never ended"])
@pytest.mark.parametrize(
    ("asks", "own", "late", "counted"),
    [
        (["refused", MODEL, MODEL], {INPUT: 360, OUTPUT: 7}, [], [("framework", 720, 14)]),
        (["cut-short", MODEL], {INPUT: 999, OUTPUT: "?"}, [], [("framework", 999, 7)]),
        ([MODEL, "refused"], {}, [], [("framework", 360, 7)]),
        (["failing"], {}, [], [("framework", 360, None, "overloaded_error")]),
        # CrewAI says that a call failed, but not why. Only the last answer can be the reason.
        ([MODEL, "refused"], {"error.type": "_OTHER"}, [], [("framework", 360, 7, "invalid_request_error")]),
        (["refused", MODEL], {"error.type": "_OTHER"}, [], [("framework", 360, 7, "_OTHER")]),
        (["refused"], {"error.type": "blocked"}, [], [("framework", None, None, "blocked")]),
        # An answer that a framework left has the names of one that it read.
        ([MODEL], {"gen_ai.provider.name": "gateway", "gen_ai.agent.name": "support"}, [], [("framework", 360, 7)]),
        ([], {"gen_ai.provider.name": "gateway", "gen_ai.agent.name": "support"}, [MODEL], [(PACKAGE, 360, 7)]),
        ([], {}, ["failing"], [(PACKAGE, 360, None, "overloaded_error")]),
        ([], {"error.type": "blocked"}, ["failing"], [(PACKAGE, 360, None, "overloaded_error")]),
        ([], {"error.type": "blocked"}, ["5", "5"], [(PACKAGE, 5, 7, "blocked"), (PACKAGE, 5, 7)]),
        ([], {INPUT: 20, "error.type": "blocked"}, [MODEL], [("framework", 20, None, "blocked"), (PACKAGE, 340, 7)]),
        ([], {INPUT: 0, OUTPUT: 0}, [MODEL], [(PACKAGE, 360, 7)]),
        ([], {INPUT: 20, OUTPUT: 7}, [MODEL], [("framework", 20, 7), (PACKAGE, 340, 0)]),
        ([], {INPUT: 360, OUTPUT: 1}, [MODEL], [("framework", 360, 1), (PACKAGE, 0, 6)]),
        ([], {INPUT: 360, OUTPUT: 1}, ["failing"], [("framework", 360, 1)]),  # the failure came too late to show
        ([], {INPUT: 20, OUTPUT: 7}, [MODEL], [(STRUCT, 20, 7)]),  # it covers one request, so that is this answer's count
        ([MODEL], {}, [MODEL], [("framework", 360, 7), (PACKAGE, 360, 7)]),
        (["5"], {INPUT: 360, OUTPUT: 7}, [MODEL], [("framework", 360, 7), (PACKAGE, 5, 7)]),
        (["5"], {INPUT: 365, OUTPUT: 14}, [MODEL], [("framework", 365, 14)]),
        ([MODEL], {INPUT: 360, OUTPUT: 7}, ["5", "5"], [("framework", 360, 7), *[(PACKAGE, 5, 7)] * 2]),
        # Each failed try of a fallback model counts by itself, whichever model then answers.
        (["refused", "empty", MODEL], {**FALLBACK, INPUT: 360}, [], [(PACKAGE, None, None, "invalid_request_error"), (PACKAGE, None, None, "api_error"), ("framework", 360, 7)]),
        (["refused"], {**FALLBACK, INPUT: 5}, [], [(PACKAGE, None, None, "invalid_request_error"), ("framework", 5, None)]),
        (["refused"], FALLBACK, [], [(PACKAGE, None, None, "invalid_request_error"), ("framework", None, None)]),
        (["refused", "refused-too"], {**FALLBACK, "error.type": "none answered"}, [], [(PACKAGE, None, None, "invalid_request_error")] * 2),
        ([], FALLBACK, [MODEL], [(PACKAGE, 360, 7)]),
    ],
)
def test_requests_under_one_chat_span_are_one_call(backends: _Backends, asks: list[str], own: dict[str, Any], late: list[str], counted: list[Any], chat_span: str) -> None:
    """With all their tokens, or the framework's own count if that is larger: before 2.22.0 the package's leave
    out an attempt that a first model declined. For an answer that ends after the chat span (``late``), what that
    count leaves out is a call of its own. The call failed only if its last answer did."""

    def ask(how: str) -> Any:
        return _client().messages.create(stream=True, **{**CALL, "model": how, "messages": [{"role": "user", "content": how}]})

    tracer = trace.get_tracer(STRUCT if counted[0][0] == STRUCT else "framework")
    chat = tracer.start_span("chat", attributes={"gen_ai.operation.name": "chat", **own})
    chat.set_status(StatusCode.ERROR if "error.type" in own else StatusCode.UNSET)
    with _made_for(chat, chat_span == "current"):
        still_open = [ask(how) for how in late]
        for how in asks:
            with contextlib.suppress(anthropic.APIStatusError):
                list(ask(how))
    setattr(chat, "itself", chat)
    if chat_span != "never ended":
        chat.end()
    del chat
    gc.collect()
    backends.struct()
    for stream in still_open:
        with contextlib.suppress(anthropic.APIStatusError):
            list(stream)
    assert backends.counted() == counted
    for span in _calls(backends.struct()):
        names = span.attributes or {}
        # A fallback model's span names all of its models. pydantic-ai adds the provider once one has answered.
        several = "fallback" in str(own) and _scope(span) != PACKAGE
        assert ("fallback" in str(names["gen_ai.request.model"])) == several
        assert names.get("gen_ai.provider.name") == (None if several else own.get("gen_ai.provider.name", "anthropic"))
        assert names.get("gen_ai.agent.name") == own.get("gen_ai.agent.name")


def _langchain(ask: _Do) -> Any:
    class Model(BaseChatModel):
        _llm_type: ClassVar[str] = "anthropic"
        _identifying_params: ClassVar[dict[str, Any]] = {"model": MODEL}
        _generate: ClassVar[Any] = None

        async def _agenerate(self, messages: Any, *args: Any, **kwargs: Any) -> ChatResult:
            return ChatResult(generations=[ChatGeneration(message=await ask(messages[0].content))])

    return Model()


@pytest.mark.parametrize("prompt_is_known", [True, False])
def test_each_prompt_of_a_langchain_call_counts_its_own_tokens(backends: _Backends, prompt_is_known: bool) -> None:
    """On a task of its own, a request doesn't show which prompt it is for. LangChain's counts stand then."""

    async def ask(prompt: str) -> AIMessage:
        call = {**CALL, "messages": [{"role": "user", "content": prompt}]}
        request = _client(kind=anthropic.AsyncAnthropic).messages.create(**call)
        used = (await (request if prompt_is_known else asyncio.create_task(request))).usage.input_tokens
        usage: Any = {"input_tokens": used, "output_tokens": 7, "total_tokens": used + 7}
        return AIMessage("7", usage_metadata=None if prompt_is_known else usage)

    asyncio.run(_langchain(ask).agenerate([[HumanMessage(size)] for size in ("100", "200", "300")]))
    assert sorted(backends.counted()) == [("struct-sdk-langchain", size, 7) for size in (100, 200, 300)]


def test_a_langchain_call_that_the_app_cancels_counts_once(backends: _Backends) -> None:
    """Before langchain-core 1.9.2 no callback hears of its end. A tracer can keep the run's ID, as a mock does."""

    async def hang(request: Any) -> None:
        for task in asyncio.all_tasks():
            task.cancel()
        await asyncio.sleep(9)

    tracer = mock.Mock(BaseCallbackHandler, ignore_chat_model=False)
    model = _langchain(lambda _: _client(hang, anthropic.AsyncAnthropic).messages.create(**CALL))
    with pytest.raises(asyncio.CancelledError):
        asyncio.run(model.ainvoke("hi", {"callbacks": [tracer]}))
    tracer.on_chat_model_start.assert_called_once()
    gc.collect()
    record = backends.one_counted("struct-sdk-langchain", tokens={})
    assert [span.end_time for span in backends.host() if _scope(span) == PACKAGE] == [record.end_time]


@pytest.mark.parametrize("chat_span", ["another model's", "ended", "another provider's", "not sampled"])
def test_a_chat_span_that_does_not_cover_the_call_hides_nothing(backends: _Backends, chat_span: str) -> None:
    """A task that was started under a chat span still has it as the current one after its end."""
    provider: Any = TracerProvider() if chat_span == "another provider's" else trace.get_tracer_provider()
    if chat_span == "not sampled":
        provider = TracerProvider(StaticSampler(Decision.RECORD_ONLY))
        provider.add_span_processor(core._span_processor("http://localhost:4318", {}))
    attributes = {**CHAT, "gen_ai.request.model": "other-model"} if chat_span == "another model's" else CHAT
    chat = provider.get_tracer("framework").start_span("chat", attributes=attributes)
    if chat_span == "ended":
        chat.end()
    with _made_for(chat, current=chat_span != "not sampled"):
        _client().messages.create(**CALL)
    assert backends.counted()[-1:] == [(PACKAGE, 360, 7)]


def test_a_call_inside_a_stream_block_counts_by_itself(backends: _Backends) -> None:
    async def run(client: Any) -> None:
        async with client.messages.stream(**CALL) as stream:
            await client.messages.create(**CALL)
            await stream.until_done()

    with _client().messages.stream(**CALL) as stream:
        _client().messages.create(**CALL)
        stream.until_done()
    asyncio.run(run(_client(kind=anthropic.AsyncAnthropic)))
    assert backends.counted() == [(STRUCT, 360, 7)] * 4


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
    """Do ``act``. At that line of the pairing or of OpenTelemetry's queue, another thread does ``meanwhile``: False if there were fewer."""
    other, lines = threading.Thread(target=meanwhile), itertools.count()

    def at_line(frame: Any, event: str, arg: Any) -> Any:
        if event == "line" and next(lines) == step:
            other.start()
            other.join()
        return at_line

    sys.settrace(lambda frame, event, arg: at_line if frame.f_globals.get("__name__") in ("struct_sdk._package_spans", "opentelemetry.sdk._shared_internal") else None)
    try:
        act()
    finally:
        sys.settrace(None)
    return other.ident is not None


# For a call's two spans: if the other one has ended, what then happens to this one, and what another thread does meanwhile.
RACES: dict[str, _Do] = {
    "the other ends": lambda provider, span, other: (False, span.end, other.end),
    "the other is dropped": lambda provider, span, other: (False, span.end, lambda: (_package_spans._dropped(other.context.span_id), provider.force_flush())),
    "it is dropped, then a finalizer ends it": lambda provider, span, other: (True, lambda: (_package_spans._dropped(span.context.span_id), provider.force_flush()), span.end),
    "a shutdown before the other ends": lambda provider, span, other: (False, span.end, provider.shutdown),
    "a shutdown after the other ended": lambda provider, span, other: (True, span.end, provider.shutdown),
    "it ends during a shutdown": lambda provider, span, other: (True, provider.shutdown, span.end),
    "a call starts during a shutdown": lambda provider, span, other: (True, provider.shutdown, lambda: vars(other).update(kept=_open_call(provider=provider))),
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
        provider.shutdown()
        counted = backends.counted()
        missed = not counted and reached and meanwhile == provider.shutdown
        assert missed or [tokens for _, *tokens in counted] == [[360, 7]], f"at line {step}"
        assert len(backends.struct()) == 2 or race.startswith("a shutdown"), f"at line {step}"
        backends.received.clear()
        if not reached:
            break
    assert step > 10


def _open_raw_stream(client: Any) -> Any:
    stream = client.messages.with_raw_response.create(stream=True, **CALL).parse()
    next(iter(stream))
    return stream


def _start_again(connect: _Do) -> _Backends:
    """The second start finds the first one's provider, which still has the closed processor."""
    connect(host=False).sdk.shutdown()
    core._patched_integrations.clear()
    struct_anthropic.unpatch()
    return connect(host=False)


def _start_before_the_app(connect: _Do) -> _Backends:
    """A library can set up OpenTelemetry after Struct has its tracers. A call's two spans are then on two providers."""
    patch = struct_anthropic.patch
    with pytest.MonkeyPatch.context() as patched:
        patched.setattr(struct_anthropic, "patch", lambda sdk: (patch(sdk), trace.set_tracer_provider(TracerProvider())))
        return connect(host=False)


@pytest.mark.parametrize("start", [lambda connect: connect(), lambda connect: connect(host=False), _start_again, _start_before_the_app],
                         ids=["after the app", "alone", "again", "before the app"])
@pytest.mark.parametrize(("leave_open", "counted"), [(_open_after_its_answer, (STRUCT, 360, 7)), (_open_raw_stream, (PACKAGE, None, None))],
                         ids=["the package's span ended", "the chat span ended"])
def test_a_shutdown_counts_a_call_that_struct_has_one_span_of(connect: _Do, start: _Do, leave_open: _Do, counted: Any) -> None:
    backends = start(connect)
    _client().messages.with_raw_response.create(**CALL).parse()
    unanswered = [_client().messages.create(stream=True, **CALL)]
    left, chat = leave_open(_client()), _chat()
    with _made_for(chat, current=False):
        _client().messages.create(**CALL)
        unanswered.append(_client().messages.create(stream=True, **CALL))
    backends.sdk.shutdown()
    for second_client, sent in ((None, 6), (core.StructSDK(), 7)):  # it sends an unanswered request's too, as the chat span is out by then
        if second_client:
            second_client.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318", observations=False)
        trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
        assert sum(_scope(span) != "http" and (span.end_time or 0) >= span.start_time for span in backends.struct()) == sent
    for still_open in (left, *unanswered):
        still_open.__exit__(None, None, None)
    chat.end()
    assert sorted(backends.counted(), key=str) == sorted([(STRUCT, 360, 7), counted, ("framework", 360, 7)], key=str)


@pytest.mark.parametrize("raw", [False, True], ids=["the chat span is open", "the package's span is open"])
def test_a_call_that_outlives_structs_shutdown_counts_once(backends: _Backends, raw: bool) -> None:
    """The app's own provider still works after ``struct.shutdown()``."""
    left = (_open_raw_stream if raw else _open_after_its_answer)(_client())
    backends.sdk.shutdown()
    list(left) if raw else left.__exit__(None, None, None)
    backends.one_counted(PACKAGE if raw else STRUCT)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_childs_shutdown_leaves_the_parents_open_call(backends: _Backends) -> None:
    left = _open_after_its_answer(_client())
    child = os.fork()
    if not child:
        trace.get_tracer_provider().shutdown()  # ty: ignore[missing-attribute]
        os._exit(len(_calls(backends.struct())))
    assert os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]) == 0
    left.__exit__(None, None, None)
    backends.one_counted(STRUCT)


@pytest.mark.parametrize("at_shutdown", [False, True])
def test_a_fault_in_the_pairing_costs_only_that_calls_tokens(backends: _Backends, monkeypatch: pytest.MonkeyPatch, at_shutdown: bool) -> None:
    provider, package, chat = _open_call()
    _, other_package, other_chat = _open_call(provider=provider)
    package.end(), other_package.end()
    fails_once = mock.Mock(wraps=_package_spans._with, side_effect=[TypeError("once"), *[mock.DEFAULT] * 9])
    monkeypatch.setattr(_package_spans, "_with", fails_once)
    monkeypatch.setattr(core.logger, "debug", mock.Mock(side_effect=OSError("the app's log handler")))
    if at_shutdown:
        provider.shutdown()
    chat.end(), other_chat.end()
    provider.shutdown()
    assert backends.counted() == [("framework", None, None), ("framework", 360, 7)]
    assert len(backends.struct()) == 4
