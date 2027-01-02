"""``messages.create(stream=True)`` — the raw event stream.

The ``chat`` span must cover the whole generation and end EXACTLY ONCE on every
path a consumer can take — exhaustion, ``close()``, ``with`` exit, early break,
an error mid-stream, cancellation on another asyncio task, garbage collection of
an abandoned stream — carrying the same response attributes as the
non-streaming path (usage incl. cache tokens, response id/model, finish
reasons, output content, pending tool-call ids). The stream object the host
gets back is the provider's own, and its events are unchanged.

Drives the REAL anthropic client with HTTP mocked at the httpx transport.
"""

from __future__ import annotations

import asyncio
import gc
import json
import logging
import sys
import time
from types import SimpleNamespace
from typing import Any

import anthropic
import pytest
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import SpanKind, StatusCode

from struct_sdk import anthropic as struct_anthropic
from struct_sdk import core as struct_core
from struct_sdk.core import ContentCaptureMode, StructSDK, _PendingToolCallQueue, _patched_integrations, _pending_tool_calls

# anthropic builds its clients on httpx, and newer releases on httpx2.
httpx: Any = getattr(anthropic._base_client, "httpx2", None) or anthropic._base_client.httpx


def _dropped(error: type[Exception]) -> type[Exception]:
    """What an app gets when ``error`` breaks a response's body: newer releases raise their own error."""
    return anthropic.APIConnectionError if hasattr(anthropic._streaming, "BaseResponseBody") else error


class _Exporter(InMemorySpanExporter):
    def chat(self) -> list[ReadableSpan]:
        return [s for s in self.get_finished_spans() if s.name.startswith("chat ")]


@pytest.fixture()
def exporter() -> _Exporter:
    return _Exporter()


def _sdk(exporter: _Exporter, mode: ContentCaptureMode) -> StructSDK:
    # Patch fresh for this SDK: patch() is idempotent per process, so a stale
    # patch would keep an earlier test's tracer.
    struct_anthropic.unpatch()
    _patched_integrations.clear()
    s = StructSDK()
    s.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318",
           content_capture=mode)
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return s


@pytest.fixture(autouse=True)
def _unpatch_after() -> Any:
    yield
    struct_anthropic.unpatch()


@pytest.fixture()
def sdk(exporter: _Exporter) -> StructSDK:
    return _sdk(exporter, ContentCaptureMode.SPAN_AND_EVENT)


# --- wire fixtures -----------------------------------------------------------

def _event(name: str, data: dict[str, Any]) -> bytes:
    return f"event: {name}\ndata: {json.dumps({'type': name, **data})}\n\n".encode()


def _text_events() -> list[bytes]:
    return [
        _event("message_start", {"message": {
            "id": "msg_stream_1", "type": "message", "role": "assistant",
            "model": "claude-opus-5-5", "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 20, "output_tokens": 1,
                      "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40},
        }}),
        _event("content_block_start", {"index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        _event("content_block_delta", {"index": 0, "delta": {"type": "thinking_delta", "thinking": "Let me "}}),
        _event("content_block_delta", {"index": 0, "delta": {"type": "thinking_delta", "thinking": "think."}}),
        _event("content_block_stop", {"index": 0}),
        _event("content_block_start", {"index": 1, "content_block": {"type": "text", "text": ""}}),
        _event("content_block_delta", {"index": 1, "delta": {"type": "text_delta", "text": "Hello "}}),
        _event("content_block_delta", {"index": 1, "delta": {"type": "text_delta", "text": "world"}}),
        _event("content_block_stop", {"index": 1}),
        _event("message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None},
                                 "usage": {"output_tokens": 57}}),
        _event("message_stop", {}),
    ]


def _tool_events() -> list[bytes]:
    return [
        _event("message_start", {"message": {
            "id": "msg_stream_tool", "type": "message", "role": "assistant",
            "model": "claude-opus-5-5", "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 12, "output_tokens": 1},
        }}),
        _event("content_block_start", {"index": 0, "content_block": {
            "type": "tool_use", "id": "toolu_42", "name": "lookup", "input": {}}}),
        _event("content_block_delta", {"index": 0, "delta": {"type": "input_json_delta", "partial_json": '{"q": '}}),
        _event("content_block_delta", {"index": 0, "delta": {"type": "input_json_delta", "partial_json": '"cpu"}'}}),
        _event("content_block_stop", {"index": 0}),
        _event("message_delta", {"delta": {"stop_reason": "tool_use", "stop_sequence": None},
                                 "usage": {"output_tokens": 9}}),
        _event("message_stop", {}),
    ]


_KWARGS: dict[str, Any] = {
    "model": "claude-opus-5-5", "max_tokens": 32000, "stream": True,
    "messages": [{"role": "user", "content": "hi"}],
}


class _HostileReadError(httpx.ReadError):
    """A host error whose traceback getter raises."""

    @property  # type: ignore[override]
    def __traceback__(self) -> Any:
        raise RuntimeError("traceback getter")

    @__traceback__.setter
    def __traceback__(self, value: Any) -> None:  # contextlib re-sets it on the way out
        pass


class _SyncBody(httpx.SyncByteStream):
    def __init__(self, chunks: list[bytes], fail_after: int | None = None,
                 error: type[Exception] = httpx.ReadError, close_error: type[Exception] | None = None) -> None:
        self._chunks, self._fail_after, self._error = chunks, fail_after, error
        self._close_error, self.closes = close_error, 0

    def __iter__(self) -> Any:
        for i, chunk in enumerate(self._chunks):
            if self._fail_after is not None and i == self._fail_after:
                raise self._error("stream dropped")
            yield chunk

    def close(self) -> None:
        self.closes += 1
        if self._close_error is not None:
            raise self._close_error("close failed")


class _AsyncBody(httpx.AsyncByteStream):
    def __init__(self, chunks: list[bytes], fail_after: int | None = None,
                 error: type[Exception] = httpx.ReadError, close_error: type[Exception] | None = None) -> None:
        self._chunks, self._fail_after, self._error = chunks, fail_after, error
        self._close_error, self.closes = close_error, 0

    async def __aiter__(self) -> Any:
        for i, chunk in enumerate(self._chunks):
            if self._fail_after is not None and i == self._fail_after:
                raise self._error("stream dropped")
            await asyncio.sleep(0)
            yield chunk

    async def aclose(self) -> None:
        self.closes += 1
        if self._close_error is not None:
            raise self._close_error("close failed")


_SSE = {"content-type": "text/event-stream"}


def _sync_create(sdk: StructSDK, chunks: list[bytes], fail_after: int | None = None,
                 error: type[Exception] = httpx.ReadError) -> Any:
    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(
        transport=httpx.MockTransport(
            lambda r: httpx.Response(200, headers=_SSE, stream=_SyncBody(chunks, fail_after, error)))))
    return client.messages.create


