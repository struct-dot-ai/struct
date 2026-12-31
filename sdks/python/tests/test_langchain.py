"""Tests for struct_sdk.langchain — BaseCallbackHandler-based integration.

The old module monkey-patched BaseChatModel/BaseTool/Pregel.  The new module
installs a BaseCallbackHandler subclass and lets LangChain call into us with
its own run tree.  These tests exercise the handler directly — we fire
on_chain_start / on_chat_model_start / on_tool_start / on_retriever_start
with well-formed arguments and assert on the OTel spans that come out.

Parent-child linkage is built from LangChain's run_id / parent_run_id, so
these tests don't need a live LangGraph to verify it — they just pass UUIDs.
"""

from __future__ import annotations

import asyncio
import logging
import threading
import time
import types
import uuid
from typing import Any, Sequence
from unittest.mock import MagicMock

import pytest
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace.export import (
    ReadableSpan,
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)
from opentelemetry.trace import StatusCode

from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    _PendingToolCallQueue,
    _pending_tool_calls,
)
from struct_sdk.langchain import StructCallbackHandler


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
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.SPAN_AND_EVENT,
    )
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    s._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
    return s


@pytest.fixture()
def handler(sdk: StructSDK) -> StructCallbackHandler:
    return StructCallbackHandler(
        sdk,
        sdk.get_tracer("struct-sdk-langchain"),
        sdk.get_logger("struct-sdk-langchain") if sdk.emit_events else None,
    )


def _find_spans(exporter: InMemorySpanExporter, name_prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(name_prefix)]


def _find_span(exporter: InMemorySpanExporter, name_prefix: str) -> ReadableSpan:
    spans = _find_spans(exporter, name_prefix)
    assert spans, f"no span matched prefix {name_prefix!r}"
    return spans[0]


def _serialized(class_name: str, module_path: str = "langchain_core") -> dict[str, Any]:
    """Minimal Serialized dict as LangChain would pass it."""
    return {"lc": 1, "type": "constructor", "id": [module_path, class_name]}


def _fake_llm_response(text: str) -> Any:
    # Build the duck-typed LLMResult the handler reads (generations[0][0].message)
    # WITHOUT importing langchain — most of this suite runs in CI where the
    # optional langchain extra isn't installed (see _make_message/_make_llm_result).
    return _make_llm_result(_make_message("AIMessage", content=text))


def _ids(
    n: int = 1, parent: uuid.UUID | None = None
) -> tuple[list[uuid.UUID], uuid.UUID | None]:
    return [uuid.uuid4() for _ in range(n)], parent


# ---------------------------------------------------------------------------
# Agent chain promotion / skipping
# ---------------------------------------------------------------------------


