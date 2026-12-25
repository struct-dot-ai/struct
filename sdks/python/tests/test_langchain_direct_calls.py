"""An app's own model calls next to LangChain's — real models, real clients.

A LangChain model run owns the provider request made under it: the run is the
request's one ``chat`` span. Any other request is the app's, and gets a span of
its own. Each test mixes the two and expects one span for every request the
provider received, whichever way LangChain ended its run and wherever the app
made its call, its own LangChain callbacks included.

HTTP is mocked at the transport of the REAL ``openai`` and ``anthropic`` clients,
the layer directly beneath Struct's patches.
"""

from __future__ import annotations

import asyncio
import json
import logging
import sys
import time
from collections import Counter
from typing import Any, AsyncIterator, Awaitable, Callable, Iterator, Optional

import anthropic
import httpx
import openai
import pytest
from langchain_core.callbacks import AsyncCallbackHandler, BaseCallbackHandler
from langchain_core.language_models import FakeListLLM
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import AIMessage, AIMessageChunk, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatGenerationChunk, ChatResult
from langgraph.graph import END, START, MessagesState, StateGraph
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import StatusCode

import struct_sdk.anthropic as struct_anthropic
import struct_sdk.langchain as struct_langchain
import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations

_SAY: Any = [{"role": "user", "content": "hi"}]
_TOKENS = {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}