def _async_create(sdk: StructSDK, chunks: list[bytes], fail_after: int | None = None,
                  error: type[Exception] = httpx.ReadError) -> Any:
    client = anthropic.AsyncAnthropic(api_key="test", max_retries=0, http_client=httpx.AsyncClient(
        transport=httpx.MockTransport(
            lambda r: httpx.Response(200, headers=_SSE, stream=_AsyncBody(chunks, fail_after, error)))))
    return client.messages.create


def _create_over(sdk: StructSDK, body: httpx.SyncByteStream | httpx.AsyncByteStream) -> Any:
    """``messages.create`` over one prepared response body (so a test can watch it)."""
    if isinstance(body, httpx.AsyncByteStream):
        return anthropic.AsyncAnthropic(api_key="test", max_retries=0, http_client=httpx.AsyncClient(
            transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=body)))).messages.create
    return anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=body)))).messages.create


def _only(exporter: _Exporter) -> ReadableSpan:
    spans = exporter.chat()
    assert len(spans) == 1, [s.name for s in spans]
    return spans[0]


@pytest.mark.parametrize("how", ["ordinary", "streamed", "stream helper"])
def test_a_declined_attempt_counts_under_the_model_that_answered(exporter: _Exporter, how: str) -> None:
    """Anthropic's own totals leave out an attempt that a first model declined partway."""
    attempt = {"cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
    usage = {
        "input_tokens": 11, "output_tokens": 7, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 0,
        "output_tokens_details": {"thinking_tokens": 3},
        "iterations": [
            {**attempt, "type": "message", "model": "claude-first", "input_tokens": 5, "output_tokens": 2},
            {**attempt, "type": "fallback_message", "model": "claude-second", "input_tokens": 11, "output_tokens": 7,
             "cache_read_input_tokens": 300},
            {**attempt, "type": "compaction", "input_tokens": 900, "output_tokens": 90},
        ],
    }
    fallback = {"type": "fallback", "from": {"model": "claude-first"}, "to": {"model": "claude-second"}}
    message = {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-second", "content": [fallback],
               "stop_reason": "end_turn", "stop_sequence": None, "usage": usage}
    if how == "ordinary":
        answer = httpx.Response(200, json=message)
    else:
        start = {**message, "model": "claude-first", "content": [], "stop_reason": None,
                 "usage": {"input_tokens": 5, "output_tokens": 1}}
        body = b"".join((
            _event("message_start", {"message": start}),
            _event("content_block_start", {"index": 0, "content_block": fallback}),
            _event("content_block_stop", {"index": 0}),
            _event("message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": usage}),
            _event("message_stop", {}),
        ))
        answer = httpx.Response(200, headers=_SSE, content=body)
    _sdk(exporter, ContentCaptureMode.NONE)
    http = httpx.Client(transport=httpx.MockTransport(lambda request: answer))
    # Fallback models need the beta API.
    messages = anthropic.Anthropic(api_key="test-not-real", http_client=http).beta.messages
    ask: dict[str, Any] = {"model": "claude-first", "messages": _KWARGS["messages"], "max_tokens": 64}
    counts = {"input_tokens": 5 + 11 + 300, "output_tokens": 2 + 7, "cache_read.input_tokens": 300,
              "reasoning.output_tokens": 3}
    if how == "stream helper":
        with messages.stream(**ask) as events:
            events.until_done()
        # The helper keeps the thinking count from anthropic 0.122.0 on.
        if getattr(events.get_final_message().usage, "output_tokens_details", None) is None:
            del counts["reasoning.output_tokens"]
    else:
        result = messages.create(**ask, stream=how == "streamed")
        if how == "streamed":
            list(result)
    attributes = _only(exporter).attributes or {}
    assert attributes["gen_ai.response.model"] == "claude-second"
    assert {key.removeprefix("gen_ai.usage."): value for key, value in attributes.items() if "usage" in key} == counts


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("is_async", "ending"),
    [(False, "closed"), (False, "failed"), (True, "closed"), (True, "failed"), (True, "cancelled")],
)
async def test_a_stream_cut_off_after_a_fallback_keeps_what_arrived(
    sdk: StructSDK, exporter: _Exporter, is_async: bool, ending: str
) -> None:
    class Cancelled(_AsyncBody):
        async def __aiter__(self) -> Any:
            async for chunk in super().__aiter__():
                yield chunk
            asyncio.current_task().cancel()  # type: ignore[union-attr]
            await asyncio.sleep(0)

    fallback = {"type": "fallback", "from": {"model": "claude-first"}, "to": {"model": "claude-second"}}
    events = [
        _event("message_start", {"message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-first", "content": [],
            "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 5, "output_tokens": 2, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 4},
        }}),
        _event("content_block_start", {"index": 0, "content_block": fallback}),
        _event("content_block_stop", {"index": 0}),
    ]
    if ending == "cancelled":
        body: Any = Cancelled(events)
    else:
        body = (_AsyncBody if is_async else _SyncBody)([*events, b""], fail_after=3 if ending == "failed" else None)
    stream = _create_over(sdk, body)(**_KWARGS)
    received = []
    try:
        if is_async:
            stream = await stream
            async for event in stream:
                received.append(event.type)
                if ending == "closed" and len(received) == 3:
                    await stream.close()
        else:
            for event in stream:
                received.append(event.type)
                if ending == "closed" and len(received) == 3:
                    stream.close()
    except (httpx.ReadError, asyncio.CancelledError) as error:
        failure = type(error).__name__
    else:
        failure = None

    assert received == ["message_start", "content_block_start", "content_block_stop"]
    assert failure == {"closed": None, "failed": "ReadError", "cancelled": "CancelledError"}[ending]
    assert body.closes == 1
    attributes = _only(exporter).attributes or {}
    assert attributes.get("error.type") == failure
    assert attributes["gen_ai.response.model"] == "claude-second"
    assert {key.removeprefix("gen_ai.usage."): value for key, value in attributes.items() if "usage" in key} == {
        "input_tokens": 5 + 20 + 4, "output_tokens": 2, "cache_read.input_tokens": 20, "cache_creation.input_tokens": 4,
    }


