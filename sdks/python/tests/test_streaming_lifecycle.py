"""Streaming span-lifecycle contract (Workstream B).

``messages.stream(...)`` returns a context manager; the SDK must end its
``chat`` span EXACTLY ONCE on every completion path — normal exhaustion, early
break, exception inside the ``with`` block, and async variants — populating
response attributes from the accumulated final message. The pre-fix wrapper
stashed the span but never ended it, so the entire streaming chat was dropped
from telemetry (and leaked).

No network: a self-contained fake stream manager mirrors the Anthropic SDK's
``MessageStreamManager`` / ``AsyncMessageStreamManager`` interface.
"""

from __future__ import annotations

import threading
from typing import Any, Sequence

import pytest
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.anthropic import _wrap_stream
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations


class _InMemorySpanExporter(SpanExporter):
    def __init__(self) -> None:
        self._spans: list[ReadableSpan] = []
        self._lock = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self._spans.extend(spans)
        return SpanExportResult.SUCCESS

    def get_finished_spans(self) -> list[ReadableSpan]:
        with self._lock:
            return list(self._spans)

    def shutdown(self) -> None:
        pass


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture()
def sdk(span_exporter: _InMemorySpanExporter) -> StructSDK:
    _patched_integrations.clear()
    s = StructSDK()
    s.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318",
           content_capture=ContentCaptureMode.EVENT_ONLY)
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    return s


# --- fakes mirroring the Anthropic streaming interface ---------------------

class _Usage:
    input_tokens = 7
    output_tokens = 4
    cache_read_input_tokens = 0
    cache_creation_input_tokens = 0


class _FinalMessage:
    usage = _Usage()
    model = "claude-test"
    stop_reason = "end_turn"
    id = "msg_test"
    content: list[Any] = []


class _FakeStream:
    """The iterator yielded by __enter__ (like Anthropic's MessageStream)."""

    def __init__(self, events: list[str]) -> None:
        self._events = iter(events)

    def __iter__(self) -> "_FakeStream":
        return self

    def __next__(self) -> str:
        return next(self._events)

    def get_final_message(self) -> _FinalMessage:
        return _FinalMessage()


class _FakeStreamManager:
    def __init__(self, events: list[str]) -> None:
        self._stream = _FakeStream(events)

    def __enter__(self) -> _FakeStream:
        return self._stream

    def __exit__(self, *exc: Any) -> bool:
        return False


class _FakeAsyncStream:
    def __init__(self, events: list[str]) -> None:
        self._events = iter(events)

    def __aiter__(self) -> "_FakeAsyncStream":
        return self

    async def __anext__(self) -> str:
        try:
            return next(self._events)
        except StopIteration:
            raise StopAsyncIteration

    async def get_final_message(self) -> _FinalMessage:
        # Faithful to the real SDK: AsyncMessageStream.get_final_message() is
        # a COROUTINE. A sync fake here masked the bug where the finish path
        # called it without awaiting and dropped every response attribute.
        return _FinalMessage()


class _FakeAsyncStreamManager:
    def __init__(self, events: list[str]) -> None:
        self._stream = _FakeAsyncStream(events)

    async def __aenter__(self) -> _FakeAsyncStream:
        return self._stream

    async def __aexit__(self, *exc: Any) -> bool:
        return False


def _chat_spans(exp: _InMemorySpanExporter) -> list[ReadableSpan]:
    return [s for s in exp.get_finished_spans() if s.name.startswith("chat ")]


def _wrap_sync(sdk: StructSDK, events: list[str]) -> Any:
    def fake_stream(*args: Any, **kwargs: Any) -> _FakeStreamManager:
        return _FakeStreamManager(events)
    return _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=False)


KW = {"model": "claude-test", "messages": [{"role": "user", "content": "hi"}]}