class _Provider:
    """OpenAI's and Anthropic's APIs. Keeps the model each request asked for.

    A request for "broken" fails. One for "hanging" is never answered; ``on_hang``
    runs once it arrived."""

    def __init__(self) -> None:
        self.asked_for: list[str] = []
        self.on_hang: Callable[[], None] = lambda: None

    def _answer(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        model = body["model"]
        self.asked_for.append(model)
        if model == "broken":
            return httpx.Response(500, json={"error": {"message": "boom"}})
        if request.url.path.endswith("/messages"):
            return httpx.Response(200, json=_anthropic_answer(model))
        return _chat_answer(model, body.get("stream"))

    async def _aanswer(self, request: httpx.Request) -> httpx.Response:
        answer = self._answer(request)
        if self.asked_for[-1] == "hanging":
            self.on_hang()
            await asyncio.Event().wait()
        return answer

    def openai(self) -> openai.OpenAI:
        http = httpx.Client(transport=httpx.MockTransport(self._answer))
        return openai.OpenAI(api_key="test-not-real", max_retries=0, http_client=http)

    def aopenai(self) -> openai.AsyncOpenAI:
        http = httpx.AsyncClient(transport=httpx.MockTransport(self._aanswer))
        return openai.AsyncOpenAI(api_key="test-not-real", max_retries=0, http_client=http)

    def aanthropic(self) -> anthropic.AsyncAnthropic:
        # Anthropic 2.x uses httpx2; older releases use httpx.
        from anthropic import _base_client

        http = getattr(_base_client, "httpx2", httpx)
        return anthropic.AsyncAnthropic(
            api_key="test-not-real", max_retries=0, http_client=http.AsyncClient(transport=http.MockTransport(self._aanswer))
        )


def _chat_answer(model: str, stream: Optional[bool]) -> httpx.Response:
    base = {"id": "chatcmpl-1", "created": 1, "model": model}
    usage = {"usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}
    if not stream:
        choices = [{"index": 0, "message": {"role": "assistant", "content": "one two"}, "finish_reason": "stop"}]
        return httpx.Response(200, json={**base, **usage, "object": "chat.completion", "choices": choices})
    pieces = [
        {**base, "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"content": word}, "finish_reason": None}]}
        for word in ("one ", "two")
    ]
    pieces[-1].update(usage)
    text = "".join(f"data: {json.dumps(piece)}\n\n" for piece in pieces)
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, text=text)


def _anthropic_answer(model: str) -> dict[str, Any]:
    return {"id": "msg_1", "type": "message", "role": "assistant", "model": model, "stop_reason": "end_turn", "stop_sequence": None,
            "content": [{"type": "text", "text": "one"}], "usage": {"input_tokens": 10, "output_tokens": 5}}


class _Chat(BaseChatModel):
    """A chat model on the ``openai`` client, built like LangChain's own packages. The
    prompt is the model it asks the provider for."""

    provider: Any

    @property
    def _llm_type(self) -> str:
        return "chat-on-openai"

    @property
    def _identifying_params(self) -> dict[str, Any]:
        return {"model": "framework"}

    def _generate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> ChatResult:
        reply = self.provider.openai().chat.completions.create(model=messages[0].content, messages=_SAY)
        return ChatResult(generations=[ChatGeneration(message=AIMessage(reply.choices[0].message.content))])

    async def _agenerate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> ChatResult:
        reply = await self.provider.aopenai().chat.completions.create(model=messages[0].content, messages=_SAY)
        return ChatResult(generations=[ChatGeneration(message=AIMessage(reply.choices[0].message.content))])

    def _stream(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> Iterator[ChatGenerationChunk]:
        for piece in self.provider.openai().chat.completions.create(model=messages[0].content, messages=_SAY, stream=True):
            yield _chunk(piece)

    async def _astream(
        self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any
    ) -> AsyncIterator[ChatGenerationChunk]:
        request = self.provider.aopenai().chat.completions.create(model=messages[0].content, messages=_SAY, stream=True)
        async for piece in await request:
            yield _chunk(piece)


def _chunk(piece: Any) -> ChatGenerationChunk:
    usage: Any = _TOKENS if piece.usage else None
    return ChatGenerationChunk(message=AIMessageChunk(piece.choices[0].delta.content, usage_metadata=usage))


class _ChatThatContinues(_Chat):
    """Makes a second request in one streamed answer. LangChain adds the tokens of both."""

    def _stream(self, messages: Any, *args: Any, **kwargs: Any) -> Iterator[ChatGenerationChunk]:
        yield from super()._stream(messages)
        yield from super()._stream(messages)

    async def _astream(self, messages: Any, *args: Any, **kwargs: Any) -> AsyncIterator[ChatGenerationChunk]:
        for _ in range(2):
            async for chunk in super()._astream(messages):
                yield chunk


class _ChatThatContinuesInAThread(_ChatThatContinues):
    """Streams only synchronously, so LangChain's async API runs it in threads."""

    _astream = BaseChatModel._astream


class _App:
    """An app that calls the provider through LangChain and directly."""

    def __init__(self, provider: _Provider) -> None:
        self.provider = provider

    def langchain(self) -> _Chat:
        return _Chat(provider=self.provider)

    async def direct(self) -> None:
        await self.provider.aopenai().chat.completions.create(model="direct", messages=_SAY)

    def direct_sync(self) -> None:
        self.provider.openai().chat.completions.create(model="direct", messages=_SAY)


@pytest.fixture()
def span_exporter() -> InMemorySpanExporter:
    return InMemorySpanExporter()


@pytest.fixture()
def app(span_exporter: InMemorySpanExporter) -> Iterator[_App]:
    def unpatch() -> None:
        # Each patch stays bound to the SDK that applied it first.
        for integration in (struct_langchain, struct_openai, struct_anthropic):
            integration.unpatch()
        _patched_integrations.clear()

    unpatch()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.NONE,
        auto_instrument=False,
    )
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    yield _App(_Provider())
    unpatch()


def _spans(span_exporter: InMemorySpanExporter) -> list[tuple[str, Any]]:
    """The chat spans, each with what recorded it: LangChain's handler, or the patch of the client that was asked for a model."""
    spans = [span for span in span_exporter.get_finished_spans() if span.name.startswith("chat ")]
    return [
        ("langchain" if span.instrumentation_scope.name == "struct-sdk-langchain" else span.attributes["gen_ai.request.model"], span)
        for span in spans
    ]


def _assert_every_request_has_its_own_span(app: _App, span_exporter: InMemorySpanExporter) -> None:
    assert "direct" in app.provider.asked_for
    assert Counter(by for by, _ in _spans(span_exporter)) == Counter(
        "direct" if model == "direct" else "langchain" for model in app.provider.asked_for
    )


# --- every way a LangChain call can end -------------------------------------


async def _answered(app: _App) -> None:
    await app.langchain().ainvoke("hi")
    await app.direct()


async def _answered_for_two_prompts(app: _App) -> None:
    await app.langchain().agenerate([[HumanMessage("a")], [HumanMessage("b")]])
    await app.direct()


async def _answered_before_another_client(app: _App) -> None:
    await app.langchain().ainvoke("hi")
    await app.provider.aanthropic().messages.create(model="direct", max_tokens=8, messages=_SAY)


async def _streamed_to_the_end(app: _App) -> None:
    async for _ in app.langchain().astream("hi"):
        pass
    await app.direct()


async def _still_streaming(app: _App) -> None:
    pieces = app.langchain().astream("hi")
    await anext(pieces)
    await app.direct()
    async for _ in pieces:
        pass


async def _stream_left_early(app: _App) -> None:
    pieces = app.langchain().astream("hi")
    await anext(pieces)
    await pieces.aclose()  # type: ignore[attr-defined]
    await app.direct()


async def _failed(app: _App) -> None:
    with pytest.raises(openai.InternalServerError):
        await app.langchain().ainvoke("broken")
    await app.direct()


async def _timed_out(app: _App) -> None:
    with pytest.raises(TimeoutError):
        async with asyncio.timeout(None) as timeout:
            app.provider.on_hang = lambda: timeout.reschedule(asyncio.get_running_loop().time())
            await app.langchain().ainvoke("hanging")
    await app.direct()


async def _stream_timed_out(app: _App) -> None:
    with pytest.raises(TimeoutError):
        async with asyncio.timeout(None) as timeout:
            app.provider.on_hang = lambda: timeout.reschedule(asyncio.get_running_loop().time())
            async for _ in app.langchain().astream("hanging"):
                pass
    await app.direct()


async def _in_the_same_graph_step(app: _App) -> None:
    async def step(state: MessagesState) -> dict[str, Any]:
        answer = await app.langchain().ainvoke(state["messages"])
        await app.direct()
        return {"messages": [answer]}

    graph = StateGraph(MessagesState)
    graph.add_node("step", step)
    graph.add_edge(START, "step")
    graph.add_edge("step", END)
    await graph.compile().ainvoke({"messages": [HumanMessage("hi")]})


async def _answered_sync(app: _App) -> None:
    app.langchain().invoke("hi")
    app.direct_sync()


async def _still_streaming_sync(app: _App) -> None:
    pieces = app.langchain().stream("hi")
    next(pieces)
    app.direct_sync()
    list(pieces)


async def _two_sync_streams_at_once(app: _App) -> None:
    first, second = app.langchain().stream("a"), app.langchain().stream("b")
    next(first), next(second)
    # The one that started first ends first: not the order contexts nest in.
    list(first), list(second)
    app.direct_sync()


_NEEDS_TIMEOUT = pytest.mark.skipif(sys.version_info < (3, 11), reason="asyncio.timeout is new in Python 3.11")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "calls",
    [
        _answered,
        _answered_for_two_prompts,
        _answered_before_another_client,
        _streamed_to_the_end,
        _still_streaming,
        _stream_left_early,
        _failed,
        pytest.param(_timed_out, marks=_NEEDS_TIMEOUT),
        pytest.param(_stream_timed_out, marks=_NEEDS_TIMEOUT),
        _in_the_same_graph_step,
        _answered_sync,
        _still_streaming_sync,
        _two_sync_streams_at_once,
    ],
)
async def test_a_direct_call_is_recorded_however_langchain_ended_its_own(
    app: _App,
    span_exporter: InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
    calls: Callable[[_App], Awaitable[None]],
) -> None:
    caplog.set_level(logging.DEBUG)

    await calls(app)

    _assert_every_request_has_its_own_span(app, span_exporter)
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]
    assert [r.getMessage() for r in caplog.records if "Failed to detach context" in r.getMessage()] == []


