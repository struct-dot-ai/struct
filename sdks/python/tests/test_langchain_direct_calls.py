"""An app's own model calls next to LangChain's — real models, real clients.

A LangChain model's call is one ``chat`` span, whichever provider requests the model
makes for it. Any other request is the app's, and gets a span of its own. HTTP is mocked
at the transport of the REAL ``openai`` client, directly beneath Struct's patch.
"""

from __future__ import annotations

import asyncio
import contextvars
import functools
import gc
import itertools
import json
import logging
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from typing import Any, AsyncIterator, Awaitable, Callable, Iterator, Optional

import httpx
import openai
import pytest
from langchain_core.callbacks import AsyncCallbackHandler, BaseCallbackHandler, manager
from langchain_core.language_models import BaseChatModel, BaseLLM, FakeListLLM
from langchain_core.messages import AIMessage, AIMessageChunk, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatGenerationChunk, ChatResult, Generation, LLMResult
from langgraph.graph import END, START, MessagesState, StateGraph
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

import struct_sdk.langchain as struct_langchain
import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations, reset_genai, suppress_genai_token

_SAY: Any = [{"role": "user", "content": "hi"}]


class _Provider:
    """OpenAI's API. Keeps the model each request asked for.

    A request for "broken" fails. One for "hanging" is never answered; ``on_hang``
    runs once it arrived."""

    def __init__(self) -> None:
        self.asked_for: list[str] = []
        self.on_hang: Callable[[], Any] = lambda: None

    def _answer(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.asked_for.append(body["model"])
        if body["model"] == "broken":
            return httpx.Response(500, json={"error": {"message": "boom"}})
        return _chat_answer(body["model"], body.get("stream"))

    async def _aanswer(self, request: httpx.Request) -> httpx.Response:
        answer = self._answer(request)
        if self.asked_for[-1] == "hanging":
            self.on_hang()
            await asyncio.Event().wait()
        return answer

    def ask(self, model: str, **more: Any) -> Any:
        http = httpx.Client(transport=httpx.MockTransport(self._answer))
        client = openai.OpenAI(api_key="test-not-real", max_retries=0, http_client=http)
        return client.chat.completions.create(model=model, messages=_SAY, **more)

    async def aask(self, model: str, **more: Any) -> Any:
        http = httpx.AsyncClient(transport=httpx.MockTransport(self._aanswer))
        client = openai.AsyncOpenAI(api_key="test-not-real", max_retries=0, http_client=http)
        return await client.chat.completions.create(model=model, messages=_SAY, **more)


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

    def _ask(self, messages: Any, **more: Any) -> Any:
        return self.provider.ask(messages[0].content, **more)

    async def _aask(self, messages: Any, **more: Any) -> Any:
        return await self.provider.aask(messages[0].content, **more)

    def _generate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> ChatResult:
        return _result(self._ask(messages))

    async def _agenerate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> ChatResult:
        return _result(await self._aask(messages))

    def _stream(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> Iterator[ChatGenerationChunk]:
        yield from map(_chunk, self._ask(messages, stream=True))

    async def _astream(self, messages: Any, *args: Any, **kwargs: Any) -> AsyncIterator[ChatGenerationChunk]:
        async for piece in await self._aask(messages, stream=True):
            yield _chunk(piece)


def _result(reply: Any) -> ChatResult:
    return ChatResult(generations=[ChatGeneration(message=AIMessage(reply.choices[0].message.content))])


def _chunk(piece: Any) -> ChatGenerationChunk:
    usage: Any = {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15} if piece.usage else None
    return ChatGenerationChunk(message=AIMessageChunk(piece.choices[0].delta.content, usage_metadata=usage))


class _ChatWithItsOwnThreads(_Chat):
    """Makes each request on a task or thread it starts, as LangChain's OpenAI and
    Anthropic packages open their async streams before Python 3.12."""

    def _ask(self, messages: Any, **more: Any) -> Any:
        ask = functools.partial(super()._ask, messages, **more)
        with ThreadPoolExecutor(1) as pool:
            return pool.submit(contextvars.copy_context().run, ask).result()

    async def _aask(self, messages: Any, **more: Any) -> Any:
        return await asyncio.create_task(super()._aask(messages, **more))


class _ChatThatChecksFirst(_Chat):
    """Calls another LangChain model before it makes its own request."""

    def _ask(self, messages: Any, **more: Any) -> Any:
        _Chat(provider=self.provider).invoke("check")
        return super()._ask(messages, **more)

    async def _aask(self, messages: Any, **more: Any) -> Any:
        await _Chat(provider=self.provider).ainvoke("check")
        return await super()._aask(messages, **more)


class _ChatThatChecksBeforeItStartsAThread(_ChatThatChecksFirst, _ChatWithItsOwnThreads):
    """Makes only its own request on the task or thread it starts."""


class _ChatThatChecksOnItsOwnThread(_ChatWithItsOwnThreads, _ChatThatChecksFirst):
    """Makes both calls on the task or thread it starts."""


class _ChatThatStreamsElsewhere(_Chat):
    """Returns another method's stream, as ``ChatOpenAI`` does for the Responses API."""

    def _stream(self, messages: Any, *args: Any, **kwargs: Any) -> Iterator[ChatGenerationChunk]:
        return self._stream_responses(messages)

    def _stream_responses(self, messages: Any) -> Iterator[ChatGenerationChunk]:
        yield from map(_chunk, self._ask(messages, stream=True))


class _ChatThatContinues(_Chat):
    """Makes a second request in one streamed answer. LangChain adds the tokens of both."""

    def _stream(self, messages: Any, *args: Any, **kwargs: Any) -> Iterator[ChatGenerationChunk]:
        yield from super()._stream(messages)
        yield from super()._stream(messages)

    async def _astream(self, messages: Any, *args: Any, **kwargs: Any) -> AsyncIterator[ChatGenerationChunk]:
        for _ in range(2):
            async for chunk in super()._astream(messages):
                yield chunk


class _ChatThatContinuesOnItsOwnThreads(_ChatThatContinues, _ChatWithItsOwnThreads):
    """Makes each of the two requests on a task or thread it starts."""


class _ChatThatContinuesInAThread(_ChatThatContinues):
    """Streams only synchronously, so LangChain's async API runs it in threads."""

    _astream = BaseChatModel._astream


class _Text(FakeListLLM):
    """A text-only model on the ``openai`` client."""

    provider: Any
    responses: list[str] = []

    async def _acall(self, prompt: str, *args: Any, **kwargs: Any) -> str:
        return (await self.provider.aask(prompt)).choices[0].message.content


class _TextWithoutAsync(_Text):
    """Has no async method, so LangChain runs it on a thread."""

    _agenerate = BaseLLM._agenerate

    def _generate(self, prompts: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> LLMResult:
        return LLMResult(generations=[[Generation(text=str(self.provider.ask(prompt)))] for prompt in prompts])


class _Worker:
    """A background task that makes every request it is asked for, until it is cancelled."""

    def __init__(self, ask: Callable[..., Awaitable[Any]]) -> None:
        self.jobs: asyncio.Queue[Any] = asyncio.Queue()
        self.task = asyncio.create_task(self._work(ask))

    async def _work(self, ask: Callable[..., Awaitable[Any]]) -> None:
        while True:
            reply, model = await self.jobs.get()
            reply.set_result(await ask(model))

    async def ask(self, model: str) -> Any:
        reply = asyncio.get_running_loop().create_future()
        self.jobs.put_nowait((reply, model))
        return await reply


class _ChatWithAWorker(_Chat):
    """Makes every request on one background task, which its first call starts."""

    worker: Any = None

    async def _aask(self, messages: Any, **more: Any) -> Any:
        self.worker = self.worker or _Worker(self.provider.aask)
        return await self.worker.ask(messages[0].content)


class _App:
    """An app that calls the provider through LangChain and directly."""

    def __init__(self) -> None:
        self.provider = _Provider()
        self.exporter = InMemorySpanExporter()

    def recorded(self) -> Counter[str]:
        """How many chat spans came from LangChain's handler, and how many from the
        ``openai`` patch for each model asked for."""
        return Counter(
            "langchain" if span.instrumentation_scope.name == "struct-sdk-langchain" else span.attributes["gen_ai.request.model"]
            for span in self.exporter.get_finished_spans()
            if span.name.startswith("chat ")
        )

    def tokens(self) -> list[Any]:
        spans = [span.attributes or {} for span in self.exporter.get_finished_spans()]
        return [tuple(span.get(f"gen_ai.usage.{way}_tokens", 0) for way in ("input", "output")) for span in spans]

    def langchain(self, chat: Any = _Chat, **more: Any) -> Any:
        return chat(provider=self.provider, **more)

    async def direct(self) -> None:
        await self.provider.aask("direct")

    def direct_sync(self) -> None:
        self.provider.ask("direct")


@pytest.fixture()
def app(caplog: pytest.LogCaptureFixture) -> Iterator[_App]:
    def unpatch() -> None:
        # Each patch stays bound to the SDK that applied it first.
        for integration in (struct_langchain, struct_openai):
            integration.unpatch()
        _patched_integrations.clear()

    unpatch()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test-key", service_name="test-agent", endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.NONE, auto_instrument=False,
    )
    app = _App()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(app.exporter))  # type: ignore[union-attr]
    caplog.set_level(logging.DEBUG)
    yield app
    unpatch()
    assert [r.getMessage() for r in caplog.get_records("call") if "Failed to detach context" in r.getMessage()] == []


# --- the app's call after or during LangChain's ------------------------------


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


async def _two_prompts_sync(model: Any, prompt: str, config: Any = None) -> None:
    model.generate([[HumanMessage(prompt)], [HumanMessage("hi")]], callbacks=(config or {}).get("callbacks"))


_RUNS = [_invoke, _stream, _two_prompts_sync, _ainvoke, _astream, _two_prompts]


async def _answered(run: Any, app: _App, call: Any) -> None:
    await run(app.langchain(), "hi")
    await call(app)


async def _still_streaming(app: _App, call: Any) -> None:
    pieces = app.langchain().astream("hi")
    await anext(pieces)
    await call(app)
    async for _ in pieces:
        pass


async def _stream_left_early(app: _App, call: Any) -> None:
    pieces = app.langchain().astream("hi")
    await anext(pieces)
    await pieces.aclose()
    await call(app)


async def _failed(run: Any, app: _App, call: Any) -> None:
    with pytest.raises(openai.InternalServerError):
        await run(app.langchain(), "broken")
    await call(app)


async def _in_a_graph_step(app: _App, call: Any) -> None:
    async def step(state: MessagesState) -> dict[str, Any]:
        answer = await app.langchain().ainvoke(state["messages"])
        await call(app)
        return {"messages": [answer]}

    graph = StateGraph(MessagesState)
    graph.add_node("step", step)
    graph.add_edge(START, "step")
    graph.add_edge("step", END)
    await graph.compile().ainvoke({"messages": [HumanMessage("hi")]})


async def _still_streaming_sync(app: _App, call: Any) -> None:
    pieces = app.langchain().stream("hi")
    next(pieces)
    await call(app)
    list(pieces)


async def _one_of_two_streams_over(app: _App, call: Any) -> None:
    first, last = app.langchain().stream("hi"), app.langchain().stream("hi")
    assert next(first) and next(last) and list(first)
    await call(app)
    list(last)


async def _on_a_new_task(app: _App) -> None:
    await asyncio.create_task(app.direct())


async def _on_a_thread(app: _App) -> None:
    await asyncio.to_thread(app.direct_sync)


_on_the_same_task = _App.direct
_ENDED = [
    lambda app, call: call(app), *(functools.partial(_failed, run) for run in (_invoke, _stream)),
    *(functools.partial(_answered, run) for run in _RUNS), functools.partial(_failed, _ainvoke), _stream_left_early, _in_a_graph_step,
]
_OPEN = [_still_streaming, _still_streaming_sync, _one_of_two_streams_over]
_NEXT_TO_LANGCHAINS = [
    *itertools.product(_ENDED, [_on_the_same_task, _on_a_new_task, _on_a_thread]),
    *itertools.product(_OPEN, [_on_the_same_task]),
]


@pytest.mark.asyncio
@pytest.mark.parametrize(("langchain", "call"), _NEXT_TO_LANGCHAINS)
async def test_an_apps_own_call_is_recorded_next_to_langchains(app: _App, langchain: Any, call: Any) -> None:
    await langchain(app, call)

    assert app.recorded() == Counter(langchain=len(app.provider.asked_for) - 1, direct=1)


async def _in_a_callback(app: _App, call: Any) -> None:
    await app.langchain(callbacks=[_AsyncCallbacks(app, call)]).ainvoke("hi")


@pytest.mark.asyncio
@pytest.mark.parametrize("model", [_Text, _TextWithoutAsync])
@pytest.mark.parametrize(("langchain", "call"), [(_in_a_callback, _on_the_same_task), *_NEXT_TO_LANGCHAINS])
async def test_an_async_text_models_tokens_are_kept(app: _App, langchain: Any, call: Any, model: Any) -> None:
    async def text(app: _App) -> None:
        app.exporter.clear()
        await app.langchain(model).ainvoke("text")
        # LangChain gives none for these models. Their request has them, but most earlier calls hide it, as they always did.
        kept = langchain in [*_ENDED[:5], _one_of_two_streams_over]
        assert app.recorded() == Counter(langchain=1, text=kept)
        assert sorted(app.tokens()) == [(0, 0), (10, 5)][: 1 + kept]
        await call(app)
        assert app.recorded()["direct"] == 1

    await langchain(app, text)
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]


