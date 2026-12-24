"""OpenAI streaming instrumentation — span lifecycle, serving model, content.

``create(stream=True)`` on Chat Completions and the Responses API — and the
``chat.completions.stream()`` / ``responses.stream()`` helpers, which call
``create(stream=True)`` internally — return a stream the SDK wraps so the
``chat`` span covers the whole generation and ends EXACTLY ONCE: on
exhaustion, ``close()``, ``with``-block exit, an exception (including
cancellation, possibly on another asyncio task), or garbage collection of a
stream nobody closed. Every loop over the stream shares one iteration (LiteLLM
starts one per chunk), so an early ``break`` ends the span when it releases
the stream.

Real ``openai`` clients with HTTP mocked at the httpx transport boundary,
serving genuine SSE frames (optionally slowly, so cancellation lands
mid-stream). Every test that depends on content capture names its mode. In
event modes a stream's content arrives as ONE ``operation.details`` record,
written when the stream (and with it the span) ends.

Categories: span lifecycle, context/asyncio lifecycle,
serving-model integration (FastAPI SSE + client disconnect), semconv
conformance, fault isolation.
"""

from __future__ import annotations

import asyncio
import contextlib
import contextvars
import gc
import json
import logging
import time
import weakref
from typing import Any, AsyncIterator, Iterator

import httpx
import openai
import pytest
from opentelemetry import trace
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.trace import StatusCode

import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
from tests.fault_injection import ThrowingSpan, make_throwing_tracer
from tests.test_openai_chat_conformance import _call_detail
from tests.test_openai_conformance import (
    _InMemorySpanExporter,
    _details,
    _find_span,
    _find_spans,
    _responses_api_body,
)

_ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]
_EVENT_MODES = (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
_SPAN_MODES = (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)

_MESSAGES = [{"role": "user", "content": "say hello"}]


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture()
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture()
def make_sdk(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> Any:
    def factory(content_capture: ContentCaptureMode) -> StructSDK:
        struct_openai.unpatch()
        _patched_integrations.clear()
        s = StructSDK()
        s.init(
            ingest_key="pk-test-key",
            service_name="test-agent",
            endpoint="http://localhost:4318",
            content_capture=content_capture,
        )
        s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
        s._logger_provider.add_log_record_processor(  # type: ignore[union-attr]
            SimpleLogRecordProcessor(log_exporter)
        )
        return s

    yield factory
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture()
def sdk(make_sdk: Any) -> StructSDK:
    """Span-and-event mode: every content signal is observable."""
    return make_sdk(ContentCaptureMode.SPAN_AND_EVENT)  # type: ignore[no-any-return]


@pytest.fixture()
def loud_logs(caplog: pytest.LogCaptureFixture) -> Any:
    """Every WARNING+ record from ANY logger, plus OTel context-detach errors.

    OpenTelemetry logs ``Calling end() on an ended span`` (a double end) at
    WARNING and ``Failed to detach context`` at ERROR, and asyncio logs
    un-closed async generators at ERROR — so "no loud records" proves
    exactly-once ends and clean cross-task teardown, not just silence."""
    caplog.set_level(logging.DEBUG)

    def collect() -> list[tuple[str, str, str]]:
        return [
            (r.name, r.levelname, r.getMessage())
            for r in caplog.records
            if r.levelno >= logging.WARNING
            or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
        ]

    return collect


# ---------------------------------------------------------------------------
# SSE upstream (httpx transport mock)
# ---------------------------------------------------------------------------


def _chunk(
    content: str | None = None,
    *,
    role: str | None = None,
    finish_reason: str | None = None,
    tool_calls: list[dict[str, Any]] | None = None,
    index: int = 0,
) -> dict[str, Any]:
    delta: dict[str, Any] = {}
    if role is not None:
        delta["role"] = role
    if content is not None:
        delta["content"] = content
    if tool_calls is not None:
        delta["tool_calls"] = tool_calls
    return {
        "id": "chatcmpl_stream1",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000,
        "model": "gpt-5.5",
        "choices": [
            {"index": index, "delta": delta, "finish_reason": finish_reason, "logprobs": None}
        ],
    }


_USAGE_CHUNK: dict[str, Any] = {
    "id": "chatcmpl_stream1",
    "object": "chat.completion.chunk",
    "created": 1_700_000_000,
    "model": "gpt-5.5",
    "choices": [],
    "usage": {
        "prompt_tokens": 100,
        "completion_tokens": 10,
        "total_tokens": 110,
        "prompt_tokens_details": {"cached_tokens": 40},
        "completion_tokens_details": {"reasoning_tokens": 3},
    },
}


def _chat_chunks(texts: tuple[str, ...] = ("hel", "lo"), usage: bool = True) -> list[dict[str, Any]]:
    chunks = [_chunk("", role="assistant")]
    chunks += [_chunk(t) for t in texts]
    chunks.append(_chunk(finish_reason="stop"))
    if usage:
        chunks.append(_USAGE_CHUNK)
    return chunks


def _frames(events: list[dict[str, Any]], *, done: bool = True) -> list[bytes]:
    frames = [f"data: {json.dumps(e)}\n\n".encode() for e in events]
    if done:
        frames.append(b"data: [DONE]\n\n")
    return frames


def _endless_chat_frames() -> Iterator[bytes]:
    yield f"data: {json.dumps(_chunk('', role='assistant'))}\n\n".encode()
    for i in range(100_000):
        yield f"data: {json.dumps(_chunk(f'tok{i} '))}\n\n".encode()


class _Upstream:
    """Mocked OpenAI endpoint serving SSE frames; records request bodies."""

    def __init__(self, frames: Any, delay: float = 0.0) -> None:
        self._frames = frames
        self._delay = delay
        self.bodies: list[dict[str, Any]] = []

    def _frame_list(self) -> Iterator[bytes]:
        return iter(self._frames() if callable(self._frames) else self._frames)

    def sync_client(self, base_url: str | None = None) -> openai.OpenAI:
        def body() -> Iterator[bytes]:
            for frame in self._frame_list():
                if self._delay:
                    time.sleep(self._delay)
                yield frame

        def handler(request: httpx.Request) -> httpx.Response:
            self.bodies.append(json.loads(request.content))
            return httpx.Response(
                200, headers={"content-type": "text/event-stream"}, content=body()
            )

        return openai.OpenAI(
            api_key="sk-test-not-real",
            http_client=httpx.Client(transport=httpx.MockTransport(handler)),
            max_retries=0,
            base_url=base_url,
        )

    def async_client(self) -> openai.AsyncOpenAI:
        async def body() -> AsyncIterator[bytes]:
            for frame in self._frame_list():
                await asyncio.sleep(self._delay)
                yield frame

        async def handler(request: httpx.Request) -> httpx.Response:
            self.bodies.append(json.loads(request.content))
            return httpx.Response(
                200, headers={"content-type": "text/event-stream"}, content=body()
            )

        return openai.AsyncOpenAI(
            api_key="sk-test-not-real",
            http_client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
            max_retries=0,
        )


def _chat_spans(exporter: _InMemorySpanExporter) -> list[Any]:
    return _find_spans(exporter, "chat ")


def _create_stream(client: Any, **extra: Any) -> Any:
    return client.chat.completions.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, **extra
    )


async def _settle(exporter: _InMemorySpanExporter | None = None, *, expect: int = 1) -> None:
    """Let asyncio finalize dropped async generators (their aclose() is
    scheduled on the loop by the asyncgen finalizer hook). With ``exporter``,
    keep going — bounded — until ``expect`` chat spans have ended, so a slow
    runner cannot flake the assertion that follows."""
    deadline = time.monotonic() + 2.0
    while True:
        gc.collect()
        for _ in range(5):
            await asyncio.sleep(0)
        if exporter is None or len(_chat_spans(exporter)) >= expect or time.monotonic() > deadline:
            return
        await asyncio.sleep(0.01)


# ---------------------------------------------------------------------------
# Chat Completions — exhaustion, semconv shape, usage
# ---------------------------------------------------------------------------


def _assert_stream_span(span: Any, *, usage: bool) -> None:
    attrs = span.attributes
    assert attrs is not None
    assert span.name == "chat gpt-5.5"
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-5.5"
    assert attrs["gen_ai.request.stream"] is True
    assert isinstance(attrs["gen_ai.response.time_to_first_chunk"], float)
    assert attrs["gen_ai.response.time_to_first_chunk"] >= 0
    assert attrs["gen_ai.response.id"] == "chatcmpl_stream1"
    assert attrs["gen_ai.response.model"] == "gpt-5.5"
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    if usage:
        assert attrs["gen_ai.usage.input_tokens"] == 100
        assert attrs["gen_ai.usage.output_tokens"] == 10
        assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
        assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
    else:
        assert "gen_ai.usage.input_tokens" not in attrs
        assert "gen_ai.usage.output_tokens" not in attrs
    assert span.status.status_code == StatusCode.OK


class _StructRecords:
    """The records Struct's own loggers wrote. With ``loud_logs`` at DEBUG,
    full-app mode's log bridge also exports the openai and httpx clients' app
    logs, which are not GenAI records."""

    def __init__(self, exporter: InMemoryLogExporter) -> None:
        self._exporter = exporter

    def get_finished_logs(self) -> tuple[Any, ...]:
        return tuple(
            r for r in self._exporter.get_finished_logs()
            if r.instrumentation_scope is not None and r.instrumentation_scope.name.startswith("struct-sdk")
        )


def _assert_stream_record(log_exporter: InMemoryLogExporter, span: Any, answer: str | None) -> None:
    """The stream's ONE operation.details record, written when its span ended:
    what was sent, and the answer when the stream produced one."""
    detail = _call_detail(_StructRecords(log_exporter), span)  # type: ignore[arg-type]
    assert detail["gen_ai.input.messages"] == [
        {"role": "user", "parts": [{"type": "text", "content": "say hello"}]}
    ]
    if answer is None:
        assert "gen_ai.output.messages" not in detail
    else:
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": answer}], "finish_reason": "stop"}
        ]