def _assert_full_response(span: ReadableSpan) -> None:
    a = span.attributes or {}
    assert span.kind == SpanKind.CLIENT
    assert span.name == "chat claude-opus-5-5"
    assert a["gen_ai.operation.name"] == "chat"
    assert a["gen_ai.provider.name"] == "anthropic"
    # Inclusive total: 20 uncached + 300 cache read + 40 cache write.
    assert a["gen_ai.usage.input_tokens"] == 360
    assert a["gen_ai.usage.cache_read.input_tokens"] == 300
    assert a["gen_ai.usage.cache_creation.input_tokens"] == 40
    assert a["gen_ai.usage.output_tokens"] == 57
    assert a["gen_ai.response.id"] == "msg_stream_1"
    assert a["gen_ai.response.model"] == "claude-opus-5-5"
    assert tuple(a["gen_ai.response.finish_reasons"]) == ("end_turn",)
    assert span.status.status_code == StatusCode.OK


# --- span lifecycle + semconv ------------------------------------------------

def test_sync_span_stays_open_until_the_stream_is_exhausted(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    assert isinstance(stream, anthropic.Stream)  # the provider's own object
    assert exporter.chat() == []  # still open: no usage has arrived yet
    events = list(stream)
    assert [e.type for e in events][0] == "message_start" and len(events) == 11
    _assert_full_response(_only(exporter))
    output = json.loads((_only(exporter).attributes or {})["gen_ai.output.messages"])
    assert output == [{"role": "assistant", "finish_reason": "stop", "parts": [
        {"type": "reasoning", "content": "Let me think."}, {"type": "text", "content": "Hello world"}]}]


@pytest.mark.asyncio
async def test_async_span_stays_open_until_the_stream_is_exhausted(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = await _async_create(sdk, _text_events())(**_KWARGS)
    assert isinstance(stream, anthropic.AsyncStream)
    assert exporter.chat() == []
    events = [e async for e in stream]
    assert len(events) == 11
    _assert_full_response(_only(exporter))


def test_early_break_then_close_ends_once_with_what_arrived(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    for event in stream:
        if event.type == "content_block_start":
            break
    assert exporter.chat() == []
    stream.close()
    stream.close()  # idempotent
    span = _only(exporter)
    assert (span.attributes or {})["gen_ai.usage.input_tokens"] == 360
    assert (span.attributes or {})["gen_ai.response.id"] == "msg_stream_1"
    assert span.status.status_code == StatusCode.OK


def test_with_block_exit_without_iterating_ends_once(sdk: StructSDK, exporter: _Exporter) -> None:
    with _sync_create(sdk, _text_events())(**_KWARGS):
        pass
    assert _only(exporter).status.status_code == StatusCode.OK


@pytest.mark.asyncio
async def test_async_with_block_exit_ends_once(sdk: StructSDK, exporter: _Exporter) -> None:
    async with await _async_create(sdk, _text_events())(**_KWARGS) as stream:
        async for event in stream:
            if event.type == "message_delta":
                break
    span = _only(exporter)
    assert (span.attributes or {})["gen_ai.usage.output_tokens"] == 57


def test_error_mid_stream_is_recorded_and_reraised_unchanged(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = _sync_create(sdk, _text_events(), fail_after=3)(**_KWARGS)
    with pytest.raises(_dropped(httpx.ReadError), match="stream dropped"):
        list(stream)
    span = _only(exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert (span.attributes or {})["error.type"] == _dropped(httpx.ReadError).__name__
    # What arrived before the drop is still recorded.
    assert (span.attributes or {})["gen_ai.response.id"] == "msg_stream_1"


@pytest.mark.asyncio
async def test_async_error_mid_stream_is_recorded_and_reraised(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = await _async_create(sdk, _text_events(), fail_after=3)(**_KWARGS)
    with pytest.raises(_dropped(httpx.ReadError)):
        async for _ in stream:
            pass
    assert _only(exporter).status.status_code == StatusCode.ERROR


@pytest.mark.asyncio
async def test_stream_opened_on_one_task_consumed_and_closed_on_another(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG)
    stream = await asyncio.create_task(_async_create(sdk, _text_events())(**_KWARGS))

    async def consume() -> None:
        async for event in stream:
            if event.type == "content_block_delta":
                break
        await stream.close()

    await asyncio.create_task(consume())
    assert _only(exporter).status.status_code == StatusCode.OK
    assert "Failed to detach context" not in caplog.text


@pytest.mark.asyncio
async def test_cancellation_mid_stream_ends_the_span(sdk: StructSDK, exporter: _Exporter) -> None:
    gate = asyncio.Event()

    class _Stalled(httpx.AsyncByteStream):
        async def __aiter__(self) -> Any:
            yield _text_events()[0]
            gate.set()
            await asyncio.sleep(3600)
            yield b""

    client = anthropic.AsyncAnthropic(api_key="test", max_retries=0, http_client=httpx.AsyncClient(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=_Stalled()))))
    stream = await client.messages.create(**_KWARGS)

    async def consume() -> None:
        async for _ in stream:
            pass

    task = asyncio.create_task(consume())
    await gate.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    span = _only(exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert (span.attributes or {})["error.type"] == "CancelledError"


def test_an_abandoned_stream_ends_its_span_when_collected(sdk: StructSDK, exporter: _Exporter) -> None:
    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    next(iter(stream))
    del stream
    gc.collect()
    assert len(exporter.chat()) == 1


# --- tool linkage + content modes ----------------------------------------------

def test_streamed_tool_use_queues_its_call_id_and_arguments(sdk: StructSDK, exporter: _Exporter) -> None:
    token = _pending_tool_calls.set(_PendingToolCallQueue())
    try:
        list(_sync_create(sdk, _tool_events())(**_KWARGS))
        assert _pending_tool_calls.get() == {"lookup": ["toolu_42"]}
    finally:
        _pending_tool_calls.reset(token)
    output = json.loads((_only(exporter).attributes or {})["gen_ai.output.messages"])
    assert output[0]["parts"] == [{"type": "tool_call", "name": "lookup", "id": "toolu_42", "arguments": {"q": "cpu"}}]
    assert output[0]["finish_reason"] == "tool_call"


def test_content_mode_none_records_usage_but_no_content(exporter: _Exporter) -> None:
    sdk = _sdk(exporter, ContentCaptureMode.NONE)
    list(_sync_create(sdk, _text_events())(**_KWARGS))
    a = _only(exporter).attributes or {}
    assert a["gen_ai.usage.output_tokens"] == 57
    assert "gen_ai.output.messages" not in a


# --- fault isolation ----------------------------------------------------------

def test_a_broken_accumulator_never_changes_the_hosts_events(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    def boom(self: Any, event: Any) -> None:
        raise RuntimeError("telemetry bug")

    monkeypatch.setattr(struct_anthropic._StreamAccumulator, "add", boom)
    events = list(_sync_create(sdk, _text_events())(**_KWARGS))
    assert len(events) == 11
    assert len(exporter.chat()) == 1


def test_repeated_accumulator_faults_log_one_traceback(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
) -> None:
    def boom(self: Any, event: Any) -> None:
        raise RuntimeError("telemetry bug")

    site = "anthropic.raw_stream.accumulate"
    struct_core._first_failure_logged.discard(site)
    caplog.set_level(logging.DEBUG, logger="struct_sdk")
    monkeypatch.setattr(struct_anthropic._StreamAccumulator, "add", boom)
    events = list(_sync_create(sdk, _text_events())(**_KWARGS))
    assert len(events) == 11
    assert len(exporter.chat()) == 1
    records = [r for r in caplog.records if site in r.getMessage()]
    assert len(records) == 11
    assert [r.exc_info is not None for r in records] == [True] + [False] * 10


def test_a_stream_without_the_iterator_slot_falls_back_to_ending_at_return(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A future anthropic Stream we cannot hook keeps today's behaviour: the span
    ends when create() returns, and the host's stream is untouched."""
    monkeypatch.setattr(struct_anthropic, "_ITERATOR_SLOT", "_no_such_slot")
    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    assert len(exporter.chat()) == 1
    assert len(list(stream)) == 11


def test_non_streaming_create_is_unchanged(sdk: StructSDK, exporter: _Exporter) -> None:
    body = {"id": "msg_plain", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "hi"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 5, "output_tokens": 2}}
    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, json=body))))
    message = client.messages.create(**{**_KWARGS, "stream": False, "max_tokens": 1024})
    assert message.id == "msg_plain"
    assert (_only(exporter).attributes or {})["gen_ai.usage.output_tokens"] == 2


def test_a_hook_that_fails_halfway_ends_the_span_once_and_quietly(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
) -> None:
    """Telemetry is attached, then swapping the iterator fails: the telemetry slot
    is removed, the class close hook remains installed, and create() ends the span
    once. Later close() must neither end it again nor log a WARNING."""
    caplog.set_level(logging.WARNING)

    def failing_setattr(obj: Any, name: str, value: Any) -> None:
        if name == struct_anthropic._ITERATOR_SLOT:
            raise AttributeError("read-only iterator slot")
        setattr(obj, name, value)

    monkeypatch.setattr(struct_anthropic, "setattr", failing_setattr, raising=False)
    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    monkeypatch.undo()
    assert struct_anthropic._TELEMETRY_SLOT not in vars(stream)  # attached, then removed
    assert len(exporter.chat()) == 1  # ended by create(), as before
    assert len(list(stream)) == 11
    stream.close()
    assert len(exporter.chat()) == 1
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING], caplog.text


def test_messages_stream_helper_still_emits_exactly_one_span(sdk: StructSDK, exporter: _Exporter) -> None:
    """The ``.stream()`` helper must not ALSO reach the raw-stream path (in the JS
    SDK ``stream()`` delegates to ``create(stream=True)``; a Python release that did
    the same would double every streamed chat)."""
    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=_SyncBody(_text_events())))))
    with client.messages.stream(model="claude-opus-5-5", max_tokens=1024,
                                messages=[{"role": "user", "content": "hi"}]) as stream:
        final = stream.get_final_message()
    span = _only(exporter)
    assert (span.attributes or {})["gen_ai.response.id"] == final.id
    assert (span.attributes or {})["gen_ai.usage.output_tokens"] == 57