async def _cancelled(app: _App) -> None:
    app.provider.on_hang = asyncio.current_task().cancel  # type: ignore[union-attr]
    with pytest.raises(asyncio.CancelledError):
        await app.langchain().ainvoke("hanging")


async def _stream_cancelled(app: _App) -> None:
    app.provider.on_hang = asyncio.current_task().cancel  # type: ignore[union-attr]
    with pytest.raises(asyncio.CancelledError):
        async for _ in app.langchain().astream("hanging"):
            pass


async def _refused_by_a_callback(app: _App) -> None:
    class Guard(BaseCallbackHandler):
        raise_error = True

        def on_chat_model_start(self, *args: Any, **kwargs: Any) -> None:
            raise PermissionError("over budget")

    with pytest.raises(PermissionError):
        await app.langchain().ainvoke("hi", {"callbacks": [Guard()]})


@pytest.mark.asyncio
@pytest.mark.parametrize("langchain", [_cancelled, _stream_cancelled, _refused_by_a_callback])
async def test_an_apps_own_call_is_recorded_after_a_call_langchain_never_answered(app: _App, langchain: Any) -> None:
    # LangChain doesn't always tell its callbacks that such a call is over.
    await langchain(app)
    await app.direct()
    assert app.recorded()["direct"] == 1

    await app.langchain().ainvoke("hi")
    await app.direct()
    assert app.recorded()["direct"] == 2


