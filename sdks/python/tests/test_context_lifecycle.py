"""Context / asyncio lifecycle contract tests.

A ``struct.agent()``
context manager entered on one asyncio task and finalized on ANOTHER (an SSE
streaming generator's ``aclose()`` driven from a different task, or a client
disconnect mid-stream) must tear down cleanly — no ``opentelemetry.context``
``Failed to detach context`` ERROR, and every span ended exactly once.

No network: all OTel providers are in-memory.
"""

from __future__ import annotations

import asyncio
import logging
import threading
from typing import Sequence

import pytest
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk import core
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
    s.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.SPAN_AND_EVENT,
    )
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    return s


def _detach_errors(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        r.getMessage()
        for r in caplog.records
        if r.name == "opentelemetry.context" and "detach" in r.getMessage().lower()
    ]


@pytest.mark.asyncio
async def test_agent_teardown_on_foreign_task_does_not_log_detach_error(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    """Enter on task A, finalize on task B — the exact shape Starlette + a
    keepalive pump impose on an SSE generator. Must not log a cross-context
    detach, and the invoke_agent span must still end exactly once."""
    caplog.set_level(logging.DEBUG, logger="opentelemetry.context")

    cm = sdk.agent(name="omni", session_id="s1")
    await cm.__aenter__()  # task A (this task) attaches the OTel context

    async def _finalize() -> None:
        # A fresh task copies this task's contextvars Context, so the detach
        # token created in __aenter__ belongs to a DIFFERENT Context here.
        await cm.__aexit__(None, None, None)

    await asyncio.create_task(_finalize())  # task B

    errs = _detach_errors(caplog)
    assert not errs, f"cross-task detach was logged at teardown: {errs}"

    invoke = [s for s in span_exporter.get_finished_spans() if s.name.startswith("invoke_agent")]
    assert len(invoke) == 1, f"expected exactly one ended invoke_agent span, got {len(invoke)}"


@pytest.mark.asyncio
async def test_streaming_generator_finalized_on_foreign_task_is_clean(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    """A realistic SSE shape: an async generator wraps its body in
    ``async with struct.agent(): ... yield``; it is pumped to its first yield
    on one task, then ``aclose()``d from another (client disconnect). Clean
    teardown, no detach error."""
    caplog.set_level(logging.DEBUG, logger="opentelemetry.context")

    async def body():
        async with sdk.agent(name="omni", session_id="s2"):
            for i in range(5):
                yield f"chunk-{i}"

    gen = body()
    await gen.__anext__()  # drive to first yield on task A (enters struct.agent)

    async def _close() -> None:
        await gen.aclose()  # finalize on task B → GeneratorExit through the CM

    await asyncio.create_task(_close())

    errs = _detach_errors(caplog)
    assert not errs, f"cross-task detach was logged at generator finalize: {errs}"


@pytest.mark.asyncio
async def test_agent_stream_disconnect_during_pending_read(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    """A keepalive loop starts a new read task for each chunk, then loses the client."""
    caplog.set_level(logging.DEBUG, logger="opentelemetry.context")
    reading = asyncio.Event()
    release = asyncio.Event()

    async def chunks():
        async with sdk.agent(name="stream", session_id="stream-test"):
            yield "first"
            yield "second"
            reading.set()
            await release.wait()
            yield "last"

    stream = chunks()
    try:
        assert await asyncio.create_task(anext(stream)) == "first"
        assert await asyncio.create_task(anext(stream)) == "second"
        read = asyncio.create_task(anext(stream))
        try:
            await asyncio.wait_for(reading.wait(), timeout=5)
            exported = span_exporter.get_finished_spans()
            assert not any(s.name.startswith("invoke_agent") for s in exported)
            read.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(read, timeout=5)
        finally:
            release.set()
            await asyncio.gather(read, return_exceptions=True)
    finally:
        await stream.aclose()

    assert not _detach_errors(caplog)
    invoke = [s for s in span_exporter.get_finished_spans() if s.name.startswith("invoke_agent")]
    assert len(invoke) == 1


@pytest.mark.asyncio
async def test_suppress_genai_detach_on_foreign_task_is_clean(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The LangChain suppression key (suppress_genai_token / reset_genai) spans two
    callbacks (on_chat_model_start -> on_llm_end) that LangGraph can schedule on
    DIFFERENT asyncio tasks. Resetting on a foreign task must not log
    'Failed to detach context' (the second detach source the live demo exposed,
    distinct from struct.agent())."""
    from struct_sdk.core import is_genai_suppressed, reset_genai, suppress_genai_token

    caplog.set_level(logging.DEBUG, logger="opentelemetry.context")
    pair = suppress_genai_token()  # attach on THIS task
    assert is_genai_suppressed()

    async def _reset() -> None:
        reset_genai(pair)  # reset on a DIFFERENT task

    await asyncio.create_task(_reset())

    errs = _detach_errors(caplog)
    assert not errs, f"suppression-key detach logged cross-task: {errs}"


def test_a_framework_can_own_only_the_provider_calls_it_makes() -> None:
    from struct_sdk.core import is_genai_suppressed, reset_genai, suppress_genai_token

    for owner, suppressed in ((lambda: True, True), (lambda: False, False)):
        pair = suppress_genai_token(owner=owner)
        assert is_genai_suppressed() is suppressed
        reset_genai(pair)

    # A framework around it owns every call.
    enclosing = suppress_genai_token()
    pair = suppress_genai_token(owner=lambda: False)
    assert is_genai_suppressed() is True
    reset_genai(pair)
    reset_genai(enclosing)


def test_an_owner_that_fails_is_logged_at_debug_and_never_reaches_the_app(
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    def broken() -> bool:
        raise RuntimeError("never reaches the app's call")

    class BadHandler(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            asked.append(core.is_genai_suppressed())  # as a provider call of its own would
            raise OSError("neither does this")

    asked: list[bool] = []
    monkeypatch.setattr(core, "_first_failure_logged", set())
    pair = core.suppress_genai_token(owner=broken)
    with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
        assert [core.is_genai_suppressed() for _ in range(3)] == [True] * 3
        assert [(r.levelname, r.exc_info is not None) for r in caplog.records] == [("DEBUG", i == 0) for i in range(3)]
        monkeypatch.setattr(core.logger, "handlers", [BadHandler()])
        assert core.is_genai_suppressed() is True
    assert asked == [True, True]  # for the report and for the handler's own error
    core.reset_genai(pair)
    assert core.is_genai_suppressed() is False


@pytest.mark.parametrize("oversized", [False, True])
def test_remote_parent_survives_rejected_tracestate(
    oversized: bool, caplog: pytest.LogCaptureFixture,
) -> None:
    """Untrusted trace metadata must not discard the valid remote parent or flood logs."""
    from opentelemetry.trace import get_current_span
    from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator

    carrier = {
        "traceparent": "00-12345678901234567890123456789012-1234567890123456-01",
        "tracestate": "vendor=value" + (" " * 10_000 if oversized else ""),
    }
    context = TraceContextTextMapPropagator().extract(carrier)
    parent = get_current_span(context).get_span_context()

    assert parent.is_valid and parent.is_remote
    assert parent.trace_id == int("12345678901234567890123456789012", 16)
    assert parent.span_id == int("1234567890123456", 16)
    assert dict(parent.trace_state) == ({} if oversized else {"vendor": "value"})
    assert all(len(record.getMessage()) < 1024 for record in caplog.records)
