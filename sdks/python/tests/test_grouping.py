"""Unit tests for the conversation.id grouping model (REVISION R1).

Tests for struct.agent() explicit break-out behavior:
  - same/absent session_id → inline (same trace, same conv)
  - different explicit session_id → new root trace + OTel Link + parent_session_id attr

Fixtures are compatible with test_langchain.py: sdk + span_exporter wired to an
InMemorySpanExporter so no network is needed.
"""

from __future__ import annotations

import threading
from typing import Sequence

import pytest
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations


# ---------------------------------------------------------------------------
# Minimal in-memory span exporter (mirrors test_langchain.py)
# ---------------------------------------------------------------------------


class InMemorySpanExporter(SpanExporter):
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
def span_exporter() -> InMemorySpanExporter:
    return InMemorySpanExporter()


@pytest.fixture()
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture()
def sdk(span_exporter: InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> StructSDK:
    _patched_integrations.clear()
    s = StructSDK()
    s.init(
        ingest_key="pk-test-key",
        service_name="test-grouping",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.SPAN_AND_EVENT,
    )
    assert s._tracer_provider is not None
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    assert s._logger_provider is not None
    s._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
    return s


def _find_spans(exporter: InMemorySpanExporter, name_prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(name_prefix)]


def _find_span(exporter: InMemorySpanExporter, name_prefix: str) -> ReadableSpan:
    spans = _find_spans(exporter, name_prefix)
    assert spans, f"no span matched prefix {name_prefix!r}"
    return spans[0]


# ---------------------------------------------------------------------------
# REVISION R1 — TestConversationGroupingModel
# ---------------------------------------------------------------------------


class TestConversationGroupingModel:
    def _trace_id(self, span: ReadableSpan) -> int:
        return span.context.trace_id  # type: ignore[union-attr]

    def test_nested_same_id_is_inline_same_trace(self, sdk: StructSDK, span_exporter: InMemorySpanExporter) -> None:
        import asyncio
        async def run() -> None:
            async with sdk.agent(name="outer", session_id="Y"):
                async with sdk.agent(name="inner", session_id="Y"):
                    pass
        asyncio.run(run())
        outer = _find_span(span_exporter, "invoke_agent outer")
        inner = _find_span(span_exporter, "invoke_agent inner")
        assert self._trace_id(inner) == self._trace_id(outer)          # same trace (inline)
        assert inner.attributes["gen_ai.conversation.id"] == "Y"
        assert not inner.links                                          # no break-out link

    def test_nested_no_id_inherits_ambient_inline(self, sdk: StructSDK, span_exporter: InMemorySpanExporter) -> None:
        import asyncio
        async def run() -> None:
            async with sdk.agent(name="outer", session_id="Y"):
                async with sdk.agent(name="inner"):                    # no explicit id
                    pass
        asyncio.run(run())
        outer = _find_span(span_exporter, "invoke_agent outer")
        inner = _find_span(span_exporter, "invoke_agent inner")
        assert self._trace_id(inner) == self._trace_id(outer)          # inherits ambient -> inline
        assert inner.attributes["gen_ai.conversation.id"] == "Y"

    def test_nested_different_explicit_id_breaks_out_new_trace_and_link(self, sdk: StructSDK, span_exporter: InMemorySpanExporter) -> None:
        import asyncio
        async def run() -> None:
            async with sdk.agent(name="outer", session_id="Y"):
                async with sdk.agent(name="inner", session_id="X"):    # explicit, different
                    pass
        asyncio.run(run())
        outer = _find_span(span_exporter, "invoke_agent outer")
        inner = _find_span(span_exporter, "invoke_agent inner")
        assert self._trace_id(inner) != self._trace_id(outer)          # NEW trace
        assert inner.attributes["gen_ai.conversation.id"] == "X"       # joins session X
        assert inner.attributes.get("struct.agent.parent_session_id") == "Y"
        # spawned-by Link points at the enclosing (outer) agent span
        link_targets = [lnk.context.span_id for lnk in (inner.links or [])]
        assert outer.context.span_id in link_targets

    def test_top_level_no_active_context_is_root(self, sdk: StructSDK, span_exporter: InMemorySpanExporter) -> None:
        # Baseline: a top-level agent run with nothing active starts a root trace.
        import asyncio

        async def run() -> None:
            async with sdk.agent(name="solo", session_id="Z"):
                pass

        asyncio.run(run())
        solo = _find_span(span_exporter, "invoke_agent solo")
        assert solo.parent is None
        assert solo.attributes["gen_ai.conversation.id"] == "Z"
        assert not solo.links

    def test_active_inner_span_with_enclosing_agent_still_inlines(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter
    ) -> None:
        # GUARD for the foreign-context fix: when there IS an enclosing Struct
        # agent, an active inner span (e.g. a tool span — the delegate_to_subagent
        # shape) must NOT trip the new foreign-root branch. The sub-agent stays
        # nested in the SAME trace (inline), parented under that active span.
        import asyncio

        from opentelemetry import trace as ot_trace

        async def run() -> None:
            async with sdk.agent(name="orchestrator", session_id="Y"):
                tracer = sdk.get_tracer("toolish")
                with ot_trace.use_span(tracer.start_span("tool_op"), end_on_exit=True):
                    async with sdk.agent(name="subagent"):  # no explicit id → inline
                        pass

        asyncio.run(run())
        outer = _find_span(span_exporter, "invoke_agent orchestrator")
        tool = _find_span(span_exporter, "tool_op")
        inner = _find_span(span_exporter, "invoke_agent subagent")
        assert self._trace_id(inner) == self._trace_id(outer)  # same trace (inline, NOT rooted)
        assert inner.parent is not None and inner.parent.span_id == tool.context.span_id  # nested under the active span
        assert not inner.links  # no break-out / foreign link

    def test_foreign_active_context_top_level_nests(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter
    ) -> None:
        # A top-level agent inherits the active host span. The conversation
        # ID groups turns independently of the trace parent.
        #
        # Hosts that do not want a long-lived workflow span as a parent can
        # clear the active OTel context at the activity boundary.
        import asyncio

        from opentelemetry import trace as ot_trace

        async def run() -> None:
            tracer = sdk.get_tracer("foreign")
            foreign = tracer.start_span("foreign_op")  # a genuine host/ambient span
            with ot_trace.use_span(foreign, end_on_exit=True):
                async with sdk.agent(name="woke_up", session_id="Z"):  # top-level wake-up
                    pass

        asyncio.run(run())
        foreign = _find_span(span_exporter, "foreign_op")
        inner = _find_span(span_exporter, "invoke_agent woke_up")
        assert self._trace_id(inner) == self._trace_id(foreign)  # same trace (nested, not re-rooted)
        assert inner.parent is not None
        assert inner.parent.span_id == foreign.context.span_id  # nested UNDER the active host span
        assert not inner.links  # no unilateral foreign-root link
        assert inner.attributes["gen_ai.conversation.id"] == "Z"