# --- the app's own LangChain callbacks ---------------------------------------


async def _invoke(model: Any, prompt: str, config: Any = None) -> None:
    model.invoke(prompt, config)


async def _stream(model: Any, prompt: str, config: Any = None) -> None:
    list(model.stream(prompt, config))


async def _ainvoke(model: Any, prompt: str, config: Any = None) -> None:
    await model.ainvoke(prompt, config)


async def _astream(model: Any, prompt: str, config: Any = None) -> None:
    async for _ in model.astream(prompt, config):
        pass


async def _two_prompts(model: Any, prompt: str, config: Any = None) -> None:
    await model.agenerate([[HumanMessage(prompt)], [HumanMessage("hi")]], callbacks=(config or {}).get("callbacks"))


_EVENTS = ("on_chat_model_start", "on_llm_new_token", "on_llm_end", "on_llm_error")


def _calling_handler(app: _App, kind: str) -> Any:
    """An app's callback handler that calls the provider from every callback."""

    def call_sync(self: Any, *args: Any, **kwargs: Any) -> None:
        app.direct_sync()

    async def call(self: Any, *args: Any, **kwargs: Any) -> None:
        await app.direct()

    if kind == "async":
        return type("App", (AsyncCallbackHandler,), dict.fromkeys(_EVENTS, call))()
    return type("App", (BaseCallbackHandler,), {**dict.fromkeys(_EVENTS, call_sync), "run_inline": kind == "inline"})()