@pytest.mark.asyncio
@pytest.mark.parametrize("langchain", [_cancelled, _refused_by_a_callback])
async def test_a_call_langchain_never_answered_is_forgotten(app: _App, monkeypatch: pytest.MonkeyPatch, langchain: Any) -> None:
    handler: Any = struct_langchain.get_langchain_handler()
    answer = app.langchain().astream("hi")
    await anext(answer)
    for tracer in (handler._tracer, None):  # without one, Struct can't start the call's span
        monkeypatch.setattr(handler, "_tracer", tracer)
        await app.langchain().ainvoke("hi")  # the log keeps the first error, and with it that call
        await langchain(app)
    await asyncio.sleep(0)  # the event loop has the last error until then
    gc.collect()
    assert len(handler._runs) == 1  # the open answer's
    for n in range(150):  # a call whose ID is a string stays open, as a refused one does with LangSmith's tracer
        handler.on_chat_model_start({}, [[]], run_id=str(n))
    latest: Any = struct_langchain._ModelCall(handler._runs, "latest")
    assert functools.reduce(lambda call, _: call.before, range(101), latest) is None  # it looks at 100
    assert [chunk async for chunk in answer]


# --- the app's call from its own LangChain callbacks -------------------------


def _checked(callback: Any) -> Any:
    """A decorator that calls the provider before the callback it wraps."""

    @functools.wraps(callback)
    def check(*args: Any, **kwargs: Any) -> Any:
        args[0].app.direct_sync()
        return callback(*args, **kwargs)

    return check


