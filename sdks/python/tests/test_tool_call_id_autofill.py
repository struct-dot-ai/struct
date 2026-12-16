"""Tests for auto-populating gen_ai.tool.call.id on @struct.tool() spans.

The SDK watches Anthropic responses for tool_use blocks and stashes each
(name, id) pair in a contextvar.  When a subsequent @struct.tool() /
struct.tool(...) span starts, if the caller didn't pass tool_call_id=
explicitly, the SDK pops the first matching name from the queue and sets
gen_ai.tool.call.id on the span.

These tests exercise that flow with a fake Anthropic response object
(avoiding the real anthropic SDK).  They drive ``_record_pending_tool_calls``
directly to simulate what ``_set_response_attrs`` does on a real response.
"""

from __future__ import annotations

import threading
from dataclasses import dataclass
from typing import Sequence

import pytest
from opentelemetry.sdk.trace.export import (
    ReadableSpan,
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.anthropic import _iter_tool_uses, _record_pending_tool_calls
from struct_sdk.core import StructSDK, _patched_integrations


# ---------------------------------------------------------------------------
# Test infra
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


@dataclass
class _FakeToolUse:
    type: str
    name: str
    id: str


@pytest.fixture()
def sdk_with_exporter():
    """Initialise a fresh SDK and attach an in-memory span exporter."""
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test", service_name="test-agent", endpoint="http://localhost:4318")
    exporter = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk, exporter


def _tool_call_id_attrs(exporter: InMemorySpanExporter, span_name_prefix: str = "execute_tool") -> list[str | None]:
    """Return gen_ai.tool.call.id from finished spans whose name starts with prefix, in order."""
    out: list[str | None] = []
    for span in exporter.get_finished_spans():
        if span.name.startswith(span_name_prefix):
            attrs = dict(span.attributes or {})
            out.append(attrs.get("gen_ai.tool.call.id"))
    return out


# ---------------------------------------------------------------------------
# _iter_tool_uses — pure helper coverage
# ---------------------------------------------------------------------------


def test_iter_tool_uses_empty_and_none():
    assert _iter_tool_uses(None) == []
    assert _iter_tool_uses([]) == []


def test_iter_tool_uses_skips_non_tool_use_blocks():
    blocks = [
        _FakeToolUse(type="text", name="", id=""),
        _FakeToolUse(type="tool_use", name="search", id="toolu_1"),
        _FakeToolUse(type="thinking", name="", id=""),
    ]
    pairs = _iter_tool_uses(blocks)
    assert pairs == [("search", "toolu_1")]


def test_iter_tool_uses_supports_dict_blocks():
    blocks = [
        {"type": "text", "text": "hi"},
        {"type": "tool_use", "name": "grep", "id": "toolu_2"},
    ]
    assert _iter_tool_uses(blocks) == [("grep", "toolu_2")]


def test_iter_tool_uses_skips_blocks_missing_id_or_name():
    blocks = [
        _FakeToolUse(type="tool_use", name="", id="toolu_x"),
        _FakeToolUse(type="tool_use", name="bash", id=""),
    ]
    assert _iter_tool_uses(blocks) == []


# ---------------------------------------------------------------------------
# End-to-end autofill via @struct.tool() / struct.tool(...)
# ---------------------------------------------------------------------------


def test_autofill_single_tool(sdk_with_exporter):
    """One tool_use → one decorated call → gen_ai.tool.call.id matches."""
    sdk, exporter = sdk_with_exporter

    with sdk.agent(name="t"):
        _record_pending_tool_calls(
            [_FakeToolUse(type="tool_use", name="search", id="toolu_AAA")]
        )
        with sdk.tool(name="search"):
            pass

    assert _tool_call_id_attrs(exporter) == ["toolu_AAA"]


def test_autofill_out_of_order_invocation(sdk_with_exporter):
    """LLM returns (A, B); caller invokes B then A.  Each span gets its own id."""
    sdk, exporter = sdk_with_exporter

    with sdk.agent(name="t"):
        _record_pending_tool_calls([
            _FakeToolUse(type="tool_use", name="alpha", id="toolu_A"),
            _FakeToolUse(type="tool_use", name="beta", id="toolu_B"),
        ])
        with sdk.tool(name="beta"):
            pass
        with sdk.tool(name="alpha"):
            pass

    # order in exporter reflects end-of-span order: beta finishes first, then alpha
    by_name = {}
    for span in exporter.get_finished_spans():
        if span.name.startswith("execute_tool"):
            attrs = dict(span.attributes or {})
            by_name[attrs.get("gen_ai.tool.name")] = attrs.get("gen_ai.tool.call.id")
    assert by_name == {"alpha": "toolu_A", "beta": "toolu_B"}


def test_autofill_same_tool_twice_fifo(sdk_with_exporter):
    """LLM returns (A, A); two decorated calls consume ids in FIFO order."""
    sdk, exporter = sdk_with_exporter

    with sdk.agent(name="t"):
        _record_pending_tool_calls([
            _FakeToolUse(type="tool_use", name="search", id="toolu_FIRST"),
            _FakeToolUse(type="tool_use", name="search", id="toolu_SECOND"),
        ])
        with sdk.tool(name="search"):
            pass
        with sdk.tool(name="search"):
            pass

    assert _tool_call_id_attrs(exporter) == ["toolu_FIRST", "toolu_SECOND"]


def test_explicit_tool_call_id_overrides_autofill(sdk_with_exporter):
    """Caller passing tool_call_id= wins; the pending queue is not consumed."""
    sdk, exporter = sdk_with_exporter

    with sdk.agent(name="t"):
        _record_pending_tool_calls(
            [_FakeToolUse(type="tool_use", name="search", id="toolu_PENDING")]
        )
        with sdk.tool(name="search", tool_call_id="toolu_EXPLICIT"):
            pass
        # The pending id should still be there for a subsequent call
        with sdk.tool(name="search"):
            pass

    assert _tool_call_id_attrs(exporter) == ["toolu_EXPLICIT", "toolu_PENDING"]


def test_agent_scope_isolation(sdk_with_exporter):
    """Pending ids from one agent run do not leak into a sibling agent run."""
    sdk, exporter = sdk_with_exporter

    with sdk.agent(name="first"):
        _record_pending_tool_calls(
            [_FakeToolUse(type="tool_use", name="search", id="toolu_FIRST")]
        )
        # no @struct.tool call — id stays pending at end of scope

    with sdk.agent(name="second"):
        # No prior _record — this agent's tool call must NOT get the leaked id
        with sdk.tool(name="search"):
            pass

    # The only execute_tool span is from the second agent, and it has no id
    attrs_list = _tool_call_id_attrs(exporter)
    assert attrs_list == [None]


def test_autofill_works_without_event_emission():
    """Contextvar population runs in _set_response_attrs, not the content path,
    so auto-fill works even when content capture is NONE (no operation.details event).

    This is exercised by calling _record_pending_tool_calls directly — the same
    code path _set_response_attrs uses, regardless of capture mode.
    """
    _patched_integrations.clear()
    sdk = StructSDK()
    # Explicitly disable event emission
    from struct_sdk.core import ContentCaptureMode
    sdk.init(
        ingest_key="pk-test",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.NONE,
    )
    exporter = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]

    # emit_events is False, but _record_pending_tool_calls still populates the contextvar
    with sdk.agent(name="t"):
        assert sdk.emit_events is False
        _record_pending_tool_calls(
            [_FakeToolUse(type="tool_use", name="search", id="toolu_NOCAPTURE")]
        )
        with sdk.tool(name="search"):
            pass

    assert _tool_call_id_attrs(exporter) == ["toolu_NOCAPTURE"]