class TestAgentChainFiltering:
    def test_agent_class_creates_span(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {"messages": []}, run_id=run_id,
        )
        handler.on_chain_end({}, run_id=run_id)
        assert _find_spans(span_exporter, "invoke_agent ") != []

    def test_internal_runnable_is_filtered(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("RunnableSequence"), {}, run_id=run_id,
        )
        handler.on_chain_end({}, run_id=run_id)
        assert _find_spans(span_exporter, "invoke_agent ") == []

    def test_run_type_agent_is_promoted(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("MyCustomRunnable"),
            {},
            run_id=run_id,
            run_type="agent",
            name="custom-agent",
        )
        handler.on_chain_end({}, run_id=run_id)
        assert _find_spans(span_exporter, "invoke_agent ") != []

    def test_internal_langgraph_node_is_filtered(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """``langchain.agents.create_agent`` Pregel has internal nodes "model"
        and "tools" that fire on_chain_start. They are NOT user-defined agents
        — they're internal plumbing. lc-core sets metadata.langgraph_node to
        the node name; for internal nodes it equals run_name. We must filter
        these out, otherwise every chat gets a useless ``invoke_agent model``
        ancestor that pollutes the tree.
        """
        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized(None),
            {},
            run_id=run_id,
            name="model",  # langchain 1.x create_agent's LLM-calling node
            metadata={
                "langgraph_node": "model",  # matches run_name → internal
                "langgraph_step": 1,
            },
        )
        handler.on_chain_end({}, run_id=run_id)
        assert _find_spans(span_exporter, "invoke_agent ") == []

    def test_subagent_invoked_from_tool_is_not_filtered(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """When a sub-agent (its own Pregel) is invoked from inside a tool body,
        lc-core sometimes propagates the *parent's* langgraph_node into the
        child run's metadata (e.g. ``langgraph_node="tools"`` because the
        parent was in its "tools" node). The sub-agent's run_name differs
        from that propagated node name — so we must NOT filter it.
        """
        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized(None),
            {},
            run_id=run_id,
            name="bi_agent",  # sub-agent's name (from create_agent(name=...))
            metadata={
                "langgraph_node": "tools",  # parent's node name, NOT bi_agent's
                "langgraph_step": 2,
            },
        )
        handler.on_chain_end({}, run_id=run_id)
        assert _find_spans(span_exporter, "invoke_agent bi_agent") != []

    def test_output_parser_is_filtered(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """LangChain's ``PydanticToolsParser`` (and friends) get invoked as
        Runnables and fire on_chain_start. They are not agents — they're
        parsers. Filter by class-name denylist."""
        for parser_name in ("PydanticToolsParser", "JsonOutputParser",
                             "StrOutputParser"):
            run_id = uuid.uuid4()
            handler.on_chain_start(
                _serialized(None),
                {},
                run_id=run_id,
                name=parser_name,
            )
            handler.on_chain_end({}, run_id=run_id)
            assert _find_spans(span_exporter, f"invoke_agent {parser_name}") == [], (
                f"{parser_name} should be filtered (not an agent)"
            )


# ---------------------------------------------------------------------------
# Span parentage via run tree (not OTel active context)
# ---------------------------------------------------------------------------


class TestRunTreeParentage:
    def test_tool_parents_under_agent(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        agent_id = uuid.uuid4()
        tool_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"),
            {},
            run_id=agent_id,
            metadata={"thread_id": "thread-abc"},
            name="Orchestrator",
        )
        handler.on_tool_start(
            _serialized("my_tool"), "hello", run_id=tool_id, parent_run_id=agent_id, name="my_tool",
        )
        handler.on_tool_end("ok", run_id=tool_id)
        handler.on_chain_end({}, run_id=agent_id)

        agent_span = _find_span(span_exporter, "invoke_agent Orchestrator")
        tool_span = _find_span(span_exporter, "execute_tool my_tool")
        assert tool_span.context.trace_id == agent_span.context.trace_id
        assert tool_span.parent.span_id == agent_span.context.span_id

    def test_subagent_reparents_under_tool_via_checkpoint_ns_even_when_names_differ(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """LangChain agent-as-tool: the sub-agent graph is a SIBLING of its
        triggering execute_tool (parent_run_id is the ToolNode, here modelled as
        the agent), so it would emit as a sibling. LangGraph stamps the SAME
        ``langgraph_checkpoint_ns`` on the tool branch and its sub-agent — so we
        re-parent the invoke_agent under the execute_tool. This must work even
        when the tool name != the sub-agent name (the customer's
        ``commerce_explorer`` tool wrapping an unnamed create_agent).
        """
        omni, tool, sub = uuid.uuid4(), uuid.uuid4(), uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=omni,
            metadata={"thread_id": "t"}, name="omni_agent",
        )
        handler.on_tool_start(
            _serialized("commerce_explorer"), "q", run_id=tool, parent_run_id=omni,
            name="commerce_explorer",
            metadata={"langgraph_checkpoint_ns": "tools:branch-1"},
        )
        # Sub-agent: parent_run_id is the agent (sibling of the tool), NAME DIFFERS
        # from the tool, but it shares the tool's checkpoint_ns.
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=sub, parent_run_id=omni,
            name="data_explorer_agent",
            metadata={"langgraph_checkpoint_ns": "tools:branch-1"},
        )
        handler.on_chain_end({}, run_id=sub)
        handler.on_tool_end("ok", run_id=tool)
        handler.on_chain_end({}, run_id=omni)

        tool_span = _find_span(span_exporter, "execute_tool commerce_explorer")
        sub_span = _find_span(span_exporter, "invoke_agent data_explorer_agent")
        # Nested under the TOOL, not the omni agent — by checkpoint_ns, not name.
        assert sub_span.parent.span_id == tool_span.context.span_id
        assert sub_span.context.trace_id == tool_span.context.trace_id

    def test_parallel_same_named_subagents_pair_to_distinct_tools_via_checkpoint_ns(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """Two simultaneous same-named sub-agents: name-match AND time-window
        containment are both ambiguous, but each parallel tool-call branch has a
        unique ``langgraph_checkpoint_ns`` shared with its sub-agent. Each
        sub-agent must re-parent under its OWN tool — no mis-pairing.
        """
        omni = uuid.uuid4()
        tool_a, tool_b = uuid.uuid4(), uuid.uuid4()
        sub_a, sub_b = uuid.uuid4(), uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=omni,
            metadata={"thread_id": "t"}, name="omni_agent",
        )
        # Two parallel bi_agent tool calls, each its own checkpoint ns.
        handler.on_tool_start(
            _serialized("bi_agent"), "qA", run_id=tool_a, parent_run_id=omni,
            name="bi_agent", metadata={"langgraph_checkpoint_ns": "tools:branch-A"},
        )
        handler.on_tool_start(
            _serialized("bi_agent"), "qB", run_id=tool_b, parent_run_id=omni,
            name="bi_agent", metadata={"langgraph_checkpoint_ns": "tools:branch-B"},
        )
        # Two parallel sub-agents (interleaved), each sharing ITS tool's ns.
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=sub_a, parent_run_id=omni,
            name="bi_agent", metadata={"langgraph_checkpoint_ns": "tools:branch-A"},
        )
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=sub_b, parent_run_id=omni,
            name="bi_agent", metadata={"langgraph_checkpoint_ns": "tools:branch-B"},
        )
        handler.on_chain_end({}, run_id=sub_a)
        handler.on_chain_end({}, run_id=sub_b)
        handler.on_tool_end("okA", run_id=tool_a)
        handler.on_tool_end("okB", run_id=tool_b)
        handler.on_chain_end({}, run_id=omni)

        tool_ids = {s.context.span_id for s in _find_spans(span_exporter, "execute_tool bi_agent")}
        sub_spans = _find_spans(span_exporter, "invoke_agent bi_agent")
        assert len(tool_ids) == 2
        assert len(sub_spans) == 2
        sub_parents = {s.parent.span_id for s in sub_spans}
        # Each sub-agent nests under a DISTINCT tool, and both tools are used —
        # no sub-agent landed under omni, none doubled up. (omni's span_id is not
        # in tool_ids, so this also proves none re-parented to the orchestrator.)
        assert sub_parents == tool_ids

    def test_chat_parents_through_filtered_chain(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        # Agent -> filtered RunnableSequence -> chat model.
        # The chat span should parent to the agent, not become a root.
        agent_id = uuid.uuid4()
        seq_id = uuid.uuid4()
        chat_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=agent_id,
            metadata={"thread_id": "t1"}, name="A",
        )
        handler.on_chain_start(
            _serialized("RunnableSequence"), {}, run_id=seq_id, parent_run_id=agent_id,
        )
        handler.on_chat_model_start(
            _serialized("ChatOpenAI", module_path="langchain_openai"),
            [[_make_message("HumanMessage", content="hi")]],
            run_id=chat_id,
            parent_run_id=seq_id,
            invocation_params={"model": "gpt-4o", "temperature": 0.5},
        )
        handler.on_llm_end(_make_llm_result(_make_message("AIMessage", content="ok")), run_id=chat_id)
        handler.on_chain_end({}, run_id=seq_id)
        handler.on_chain_end({}, run_id=agent_id)

        agent_span = _find_span(span_exporter, "invoke_agent A")
        chat_span = _find_span(span_exporter, "chat gpt-4o")
        assert chat_span.context.trace_id == agent_span.context.trace_id
        assert chat_span.parent.span_id == agent_span.context.span_id

    def test_subagent_inherits_conversation_id(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """Subagents now INHERIT the parent's conversation.id so the whole run
        shares one id. A subagent-supplied thread_id is preserved as the
        non-grouping ``struct.agent.thread_id`` attribute instead of being
        used as the conversation grouping key.

        Updated from the old ``test_subagent_gets_its_own_session`` test which
        asserted the pre-Task-2 behavior (subagent splits into a separate
        session when it supplies its own thread_id). The new behavior is
        intentional: one run = one ``gen_ai.conversation.id``.
        """
        outer = uuid.uuid4()
        tool = uuid.uuid4()
        inner = uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=outer,
            metadata={"thread_id": "outer-session"}, name="Orchestrator",
        )
        handler.on_tool_start(_serialized("delegate"), "ask", run_id=tool, parent_run_id=outer, name="delegate")
        handler.on_chain_start(
            _serialized("CompiledStateGraph"), {}, run_id=inner, parent_run_id=outer,
            metadata={"thread_id": "inner-session"}, name="ResearchAgent",
        )
        handler.on_chain_end({}, run_id=inner)
        handler.on_tool_end("done", run_id=tool)
        handler.on_chain_end({}, run_id=outer)

        outer_span = _find_span(span_exporter, "invoke_agent Orchestrator")
        inner_span = _find_span(span_exporter, "invoke_agent ResearchAgent")
        # Both agents share the same conversation id (the parent's).
        assert outer_span.attributes["gen_ai.conversation.id"] == "outer-session"
        assert inner_span.attributes["gen_ai.conversation.id"] == "outer-session"
        # The subagent's own thread_id is preserved as a non-grouping attribute.
        assert inner_span.attributes.get("struct.agent.thread_id") == "inner-session"
        # Parent linkage is still recorded.
        assert inner_span.attributes["struct.agent.parent_session_id"] == "outer-session"

    def test_inlined_subagent_still_links_parent_session_id(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """When the SDK's ambient ``_current_session_id`` propagates through
        nested invoke_agent spans (e.g. customer wraps the whole request in
        ``struct.agent(session_id=conv_id)``), parent and child share the
        session_id. The ``struct.agent.parent_session_id`` attribute must
        STILL be set — it encodes the structural "this span has a parent
        agent" relationship that the UI uses to render an inline expansion
        instead of a top-level turn.
        """
        from struct_sdk.core import _current_session_id
        token = _current_session_id.set("shared-conv-id")
        try:
            outer = uuid.uuid4()
            inner = uuid.uuid4()
            # Both agents have no explicit metadata.thread_id, so both inherit
            # the ambient — same session_id.
            handler.on_chain_start(
                _serialized("CompiledStateGraph"), {}, run_id=outer,
                name="Orchestrator",
            )
            handler.on_chain_start(
                _serialized("CompiledStateGraph"), {}, run_id=inner, parent_run_id=outer,
                name="ResearchAgent",
            )
            handler.on_chain_end({}, run_id=inner)
            handler.on_chain_end({}, run_id=outer)
        finally:
            _current_session_id.reset(token)

        outer_span = _find_span(span_exporter, "invoke_agent Orchestrator")
        inner_span = _find_span(span_exporter, "invoke_agent ResearchAgent")
        # Both share the ambient session_id.
        assert outer_span.attributes["gen_ai.conversation.id"] == "shared-conv-id"
        assert inner_span.attributes["gen_ai.conversation.id"] == "shared-conv-id"
        # parent_session_id is set on the subagent — pointing to the
        # (same-valued) parent session. The UI uses this to detect "this
        # invoke_agent has a parent agent" structurally.
        assert inner_span.attributes["struct.agent.parent_session_id"] == "shared-conv-id"
        # The outermost agent (no parent agent) should NOT have the
        # attribute — it has no parent to link to.
        assert "struct.agent.parent_session_id" not in outer_span.attributes


# ---------------------------------------------------------------------------
# Chat model: attributes + events
# ---------------------------------------------------------------------------


class TestChatModel:
    def test_chat_span_attributes(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="hi")]],
            run_id=run_id,
            invocation_params={
                "model": "claude-3-5-sonnet",
                "temperature": 0.7,
                "max_tokens": 512,
            },
        )
        handler.on_llm_end(
            _make_llm_result(
                _make_message(
                    "AIMessage",
                    content="hello",
                    usage_metadata={"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
                    response_metadata={"finish_reason": "end_turn"},
                )
            ),
            run_id=run_id,
        )
        span = _find_span(span_exporter, "chat claude-3-5-sonnet")
        assert span.attributes["gen_ai.provider.name"] == "anthropic"
        assert span.attributes["gen_ai.request.temperature"] == 0.7
        assert span.attributes["gen_ai.request.max_tokens"] == 512
        assert span.attributes["gen_ai.usage.input_tokens"] == 10
        assert span.attributes["gen_ai.usage.output_tokens"] == 5
        assert span.attributes["gen_ai.response.finish_reasons"] == ("stop",)

    def test_tool_calls_populate_pending_queue(
        self, handler: StructCallbackHandler
    ) -> None:
        token = _pending_tool_calls.set(_PendingToolCallQueue())
        try:
            run_id = uuid.uuid4()
            handler.on_chat_model_start(
                _serialized("ChatOpenAI", module_path="langchain_openai"),
                [[_make_message("HumanMessage", content="do it")]],
                run_id=run_id,
                invocation_params={"model": "gpt-4o"},
            )
            handler.on_llm_end(
                _make_llm_result(
                    _make_message(
                        "AIMessage",
                        content="",
                        tool_calls=[{"name": "search", "id": "call_abc", "args": {"q": "t"}}],
                        response_metadata={"finish_reason": "tool_calls"},
                    )
                ),
                run_id=run_id,
            )
            pending = _pending_tool_calls.get()
            assert pending == {"search": ["call_abc"]}
        finally:
            _pending_tool_calls.reset(token)

    def test_errors_are_recorded(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_chat_model_start(
            _serialized("ChatOpenAI", module_path="langchain_openai"),
            [[_make_message("HumanMessage", content="hi")]],
            run_id=run_id,
            invocation_params={"model": "gpt-4o"},
        )
        handler.on_llm_error(RuntimeError("boom"), run_id=run_id)
        span = _find_span(span_exporter, "chat gpt-4o")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "RuntimeError"


# ---------------------------------------------------------------------------
# Tool
# ---------------------------------------------------------------------------


class TestTool:
    def test_tool_span_basic(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(
            _serialized("search"), "query=hi", run_id=run_id, name="search",
        )
        handler.on_tool_end("result", run_id=run_id)
        span = _find_span(span_exporter, "execute_tool search")
        assert span.attributes["gen_ai.tool.name"] == "search"
        assert span.status.status_code == StatusCode.OK

    def test_tool_call_id_from_inputs(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(
            _serialized("search"),
            "q=hi",
            run_id=run_id,
            inputs={"name": "search", "args": {"q": "hi"}, "id": "call_xyz", "type": "tool_call"},
            name="search",
        )
        handler.on_tool_end("r", run_id=run_id)
        span = _find_span(span_exporter, "execute_tool search")
        assert span.attributes["gen_ai.tool.call.id"] == "call_xyz"

    def test_tool_call_id_from_pending_queue(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        # Previous LLM call populated the pending queue.
        pending = _PendingToolCallQueue()
        pending.enqueue([("search", "call_from_llm")])
        token = _pending_tool_calls.set(pending)
        try:
            run_id = uuid.uuid4()
            handler.on_tool_start(
                _serialized("search"), "q=hi", run_id=run_id, name="search",
            )
            handler.on_tool_end("r", run_id=run_id)
            span = _find_span(span_exporter, "execute_tool search")
            assert span.attributes["gen_ai.tool.call.id"] == "call_from_llm"
        finally:
            _pending_tool_calls.reset(token)


class _FakeToolMessage:
    """Duck-typed stand-in for langchain_core ToolMessage."""

    def __init__(self, content: str, status: str) -> None:
        self.content = content
        self.status = status
        self.tool_call_id = "call-1"


class _HostileEq:
    """A status value whose ``__eq__`` raises — simulates untrusted output."""

    def __eq__(self, other):  # noqa: D105
        raise RuntimeError("hostile __eq__")

    __hash__ = None  # type: ignore[assignment]


class TestToolEndStatusDetection:
    def test_hostile_status_eq_does_not_mask_is_error_alias(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """A raising ``__eq__`` on status must not abort detection before
        the hook-free boolean aliases are checked."""
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        output = types.SimpleNamespace(
            status=_HostileEq(), is_error=True, content="boom"
        )
        handler.on_tool_end(output, run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"

    def test_lying_eq_cannot_fabricate_tool_error(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """A non-str status whose ``__eq__`` returns True for anything must
        NOT classify the span as tool_error — exact-type pin required."""

        class _LyingEq:
            def __eq__(self, other):
                return True

            __hash__ = None  # type: ignore[assignment]

        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(types.SimpleNamespace(status=_LyingEq()), run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.OK
        assert "error.type" not in span.attributes

    def test_status_eq_returning_hostile_bool_degrades_to_ok(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """``__eq__`` may RETURN an object whose ``__bool__`` raises; the
        bool() coercion inside the guard must contain it."""

        class _HostileBool:
            def __bool__(self):
                raise RuntimeError("hostile __bool__")

        class _EqReturnsHostileBool:
            def __eq__(self, other):
                return _HostileBool()

            __hash__ = None  # type: ignore[assignment]

        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(
            types.SimpleNamespace(status=_EqReturnsHostileBool()), run_id=run_id
        )
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.OK
        assert "error.type" not in span.attributes

    def test_hostile_status_eq_alone_degrades_to_ok(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """With only a hostile status (no boolean aliases), the helper
        returns False cleanly — span OK, no error.type, nothing escapes."""
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(types.SimpleNamespace(status=_HostileEq()), run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.OK
        assert "error.type" not in span.attributes

    def test_tool_message_status_error_marks_tool_error(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(_FakeToolMessage("entity not found", "error"), run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"

    def test_tool_message_status_success_stays_ok(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(_FakeToolMessage("found", "success"), run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.OK
        assert "error.type" not in span.attributes

    def test_dict_output_is_error_marks_tool_error(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end({"is_error": True, "content": "boom"}, run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"

    def test_hostile_status_getter_does_not_mask_flag(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """Per-property probe isolation: a throwing `status` property must
        not mask a readable MCP-style flag."""

        class HostileOutput:
            isError = True

            @property
            def status(self):  # probed first — must not mask isError
                raise RuntimeError("hostile getter")

        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end(HostileOutput(), run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"

    def test_string_output_stays_ok(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_tool_start(_serialized("lookup"), "q=x", run_id=run_id, name="lookup")
        handler.on_tool_end("plain result", run_id=run_id)
        span = _find_span(span_exporter, "execute_tool lookup")
        assert span.status.status_code == StatusCode.OK


class TestToolCallIdSource:
    def test_uses_kwargs_tool_call_id_over_queue(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        run = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=run, name="omni")
        # No id in inputs, empty pending queue — only kwargs carries the real id.
        t = uuid.uuid4()
        handler.on_tool_start(_serialized("StructuredTool"), "in", run_id=t,
                              parent_run_id=run, inputs={"path": "a.tsx"},
                              name="read_module_file", tool_call_id="toolu_REAL")
        handler.on_tool_end("res", run_id=t, parent_run_id=run)
        span = _find_span(span_exporter, "execute_tool read_module_file")
        assert span.attributes.get("gen_ai.tool.call.id") == "toolu_REAL"

    def test_parallel_tools_keep_distinct_ids(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        # Two tool calls under one agent, each with its OWN kwargs id and the
        # SAME tool name (the cross-contamination shape). Both must keep their id.
        run = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=run, name="omni")
        for cid in ("toolu_A", "toolu_B"):
            t = uuid.uuid4()
            handler.on_tool_start(_serialized("StructuredTool"), "in", run_id=t,
                                  parent_run_id=run, inputs={"path": "x"},
                                  name="read_module_file", tool_call_id=cid)
            handler.on_tool_end("res", run_id=t, parent_run_id=run)
        ids = sorted(s.attributes.get("gen_ai.tool.call.id")
                     for s in _find_spans(span_exporter, "execute_tool read_module_file"))
        assert ids == ["toolu_A", "toolu_B"]


# ---------------------------------------------------------------------------
# Retriever
# ---------------------------------------------------------------------------


class TestUniformConversationId:
    def test_subagent_inherits_parent_conversation_id(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        parent = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=parent, name="omni")
        tool = uuid.uuid4()
        handler.on_tool_start(_serialized("StructuredTool"), "in", run_id=tool,
                              parent_run_id=parent, inputs={}, name="bi_agent",
                              tool_call_id="t1")
        sub = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=sub, parent_run_id=tool, name="bi")
        handler.on_chain_end({}, run_id=sub)
        handler.on_tool_end("done", run_id=tool)
        handler.on_chain_end({}, run_id=parent)
        omni = _find_span(span_exporter, "invoke_agent omni")
        bi = _find_span(span_exporter, "invoke_agent bi")
        assert (bi.attributes["gen_ai.conversation.id"]
                == omni.attributes["gen_ai.conversation.id"])

    def test_local_thread_id_preserved_as_attribute(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        parent = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=parent, name="omni")
        sub = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=sub, parent_run_id=parent, name="bi",
                               metadata={"thread_id": "LOCAL-X"})
        handler.on_chain_end({}, run_id=sub)
        bi = _find_span(span_exporter, "invoke_agent bi")
        # Grouping still inherits parent; the local id is kept as metadata only.
        assert bi.attributes["gen_ai.conversation.id"] != "LOCAL-X"
        assert bi.attributes.get("struct.agent.thread_id") == "LOCAL-X"


class TestAgentTwinSuppression:
    def test_struct_agent_wrap_yields_single_invoke_agent(self, sdk: StructSDK, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        # Manual struct.agent owns "omni_agent"; the handler must NOT add a twin.
        import asyncio
        async def run() -> None:
            async with sdk.agent(name="omni_agent", session_id="S"):
                rid = uuid.uuid4()
                handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                                       run_id=rid, name="omni_agent")
                # a child chat must still parent under the (single) agent span
                cid = uuid.uuid4()
                handler.on_chat_model_start(_serialized("ChatOpenAI"), [[]],
                                            run_id=cid, parent_run_id=rid,
                                            invocation_params={"model": "gpt-5"})
                handler.on_llm_end(_fake_llm_response("hi"), run_id=cid, parent_run_id=rid)
                handler.on_chain_end({}, run_id=rid)
        asyncio.run(run())
        agents = _find_spans(span_exporter, "invoke_agent omni_agent")
        assert len(agents) == 1
        # the chat is parented under that one agent span (same trace)
        chat = _find_span(span_exporter, "chat gpt-5")
        assert chat.parent is not None

    def test_on_chain_end_does_not_end_manual_span(self, sdk: StructSDK, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        """on_chain_end must NOT end the manual struct.agent() span.

        The manual span is owned by core.py's _AgentContext.__aexit__.
        When on_chain_end fires (LangChain chain finishes), the manual span
        should remain open — it must only export after the `async with` block exits.
        """
        import asyncio
        async def run() -> None:
            async with sdk.agent(name="omni_agent", session_id="S"):
                rid = uuid.uuid4()
                handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                                       run_id=rid, name="omni_agent")
                handler.on_chain_end({}, run_id=rid)
                # At this point the chain ended but we're still inside struct.agent().
                # The manual span must NOT have been exported yet.
                assert _find_spans(span_exporter, "invoke_agent omni_agent") == [], (
                    "manual span was ended by on_chain_end — it should be owned by struct.agent()"
                )
            # Now the async with block has exited; _AgentContext ends the manual span.
            # Exactly ONE invoke_agent span should now be exported.
        asyncio.run(run())
        agents = _find_spans(span_exporter, "invoke_agent omni_agent")
        assert len(agents) == 1, f"expected 1 invoke_agent span after context exit, got {len(agents)}"


class TestRetriever:
    def test_retrieval_span(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        handler.on_retriever_start(
            _serialized("Chroma"), "what is x?", run_id=run_id, name="vector-search",
        )
        handler.on_retriever_end([MagicMock(), MagicMock(), MagicMock()], run_id=run_id)
        span = _find_span(span_exporter, "retrieval vector-search")
        assert span.attributes["gen_ai.data_source.id"] == "vector-search"
        assert span.attributes["gen_ai.retrieval.documents"] == 3


# ---------------------------------------------------------------------------
# OTel suppression key — replaces _current_langchain_chat_span enrich contextvar
# ---------------------------------------------------------------------------


class TestChatSuppression:
    def test_genai_suppressed_during_chat(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        from struct_sdk.core import is_genai_suppressed
        run = uuid.uuid4()
        handler.on_chat_model_start(_serialized("ChatAnthropic"), [[]], run_id=run,
                                    invocation_params={"model": "claude-x"})
        assert is_genai_suppressed() is True   # provider patch would skip here
        handler.on_llm_end(_fake_llm_response("hi"), run_id=run)
        assert is_genai_suppressed() is False   # reset cleanly, no exception
        assert len(_find_spans(span_exporter, "chat claude-x")) == 1

    def test_provider_id_wins_over_run_id(
        self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter
    ) -> None:
        """gen_ai.response.id must be the provider message id (msg_…), not the
        LangChain run id (run-…).  ChatAnthropic places the real provider id in
        response_metadata["id"] while message.id is the LangChain run UUID.
        Regression guard for the SUPPRESSION path (Task 4): without enrich, the
        old sourcing order (`message.id or resp_meta.get("id")`) would write the
        run id into gen_ai.response.id. The fix reverses the preference so the
        provider id is used first, and the run id is preserved as langchain.run.id.
        """
        run = uuid.uuid4()
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="hello")]],
            run_id=run,
            invocation_params={"model": "claude-x"},
        )
        # Simulate the AIMessage that ChatAnthropic produces: message.id is the
        # LangChain run id, but response_metadata["id"] is the provider id.
        ai_msg = _make_message(
            "AIMessage",
            content="world",
            id="run-lc-uuid-abc",
            response_metadata={
                "id": "msg_REAL_PROVIDER_ID",
                "model": "claude-x",
                "stop_reason": "end_turn",
            },
        )
        handler.on_llm_end(_make_llm_result(ai_msg), run_id=run)
        span = _find_span(span_exporter, "chat claude-x")
        # Provider id must be the fingerprint.
        assert span.attributes.get("gen_ai.response.id") == "msg_REAL_PROVIDER_ID"
        # Keep the original run ID so the span can be matched to the LangChain run.
        assert span.attributes.get("langchain.run.id") == "run-lc-uuid-abc"


# ---------------------------------------------------------------------------
# The app's own callbacks
# ---------------------------------------------------------------------------


class TestAppsOwnCallbacks:
    @pytest.mark.asyncio
    @pytest.mark.parametrize("how", ["invoke", "stream", "ainvoke", "astream", "agenerate"])
    @pytest.mark.parametrize("kinds", [["sync"], ["async"], ["sync", "async"], ["sync", "inline"], ["inline"]])
    async def test_a_text_model_runs_the_apps_callbacks_as_without_struct(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter, kinds: list[str], how: str
    ) -> None:
        # AsyncCallbackManager.on_llm_start skips the ordinary handlers once there is an
        # inline one, and Struct's is inline.
        pytest.importorskip("langchain_core")
        from langchain_core.language_models import FakeListLLM
        from struct_sdk.langchain import get_langchain_handler, patch, unpatch

        async def callbacks_that_run() -> list[tuple[str, str]]:
            ran: list[tuple[str, str]] = []
            model = FakeListLLM(responses=["ok"])
            config: Any = {"callbacks": [_callbacks(kind, ran) for kind in kinds], "metadata": {"thread_id": "a-thread"}}
            if how == "invoke":
                model.invoke("hi", config)
            elif how == "stream":
                list(model.stream("hi", config))
            elif how == "ainvoke":
                await model.ainvoke("hi", config)
            elif how == "astream":
                async for _ in model.astream("hi", config):
                    pass
            else:
                await model.agenerate(["a", "b"], **config)
            return sorted(ran)

        unpatch()
        without_struct = await callbacks_that_run()
        patch(sdk)
        try:
            assert await callbacks_that_run() == without_struct
            assert get_langchain_handler()._runs == {}  # type: ignore[union-attr]
        finally:
            unpatch()
        sessions = [span.attributes["gen_ai.conversation.id"] for span in _find_spans(span_exporter, "chat ")]
        assert sessions == ["a-thread"] * (2 if how == "agenerate" else 1)

    @pytest.mark.asyncio
    async def test_a_text_model_call_the_app_refuses_leaves_no_open_run(self, sdk: StructSDK) -> None:
        pytest.importorskip("langchain_core")
        from langchain_core.callbacks import BaseCallbackHandler
        from langchain_core.language_models import FakeListLLM
        from struct_sdk.langchain import get_langchain_handler, patch, unpatch

        class Guard(BaseCallbackHandler):
            raise_error = True

            def on_llm_start(self, *args: Any, **kwargs: Any) -> None:
                raise PermissionError("over budget")

        unpatch()
        patch(sdk)
        try:
            with pytest.raises(PermissionError):
                await FakeListLLM(responses=["ok"]).ainvoke("hi", {"callbacks": [Guard()]})
            assert get_langchain_handler()._runs == {}  # type: ignore[union-attr]
        finally:
            unpatch()

    @pytest.mark.asyncio
    @pytest.mark.parametrize("fails", ["the model", "the caller"])
    @pytest.mark.parametrize("how", ["agenerate", "astream"])
    async def test_a_text_model_call_that_fails_or_is_cancelled_ends_every_run(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter, how: str, fails: str
    ) -> None:
        pytest.importorskip("langchain_core")
        from langchain_core.language_models import FakeListLLM
        from langchain_core.outputs import GenerationChunk
        from struct_sdk.langchain import get_langchain_handler, patch, unpatch

        async def break_off() -> None:
            if fails == "the model":
                raise ConnectionError("cut off")
            asyncio.current_task().cancel()  # type: ignore[union-attr]
            await asyncio.sleep(0)

        class Model(FakeListLLM):
            async def _acall(self, *args: Any, **kwargs: Any) -> str:
                await break_off()
                return "never"

            async def _astream(self, *args: Any, **kwargs: Any) -> Any:
                yield GenerationChunk(text="o")
                await break_off()

        ran: list[tuple[str, str]] = []
        config: Any = {"callbacks": [_callbacks("sync", ran)]}
        unpatch()
        patch(sdk)
        try:
            with pytest.raises(ConnectionError if fails == "the model" else asyncio.CancelledError):
                if how == "agenerate":
                    await Model(responses=["ok"]).agenerate(["a", "b"], **config)
                else:
                    async for _ in Model(responses=["ok"]).astream("hi", config):
                        pass
            assert get_langchain_handler()._runs == {}  # type: ignore[union-attr]
        finally:
            unpatch()
        chats = _find_spans(span_exporter, "chat ")
        assert len(chats) == len(ran) == (2 if how == "agenerate" else 1)
        assert all(span.status.status_code is StatusCode.ERROR for span in chats)

    @pytest.mark.asyncio
    @pytest.mark.parametrize("logger", ["struct_sdk", ""], ids=["struct's log", "every log"])
    async def test_a_text_model_answers_when_struct_and_the_apps_logging_fail(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, logger: str
    ) -> None:
        pytest.importorskip("langchain_core")
        from langchain_core.language_models import FakeListLLM
        from struct_sdk.langchain import get_langchain_handler, patch, unpatch

        class BrokenLog(logging.Handler):
            def emit(self, record: logging.LogRecord) -> None:
                raise RuntimeError("the app's log is broken")

        ran: list[tuple[str, str]] = []
        broken = BrokenLog()
        unpatch()
        patch(sdk)
        monkeypatch.setattr(get_langchain_handler(), "_tracer", None)
        monkeypatch.setattr(logging.getLogger("struct_sdk"), "level", logging.DEBUG)
        logging.getLogger(logger).addHandler(broken)
        try:
            answer = await FakeListLLM(responses=["ok"]).ainvoke("hi", {"callbacks": [_callbacks("sync", ran)]})
        finally:
            logging.getLogger(logger).removeHandler(broken)
            unpatch()
        assert answer == "ok"
        assert ran == [("sync", "on_llm_start"), ("sync", "on_llm_end")]

    @pytest.mark.asyncio
    async def test_a_text_model_call_struct_is_told_to_ignore_leaves_no_open_run(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        pytest.importorskip("langchain_core")
        from langchain_core.language_models import FakeListLLM
        from struct_sdk.langchain import get_langchain_handler, patch, unpatch

        ran: list[tuple[str, str]] = []
        monkeypatch.setattr(StructCallbackHandler, "ignore_llm", True)
        unpatch()
        patch(sdk)
        try:
            await FakeListLLM(responses=["ok"]).ainvoke("hi", {"callbacks": [_callbacks("sync", ran)]})
            assert get_langchain_handler()._runs == {}  # type: ignore[union-attr]
        finally:
            unpatch()
        assert ran == [("sync", "on_llm_start"), ("sync", "on_llm_end")]
        assert _find_spans(span_exporter, "chat ") == []

    @pytest.mark.asyncio
    @pytest.mark.parametrize("attached_to", ["call", "model"])
    @pytest.mark.parametrize("inline", [False, True])
    async def test_a_text_models_span_leaves_out_the_apps_start_callbacks(
        self, sdk: StructSDK, span_exporter: InMemorySpanExporter, inline: bool, attached_to: str
    ) -> None:
        pytest.importorskip("langchain_core")
        from langchain_core.callbacks import AsyncCallbackHandler
        from langchain_core.language_models import FakeListLLM
        from struct_sdk.langchain import patch, unpatch

        finished = []

        class Slow(AsyncCallbackHandler):
            run_inline = inline

            async def on_llm_start(self, *args: Any, **kwargs: Any) -> None:
                await asyncio.sleep(0.01)
                finished.append(time.time_ns())

        handlers: Any = {attached_to: [Slow()]}
        unpatch()
        patch(sdk)
        try:
            model = FakeListLLM(responses=["ok"], callbacks=handlers.get("model"))
            await model.agenerate(["a", "b"], callbacks=handlers.get("call"))
        finally:
            unpatch()
        started = sorted(span.start_time for span in _find_spans(span_exporter, "chat "))
        left_out = [start >= end for start, end in zip(started, sorted(finished), strict=True)]
        # LangChain runs inline handlers one after another, and the model's come after Struct's.
        assert left_out == [not inline or attached_to == "call"] * 2


def _callbacks(kind: str, ran: list[tuple[str, str]]) -> Any:
    """An app's handler that notes which of its callbacks LangChain ran."""
    from langchain_core.callbacks import AsyncCallbackHandler, BaseCallbackHandler

    class Sync(BaseCallbackHandler):
        run_inline = kind == "inline"

        def on_llm_start(self, *args: Any, **kwargs: Any) -> None:
            ran.append((kind, "on_llm_start"))

        def on_llm_end(self, *args: Any, **kwargs: Any) -> None:
            ran.append((kind, "on_llm_end"))

    class Async(AsyncCallbackHandler):
        async def on_llm_start(self, *args: Any, **kwargs: Any) -> None:
            ran.append((kind, "on_llm_start"))

        async def on_llm_end(self, *args: Any, **kwargs: Any) -> None:
            ran.append((kind, "on_llm_end"))

    return Async() if kind == "async" else Sync()


# ---------------------------------------------------------------------------
# Handler registration de-dup (inheritable vs local)
# ---------------------------------------------------------------------------


class TestScopeVersion:
    def test_spans_carry_scope_version(self, handler: StructCallbackHandler, span_exporter: InMemorySpanExporter) -> None:
        run = uuid.uuid4()
        handler.on_chain_start(_serialized("CompiledStateGraph"), {"messages": []},
                               run_id=run, name="omni")
        handler.on_chain_end({}, run_id=run)
        span = _find_span(span_exporter, "invoke_agent omni")
        assert span.instrumentation_scope.version not in (None, "")


class TestHandlerRegistrationDedup:
    def test_struct_handler_not_duplicated_across_lists(self, sdk: StructSDK) -> None:
        """_strip_struct must remove a DISTINCT struct handler from local_callbacks.

        The original test used the singleton get_langchain_handler() in both the
        inheritable slot (injected by our configure wrapper) and local_callbacks.
        LangChain's add_handler identity-dedups the same object, so the old test
        passed even without _strip_struct — it had no RED phase.

        The real duplication only fires when a DIFFERENT StructCallbackHandler
        instance (also name == "struct") appears in local_callbacks.  Two distinct
        objects bypass LangChain's identity check; without _strip_struct both land
        on the CallbackManager (2 handlers); with _strip_struct only the injected
        inheritable copy survives (1 handler).

        RED evidence: temporarily removing the ``local_callbacks = _strip_struct(
        local_callbacks)`` line from the configure wrapper leaves two distinct
        StructCallbackHandler objects on cm.handlers — the inheritable one injected
        by _inject_handler and the second_handler passed as local_callbacks.
        Both share name == "struct" but are different objects so LangChain's
        identity check does not deduplicate them.  The assertion ``== 1`` then
        fails with ``AssertionError: assert 2 == 1``.
        """
        # This one genuinely exercises LangChain's real CallbackManager.configure
        # dedup, so it needs langchain installed — skip where the optional extra
        # isn't present (default CI), unlike the rest of this suite.
        pytest.importorskip("langchain_core")
        from langchain_core.callbacks.manager import CallbackManager
        from struct_sdk.langchain import patch, unpatch

        # Ensure patch() is active so the configure wrapper (_strip_struct) is installed.
        patch(sdk)
        try:
            # Build a SECOND, DISTINCT StructCallbackHandler — same name == "struct"
            # but a different object from the singleton that patch() injected as
            # inheritable. This is the shape that triggers the real duplication bug.
            second_handler = StructCallbackHandler(
                sdk,
                sdk.get_tracer("struct-sdk-langchain"),
                sdk.get_logger("struct-sdk-langchain") if sdk.emit_events else None,
            )
            # Sanity: confirm it's genuinely a different object from the active handler
            from struct_sdk.langchain import get_langchain_handler
            assert second_handler is not get_langchain_handler(), (
                "second_handler must be a distinct object to exercise the real dedup path"
            )

            cm = CallbackManager.configure(inheritable_callbacks=None, local_callbacks=[second_handler])
            struct_handlers = [x for x in cm.handlers if getattr(x, "name", None) == "struct"]
            assert len(struct_handlers) == 1, (
                f"expected exactly 1 struct handler, got {len(struct_handlers)}; "
                "_strip_struct did not remove the local duplicate"
            )
        finally:
            unpatch()

    def test_configure_survives_hostile_handler_name_getter(self, sdk: StructSDK) -> None:
        """Our handler injection/stripping must NEVER break the host's configure().

        CallbackManager.configure runs on the host's invoke/stream/batch path and,
        unlike the on_* callbacks, has no ``raise_error=False`` net. _strip_struct /
        _inject_handler read ``h.name`` on host-owned callback objects via
        ``getattr(h, "name", None)``, which swallows ONLY AttributeError — a name
        getter raising anything else would abort a host call that LangChain's own
        configure (which never reads ``.name``) would have completed.

        RED evidence: removing the try/except around the _inject_handler /
        _strip_struct pre-processing in the configure wrapper makes this raise
        RuntimeError out of ``CallbackManager.configure``. (TS parity: langchain.ts
        already guards this — self-audit round 5, FIX D.)
        """
        pytest.importorskip("langchain_core")
        from langchain_core.callbacks.base import BaseCallbackHandler
        from langchain_core.callbacks.manager import CallbackManager

        from struct_sdk.langchain import patch, unpatch

        class HostileHandler(BaseCallbackHandler):
            @property
            def name(self) -> str:  # type: ignore[override]
                raise RuntimeError("hostile name getter")

        patch(sdk)
        try:
            # Must NOT raise: our pre-processing degrades and the host configure runs.
            cm = CallbackManager.configure(
                inheritable_callbacks=None, local_callbacks=[HostileHandler()]
            )
            assert cm is not None
        finally:
            unpatch()


# ---------------------------------------------------------------------------
# Message-shape fixtures
# ---------------------------------------------------------------------------


def _make_message(cls_name: str, **kwargs: Any) -> Any:
    """Build a dummy LangChain message object with the expected class name."""
    attrs = {
        "content": kwargs.get("content", ""),
        "tool_calls": kwargs.get("tool_calls", []),
        "usage_metadata": kwargs.get("usage_metadata", {}),
        "response_metadata": kwargs.get("response_metadata", {}),
        "tool_call_id": kwargs.get("tool_call_id", ""),
        "id": kwargs.get("id", None),
    }
    klass = type(cls_name, (), {})
    m = klass()
    for k, v in attrs.items():
        setattr(m, k, v)
    return m


def _make_llm_result(message: Any) -> Any:
    """Build a dummy LLMResult with one ChatGeneration carrying `message`."""
    gen = MagicMock()
    gen.message = message
    gen.text = getattr(message, "content", "")
    result = MagicMock()
    result.generations = [[gen]]
    result.llm_output = None
    return result