class _Callbacks(BaseCallbackHandler):
    """An app's handler that calls the provider from every callback. The functions have
    names of their own: one is an alias, and one comes from a decorator."""

    def __init__(self, app: _App, run_inline: bool = False) -> None:
        self.app, self.run_inline = app, run_inline

    def check(self, *args: Any, **kwargs: Any) -> None:
        self.app.direct_sync()

    on_chat_model_start = on_llm_end = on_llm_error = check
    on_llm_new_token = _checked(BaseCallbackHandler.on_llm_new_token)


class _AsyncCallbacks(AsyncCallbackHandler):
    def __init__(self, app: _App, call: Any = _on_the_same_task) -> None:
        self.app, self.call, self.raise_error = app, call, True  # so that a check in ``call`` can fail the test

    async def check(self, *args: Any, **kwargs: Any) -> None:
        await self.call(self.app)

    on_chat_model_start = on_llm_new_token = on_llm_end = on_llm_error = check


_HANDLERS: dict[str, Callable[[_App], Any]] = {
    "sync": _Callbacks,
    "inline": functools.partial(_Callbacks, run_inline=True),
    "async": _AsyncCallbacks,
    "async, on new tasks": functools.partial(_AsyncCallbacks, call=_on_a_new_task),
    "async, streams on new tasks": lambda app: _AsyncCallbacks(app, lambda app: asyncio.create_task(_still_streaming(app, _App.direct))),
}