@pytest.mark.asyncio
@pytest.mark.parametrize("prompt", ["hi", "broken"])
@pytest.mark.parametrize("given_to", ["model", "call"])
@pytest.mark.parametrize("kind", ["sync", "inline", "async"])
@pytest.mark.parametrize("run", [_invoke, _stream, _ainvoke, _astream, _two_prompts])
async def test_a_direct_call_from_an_apps_own_callback_is_recorded(
    app: _App, span_exporter: InMemorySpanExporter, run: Any, kind: str, given_to: str, prompt: str
) -> None:
    # Struct's handler runs between the two places an app can give its own.
    handler = _calling_handler(app, kind)
    chat = app.langchain()
    if given_to == "model":
        chat.callbacks = [handler]
    try:
        await run(chat, prompt, {"callbacks": [handler]} if given_to == "call" else None)
    except openai.InternalServerError:
        assert prompt == "broken"

    # At least one from the start and one from the end or the error.
    assert app.provider.asked_for.count("direct") >= 2
    _assert_every_request_has_its_own_span(app, span_exporter)
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("chat", "run"),
    [(_ChatThatContinues, _stream), (_ChatThatContinues, _astream), (_ChatThatContinuesInAThread, _astream)],
)
async def test_a_second_request_in_a_streamed_answer_is_langchains(
    app: _App, span_exporter: InMemorySpanExporter, chat: Any, run: Any
) -> None:
    await run(chat(provider=app.provider, callbacks=[_calling_handler(app, "inline")]), "hi")

    spans, asked_for = _spans(span_exporter), app.provider.asked_for
    assert asked_for.count("hi") == 2 and asked_for.index("direct") < 1 < len(asked_for) - 1
    assert Counter(by for by, _ in spans) == {"langchain": 1, "direct": asked_for.count("direct")}
    assert sum(span.attributes["gen_ai.usage.input_tokens"] for _, span in spans) == 10 * len(asked_for)


