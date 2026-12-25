"""Batch callbacks queue every record without importing in a workflow sandbox. A
``struct.capture`` record is queued too: no Observation output reaches a provider, and Struct's
health records take this path while no native queue runs."""

import builtins
import logging
import threading
import time
from typing import Any, Callable

import pytest
from opentelemetry._logs import LogRecord
from opentelemetry.sdk._logs import ReadWriteLogRecord
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.util.instrumentation import InstrumentationScope
from opentelemetry.trace import SpanContext, TraceFlags

from struct_sdk.core import _StructBatchLogRecordProcessor, _StructBatchSpanProcessor


@pytest.mark.parametrize("scope_name", ["struct.capture", "ordinary"])
@pytest.mark.parametrize("signal", ["span", "log"])
def test_batch_callbacks_queue_without_sdk_imports(
    monkeypatch: pytest.MonkeyPatch, scope_name: str, signal: str
) -> None:
    scope = InstrumentationScope(scope_name)
    if signal == "span":
        exporter = InMemorySpanExporter()
        processor = _StructBatchSpanProcessor(exporter)
        record = ReadableSpan(
            "test", instrumentation_scope=scope,
            context=SpanContext(1, 1, False, TraceFlags(TraceFlags.SAMPLED)),
        )
        callback = processor.on_end
        exported = exporter.get_finished_spans
    else:
        exporter = InMemoryLogRecordExporter()
        processor = _StructBatchLogRecordProcessor(exporter)
        record = ReadWriteLogRecord(
            LogRecord(body="test"), resource=Resource({}), instrumentation_scope=scope,
        )
        callback = processor.on_emit
        exported = exporter.get_finished_logs

    original_import = builtins.__import__

    def reject_sdk_import(name: str, *args: Any, **kwargs: Any) -> Any:
        if name == "struct_sdk" or name.startswith("struct_sdk."):
            raise AssertionError(f"SDK import in batch callback: {name}")
        return original_import(name, *args, **kwargs)

    try:
        with monkeypatch.context() as patch:
            patch.setattr(builtins, "__import__", reject_sdk_import)
            callback(record)
        assert processor.force_flush()
        records = exported()
        assert len(records) == 1
        assert records[0].instrumentation_scope == scope
    finally:
        processor.shutdown()


class _BlockingSpanExporter(InMemorySpanExporter):
    def __init__(self) -> None:
        super().__init__()
        self.release = threading.Event()
        self.entered = threading.Event()

    def export(self, spans: Any) -> Any:
        self.entered.set()
        self.release.wait(10)
        return super().export(spans)


class _BlockingLogExporter(InMemoryLogRecordExporter):
    def __init__(self) -> None:
        super().__init__()
        self.release = threading.Event()
        self.entered = threading.Event()

    def export(self, batch: Any) -> Any:
        self.entered.set()
        self.release.wait(10)
        return super().export(batch)


def _record(signal: str) -> Any:
    scope = InstrumentationScope("ordinary")
    if signal == "span":
        return ReadableSpan(
            "test", instrumentation_scope=scope, context=SpanContext(1, 1, False, TraceFlags(TraceFlags.SAMPLED)),
        )
    return ReadWriteLogRecord(LogRecord(body="test"), resource=Resource({}), instrumentation_scope=scope)


@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_full_queue_or_a_shut_down_processor_reports_at_debug_only(
    caplog: pytest.LogCaptureFixture, signal: str
) -> None:
    """The reports OpenTelemetry's batch processor makes when it can't queue (full, shut down) move
    to Struct's DEBUG logger instead of the host's logs."""
    exporter: Any = _BlockingSpanExporter() if signal == "span" else _BlockingLogExporter()
    cls: Any = _StructBatchSpanProcessor if signal == "span" else _StructBatchLogRecordProcessor
    processor = cls(exporter, max_queue_size=2, max_export_batch_size=1, schedule_delay_millis=60_000)
    callback = processor.on_end if signal == "span" else processor.on_emit
    caplog.set_level(logging.DEBUG)
    try:
        callback(_record(signal))
        assert exporter.entered.wait(5)
        for _ in range(4):
            callback(_record(signal))
    finally:
        exporter.release.set()
        processor.shutdown()
    callback(_record(signal))

    host_visible = [r for r in caplog.records if r.levelno >= logging.INFO and not r.name.startswith("struct_sdk")]
    assert host_visible == []
    moved = [r.getMessage() for r in caplog.records if r.name == "struct_sdk" and r.levelno == logging.DEBUG]
    assert any("full" in message.lower() for message in moved)
    assert any("shutdown" in message.lower() for message in moved)


def _overfill(signal: str, lost: int) -> tuple[Any, Any]:
    """Hands a processor three records it can take and ``lost`` it can't, then shuts it down."""
    exporter: Any = _BlockingSpanExporter() if signal == "span" else _BlockingLogExporter()
    cls: Any = _StructBatchSpanProcessor if signal == "span" else _StructBatchLogRecordProcessor
    processor = cls(exporter, max_queue_size=2, max_export_batch_size=1, schedule_delay_millis=60_000)
    callback = processor.on_end if signal == "span" else processor.on_emit
    try:
        callback(_record(signal))
        assert exporter.entered.wait(5)
        for _ in range(2 + lost):
            callback(_record(signal))
    finally:
        exporter.release.set()
        processor.shutdown()
    return callback, exporter


@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_full_queue_is_reported_once_and_not_for_each_lost_record(
    signal: str, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    """OpenTelemetry drops a report that repeats its last one within 20 s."""
    now = {"span": 1e10, "log": 2e10}[signal]  # Long after what another test had reported.
    monkeypatch.setattr(time, "time", lambda: now)
    caplog.set_level(logging.DEBUG)
    _overfill(signal, lost=50)
    assert sum("full" in r.getMessage().lower() for r in caplog.records) == 1


@pytest.mark.parametrize("signal", ["span", "log"])
def test_a_log_handler_that_raises_on_those_reports_never_fails_the_apps_own_call(
    signal: str, failing_log_handler: Callable[..., None]
) -> None:
    """They are written while the app ends a span or logs a line."""
    failing_log_handler("struct_sdk")
    callback, exporter = _overfill(signal, lost=2)
    callback(_record(signal))
    assert len(exporter.get_finished_spans() if signal == "span" else exporter.get_finished_logs()) == 3