@pytest.mark.asyncio
@pytest.mark.parametrize("prompt", ["hi", "broken"])
@pytest.mark.parametrize("given_to", ["model", "call"])
@pytest.mark.parametrize("handler", _HANDLERS)
@pytest.mark.parametrize("run", _RUNS)
async def test_an_apps_own_call_from_a_callback_is_recorded(
    app: _App, run: Any, handler: str, given_to: str, prompt: str
) -> None:
    # Struct's handler runs between the two places an app can give its own.
    callbacks = {"callbacks": [_HANDLERS[handler](app)]}
    try:
        if given_to == "model":
            await run(app.langchain(**callbacks), prompt)
        else:
            await run(app.langchain(), prompt, callbacks)
    except openai.InternalServerError:
        assert prompt == "broken"

    direct = app.provider.asked_for.count("direct")
    # At least one from the start and one from the end or the error.
    assert direct >= 2
    assert app.recorded() == {"langchain": len(app.provider.asked_for) - direct, "direct": direct}


@pytest.mark.asyncio
@pytest.mark.parametrize("run", [_invoke, _ainvoke])
async def test_langchain_leaves_an_enclosing_frameworks_calls_to_it(app: _App, run: Any) -> None:
    # CrewAI, for one, owns every provider call that is made during its own.
    pair = suppress_genai_token()
    await run(app.langchain(callbacks=[_Callbacks(app)]), "hi")
    await app.direct()
    reset_genai(pair)

    assert app.provider.asked_for == ["direct", "hi", "direct", "direct"]
    assert app.recorded() == {"langchain": 1}