@pytest.mark.parametrize("provider", ["anthropic", "google_genai", "langchain", "litellm", "llamaindex"])
def test_other_producers_keep_fifo_without_openai_limit_and_respect_disabled_scope(provider):
    from struct_sdk import anthropic, google_genai, langchain, litellm, openai
    from struct_sdk.core import _PendingToolCallQueue, _pending_tool_calls

    if provider == "llamaindex":
        pytest.importorskip("llama_index.core")
        from struct_sdk import llamaindex

    def enqueue(pairs):
        if provider == "anthropic":
            anthropic._record_pending_tool_calls([
                {"type": "tool_use", "name": name, "id": call_id} for name, call_id in pairs
            ])
        elif provider == "google_genai":
            google_genai._queue_tool_calls({"content": {"parts": [
                {"function_call": {"name": name, "id": call_id}} for name, call_id in pairs
            ]}})
        elif provider == "langchain":
            langchain._push_pending_tool_calls(pairs)
        elif provider == "litellm":
            litellm._queue_tool_calls(pairs)
        else:
            llamaindex._queue_tool_calls([
                {"type": "tool_call", "name": name, "id": call_id} for name, call_id in pairs
            ])

    queue = _PendingToolCallQueue()
    token = _pending_tool_calls.set(queue)
    try:
        ids = [f"call_{i}" for i in range(257)]
        enqueue([("search", call_id) for call_id in ids])
        assert not queue.overflowed
        assert [queue.consume("search") for _ in ids] == ids
        assert not queue

        enqueue([("search", call_id) for call_id in ids[:256]])
        openai._queue_pending_tool_calls([("search", "overflow")])
        assert queue.overflowed and not queue
        enqueue([("search", "late")])
        assert queue.consume("search") is None
    finally:
        _pending_tool_calls.reset(token)