def test_an_abandoned_streams_tool_ids_never_reach_another_request(sdk: StructSDK, exporter: _Exporter) -> None:
    """GC may finalize request A's stream while request B runs: A's tool_use ids
    must go to A's agent scope (captured at create), never into B's queue."""
    import contextvars

    def request_a() -> Any:
        token = _pending_tool_calls.set(_PendingToolCallQueue())
        try:
            stream = _sync_create(sdk, _tool_events())(**_KWARGS)
            for event in stream:
                if event.type == "content_block_stop":
                    break  # abandoned: no close, no exhaustion
            return stream
        finally:
            _pending_tool_calls.reset(token)

    holder = [contextvars.copy_context().run(request_a)]

    def request_b() -> dict[str, list[str]]:
        _pending_tool_calls.set(_PendingToolCallQueue())
        holder.clear()
        gc.collect()  # A's stream is finalized here, inside B's context
        return dict(_pending_tool_calls.get() or {})

    assert contextvars.copy_context().run(request_b) == {}
    assert len(exporter.chat()) == 1


def test_a_failing_final_message_still_ends_the_span(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    def boom(self: Any) -> Any:
        raise RecursionError("deeply nested tool input")

    monkeypatch.setattr(struct_anthropic._StreamAccumulator, "final_message", boom)
    assert len(list(_sync_create(sdk, _text_events())(**_KWARGS))) == 11
    span = _only(exporter)
    assert span.end_time is not None and span.status.status_code == StatusCode.OK


def test_deeply_nested_tool_arguments_keep_the_raw_text() -> None:
    acc = struct_anthropic._StreamAccumulator(keep_text=True)
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0, content_block=SimpleNamespace(type="tool_use", id="t", name="n")))
    deep = "[" * 100_000 + "]" * 100_000
    acc.add(SimpleNamespace(type="content_block_delta", index=0, delta=SimpleNamespace(type="input_json_delta", partial_json=deep)))
    assert acc.final_message().content[0].input == deep