def test_sync_stream_span_covers_generation_and_records_final_usage(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    upstream = _Upstream(_frames(_chat_chunks()))
    with sdk.agent(name="stream_probe", session_id="conv-stream"):
        stream = _create_stream(
            upstream.sync_client(), stream_options={"include_usage": True}
        )
        # The caller still holds an openai.Stream.
        assert isinstance(stream, openai.Stream)
        assert _chat_spans(span_exporter) == [], "span must stay open until the stream ends"
        texts = [c.choices[0].delta.content for c in stream if c.choices]

    assert texts == ["", "hel", "lo", None]
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)
    agent = _find_span(span_exporter, "invoke_agent stream_probe")
    assert spans[0].parent is not None
    assert spans[0].parent.span_id == agent.context.span_id  # type: ignore[union-attr]
    assert spans[0].attributes is not None
    assert spans[0].attributes["gen_ai.conversation.id"] == "conv-stream"
    assert upstream.bodies[0]["stream_options"] == {"include_usage": True}
    assert loud_logs() == []


def test_xai_stream_counts_reasoning_tokens_as_output_tokens(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """On xAI the final usage chunk's ``completion_tokens`` exclude reasoning, so the
    stream's span adds them back, as for a non-streamed xAI response."""
    upstream = _Upstream(_frames(_chat_chunks()))
    list(_create_stream(upstream.sync_client(base_url="https://api.x.ai/v1"),
                        stream_options={"include_usage": True}))
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    attrs = spans[0].attributes
    assert attrs is not None
    assert attrs["gen_ai.provider.name"] == "x_ai"
    assert attrs["gen_ai.usage.output_tokens"] == 13
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3


def test_stream_without_stream_options_records_no_usage_and_adds_no_parameter(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """Usage arrives only when the CALLER asked for it; the SDK never adds
    ``stream_options`` (or any parameter) on the caller's behalf."""
    upstream = _Upstream(_frames(_chat_chunks(usage=False)))
    list(_create_stream(upstream.sync_client()))
    assert upstream.bodies == [{"model": "gpt-5.5", "messages": _MESSAGES, "stream": True}]
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=False)


@pytest.mark.asyncio
async def test_async_stream_span_covers_generation_and_records_final_usage(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    upstream = _Upstream(_frames(_chat_chunks()))
    async with sdk.agent(name="stream_probe_async", session_id="conv-stream-async"):
        stream = await _create_stream(
            upstream.async_client(), stream_options={"include_usage": True}
        )
        assert isinstance(stream, openai.AsyncStream)
        assert _chat_spans(span_exporter) == []
        texts = [c.choices[0].delta.content async for c in stream if c.choices]

    assert texts == ["", "hel", "lo", None]
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)
    assert loud_logs() == []


def test_next_driven_stream_ends_on_stop_iteration(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    with pytest.raises(StopIteration):
        while True:
            next(stream)
    assert len(_chat_spans(span_exporter)) == 1


@pytest.mark.asyncio
async def test_anext_driven_stream_ends_on_stop_async_iteration(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    stream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    with pytest.raises(StopAsyncIteration):
        while True:
            await stream.__anext__()
    assert len(_chat_spans(span_exporter)) == 1


@pytest.mark.asyncio
async def test_async_stream_read_with_a_new_loop_per_chunk_records_final_usage(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """LiteLLM's ``CustomStreamWrapper.__anext__`` starts a new ``async for``
    over the OpenAI stream on every call and returns after one chunk. A dropped
    loop is not the end of the stream: every chunk is observed once and the
    span ends once, after the last chunk, with the usage chunk's usage."""
    upstream = _Upstream(_frames(_chat_chunks()), delay=0.001)
    stream = await _create_stream(upstream.async_client(), stream_options={"include_usage": True})

    async def litellm_anext() -> Any:
        async for chunk in stream:
            return chunk
        raise StopAsyncIteration

    chunks: list[Any] = []
    while True:
        try:
            chunks.append(await litellm_anext())
        except StopAsyncIteration:
            break
        # A consumer that awaits between chunks (an SSE relay) lets asyncio
        # finalize the loop it just dropped before the next one starts.
        await _settle()
    assert [c.choices[0].delta.content for c in chunks if c.choices] == ["", "hel", "lo", None]
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    assert loud_logs() == []


def test_sync_stream_read_with_a_new_loop_per_chunk_records_final_usage(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """The sync twin: a new ``for`` per chunk (or a loop that stops and a
    later one that reads on) shares one iteration, as ``openai.Stream`` does."""
    stream = _create_stream(
        _Upstream(_frames(_chat_chunks())).sync_client(), stream_options={"include_usage": True}
    )

    def one_chunk() -> Any:
        for chunk in stream:
            return chunk
        return None

    chunks: list[Any] = []
    while (chunk := one_chunk()) is not None:
        chunks.append(chunk)
        assert _chat_spans(span_exporter) == [], "a stopped loop must not end the span"
    assert [c.choices[0].delta.content for c in chunks if c.choices] == ["", "hel", "lo", None]
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    assert loud_logs() == []


def test_span_is_not_ambient_while_the_caller_iterates(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """The chat span is never left attached across the caller's iteration
    between chunks the agent span is still current."""
    seen: list[Any] = []
    with sdk.agent(name="ambient_probe"):
        agent_ctx = trace.get_current_span().get_span_context()
        for _ in _create_stream(_Upstream(_frames(_chat_chunks())).sync_client()):
            seen.append(trace.get_current_span().get_span_context())
    assert seen and all(ctx == agent_ctx for ctx in seen)


# ---------------------------------------------------------------------------
# Chat Completions — every other end path, exactly once
# ---------------------------------------------------------------------------


def test_early_break_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """A break out of a loop that holds the stream's only reference releases
    it, which ends the span at the break."""
    for i, _ in enumerate(_create_stream(_Upstream(_frames(_chat_chunks())).sync_client())):
        if i == 1:
            break
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].attributes is not None
    # Spec: a stream that ended before the final event reports ``error`` for
    # the generation's finish reason.
    assert spans[0].attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert spans[0].status.status_code == StatusCode.OK
    assert loud_logs() == []


def test_early_break_from_a_held_stream_ends_span_at_close(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """While the caller holds the stream, a later loop may read on, so the
    break leaves the span open, as it leaves ``openai.Stream``'s HTTP response
    open; ``close()`` (or a ``with`` exit, or releasing it) ends it once."""
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    for i, _ in enumerate(stream):
        if i == 1:
            break
    assert _chat_spans(span_exporter) == []
    stream.close()
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].attributes is not None
    assert spans[0].attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert spans[0].status.status_code == StatusCode.OK
    del stream
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_stream_cut_before_any_text_records_no_answer(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    """Spec: a cut-short operation records output only for what it produced —
    never an empty assistant answer."""
    for _ in _create_stream(_Upstream(_frames(_chat_chunks())).sync_client()):
        break  # only the role chunk was read
    span = _find_span(span_exporter, "chat gpt-5.5")
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.response.finish_reasons"] == ("error",)
    assert "gen_ai.output.messages" not in attrs
    # The call's record carries what was sent and no (empty) answer.
    detail = _call_detail(log_exporter, span)
    assert detail["gen_ai.input.messages"] == [
        {"role": "user", "parts": [{"type": "text", "content": "say hello"}]}
    ]
    assert "gen_ai.output.messages" not in detail


@pytest.mark.asyncio
async def test_async_early_break_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    i = 0
    async for _ in await _create_stream(_Upstream(_frames(_chat_chunks())).async_client()):
        i += 1
        if i == 2:
            break
    assert len(_chat_spans(span_exporter)) == 1, "the break released the stream"
    assert loud_logs() == []

    span_exporter._spans.clear()
    stream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    async for _ in stream:
        break
    await _settle()
    assert _chat_spans(span_exporter) == [], "a held stream stays open after a break"
    await stream.close()
    assert len(_chat_spans(span_exporter)) == 1
    del stream
    await _settle()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_with_block_exit_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    with _create_stream(_Upstream(_frames(_chat_chunks())).sync_client()) as stream:
        assert isinstance(stream, openai.Stream)
        next(stream)
        assert _chat_spans(span_exporter) == []
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_with_block_binds_the_traced_stream(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """``with create(stream=True) as s`` must bind the proxy: chunks read
    through ``s`` are what the span's usage and finish reason come from."""
    upstream = _Upstream(_frames(_chat_chunks()))
    with _create_stream(upstream.sync_client(), stream_options={"include_usage": True}) as stream:
        list(stream)
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)


@pytest.mark.asyncio
async def test_async_with_block_binds_the_traced_stream(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    upstream = _Upstream(_frames(_chat_chunks()))
    stream = await _create_stream(upstream.async_client(), stream_options={"include_usage": True})
    async with stream as entered:
        [c async for c in entered]
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)


@pytest.mark.asyncio
async def test_async_with_block_exit_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    async with await _create_stream(_Upstream(_frames(_chat_chunks())).async_client()) as stream:
        assert isinstance(stream, openai.AsyncStream)
        await stream.__anext__()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_exception_in_with_block_records_error_and_reraises(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    boom = RuntimeError("caller failed mid-stream")
    with pytest.raises(RuntimeError) as exc_info:
        with _create_stream(_Upstream(_frames(_chat_chunks())).sync_client()) as stream:
            next(stream)
            raise boom
    assert exc_info.value is boom
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "RuntimeError"


def test_close_without_iterating_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    stream.close()
    stream.close()
    assert len(_chat_spans(span_exporter)) == 1


@pytest.mark.asyncio
async def test_async_close_without_iterating_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    stream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    await stream.close()
    await stream.close()
    assert len(_chat_spans(span_exporter)) == 1


def test_abandoned_stream_ends_span_on_garbage_collection(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    assert _chat_spans(span_exporter) == []
    del stream
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_async_abandoned_stream_ends_span_on_garbage_collection(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    stream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    await stream.__anext__()
    del stream
    await _settle(span_exporter)
    assert len(_chat_spans(span_exporter)) == 1


def test_every_end_path_combined_still_ends_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    with _create_stream(_Upstream(_frames(_chat_chunks())).sync_client()) as stream:
        list(stream)  # exhaustion
        stream.close()  # close
    del stream  # GC
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_midstream_api_error_records_error_and_reraises(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    frames = _frames(
        [_chunk("", role="assistant"), _chunk("partial"), {"error": {"message": "overloaded"}}],
        done=False,
    )
    stream = _create_stream(_Upstream(frames).sync_client())
    seen: list[Any] = []
    with pytest.raises(openai.APIError, match="overloaded"):
        for chunk in stream:
            seen.append(chunk)
    assert len(seen) == 2
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "APIError"
    assert spans[0].attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert loud_logs() == []


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle — cancellation on a foreign task
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_midstream_cancel_on_foreign_task_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """The stream is created on this task and pumped one chunk at a time on
    NEW tasks (keepalive pattern using ``create_task(anext(source))``).
    Cancelling the in-flight pump task — a client disconnect — ends the span
    on that foreign task; the owner's later close() is a no-op."""
    upstream = _Upstream(_endless_chat_frames, delay=0.002)
    async with sdk.agent(name="sse_probe", session_id="sse-1"):
        stream = await _create_stream(upstream.async_client())
        for _ in range(3):
            await asyncio.create_task(stream.__anext__())
        pending = asyncio.create_task(stream.__anext__())
        await asyncio.sleep(0)
        pending.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await pending
        await stream.close()

    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "CancelledError"
    assert spans[0].attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert len(_find_spans(span_exporter, "invoke_agent")) == 1
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_consumer_task_cancelled_mid_iteration_ends_span_once(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    upstream = _Upstream(_endless_chat_frames, delay=0.002)
    stream = await _create_stream(upstream.async_client())
    started = asyncio.Event()

    async def consume() -> None:
        async for _ in stream:
            started.set()

    task = asyncio.create_task(consume())
    await started.wait()
    await asyncio.sleep(0.01)
    task.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await task
    await _settle(span_exporter)
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "CancelledError"
    assert loud_logs() == []


# ---------------------------------------------------------------------------
# Serving model — FastAPI SSE endpoint with a mid-stream client disconnect
# ---------------------------------------------------------------------------


async def _serve_until_disconnect(app: Any, spec_version: str, after_chunks: int) -> list[bytes]:
    """Drive an ASGI app directly: read ``after_chunks`` body chunks, then the
    client goes away. ASGI < 2.4 learns it from ``http.disconnect`` (Starlette
    cancels the streaming task); 2.4+ learns it from ``send`` raising
    ``OSError`` (Starlette raises ``ClientDisconnect``)."""
    received: list[bytes] = []
    gone = asyncio.Event()
    request_read = False

    async def receive() -> dict[str, Any]:
        nonlocal request_read
        if not request_read:
            request_read = True
            return {"type": "http.request", "body": b"", "more_body": False}
        await gone.wait()
        return {"type": "http.disconnect"}

    async def send(message: dict[str, Any]) -> None:
        if gone.is_set() and spec_version >= "2.4":
            raise OSError("client disconnected")
        if message["type"] == "http.response.body" and message.get("body"):
            received.append(message["body"])
            if len(received) >= after_chunks:
                gone.set()

    scope = {
        "type": "http",
        "asgi": {"version": "3.0", "spec_version": spec_version},
        "http_version": "1.1",
        "method": "GET",
        "scheme": "http",
        "path": "/chat",
        "raw_path": b"/chat",
        "query_string": b"",
        "root_path": "",
        "headers": [],
        "client": ("127.0.0.1", 50000),
        "server": ("testserver", 80),
    }
    with contextlib.suppress(Exception):
        await app(scope, receive, send)
    return received


@pytest.mark.asyncio
@pytest.mark.parametrize("spec_version", ["2.3", "2.4"])
async def test_fastapi_sse_client_disconnect_ends_span_once(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    loud_logs: Any,
    caplog: pytest.LogCaptureFixture,
    spec_version: str,
) -> None:
    """A disconnect while the endpoint is parked at its ``yield`` (ASGI 2.4,
    and 2.3 between reads) closes the endpoint's generator, which releases its
    stream and so ends the span. ``caplog`` would keep the SDK's own DEBUG
    fault records, whose tracebacks hold the endpoint's frame and the stream
    in it, so this test keeps ``struct_sdk`` at INFO; WARNING+ is still
    asserted empty."""
    caplog.set_level(logging.INFO, logger="struct_sdk")
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    client = _Upstream(_endless_chat_frames, delay=0.002).async_client()
    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            async with sdk.agent(name="sse_endpoint", session_id="sse-fastapi"):
                stream = await _create_stream(client)
                async for chunk in stream:
                    if chunk.choices and chunk.choices[0].delta.content:
                        yield f"data: {chunk.choices[0].delta.content}\n\n"

        return StreamingResponse(events(), media_type="text/event-stream")

    received = await _serve_until_disconnect(app, spec_version, after_chunks=5)
    assert len(received) >= 5
    await _settle(span_exporter)

    spans = _chat_spans(span_exporter)
    assert len(spans) == 1, f"chat span must end exactly once on disconnect, got {len(spans)}"
    assert spans[0].attributes is not None
    assert spans[0].attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert len(_find_spans(span_exporter, "invoke_agent sse_endpoint")) == 1
    assert loud_logs() == []


# ---------------------------------------------------------------------------
# Content capture — every mode, explicitly
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_stream_content_follows_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    with sdk.agent(name="content_probe", session_id="conv-stream-content"):
        list(_create_stream(_Upstream(_frames(_chat_chunks(("hel", "lo")))).sync_client()))

    span = _find_span(span_exporter, "chat gpt-5.5")
    attrs = span.attributes
    assert attrs is not None
    if mode in _SPAN_MODES:
        assert json.loads(attrs["gen_ai.input.messages"]) == [
            {"role": "user", "parts": [{"type": "text", "content": "say hello"}]}
        ]
        assert json.loads(attrs["gen_ai.output.messages"]) == [
            {"role": "assistant", "parts": [{"type": "text", "content": "hello"}],
             "finish_reason": "stop"}
        ]
    else:
        assert "gen_ai.input.messages" not in attrs
        assert "gen_ai.output.messages" not in attrs
    if mode in _EVENT_MODES:
        # One record for the whole stream, written when it ended.
        detail = _call_detail(log_exporter, span)
        assert detail["gen_ai.input.messages"] == [
            {"role": "user", "parts": [{"type": "text", "content": "say hello"}]}
        ]
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "hello"}],
             "finish_reason": "stop"}
        ]
        assert detail["gen_ai.conversation.id"] == "conv-stream-content"
        assert detail["gen_ai.response.finish_reasons"] == ["stop"]
        assert detail["gen_ai.usage.input_tokens"] == 100
    else:
        assert not log_exporter.get_finished_logs()
    # the agent's prompt preview is written only when content is
    # captured — a streaming call now records a chat span, so it copies the
    # prompt in every content mode and omits it in NONE.
    agent = _find_span(span_exporter, "invoke_agent content_probe")
    assert agent.attributes is not None
    if mode is ContentCaptureMode.NONE:
        assert "gen_ai.input.messages" not in agent.attributes
    else:
        assert json.loads(agent.attributes["gen_ai.input.messages"]) == [
            {"role": "user", "parts": [{"type": "text", "content": "say hello"}]}
        ]


def _tool_call_chunks() -> list[dict[str, Any]]:
    return [
        _chunk(role="assistant", tool_calls=[{
            "index": 0, "id": "call_stream_1", "type": "function",
            "function": {"name": "get_weather", "arguments": ""},
        }]),
        _chunk(tool_calls=[{"index": 0, "function": {"arguments": '{"city": '}}]),
        _chunk(tool_calls=[{"index": 0, "function": {"arguments": '"SF"}'}}]),
        _chunk(finish_reason="tool_calls"),
    ]


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_streamed_tool_calls_link_tool_span_in_every_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    with sdk.agent(name="tool_probe", session_id="conv-stream-tool"):
        list(_create_stream(_Upstream(_frames(_tool_call_chunks())).sync_client()))
        with sdk.tool(name="get_weather"):
            pass

    tool_span = _find_span(span_exporter, "execute_tool get_weather")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_stream_1"
    chat = _find_span(span_exporter, "chat gpt-5.5")
    assert chat.attributes is not None
    assert chat.attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)
    if mode in _EVENT_MODES:
        [choice] = _call_detail(log_exporter, chat)["gen_ai.output.messages"]
        assert choice["finish_reason"] == "tool_call"
        assert choice["parts"] == [{
            "type": "tool_call", "name": "get_weather", "id": "call_stream_1",
            "arguments": {"city": "SF"},
        }]
    else:
        assert not log_exporter.get_finished_logs()


def test_streamed_custom_tool_calls_and_legacy_function_call(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    custom_chunks = [
        _chunk(role="assistant", tool_calls=[{
            "index": 0, "id": "call_custom_stream_1", "type": "custom",
            "custom": {"name": "code_exec", "input": "4"},
        }]),
        _chunk(tool_calls=[{"index": 0, "type": "custom", "custom": {"input": "2"}}]),
        _chunk(finish_reason="tool_calls"),
    ]
    with sdk.agent(name="custom_stream_probe", session_id="conv-custom-stream"):
        list(_create_stream(_Upstream(_frames(custom_chunks)).sync_client()))
        with sdk.tool(name="code_exec"):
            pass

    tool_span = _find_span(span_exporter, "execute_tool code_exec")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_custom_stream_1"

    legacy_chunks = [
        {
            "id": "chatcmpl_fc",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": "gpt-5.5",
            "choices": [{
                "index": 0,
                "finish_reason": None,
                "delta": {
                    "role": "assistant",
                    "function_call": {"name": "get_weather", "arguments": '{"city": '},
                },
            }],
        },
        {
            "id": "chatcmpl_fc",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": "gpt-5.5",
            "choices": [{
                "index": 0,
                "finish_reason": None,
                "delta": {"function_call": {"arguments": '"SF"}'}},
            }],
        },
        _chunk(finish_reason="function_call"),
    ]
    list(_create_stream(_Upstream(_frames(legacy_chunks)).sync_client()))

    custom_span, legacy_span = _chat_spans(span_exporter)
    [custom_choice] = _call_detail(log_exporter, custom_span)["gen_ai.output.messages"]
    assert custom_choice["finish_reason"] == "tool_call"
    assert custom_choice["parts"] == [{
        "type": "tool_call", "name": "code_exec", "id": "call_custom_stream_1", "arguments": "42",
    }]
    [legacy_choice] = _call_detail(log_exporter, legacy_span)["gen_ai.output.messages"]
    assert legacy_choice["finish_reason"] == "tool_call"
    assert legacy_choice["parts"] == [{
        "type": "tool_call", "name": "get_weather", "arguments": {"city": "SF"},
    }]


def test_stream_finished_in_another_scope_records_into_the_creating_scope(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    """A stream can end in a context other than the one that created it — a
    nested agent, another asyncio task, the GC. Its tool-call ids and its
    operation.details record's session must still belong to the agent that
    made the call, never to whichever scope happens to finish it."""
    with sdk.agent(name="agent_a", session_id="sess-a"):
        stream = _create_stream(_Upstream(_frames(_tool_call_chunks())).sync_client())
        with sdk.agent(name="agent_b", session_id="sess-b"):
            for _ in stream:  # exhausted — and finished — inside agent B
                pass
            with sdk.tool(name="get_weather"):
                pass  # B never asked for this tool call
        with sdk.tool(name="get_weather"):
            pass

    tool_spans = _find_spans(span_exporter, "execute_tool get_weather")
    by_session = {
        span.attributes["gen_ai.conversation.id"]: span.attributes.get("gen_ai.tool.call.id")
        for span in tool_spans
        if span.attributes is not None
    }
    assert by_session == {"sess-b": None, "sess-a": "call_stream_1"}
    details = _details(log_exporter)
    assert [d["gen_ai.conversation.id"] for d in details] == ["sess-a"]
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    assert detail["gen_ai.output.messages"][0]["parts"][0]["id"] == "call_stream_1"


def _legacy_function_call_chunk(function_call: dict[str, Any]) -> dict[str, Any]:
    return {
        "id": "chatcmpl_fc",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000,
        "model": "gpt-5.5",
        "choices": [{"index": 0, "finish_reason": None, "delta": {"function_call": function_call}}],
    }


def test_streamed_tool_call_names_and_ids_accumulate_across_fragments(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    """A tool call's ``id`` and ``name`` can arrive split across chunks, like its
    arguments; OpenAI's own stream helper concatenates every string field. Function,
    custom and legacy ``function_call`` names and ids are rebuilt the same way, so
    the tool span links and each call's operation.details record names the whole
    call."""
    function_chunks = [
        _chunk(role="assistant", tool_calls=[{
            "index": 0, "id": "call_", "type": "function",
            "function": {"name": "get_", "arguments": '{"city": '},
        }]),
        _chunk(tool_calls=[{"index": 0, "id": "demo", "function": {"name": "weather", "arguments": '"SF"}'}}]),
        _chunk(finish_reason="tool_calls"),
    ]
    custom_chunks = [
        _chunk(role="assistant", tool_calls=[{
            "index": 0, "id": "call_cus", "type": "custom", "custom": {"name": "code_", "input": "4"},
        }]),
        _chunk(tool_calls=[{"index": 0, "id": "tom", "type": "custom", "custom": {"name": "exec", "input": "2"}}]),
        _chunk(finish_reason="tool_calls"),
    ]
    legacy_chunks = [
        _legacy_function_call_chunk({"name": "look", "arguments": '{"q": '}),
        _legacy_function_call_chunk({"name": "up", "arguments": '"x"}'}),
        _chunk(finish_reason="function_call"),
    ]
    with sdk.agent(name="fragment_probe", session_id="conv-fragments"):
        list(_create_stream(_Upstream(_frames(function_chunks)).sync_client()))
        list(_create_stream(_Upstream(_frames(custom_chunks)).sync_client()))
        list(_create_stream(_Upstream(_frames(legacy_chunks)).sync_client()))
        with sdk.tool(name="get_weather"):
            pass
        with sdk.tool(name="code_exec"):
            pass

    links = {
        span.name: (span.attributes or {}).get("gen_ai.tool.call.id")
        for span in _find_spans(span_exporter, "execute_tool")
    }
    assert links == {"execute_tool get_weather": "call_demo", "execute_tool code_exec": "call_custom"}
    parts = [
        [choice["parts"] for choice in _call_detail(log_exporter, span)["gen_ai.output.messages"]]
        for span in _chat_spans(span_exporter)
    ]
    assert parts == [
        [[{"type": "tool_call", "name": "get_weather", "id": "call_demo", "arguments": {"city": "SF"}}]],
        [[{"type": "tool_call", "name": "code_exec", "id": "call_custom", "arguments": "42"}]],
        [[{"type": "tool_call", "name": "lookup", "arguments": {"q": "x"}}]],
    ]


def test_streamed_tool_call_name_and_id_buffers_are_bounded(sdk: StructSDK) -> None:
    """Fragments accumulate only up to the per-field cap, however many arrive."""
    from struct_sdk._genai_content import _MAX_FIELD_SIZE

    piece = "x" * 100
    chunks = [_chunk(role="assistant", tool_calls=[{
        "index": 0, "id": "call_", "type": "function", "function": {"name": "f", "arguments": ""},
    }])]
    chunks += [_chunk(tool_calls=[{"index": 0, "id": piece, "function": {"name": piece}}]) for _ in range(500)]
    stream = _create_stream(_Upstream(_frames(chunks)).sync_client())
    list(stream)
    call = stream._self_recorder.accumulator.choices[0].tool_calls[0]
    assert (call.call_id.size, call.name.size) == (_MAX_FIELD_SIZE + 1, _MAX_FIELD_SIZE + 1)


_REQUEST_STATE: contextvars.ContextVar[Any] = contextvars.ContextVar("request_state")


class _RequestState:
    """Stands in for a host's request-local object (a user, a DB session)."""


def test_a_finished_stream_does_not_pin_the_request_context(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """The stream records its output in a snapshot of the creating context. Once
    it has, the snapshot is released: a finished stream the caller keeps must not
    keep every request-local ContextVar value alive with it."""
    state = _RequestState()
    token = _REQUEST_STATE.set(state)
    try:
        stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    finally:
        _REQUEST_STATE.reset(token)
    state_ref = weakref.ref(state)
    del state
    list(stream)
    assert len(_chat_spans(span_exporter)) == 1
    gc.collect()
    assert state_ref() is None, "the finished stream still holds the request's context"
    assert isinstance(stream, openai.Stream)


def test_accumulated_content_is_bounded(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """Handler state stays bounded: a long stream's text is buffered only up
    to the per-field truncation cap, never the whole generation."""
    from struct_sdk._genai_content import _MAX_FIELD_SIZE, _TRUNCATION_MARKER

    piece = "x" * 100
    chunks = [_chunk("", role="assistant")] + [_chunk(piece) for _ in range(2_000)]
    chunks.append(_chunk(finish_reason="stop"))
    stream = _create_stream(_Upstream(_frames(chunks)).sync_client())
    for _ in stream:
        pass
    buffered = stream._self_recorder.accumulator.buffered_chars()
    assert buffered == _MAX_FIELD_SIZE + 1, "one character past the cap, never more"

    attrs = _find_span(span_exporter, "chat gpt-5.5").attributes
    assert attrs is not None
    content = json.loads(attrs["gen_ai.output.messages"])[0]["parts"][0]["content"]
    assert content.endswith(_TRUNCATION_MARKER)
    assert len(content) == _MAX_FIELD_SIZE + len(_TRUNCATION_MARKER)


def test_none_mode_buffers_no_text(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """With content capture off nothing textual is buffered, no output part is
    built and nothing is kept on the span for an operation.details record —
    only the structural fields (tool-call ids, finish reasons, usage), which
    still link the tool span."""
    from struct_sdk._operation_details import _CONTENT_ATTR

    sdk = make_sdk(ContentCaptureMode.NONE)
    built: list[Any] = []
    real_part = struct_openai._tool_call_part

    def spy(*args: Any, **kwargs: Any) -> Any:
        built.append(args)
        return real_part(*args, **kwargs)

    monkeypatch.setattr(struct_openai, "_tool_call_part", spy)
    with sdk.agent(name="none_probe"):
        stream = _create_stream(_Upstream(_frames(_chat_chunks() + _tool_call_chunks())).sync_client())
        for _ in stream:
            pass
        with sdk.tool(name="get_weather"):
            pass
    assert stream._self_recorder.accumulator.buffered_chars() == 0
    assert getattr(stream._self_recorder.span, _CONTENT_ATTR, None) is None
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].attributes is not None
    assert not {"gen_ai.input.messages", "gen_ai.output.messages"} & set(spans[0].attributes)
    assert not log_exporter.get_finished_logs()
    assert built == [], "no output parts are built in none mode"
    tool_span = _find_span(span_exporter, "execute_tool get_weather")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_stream_1"


# ---------------------------------------------------------------------------
# Suppression — a framework layer owns the span
# ---------------------------------------------------------------------------


def test_suppressed_stream_is_returned_raw_with_no_span(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    from struct_sdk.core import reset_genai, suppress_genai_token

    pair = suppress_genai_token()
    try:
        stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    finally:
        reset_genai(pair)
    assert type(stream) is openai.Stream, "a suppressed stream is never wrapped"
    assert len(list(stream)) == 5
    assert _chat_spans(span_exporter) == []


# ---------------------------------------------------------------------------
# Helpers — chat.completions.stream() and responses.stream()
# ---------------------------------------------------------------------------


def test_chat_stream_helper_full_consumption(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_chat_chunks())).sync_client()
    with client.chat.completions.stream(
        model="gpt-5.5", messages=_MESSAGES, stream_options={"include_usage": True}
    ) as stream:
        final = stream.get_final_completion()
    assert final.choices[0].message.content == "hello"
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_async_chat_stream_helper_full_consumption(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_chat_chunks())).async_client()
    async with client.chat.completions.stream(
        model="gpt-5.5", messages=_MESSAGES, stream_options={"include_usage": True}
    ) as stream:
        final = await stream.get_final_completion()
    assert final.choices[0].message.content == "hello"
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_stream_span(spans[0], usage=True)
    assert loud_logs() == []


def test_chat_stream_helper_early_exit_ends_span_when_released(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """The helper's close() closes the HTTP response directly, bypassing the
    raw stream. The span then ends when the helper stream is released."""
    client = _Upstream(_frames(_chat_chunks())).sync_client()
    with client.chat.completions.stream(model="gpt-5.5", messages=_MESSAGES) as stream:
        for _ in stream:
            break
    del stream
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def _responses_events(final: dict[str, Any] | None = None) -> list[dict[str, Any]]:
    completed = final or _responses_api_body()
    created = {**completed, "status": "in_progress", "output": [], "usage": None}
    message = completed["output"][0]
    return [
        {"type": "response.created", "sequence_number": 0, "response": created},
        {"type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
         "item": {**message, "status": "in_progress", "content": []}},
        {"type": "response.content_part.added", "sequence_number": 2, "item_id": "msg_1",
         "output_index": 0, "content_index": 0,
         "part": {"type": "output_text", "text": "", "annotations": []}},
        {"type": "response.output_text.delta", "sequence_number": 3, "item_id": "msg_1",
         "output_index": 0, "content_index": 0, "delta": "hi there", "logprobs": []},
        {"type": "response.output_text.done", "sequence_number": 4, "item_id": "msg_1",
         "output_index": 0, "content_index": 0, "text": "hi there", "logprobs": []},
        {"type": "response.output_item.done", "sequence_number": 5, "output_index": 0,
         "item": message},
        {"type": "response.completed", "sequence_number": 6, "response": completed},
    ]


def _assert_responses_stream_span(span: Any) -> None:
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.request.stream"] is True
    assert isinstance(attrs["gen_ai.response.time_to_first_chunk"], float)
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert attrs["gen_ai.response.id"] == "resp_abc123"
    assert attrs["gen_ai.response.finish_reasons"] == ("completed",)
    assert span.status.status_code == StatusCode.OK


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_responses_create_stream_records_completed_response(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    client = _Upstream(_frames(_responses_events(), done=False)).sync_client()
    events = list(client.responses.create(model="gpt-5.5", input="hello", stream=True))
    assert events[-1].type == "response.completed"

    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_responses_stream_span(spans[0])
    attrs = spans[0].attributes
    assert attrs is not None
    assert ("gen_ai.output.messages" in attrs) == (mode in _SPAN_MODES)
    if mode in _EVENT_MODES:
        detail = _call_detail(log_exporter, spans[0])
        assert detail["gen_ai.input.messages"] == [
            {"role": "user", "parts": [{"type": "text", "content": "hello"}]}
        ]
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "hi there"}],
             "finish_reason": "stop"}
        ]
        assert detail["gen_ai.response.id"] == "resp_abc123"
        assert detail["gen_ai.usage.input_tokens"] == 100
    else:
        assert not log_exporter.get_finished_logs()


@pytest.mark.asyncio
async def test_async_responses_create_stream_records_completed_response(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_responses_events(), done=False)).async_client()
    stream = await client.responses.create(model="gpt-5.5", input="hello", stream=True)
    events = [e async for e in stream]
    assert events[-1].type == "response.completed"
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_responses_stream_span(spans[0])
    assert loud_logs() == []


def test_responses_stream_helper_full_consumption(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_responses_events(), done=False)).sync_client()
    with client.responses.stream(model="gpt-5.5", input="hello") as stream:
        final = stream.get_final_response()
    assert final.output_text == "hi there"
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_responses_stream_span(spans[0])
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_async_responses_stream_helper_full_consumption(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_responses_events(), done=False)).async_client()
    async with client.responses.stream(model="gpt-5.5", input="hello") as stream:
        final = await stream.get_final_response()
    assert final.output_text == "hi there"
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    _assert_responses_stream_span(spans[0])
    assert loud_logs() == []


def test_responses_stream_cut_before_completion_reports_error_finish(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _Upstream(_frames(_responses_events(), done=False)).sync_client()
    for event in client.responses.create(model="gpt-5.5", input="hello", stream=True):
        if event.type == "response.output_text.delta":
            break  # releases the stream
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    attrs = spans[0].attributes
    assert attrs is not None
    # id/model come from response.created; the generation never finished.
    assert attrs["gen_ai.response.id"] == "resp_abc123"
    assert attrs["gen_ai.response.model"] == "gpt-5.5"
    assert attrs["gen_ai.response.finish_reasons"] == ("error",)
    assert "gen_ai.usage.input_tokens" not in attrs
    # No output is synthesized from an in-progress response: the record
    # carries what was sent only.
    detail = _call_detail(log_exporter, spans[0])
    assert detail["gen_ai.input.messages"] == [
        {"role": "user", "parts": [{"type": "text", "content": "hello"}]}
    ]
    assert "gen_ai.output.messages" not in detail
    assert "gen_ai.output.messages" not in attrs


def test_responses_stream_failed_event_marks_span_error(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    failed_response = {
        **_responses_api_body(),
        "status": "failed",
        "error": {"code": "server_error", "message": "model overloaded"},
        "output": [],
    }
    events_payload = [
        {
            "type": "response.created",
            "sequence_number": 0,
            "response": {**failed_response, "status": "in_progress", "error": None, "usage": None},
        },
        {"type": "response.failed", "sequence_number": 1, "response": failed_response},
    ]
    client = _Upstream(_frames(events_payload, done=False)).sync_client()
    events = list(client.responses.create(model="gpt-5.5", input="hello", stream=True))
    assert events[-1].type == "response.failed"

    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    span = spans[0]
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == "model overloaded"
    assert span.attributes is not None
    assert span.attributes["error.type"] == "server_error"
    assert span.attributes["gen_ai.response.finish_reasons"] == ("failed",)
    detail = _call_detail(log_exporter, span)
    assert detail["error.type"] == "server_error"
    assert detail["gen_ai.output.messages"][0]["finish_reason"] == "error"


def test_responses_stream_does_not_retain_terminal_response_and_bounds_buffer(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
) -> None:
    import weakref
    from struct_sdk._genai_content import _MAX_FIELD_SIZE, _TRUNCATION_MARKER

    big_text = "x" * (_MAX_FIELD_SIZE + 5_000)
    big_final = _responses_api_body()
    big_final["output"][0]["content"][0]["text"] = big_text

    make_sdk(ContentCaptureMode.NONE)
    none_client = _Upstream(_frames(_responses_events(big_final), done=False)).sync_client()
    none_stream = none_client.responses.create(model="gpt-5.5", input="hello", stream=True)
    for _ in none_stream:
        pass
    assert none_stream._self_recorder.accumulator.buffered_chars() == 0
    assert none_stream._self_recorder.accumulator.choice_parts == []

    span_exporter._spans.clear()
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    content_client = _Upstream(_frames(_responses_events(big_final), done=False)).sync_client()
    content_stream = content_client.responses.create(model="gpt-5.5", input="hello", stream=True)
    terminal_ref: weakref.ReferenceType[Any] | None = None
    for event in content_stream:
        if event.type == "response.completed":
            terminal_ref = weakref.ref(event.response)
    del event
    gc.collect()

    assert terminal_ref is not None
    assert terminal_ref() is None, "finished stream proxy must not pin the terminal Response"
    assert content_stream._self_recorder.accumulator.buffered_chars() == _MAX_FIELD_SIZE + 1
    attrs = _find_span(span_exporter, "chat gpt-5.5").attributes
    assert attrs is not None
    emitted = json.loads(attrs["gen_ai.output.messages"])[0]["parts"][0]["content"]
    assert emitted.endswith(_TRUNCATION_MARKER)
    assert len(emitted) == _MAX_FIELD_SIZE + len(_TRUNCATION_MARKER)


@pytest.mark.asyncio
async def test_stream_close_and_exit_errors_mark_span_error(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def boom_close(self: Any) -> None:
        raise RuntimeError("close boom")

    monkeypatch.setattr(openai.Stream, "close", boom_close)
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    with pytest.raises(RuntimeError, match="close boom"):
        stream.close()
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "RuntimeError"

    span_exporter._spans.clear()
    stream2 = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    with pytest.raises(RuntimeError, match="close boom"):
        with stream2:
            next(stream2)
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "RuntimeError"

    # When the block itself raised, the block's exception wins on the span.
    span_exporter._spans.clear()
    stream3 = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    with pytest.raises(RuntimeError, match="close boom"):
        with stream3:
            raise ValueError("block boom")
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "ValueError"

    async def async_boom_close(self: Any) -> None:
        raise RuntimeError("async close boom")

    monkeypatch.setattr(openai.AsyncStream, "close", async_boom_close)
    span_exporter._spans.clear()
    astream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    with pytest.raises(RuntimeError, match="async close boom"):
        await astream.close()
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "RuntimeError"

    span_exporter._spans.clear()
    astream2 = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    with pytest.raises(RuntimeError, match="async close boom"):
        async with astream2:
            await astream2.__anext__()
    spans = _chat_spans(span_exporter)
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "RuntimeError"


# ---------------------------------------------------------------------------
# Fault isolation — broken telemetry never touches the caller's stream
# ---------------------------------------------------------------------------


def _install_chat_wrapper(sdk: StructSDK, tracer: Any) -> None:
    from openai.resources.chat.completions import Completions

    original = Completions.create.__struct_original__  # type: ignore[attr-defined]
    Completions.create = struct_openai._wrap_create(  # type: ignore[method-assign]
        original, tracer, sdk, sdk.get_logger("struct-sdk-openai"),
        is_async=False, api=struct_openai._CHAT,
    )


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_span_never_breaks_the_stream(
    sdk: StructSDK, loud_logs: Any, method: str
) -> None:
    _install_chat_wrapper(sdk, make_throwing_tracer(
        sdk.get_tracer("struct-sdk-openai"),
        lambda real_span: ThrowingSpan(real_span, method_to_break=method),
    ))
    upstream = _Upstream(_frames(_chat_chunks()))
    chunks = list(_create_stream(upstream.sync_client()))
    assert [c.choices[0].delta.content for c in chunks if c.choices] == ["", "hel", "lo", None]
    assert loud_logs() == []


@pytest.mark.parametrize("hook", ["add", "record"])
def test_broken_accumulator_never_breaks_the_stream(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    loud_logs: Any,
    monkeypatch: pytest.MonkeyPatch,
    hook: str,
) -> None:
    def boom(*args: Any, **kwargs: Any) -> None:
        raise KeyboardInterrupt("telemetry fault")

    monkeypatch.setattr(struct_openai._ChatStreamAccumulator, hook, boom)
    chunks = list(_create_stream(_Upstream(_frames(_chat_chunks())).sync_client()))
    assert len(chunks) == 5
    assert len(_chat_spans(span_exporter)) == 1, "the span still ends exactly once"
    assert loud_logs() == []


def test_wrapping_failure_returns_raw_stream_and_ends_span(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    loud_logs: Any,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def boom(*args: Any, **kwargs: Any) -> None:
        raise RuntimeError("cannot wrap")

    monkeypatch.setattr(struct_openai._TracedStream, "__init__", boom)
    stream = _create_stream(_Upstream(_frames(_chat_chunks())).sync_client())
    assert type(stream) is openai.Stream
    assert len(_chat_spans(span_exporter)) == 1, "an unwrapped stream's span must not leak"
    assert len(list(stream)) == 5
    assert loud_logs() == []


def test_a_raw_response_stream_span_follows_the_stream_parse_returns(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """``with_raw_response.create(stream=True)`` (how LiteLLM calls OpenAI)
    returns the raw response; the span follows the stream its ``parse()``
    returns, so it ends after the last chunk with the final usage."""
    client = _Upstream(_frames(_chat_chunks())).sync_client()
    raw = client.chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    )
    assert not isinstance(raw, openai.Stream)
    assert raw.headers["content-type"] == "text/event-stream"
    assert _chat_spans(span_exporter) == [], "span must stay open until the parsed stream ends"
    stream = raw.parse()
    assert isinstance(stream, openai.Stream)
    assert raw.parse() is stream
    assert len(list(stream)) == 5
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    del raw, stream
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_an_async_raw_response_stream_span_follows_the_stream_parse_returns(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    client = _Upstream(_frames(_chat_chunks())).async_client()
    raw = await client.chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    )
    assert _chat_spans(span_exporter) == []
    stream = raw.parse()
    assert isinstance(stream, openai.AsyncStream)
    del raw
    gc.collect()
    assert _chat_spans(span_exporter) == [], "dropping the raw response must not end a parsed stream's span"
    assert len([chunk async for chunk in stream]) == 5
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    assert loud_logs() == []


def test_each_stream_a_raw_response_parses_to_shares_the_span(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    loud_logs: Any,
) -> None:
    """``parse(to=Stream[...])`` and ``parse()`` build two streams over the same
    response. Each is traced and a repeated parse returns the same one; the
    alternative the caller never reads ending in the GC leaves the span open
    for the one it does read, whose answer the call's one record carries."""
    from openai.types.chat import ChatCompletionChunk

    client = _Upstream(_frames(_chat_chunks())).sync_client()
    raw = client.chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    )
    first = raw.parse(to=openai.Stream[ChatCompletionChunk])
    second = raw.parse()
    assert first is not second and isinstance(second, openai.Stream)
    assert raw.parse(to=openai.Stream[ChatCompletionChunk]) is first
    assert raw.parse() is second
    with pytest.raises(TypeError):
        raw.parse(to=httpx.Response)  # a failed alternative parse leaves the span alone
    del raw, first
    gc.collect()
    assert _chat_spans(span_exporter) == [], "the unused alternative must not end the span"
    assert len(list(second)) == 5
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    _assert_stream_record(log_exporter, span, "hello")
    del second
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def _shout(chunk: Any) -> Any:
    for choice in chunk.choices:
        if choice.delta.content:
            choice.delta.content = choice.delta.content.upper()
    return chunk


def test_a_stream_subclass_keeps_its_own_iteration(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    loud_logs: Any,
) -> None:
    """``parse(to=...)`` accepts a ``Stream`` subclass. The proxy reads the
    subclass's own ``__iter__``, once, so its chunks reach the caller (and the
    call's record) and a later loop still reads on where an earlier one
    stopped."""
    from openai.types.chat import ChatCompletionChunk

    class Shouting(openai.Stream[ChatCompletionChunk]):
        def __iter__(self) -> Iterator[ChatCompletionChunk]:
            for chunk in self._iterator:
                yield _shout(chunk)

    client = _Upstream(_frames(_chat_chunks())).sync_client()
    raw = client.chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    )
    stream = raw.parse(to=Shouting)
    assert isinstance(stream, Shouting)
    chunks = []
    for chunk in stream:
        chunks.append(chunk)
        break
    assert _chat_spans(span_exporter) == []
    chunks += list(stream)
    assert "".join(c.choices[0].delta.content or "" for c in chunks if c.choices) == "HELLO"
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    _assert_stream_record(log_exporter, span, "HELLO")
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_an_async_stream_subclass_keeps_its_own_iteration(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    from openai.types.chat import ChatCompletionChunk

    class Shouting(openai.AsyncStream[ChatCompletionChunk]):
        async def __aiter__(self) -> AsyncIterator[ChatCompletionChunk]:
            async for chunk in self._iterator:
                yield _shout(chunk)

    client = _Upstream(_frames(_chat_chunks())).async_client()
    raw = await client.chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    )
    stream = raw.parse(to=Shouting)
    assert isinstance(stream, Shouting)
    chunks = []
    async for chunk in stream:
        chunks.append(chunk)
        break
    await _settle()
    assert _chat_spans(span_exporter) == []
    chunks += [chunk async for chunk in stream]
    assert "".join(c.choices[0].delta.content or "" for c in chunks if c.choices) == "HELLO"
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_aclosing_an_async_stream_ends_its_span(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    """``AsyncStream.aclose()`` is an alias for ``close()`` bound to the
    stream itself; through the proxy it must end the span too."""
    stream = await _create_stream(_Upstream(_frames(_chat_chunks())).async_client())
    async with contextlib.aclosing(aiter(stream)) as chunks:
        async for _ in chunks:
            break
    [span] = _chat_spans(span_exporter)
    assert span.attributes is not None
    assert span.attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert span.status.status_code == StatusCode.OK
    del stream, chunks
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_a_new_close_argument_reaches_openai_and_every_span_ends(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A release whose ``close`` takes an argument Struct has never seen."""
    reasons: list[Any] = []

    def newer(close: Any) -> Any:
        def with_a_reason(self: Any, reason: Any = None) -> Any:
            reasons.append(reason)
            return close(self)

        return with_a_reason

    for owner in (openai.Stream, openai.AsyncStream, openai.APIResponse, openai.AsyncAPIResponse):
        monkeypatch.setattr(owner, "close", newer(owner.close))
    client = _Upstream(_frames(_chat_chunks())).sync_client()
    async_client = _Upstream(_frames(_chat_chunks())).async_client()
    request: dict[str, Any] = {"model": "gpt-5.5", "messages": _MESSAGES, "stream": True}

    _create_stream(client).close("stream")
    await (await _create_stream(async_client)).close(reason="async stream")
    await (await _create_stream(async_client)).aclose(reason="async stream, aclose")
    with client.chat.completions.with_streaming_response.create(**request) as response:
        response.close("response")
    async with async_client.chat.completions.with_streaming_response.create(**request) as response:
        await response.close(reason="async response")

    assert [reason for reason in reasons if reason] == [
        "stream", "async stream", "async stream, aclose", "response", "async response",
    ]
    assert [span.status.status_code for span in _chat_spans(span_exporter)] == [StatusCode.OK] * 5


def test_a_streaming_response_stream_span_follows_the_stream_parse_returns(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    loud_logs: Any,
) -> None:
    """``with_streaming_response.create(stream=True)`` returns a modern
    ``APIResponse`` inside a context manager. The span stays open past the
    manager's entry, follows the stream ``parse()`` returns, and ends at the
    manager's exit when nothing parsed it, since that exit closes HTTP directly.
    Either way the call's one record is written then: with the answer read, or
    with only what was sent."""
    client = _Upstream(_frames(_chat_chunks())).sync_client()
    create = client.chat.completions.with_streaming_response.create
    with create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    ) as response:
        assert _chat_spans(span_exporter) == [], "span must stay open past the manager's entry"
        stream = response.parse()
        assert isinstance(stream, openai.Stream)
        assert response.parse() is stream
        assert len(list(stream)) == 5
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    _assert_stream_record(log_exporter, span, "hello")

    span_exporter._spans.clear()
    with create(model="gpt-5.5", messages=_MESSAGES, stream=True):
        assert _chat_spans(span_exporter) == []
    [span] = _chat_spans(span_exporter)
    assert span.attributes is not None
    assert span.attributes["gen_ai.response.finish_reasons"] == ("error",)
    assert span.status.status_code == StatusCode.OK
    _assert_stream_record(log_exporter, span, None)
    assert loud_logs() == []


@pytest.mark.asyncio
async def test_an_async_streaming_response_stream_span_follows_the_stream_parse_returns(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    loud_logs: Any,
) -> None:
    client = _Upstream(_frames(_chat_chunks())).async_client()
    create = client.chat.completions.with_streaming_response.create
    async with create(
        model="gpt-5.5", messages=_MESSAGES, stream=True, stream_options={"include_usage": True}
    ) as response:
        assert _chat_spans(span_exporter) == []
        stream = await response.parse()
        assert isinstance(stream, openai.AsyncStream)
        assert await response.parse() is stream
        assert len([chunk async for chunk in stream]) == 5
    [span] = _chat_spans(span_exporter)
    _assert_stream_span(span, usage=True)
    _assert_stream_record(log_exporter, span, "hello")

    span_exporter._spans.clear()
    async with create(model="gpt-5.5", messages=_MESSAGES, stream=True):
        assert _chat_spans(span_exporter) == []
    [span] = _chat_spans(span_exporter)
    _assert_stream_record(log_exporter, span, None)
    assert loud_logs() == []


def test_an_unparsed_raw_response_stream_ends_its_span_on_garbage_collection(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, loud_logs: Any
) -> None:
    raw = _Upstream(_frames(_chat_chunks())).sync_client().chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True
    )
    assert _chat_spans(span_exporter) == []
    del raw
    gc.collect()
    assert len(_chat_spans(span_exporter)) == 1
    assert loud_logs() == []


def test_a_raw_response_parse_failure_ends_its_span_with_the_error(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    raw = _Upstream(_frames(_chat_chunks())).sync_client().chat.completions.with_raw_response.create(
        model="gpt-5.5", messages=_MESSAGES, stream=True
    )
    with pytest.raises(TypeError) as caught:
        raw.parse(to=httpx.Response)  # a streamed response parses only to a stream type
    [span] = _chat_spans(span_exporter)
    assert span.attributes is not None
    assert span.attributes["error.type"] == "TypeError"
    assert span.status.status_code == StatusCode.ERROR
    assert "subclass" in str(caught.value)