@pytest.mark.asyncio
@pytest.mark.parametrize("given_to", ["model", "call"])
@pytest.mark.parametrize("run", [_invoke, _stream, _ainvoke, _astream])
async def test_a_langchain_calls_time_leaves_out_the_apps_callbacks(
    app: _App, span_exporter: InMemorySpanExporter, run: Any, given_to: str
) -> None:
    clock: list[int] = []
    body = dict.fromkeys(("on_chat_model_start", "on_llm_end"), lambda self, *args, **kwargs: clock.append(time.time_ns()))
    handler = type("App", (BaseCallbackHandler,), body)()
    chat = app.langchain()
    if given_to == "model":
        chat.callbacks = [handler]
    await run(chat, "hi", {"callbacks": [handler]} if given_to == "call" else None)

    ((_, span),) = _spans(span_exporter)
    started, ended = clock
    assert started <= span.start_time < span.end_time <= ended


@pytest.mark.asyncio
@pytest.mark.parametrize("event", ["on_chat_model_start", "on_llm_end"])
@pytest.mark.parametrize("given_to", ["model", "call"])
@pytest.mark.parametrize("run", [_invoke, _stream, _ainvoke, _astream])
async def test_a_callback_that_refuses_a_call_leaves_no_run_open(
    app: _App, span_exporter: InMemorySpanExporter, run: Any, given_to: str, event: str
) -> None:
    def refuse(self: Any, *args: Any, **kwargs: Any) -> None:
        raise PermissionError("over budget")

    guard = type("Guard", (BaseCallbackHandler,), {event: refuse, "raise_error": True})()
    chat = app.langchain()
    if given_to == "model":
        chat.callbacks = [guard]
    with pytest.raises(PermissionError):
        await run(chat, "hi", {"callbacks": [guard]} if given_to == "call" else None)
    await app.direct()

    assert app.provider.asked_for == (["direct"] if event == "on_chat_model_start" else ["hi", "direct"])
    _assert_every_request_has_its_own_span(app, span_exporter)
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]


@pytest.mark.asyncio
@pytest.mark.parametrize("run", [_invoke, _stream, _ainvoke, _astream])
async def test_struct_never_stops_an_apps_callback_for_a_text_model(app: _App, run: Any) -> None:
    # AsyncCallbackManager.on_llm_start runs only the inline handlers when there
    # are any, and Struct's is inline.
    seen: list[str] = []
    events = ("on_llm_start", "on_llm_end")
    body = {event: lambda self, *args, event=event, **kwargs: seen.append(event) for event in events}
    handler = type("App", (BaseCallbackHandler,), body)()

    await run(FakeListLLM(responses=["ok"]), "hi", {"callbacks": [handler]})

    assert seen == ["on_llm_start", "on_llm_end"]


@_NEEDS_TIMEOUT
@pytest.mark.asyncio
async def test_a_langchain_call_that_timed_out_is_a_failed_call(app: _App, span_exporter: InMemorySpanExporter) -> None:
    # Before langchain-core 1.9.2 no callback reports the end of a cancelled agenerate().
    await _timed_out(app)

    ((_, span),) = [(by, span) for by, span in _spans(span_exporter) if by == "langchain"]
    assert (span.status.status_code, span.attributes["error.type"]) == (StatusCode.ERROR, "CancelledError")


def test_unpatch_restores_langchain(app: _App) -> None:
    from langchain_core.callbacks.manager import AsyncCallbackManager, CallbackManager

    places = [(BaseChatModel, "agenerate")]
    places += [(cls, event) for cls in (CallbackManager, AsyncCallbackManager) for event in struct_langchain._MODEL_STARTS]

    def wrapped() -> set[bool]:
        return {getattr(cls.__dict__[name], struct_langchain._STRUCT_WRAPPED, False) for cls, name in places}

    assert wrapped() == {True}
    struct_langchain.unpatch()
    assert wrapped() == {False}