@pytest.mark.parametrize(
    ("depth", "parsed"), [(500, True), (10_000, sys.version_info >= (3, 14)), (10_001, False)],
)
def test_tool_arguments_parse_up_to_the_nesting_limit_on_every_python(depth: int, parsed: bool) -> None:
    """json stops just short of 10,000 levels on 3.12 and 3.13, and near 1,000 on 3.10
    and 3.11; the limit adds nothing below that, and makes 3.14 stop at it too."""
    acc = struct_anthropic._StreamAccumulator(keep_text=True)
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0, content_block=SimpleNamespace(type="tool_use", id="t", name="n")))
    raw = '{"a": "[[[[", "b": ' + "[" * (depth - 1) + "]" * (depth - 1) + "}"
    acc.add(SimpleNamespace(type="content_block_delta", index=0, delta=SimpleNamespace(type="input_json_delta", partial_json=raw)))
    assert acc.final_message().content[0].input == (json.loads(raw) if parsed else raw)


def test_a_malformed_escaped_quote_tail_is_scanned_in_linear_time() -> None:
    acc = struct_anthropic._StreamAccumulator(keep_text=True)
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0, content_block=SimpleNamespace(type="tool_use", id="t", name="n")))
    raw = "[]" * 10_001 + '"' + '\\"' * 200_000
    acc.add(SimpleNamespace(type="content_block_delta", index=0, delta=SimpleNamespace(type="input_json_delta", partial_json=raw)))
    started = time.perf_counter()
    assert acc.final_message().content[0].input == raw
    assert time.perf_counter() - started < 1.0


@pytest.mark.parametrize("mode", [ContentCaptureMode.SPAN_AND_EVENT, ContentCaptureMode.NONE])
@pytest.mark.parametrize("depth", [500, 10_001])
@pytest.mark.parametrize("is_async", [False, True])
def test_streamed_tool_arguments_parse_up_to_the_nesting_limit(
    exporter: _Exporter, mode: ContentCaptureMode, depth: int, is_async: bool,
) -> None:
    sdk = _sdk(exporter, mode)
    arguments = '{"q":"[[","deep":' + "[" * (depth - 1) + "]" * (depth - 1) + "}"
    events = _tool_events()
    fragments = [arguments[i:i + 97] for i in range(0, len(arguments), 97)]
    events[2:4] = [
        _event("content_block_delta", {"index": 0, "delta": {"type": "input_json_delta", "partial_json": piece}})
        for piece in fragments
    ]
    token = _pending_tool_calls.set(_PendingToolCallQueue())
    try:
        if is_async:
            async def consume() -> int:
                return len([event async for event in await _async_create(sdk, events)(**_KWARGS)])
            received = asyncio.run(consume())
        else:
            received = len(list(_sync_create(sdk, events)(**_KWARGS)))
        assert _pending_tool_calls.get() == {"lookup": ["toolu_42"]}
    finally:
        _pending_tool_calls.reset(token)
    assert received == len(events)
    attributes = _only(exporter).attributes or {}
    assert attributes["gen_ai.usage.output_tokens"] == 9
    if mode is ContentCaptureMode.NONE:
        assert "gen_ai.output.messages" not in attributes
        return
    part = json.loads(attributes["gen_ai.output.messages"])[0]["parts"][0]
    assert part["id"] == "toolu_42"
    if depth == 500:
        assert part["arguments"] == json.loads(arguments)
    else:
        recorded = part["arguments"]
        assert isinstance(recorded, str) and recorded.endswith("[truncated]")
        assert arguments.startswith(recorded[:16_000])


def test_deltas_are_collected_as_pieces_and_joined_once() -> None:
    """Deterministic guard against the quadratic += it replaced (each delta is
    appended as a piece; the string is built once, in final_message)."""
    acc = struct_anthropic._StreamAccumulator(keep_text=True)
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0,
                            content_block=SimpleNamespace(type="tool_use", id="t", name="n")))
    for i in range(1000):
        acc.add(SimpleNamespace(type="content_block_delta", index=0,
                                delta=SimpleNamespace(type="input_json_delta", partial_json=f"{i % 9 + 1}")))
    assert isinstance(acc._blocks[0]["json"], list) and len(acc._blocks[0]["json"]) == 1000
    assert acc.final_message().content[0].input == int("".join(str(i % 9 + 1) for i in range(1000)))



def test_the_terminal_event_ends_the_span_before_the_next_advance(sdk: StructSDK, exporter: _Exporter) -> None:
    """A consumer that acts on message_stop (e.g. runs the tools) before advancing
    again already has the tool-use ids and the exported span."""
    token = _pending_tool_calls.set(_PendingToolCallQueue())
    try:
        stream = iter(_sync_create(sdk, _tool_events())(**_KWARGS))
        for event in stream:
            if event.type == "message_stop":
                assert _pending_tool_calls.get() == {"lookup": ["toolu_42"]}
                assert len(exporter.chat()) == 1
                break
    finally:
        _pending_tool_calls.reset(token)