def test_struct_starts_if_langchain_runs_callbacks_another_way(app: _App, monkeypatch: pytest.MonkeyPatch) -> None:
    sdk = struct_langchain.get_langchain_handler()._sdk  # type: ignore[union-attr]
    struct_langchain.unpatch()
    assert not hasattr(manager._ahandle_event_for_handler, "__wrapped__")
    monkeypatch.delattr(manager, "_ahandle_event_for_handler")  # not public
    struct_langchain.patch(sdk)
    app.langchain().invoke("hi")

    assert app.recorded() == {"langchain": 1}

    struct_langchain.unpatch()
    monkeypatch.setattr(manager, "_ahandle_event_for_handler", lambda event, handler: asyncio.sleep(0), raising=False)
    struct_langchain.patch(sdk)
    asyncio.run(manager._ahandle_event_for_handler("on_llm_end", _Callbacks(app)))


# --- the model's own requests ------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("chat", [
    _ChatWithItsOwnThreads, _ChatThatChecksBeforeItStartsAThread, _ChatThatChecksOnItsOwnThread, _ChatThatStreamsElsewhere,
])
@pytest.mark.parametrize("run", _RUNS)
async def test_a_langchain_models_request_is_recorded_once(app: _App, run: Any, chat: Any) -> None:
    await run(app.langchain(chat), "hi")

    assert app.recorded() == {"langchain": len(app.provider.asked_for)}


@pytest.mark.asyncio
@pytest.mark.parametrize("prompts", [("late", "hi"), ("hi", "late")])
@pytest.mark.parametrize("handler", _HANDLERS)
async def test_each_prompts_request_is_recorded_once_whichever_is_answered_first(app: _App, handler: str, prompts: Any) -> None:
    answering = asyncio.Event()

    class Chat(_ChatWithItsOwnThreads):
        async def _astream(self, messages: Any, *args: Any, **kwargs: Any) -> AsyncIterator[ChatGenerationChunk]:
            if messages[0].content == "late":
                await answering.wait()
            async for chunk in super()._astream(messages):
                yield chunk
                answering.set()

    model = app.langchain(Chat, callbacks=[_HANDLERS[handler](app)])
    await model.agenerate([[HumanMessage(prompt)] for prompt in prompts], stream=True)

    asked_for = app.provider.asked_for
    assert asked_for.index("hi") < asked_for.index("late")
    assert app.recorded() == {"langchain": len(asked_for) - asked_for.count("direct"), "direct": asked_for.count("direct")}


@pytest.mark.asyncio
@pytest.mark.parametrize("run", [_ainvoke, _astream])
async def test_a_langchain_models_request_is_recorded_once_after_a_callbacks_langchain_call(app: _App, run: Any) -> None:
    class Checks(AsyncCallbackHandler):
        run_inline = True

        async def on_chat_model_start(self, *args: Any, **kwargs: Any) -> None:
            await app.langchain().ainvoke("check")

    await run(app.langchain(_ChatWithItsOwnThreads, callbacks=[Checks()]), "hi")

    assert app.provider.asked_for == ["check", "hi"]
    assert app.recorded() == {"langchain": 2}


@pytest.mark.asyncio
@pytest.mark.parametrize(("chat", "run"), [
    *itertools.product([_ChatThatContinues, _ChatThatContinuesOnItsOwnThreads], [_stream, _astream]),
    (_ChatThatContinuesInAThread, _astream),
])
async def test_a_second_request_in_a_streamed_answer_is_langchains(app: _App, chat: Any, run: Any) -> None:
    await run(app.langchain(chat, callbacks=[_Callbacks(app, run_inline=True)]), "hi")

    asked_for = app.provider.asked_for
    assert asked_for.count("hi") == 2 and asked_for.index("direct") < 1 < len(asked_for) - 1
    assert app.recorded() == {"langchain": 1, "direct": asked_for.count("direct")}
    assert sum(tokens for tokens, _ in app.tokens()) == 10 * len(asked_for)