def test_stream_span_ends_once_on_normal_completion(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    wrapped = _wrap_sync(sdk, ["a", "b", "c"])
    with wrapped(**KW) as stream:
        assert list(stream) == ["a", "b", "c"]
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1, f"expected exactly one ended chat span, got {len(chats)}"
    # Response attrs were populated from the accumulated final message.
    assert chats[0].attributes.get("gen_ai.usage.output_tokens") == 4


def test_stream_span_ends_once_on_early_break(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    wrapped = _wrap_sync(sdk, ["a", "b", "c"])
    with wrapped(**KW) as stream:
        for _ in stream:
            break  # consume only the first event, then leave the block
    assert len(_chat_spans(span_exporter)) == 1


def test_stream_span_ends_once_on_exception(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    wrapped = _wrap_sync(sdk, ["a", "b", "c"])
    with pytest.raises(RuntimeError):
        with wrapped(**KW) as stream:
            next(iter(stream))
            raise RuntimeError("boom")
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1
    assert chats[0].status.status_code.name == "ERROR"


@pytest.mark.asyncio
async def test_async_stream_span_ends_once(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    # Anthropic's async messages.stream() is a SYNC method returning an
    # AsyncMessageStreamManager: customers write `async with client.messages
    # .stream(...) as s:` WITHOUT awaiting the call. Mirror that exactly — a sync
    # factory and `async with wrapped(**KW)` (no `await wrapped(...)`).
    def fake_stream(*args: Any, **kwargs: Any) -> _FakeAsyncStreamManager:
        return _FakeAsyncStreamManager(["a", "b"])
    wrapped = _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=True)
    async with wrapped(**KW) as stream:
        out = [x async for x in stream]
    assert out == ["a", "b"]
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1
    # Response attrs came from AWAITING the async get_final_message() — before
    # the async finish path existed these were silently absent.
    assert chats[0].attributes is not None
    assert chats[0].attributes.get("gen_ai.usage.output_tokens") == 4


@pytest.mark.asyncio
async def test_async_stream_cancellation_during_finish_still_ends_span(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter,
) -> None:
    """Cancellation hitting the awaited ``get_final_message()`` is a
    ``BaseException`` — it must keep propagating (asyncio requires it), but the
    chat span must STILL end exactly once instead of leaking unexported."""
    import asyncio

    class _CancelledStream:
        async def get_final_message(self) -> None:
            raise asyncio.CancelledError()

    class _Mgr:
        async def __aenter__(self) -> "_CancelledStream":
            return _CancelledStream()

        async def __aexit__(self, *exc: Any) -> bool:
            return False

    def fake_stream(*args: Any, **kwargs: Any) -> _Mgr:
        return _Mgr()

    wrapped = _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=True)
    with pytest.raises(asyncio.CancelledError):
        async with wrapped(**KW):
            pass
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1, "span must end exactly once even when finish is cancelled"


@pytest.mark.parametrize("is_async", [False, True], ids=["sync", "async"])
def test_stream_span_ends_when_original_call_raises_synchronously(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, is_async: bool,
) -> None:
    """``messages.stream()`` can raise SYNCHRONOUSLY (constructor/setup
    failure) before any manager exists — lifecycle ownership never reaches
    the traced manager, so the already-started chat span leaked. The wrapper
    must end the span (error recorded) and re-raise the identical
    exception; no final message is resolved (the stream was never entered)."""
    expected = RuntimeError("sync setup boom")

    def fake_stream(*args: Any, **kwargs: Any) -> Any:
        raise expected

    wrapped = _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=is_async)
    with pytest.raises(RuntimeError) as exc_info:
        wrapped(**KW)
    assert exc_info.value is expected
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1, "span must be ended, not leaked, on sync setup failure"
    assert chats[0].status.status_code.name == "ERROR"


def test_stream_span_ends_on_enter_failure(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    # If __enter__ raises (Anthropic does request/auth setup on enter), __exit__
    # never runs — the span must still be ended+exported, not leaked. The error
    # must propagate to the caller.
    class _BoomManager:
        def __enter__(self) -> Any:
            raise RuntimeError("enter boom")

        def __exit__(self, *exc: Any) -> bool:
            return False

    def fake_stream(*args: Any, **kwargs: Any) -> _BoomManager:
        return _BoomManager()

    wrapped = _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=False)
    with pytest.raises(RuntimeError):
        with wrapped(**KW):
            pass
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1, "span must be ended/exported even when __enter__ fails"
    assert chats[0].status.status_code.name == "ERROR"


@pytest.mark.asyncio
async def test_async_stream_span_ends_on_enter_failure(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    class _BoomAsyncManager:
        async def __aenter__(self) -> Any:
            raise RuntimeError("aenter boom")

        async def __aexit__(self, *exc: Any) -> bool:
            return False

    def fake_stream(*args: Any, **kwargs: Any) -> _BoomAsyncManager:
        return _BoomAsyncManager()

    wrapped = _wrap_stream(fake_stream, sdk.get_tracer("struct-sdk"), sdk, None, is_async=True)
    with pytest.raises(RuntimeError):
        async with wrapped(**KW):
            pass
    chats = _chat_spans(span_exporter)
    assert len(chats) == 1, "async span must be ended/exported even when __aenter__ fails"
    assert chats[0].status.status_code.name == "ERROR"