def test_retained_text_is_bounded_by_the_field_cap() -> None:
    acc = struct_anthropic._StreamAccumulator(keep_text=True)
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0, content_block=SimpleNamespace(type="text", text="")))
    delta = SimpleNamespace(type="content_block_delta", index=0, delta=SimpleNamespace(type="text_delta", text="y" * 1000))
    for _ in range(1000):  # 1,000,000 characters streamed
        acc.add(delta)
    assert len(acc.final_message().content[0].text) == struct_anthropic._TEXT_BUDGET


@pytest.mark.asyncio
async def test_sse_keepalive_pump_disconnect_mid_stream_ends_the_span_once(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    """The serving model: a keepalive pump reads the raw stream with one
    ``create_task(anext(...))`` per chunk, then the client disconnects mid-stream
    (the consumer task is cancelled and the stream closed from the finalizer)."""
    caplog.set_level(logging.DEBUG)
    gate = asyncio.Event()

    class _Slow(httpx.AsyncByteStream):
        async def __aiter__(self) -> Any:
            for i, chunk in enumerate(_text_events()):
                if i == 3:
                    gate.set()
                    await asyncio.sleep(3600)
                yield chunk

    client = anthropic.AsyncAnthropic(api_key="test", max_retries=0, http_client=httpx.AsyncClient(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=_Slow()))))
    stream = await client.messages.create(**_KWARGS)

    async def pump() -> None:
        try:
            while True:
                await asyncio.create_task(stream.__anext__())  # one task per chunk
        finally:
            await stream.close()

    task = asyncio.create_task(pump())
    await gate.wait()
    task.cancel()  # <- client disconnect
    with pytest.raises(asyncio.CancelledError):
        await task
    assert len(exporter.chat()) == 1
    assert "Failed to detach context" not in caplog.text