@pytest.mark.asyncio
@pytest.mark.parametrize("ends_first", [0, 1])
@pytest.mark.parametrize("chat", [_ChatThatContinues, _ChatThatContinuesOnItsOwnThreads])
@pytest.mark.parametrize("how", ["stream", "astream"])
async def test_two_streamed_answers_at_once_are_two_calls(app: _App, how: str, chat: Any, ends_first: int) -> None:
    answers = [getattr(app.langchain(chat), how)("hi") for _ in range(2)]
    for answer in answers:
        await anext(answer) if how == "astream" else next(answer)
    for answer in (answers[ends_first], answers[1 - ends_first]):
        if how == "astream":
            async for _ in answer:
                pass
            await app.direct()
        else:
            list(answer)
            app.direct_sync()

    assert Counter(app.provider.asked_for) == {"hi": 4, "direct": 2}
    assert app.recorded() == {"langchain": 2, "direct": 2}
    assert sorted(app.tokens()) == [(10, 5), (10, 5), (20, 10), (20, 10)]


@pytest.mark.asyncio
async def test_a_models_request_is_langchains_next_to_an_earlier_calls_key(app: _App) -> None:
    app.langchain(_TextWithoutAsync).generate(["one", "two"])
    pieces = app.langchain(_ChatThatContinues).astream("hi")
    while await asyncio.ensure_future(anext(pieces, None)):  # each on a new task, where the model's key is missing
        pass

    assert app.recorded() == {"langchain": 3}


def test_a_streamed_answer_can_end_where_it_did_not_start(app: _App) -> None:
    # A web framework can read each piece of an ordinary stream on another thread.
    pieces = app.langchain().stream("hi")
    with ThreadPoolExecutor(1) as pool:
        while pool.submit(contextvars.copy_context().run, next, pieces, None).result() is not None:
            pass

    with TracerProvider().get_tracer("app").start_as_current_span("step"):
        pieces = app.langchain().stream("hi")
        next(pieces)
    list(pieces)
    assert trace.get_current_span() is trace.INVALID_SPAN

    assert app.recorded() == {"langchain": 2}


@pytest.mark.asyncio
@pytest.mark.parametrize("earlier_call_is_open", [False, True])
@pytest.mark.parametrize(
    ("run", "chat"),
    [*itertools.product([_invoke, _ainvoke, _stream, _astream], [_Chat, _ChatWithItsOwnThreads]), (_ainvoke, _Text)],
)
async def test_a_request_keeps_its_own_span_when_langchains_cannot_be_made(
    app: _App, monkeypatch: pytest.MonkeyPatch, run: Any, chat: Any, earlier_call_is_open: bool
) -> None:
    handler: Any = struct_langchain.get_langchain_handler()
    earlier = app.langchain().stream("hi")
    next(earlier)
    if not earlier_call_is_open:
        list(earlier)
    with monkeypatch.context() as broken:
        broken.setattr(handler, "_tracer", None)
        await run(app.langchain(chat), "unrecorded")
    list(earlier)
    await run(app.langchain(), "hi")

    assert app.provider.asked_for == ["hi", "unrecorded", "hi"]
    assert app.recorded() == {"langchain": 2, "unrecorded": 1}
    assert [span.attributes["gen_ai.usage.input_tokens"] for span in app.exporter.get_finished_spans() if span.name == "chat unrecorded"] == [10]
    assert handler._runs == {}


# --- a task that outlives the call it was started in -------------------------


@pytest.mark.asyncio
async def test_an_apps_own_worker_is_recorded_once_that_call_has_ended(app: _App) -> None:
    pieces = app.langchain().astream("hi")
    await anext(pieces)
    worker = _Worker(app.provider.aask)
    async for _ in pieces:
        pass
    await worker.ask("direct")
    await app.langchain().ainvoke("hi")
    await worker.ask("direct")
    worker.task.cancel()

    assert app.recorded() == {"langchain": 2, "direct": 2}


@pytest.mark.asyncio
async def test_a_models_own_worker_has_spans_of_its_own_once_that_call_has_ended(app: _App) -> None:
    # The exception in SDK-PY-10: nothing tells this worker apart from an app's.
    model = app.langchain(_ChatWithAWorker)
    await model.ainvoke("hi")
    assert app.recorded() == {"langchain": 1}

    await model.ainvoke("hi")
    model.worker.task.cancel()

    assert app.recorded() == {"langchain": 2, "hi": 1}