def test_a_long_reasoning_block_never_erases_the_answer(exporter: _Exporter) -> None:
    sdk = _sdk(exporter, ContentCaptureMode.SPAN_ONLY)
    thinking = "t" * 20_000
    events = [
        _text_events()[0],
        _event("content_block_start", {"index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        _event("content_block_delta", {"index": 0, "delta": {"type": "thinking_delta", "thinking": thinking}}),
        _event("content_block_stop", {"index": 0}),
        _event("content_block_start", {"index": 1, "content_block": {"type": "text", "text": ""}}),
        _event("content_block_delta", {"index": 1, "delta": {"type": "text_delta", "text": "the answer"}}),
        _event("content_block_stop", {"index": 1}),
        _text_events()[-2], _text_events()[-1],
    ]
    list(_sync_create(sdk, events)(**_KWARGS))
    output = json.loads((_only(exporter).attributes or {})["gen_ai.output.messages"])
    assert {"type": "text", "content": "the answer"} in output[0]["parts"]


def test_a_failing_status_write_and_failing_log_handler_still_end_the_span(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from opentelemetry.sdk.trace import Span as SdkSpan

    class _BrokenHandler(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            raise RuntimeError("log handler down")

    def broken_status(self: Any, *args: Any, **kwargs: Any) -> None:
        raise RuntimeError("status write failed")

    handler = _BrokenHandler()
    sdk_logger = logging.getLogger("struct_sdk")
    old_level = sdk_logger.level
    sdk_logger.addHandler(handler)
    sdk_logger.setLevel(logging.DEBUG)
    try:
        stream = _sync_create(sdk, _text_events())(**_KWARGS)
        monkeypatch.setattr(SdkSpan, "set_status", broken_status)
        assert len(list(stream)) == 11
    finally:
        sdk_logger.removeHandler(handler)
        sdk_logger.setLevel(old_level)
    assert len(exporter.chat()) == 1


def test_choice_events_of_a_collected_stream_keep_their_own_conversation(exporter: _Exporter) -> None:
    import contextvars

    from opentelemetry.sdk._logs import export as log_export

    sdk = _sdk(exporter, ContentCaptureMode.EVENT_ONLY)
    exporter_cls = getattr(log_export, "InMemoryLogRecordExporter", None) or log_export.InMemoryLogExporter
    logs = exporter_cls()
    SimpleLogRecordProcessor = log_export.SimpleLogRecordProcessor
    sdk._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(logs))  # type: ignore[union-attr]
    holder: list[Any] = []

    def request_a() -> None:
        with sdk.agent(name="a", session_id="session-A"):
            stream = _sync_create(sdk, _text_events())(**_KWARGS)
            next(iter(stream))
            holder.append(stream)  # abandoned, still referenced

    contextvars.copy_context().run(request_a)

    def request_b() -> None:
        with sdk.agent(name="b", session_id="session-B"):
            holder.clear()
            gc.collect()

    contextvars.copy_context().run(request_b)
    # The collected stream's one operation.details event carries ITS session,
    # not the session of the request that happened to run the collection.
    details = [
        r for r in logs.get_finished_logs()
        if r.log_record.body == "gen_ai.client.inference.operation.details"
    ]
    assert len(details) == 1
    attributes = details[0].log_record.attributes
    assert attributes.get("gen_ai.conversation.id") == "session-A"
    assert attributes.get("gen_ai.output.messages"), "the collected stream's output is missing"


def test_dropping_the_last_reference_still_frees_the_stream(sdk: StructSDK, exporter: _Exporter) -> None:
    """The stream holds its telemetry, never the reverse: dropping the last
    reference frees the stream (and its connection), and collection ends the span."""
    import weakref

    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    next(iter(stream))
    assert "close" not in vars(stream)  # close stays the class's own method
    ref = weakref.ref(stream)
    del stream
    gc.collect()
    assert ref() is None
    assert len(exporter.chat()) == 1


def test_a_deferred_close_still_closes_the_response(sdk: StructSDK, exporter: _Exporter) -> None:
    import contextlib

    body = _SyncBody(_text_events())
    stream = _create_over(sdk, body)(**_KWARGS)
    stack = contextlib.ExitStack()
    stack.callback(stream.close)
    del stream
    gc.collect()
    assert body.closes == 0
    stack.close()
    assert body.closes == 1
    assert len(exporter.chat()) == 1


@pytest.mark.asyncio
async def test_a_new_close_argument_reaches_anthropic_and_the_span_ends(
    exporter: _Exporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A release whose ``close`` takes an argument Struct has never seen."""
    close, async_close = anthropic.Stream.close, anthropic.AsyncStream.close
    reasons: list[Any] = []

    def newer(self: Any, reason: Any = None) -> None:
        reasons.append(reason)
        close(self)

    async def newer_async(self: Any, reason: Any = None) -> None:
        reasons.append(reason)
        await async_close(self)

    monkeypatch.setattr(anthropic.Stream, "close", newer)
    monkeypatch.setattr(anthropic.AsyncStream, "close", newer_async)
    sdk = _sdk(exporter, ContentCaptureMode.SPAN_AND_EVENT)

    _create_over(sdk, _SyncBody(_text_events()))(**_KWARGS).close("done")
    stream = await _create_over(sdk, _AsyncBody(_text_events()))(**_KWARGS)
    await stream.close(reason="done")

    assert reasons == ["done", "done"]
    assert [span.status.status_code for span in exporter.chat()] == [StatusCode.OK, StatusCode.OK]


@pytest.mark.asyncio
async def test_a_deferred_async_close_still_closes_the_response(sdk: StructSDK, exporter: _Exporter) -> None:
    import contextlib

    body = _AsyncBody(_text_events())
    stream = await _create_over(sdk, body)(**_KWARGS)
    stack = contextlib.AsyncExitStack()
    stack.push_async_callback(stream.close)
    del stream
    gc.collect()
    assert body.closes == 0
    await stack.aclose()
    assert body.closes == 1
    assert len(exporter.chat()) == 1


def test_a_proxy_from_another_tracer_still_gets_the_span_to_the_end(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """ddtrace returns a wrapt proxy (TracedStream) around the provider's stream;
    the hooks go on the wrapped stream, which the proxy delegates to."""
    class _Proxy:  # what wrapt's ObjectProxy looks like from here: no close on the class
        def __init__(self, wrapped: Any) -> None:
            object.__setattr__(self, "__wrapped__", wrapped)

        def __getattr__(self, name: str) -> Any:
            return getattr(self.__wrapped__, name)

        def __iter__(self) -> Any:
            return iter(self.__wrapped__)

    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(
        transport=httpx.MockTransport(lambda r: httpx.Response(200, headers=_SSE, stream=_SyncBody(_text_events())))))
    original = struct_anthropic._instrument_raw_stream
    monkeypatch.setattr(struct_anthropic, "_instrument_raw_stream",
                        lambda stream, *a: original(_Proxy(stream), *a))
    stream = client.messages.create(**_KWARGS)
    assert exporter.chat() == []  # handed off, still open
    assert len(list(stream)) == 11
    _assert_full_response(_only(exporter))



def test_a_failing_tool_queue_acquisition_hands_the_span_back_to_create(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    def boom() -> Any:
        raise RuntimeError("queue lookup failed")

    import contextvars

    monkeypatch.setattr(struct_core, "_ambient_pending_tool_calls", boom)
    create = _sync_create(sdk, _tool_events())

    def run() -> list[Any]:
        # A fresh context: no queue yet, so the handoff tries to acquire one and
        # fails; the hook isn't installed and create() ends the span itself.
        stream = create(**_KWARGS)
        assert len(exporter.chat()) == 1  # ended at return, before iteration
        return list(stream)

    events = contextvars.Context().run(run)
    assert len(events) == 7  # host unaffected
    assert len(exporter.chat()) == 1


@pytest.mark.asyncio
async def test_cancelling_a_consumer_between_events_ends_the_span_ok(sdk: StructSDK, exporter: _Exporter) -> None:
    """Cancellation while the consumer awaits its OWN work (not a provider pull) is
    not seen by the stream: async-with exit closes it, and the span ends OK."""
    working = asyncio.Event()

    async def consume() -> None:
        async with await _async_create(sdk, _text_events())(**_KWARGS) as stream:
            async for event in stream:
                if event.type == "content_block_delta":
                    working.set()
                    await asyncio.sleep(3600)  # the consumer's own work

    task = asyncio.create_task(consume())
    await working.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    span = _only(exporter)
    assert span.status.status_code == StatusCode.OK
    assert "error.type" not in (span.attributes or {})


def test_an_ended_stream_stops_pinning_the_creating_request(sdk: StructSDK, exporter: _Exporter) -> None:
    import contextvars
    import weakref

    class _Request:
        pass

    request_var: contextvars.ContextVar[Any] = contextvars.ContextVar("request_var")
    holder: list[Any] = []
    request = _Request()
    ref = weakref.ref(request)

    def handle(req: Any) -> None:
        request_var.set(req)
        stream = _sync_create(sdk, _text_events())(**_KWARGS)
        list(stream)
        stream.close()
        holder.append(stream)  # the host keeps the stream object around

    contextvars.copy_context().run(handle, request)
    del request
    gc.collect()
    assert holder and ref() is None


@pytest.mark.asyncio
async def test_tool_ids_reach_the_creator_when_child_tasks_consume_the_stream(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    """No queue existed at creation and the events are pulled by child tasks: the
    ids still go to the creating context, where the next tool call looks."""
    import contextvars

    async def creator() -> Any:
        stream = await _async_create(sdk, _tool_events())(**_KWARGS)
        while True:
            try:
                await asyncio.create_task(stream.__anext__())
            except StopAsyncIteration:
                break
        with sdk.tool(name="lookup"):
            pass

    await contextvars.Context().run(asyncio.create_task, creator())
    tool = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"]
    assert tool and (tool[0].attributes or {}).get("gen_ai.tool.call.id") == "toolu_42"


def test_closing_a_stream_inside_another_agent_does_not_feed_that_agents_queue(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    import contextvars

    def run() -> dict[str, list[str]]:
        stream = _sync_create(sdk, _tool_events())(**_KWARGS)
        for event in stream:
            if event.type == "content_block_stop":
                break
        with sdk.agent(name="other"):
            stream.close()
            return dict(_pending_tool_calls.get() or {})

    assert contextvars.Context().run(run) == {}



def test_a_raising_event_type_getter_never_reaches_the_host(sdk: StructSDK, exporter: _Exporter) -> None:
    """The terminal-event probe reads event.type again; a lazy getter that raises
    must not escape into the host's iteration."""
    class _Hostile:
        @property
        def type(self) -> str:
            raise RuntimeError("lazy getter")

    stream = _sync_create(sdk, _text_events())(**_KWARGS)
    observed = stream._iterator
    inner = observed._inner
    observed._inner = iter([_Hostile(), *list(inner)])
    events = list(stream)
    assert len(events) == 12  # the hostile event plus the real ones, unchanged
    assert len(exporter.chat()) == 1


def test_content_capture_none_keeps_no_tool_arguments(exporter: _Exporter) -> None:
    sdk = _sdk(exporter, ContentCaptureMode.NONE)
    acc = struct_anthropic._StreamAccumulator(keep_text=bool(sdk.emit_events or sdk.emit_span_content))
    acc.add(SimpleNamespace(type="message_start", message=SimpleNamespace(id="m", model="x", usage=None)))
    acc.add(SimpleNamespace(type="content_block_start", index=0,
                            content_block=SimpleNamespace(type="tool_use", id="toolu_1", name="lookup")))
    acc.add(SimpleNamespace(type="content_block_delta", index=0,
                            delta=SimpleNamespace(type="input_json_delta", partial_json="x" * 1_000_000)))
    assert "json" not in acc._blocks[0]
    block = acc.final_message().content[0]
    assert (block.id, block.name, getattr(block, "input", None)) == ("toolu_1", "lookup", None)


def test_a_host_close_override_declines_the_handoff_and_still_runs(sdk: StructSDK, exporter: _Exporter) -> None:
    """Someone else (another tracer, the host) already replaced stream.close on the
    instance: don't bypass it. The span ends at return, as before 0.2.32."""
    calls: list[str] = []
    original = anthropic.Stream.close

    def wrap_close(self: Any) -> None:
        def close() -> None:
            calls.append("host wrapper")
            original(self)
        self.close = close

    real_create = struct_anthropic._instrument_raw_stream

    def install_after_host(stream: Any, *args: Any) -> bool:
        wrap_close(stream)
        return real_create(stream, *args)

    import pytest as _pytest
    mp = _pytest.MonkeyPatch()
    mp.setattr(struct_anthropic, "_instrument_raw_stream", install_after_host)
    try:
        stream = _sync_create(sdk, _text_events())(**_KWARGS)
    finally:
        mp.undo()
    assert len(exporter.chat()) == 1  # declined: ended at return
    stream.close()
    assert calls == ["host wrapper"]


def test_a_failed_install_detaches_the_telemetry_and_releases_the_request(sdk: StructSDK, exporter: _Exporter) -> None:
    import contextvars
    import weakref

    class _Request:
        pass

    request_var: contextvars.ContextVar[Any] = contextvars.ContextVar("request_var_install")
    holder: list[Any] = []
    request = _Request()
    ref = weakref.ref(request)

    def failing_setattr(obj: Any, name: str, value: Any) -> None:
        if name == struct_anthropic._ITERATOR_SLOT:
            raise AttributeError("read-only iterator slot")
        setattr(obj, name, value)

    def handle(req: Any) -> None:
        request_var.set(req)
        mp = pytest.MonkeyPatch()
        mp.setattr(struct_anthropic, "setattr", failing_setattr, raising=False)
        try:
            stream = _sync_create(sdk, _text_events())(**_KWARGS)
        finally:
            mp.undo()
        assert struct_anthropic._TELEMETRY_SLOT not in vars(stream)  # the telemetry was removed
        list(stream)
        stream.close()
        holder.append(stream)

    contextvars.copy_context().run(handle, request)
    del request
    gc.collect()
    assert holder and ref() is None


def test_a_host_error_with_a_raising_traceback_getter_propagates_from_a_pull(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    stream = _sync_create(sdk, _text_events(), fail_after=3, error=_HostileReadError)(**_KWARGS)
    caught: BaseException | None = None
    try:
        list(stream)
    except BaseException as e:  # noqa: BLE001 — the exact host error must arrive
        caught = e
    assert type(caught) is _dropped(_HostileReadError)
    assert (_only(exporter).attributes or {})["error.type"] == _dropped(_HostileReadError).__name__


@pytest.mark.asyncio
async def test_a_host_error_with_a_raising_traceback_getter_propagates_from_an_async_pull(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    stream = await _async_create(sdk, _text_events(), fail_after=3, error=_HostileReadError)(**_KWARGS)
    caught: BaseException | None = None
    try:
        async for _ in stream:
            pass
    except BaseException as e:  # noqa: BLE001
        caught = e
    assert type(caught) is _dropped(_HostileReadError)
    assert len(exporter.chat()) == 1


def test_a_host_error_with_a_raising_traceback_getter_propagates_from_close(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    stream = _create_over(sdk, _SyncBody(_text_events(), close_error=_HostileReadError))(**_KWARGS)
    next(iter(stream))
    assert exporter.chat() == []  # handed off: the close ends it
    caught: BaseException | None = None
    try:
        stream.close()
    except BaseException as e:  # noqa: BLE001
        caught = e
    assert type(caught) is _HostileReadError
    assert (_only(exporter).attributes or {})["error.type"] == "_HostileReadError"


@pytest.mark.asyncio
async def test_a_host_error_with_a_raising_traceback_getter_propagates_from_async_close(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    stream = await _create_over(sdk, _AsyncBody(_text_events(), close_error=_HostileReadError))(**_KWARGS)
    await stream.__aiter__().__anext__()
    assert exporter.chat() == []
    caught: BaseException | None = None
    try:
        await stream.close()
    except BaseException as e:  # noqa: BLE001
        caught = e
    assert type(caught) is _HostileReadError
    assert len(exporter.chat()) == 1
