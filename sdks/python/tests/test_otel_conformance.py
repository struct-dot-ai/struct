"""OTel GenAI spec conformance tests.

Asserts that every emitter in the SDK produces spans (and log events) that
conform to the OTel GenAI semantic-conventions required attribute set.

No network calls — all OTel providers are in-memory.

Coverage
--------
- chat span via LangChain handler (gen_ai.operation.name, gen_ai.provider.name,
  gen_ai.request.model, span name)
- execute_tool span via LangChain handler (gen_ai.operation.name, gen_ai.tool.name,
  span name)
- invoke_agent span via manual struct.agent() (gen_ai.operation.name,
  gen_ai.agent.name, span name)
- Log-event attribute conformance: provider events carry gen_ai.provider.name and
  do NOT carry the deprecated gen_ai.system key (C1 fix lock-in). Both the
  LangChain and native-Anthropic emitters are exercised.
"""

from __future__ import annotations

import threading
import uuid
from typing import Any, Sequence
from unittest.mock import MagicMock

import pytest
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
)
from struct_sdk.langchain import StructCallbackHandler


# ---------------------------------------------------------------------------
# Helpers shared with test_langchain.py (reproduced here to keep this file
# self-contained — no cross-test imports).
# ---------------------------------------------------------------------------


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


def _serialized(class_name: str, module_path: str = "langchain_core") -> dict[str, Any]:
    return {"lc": 1, "type": "constructor", "id": [module_path, class_name]}


def _make_message(cls_name: str, **kwargs: Any) -> Any:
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
    gen = MagicMock()
    gen.message = message
    gen.text = getattr(message, "content", "")
    result = MagicMock()
    result.generations = [[gen]]
    result.llm_output = None
    return result


def _find_spans(exporter: _InMemorySpanExporter, prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _find_span(exporter: _InMemorySpanExporter, prefix: str) -> ReadableSpan:
    spans = _find_spans(exporter, prefix)
    assert spans, f"no span matched prefix {prefix!r}"
    return spans[0]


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
def sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> StructSDK:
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


# ---------------------------------------------------------------------------
# Span conformance: required attributes per operation type
# ---------------------------------------------------------------------------


class TestChatSpanConformance:
    """chat span — required attributes per OTel GenAI spec."""

    def test_langchain_chat_span_required_attrs(
        self,
        handler: StructCallbackHandler,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        run_id = uuid.uuid4()
        model = "claude-3-5-sonnet"
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="hello")]],
            run_id=run_id,
            invocation_params={"model": model},
        )
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="world")),
            run_id=run_id,
        )

        span = _find_span(span_exporter, f"chat {model}")
        assert span.name == f"chat {model}", "span name must be 'chat <model>'"
        assert span.attributes["gen_ai.operation.name"] == "chat"
        assert span.attributes["gen_ai.provider.name"] == "anthropic"
        assert span.attributes["gen_ai.request.model"] == model


class TestStructuredOutputDetection:
    """C3/C4: with_structured_output forces a tool_choice ({type:tool,name:X});
    the model emits a tool_call X that is NEVER executed (LangChain parses it into
    the Pydantic object). That forced-tool call is structured output, not an
    agentic tool call — mark gen_ai.output.type=json and do NOT register it as a
    pending tool-call (which is what makes it a dangling 'tool with no execution'
    in the waterfall). Grounded in a real ChatAnthropic.with_structured_output
    probe: tool_choice={"type":"tool","name":"AnalysisRequest"}, tools=[that]."""

    def test_forced_tool_structured_output_marked_json_not_dangling(
        self, handler: StructCallbackHandler, span_exporter: _InMemorySpanExporter
    ) -> None:
        run_id = uuid.uuid4()
        model = "claude-sonnet-4-5"
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="analyze")]],
            run_id=run_id,
            invocation_params={
                "model": model,
                "tools": [{"name": "AnalysisRequest"}],
                "tool_choice": {"type": "tool", "name": "AnalysisRequest"},
            },
        )
        handler.on_llm_end(
            _make_llm_result(_make_message(
                "AIMessage",
                tool_calls=[{"name": "AnalysisRequest",
                             "args": {"summary": "x", "score": 1},
                             "id": "toolu_struct", "type": "tool_call"}],
            )),
            run_id=run_id,
        )
        span = _find_span(span_exporter, f"chat {model}")
        assert span.attributes.get("gen_ai.output.type") == "json", (
            "a forced-tool_choice extraction must mark the chat output as structured (json)"
        )
        from struct_sdk.core import _pending_tool_calls
        pending = _pending_tool_calls.get() or {}
        assert "AnalysisRequest" not in pending, (
            "structured-output tool_call must NOT be registered as a pending tool-call "
            "(nothing executes it → would dangle in the waterfall)"
        )

    def test_real_tool_call_is_not_structured_output(
        self, handler: StructCallbackHandler, span_exporter: _InMemorySpanExporter
    ) -> None:
        # No forced tool_choice → a genuine agentic tool call: output.type is NOT
        # json, and the call IS registered as pending so its execute_tool links.
        run_id = uuid.uuid4()
        model = "claude-3-5-haiku"
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="search the web")]],
            run_id=run_id,
            invocation_params={"model": model},
        )
        handler.on_llm_end(
            _make_llm_result(_make_message(
                "AIMessage",
                tool_calls=[{"name": "web_search", "args": {"q": "x"},
                             "id": "toolu_real", "type": "tool_call"}],
            )),
            run_id=run_id,
        )
        span = _find_span(span_exporter, f"chat {model}")
        assert span.attributes.get("gen_ai.output.type") != "json"
        from struct_sdk.core import _pending_tool_calls
        pending = _pending_tool_calls.get() or {}
        assert "web_search" in pending


class TestExecuteToolSpanConformance:
    """execute_tool span — required attributes per OTel GenAI spec."""

    def test_langchain_tool_span_required_attrs(
        self,
        handler: StructCallbackHandler,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        run_id = uuid.uuid4()
        tool_name = "web_search"
        handler.on_tool_start(
            _serialized(tool_name),
            "query=hello",
            run_id=run_id,
            name=tool_name,
        )
        handler.on_tool_end("result", run_id=run_id)

        span = _find_span(span_exporter, f"execute_tool {tool_name}")
        assert span.name == f"execute_tool {tool_name}", "span name must be 'execute_tool <tool>'"
        assert span.attributes["gen_ai.operation.name"] == "execute_tool"
        assert span.attributes["gen_ai.tool.name"] == tool_name

    def test_orphan_run_is_session_less_not_fabricated(
        self,
        handler: StructCallbackHandler,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        # A standalone LangChain tool/chat run — no parent, no thread_id metadata,
        # no struct.agent scope (the prefetch ``.ainvoke()`` shape) — must
        # NOT fabricate a gen_ai.conversation.id. A fabricated per-run uuid makes
        # each orphan render as its own degenerate "session"; leaving it unset lets
        # the backend group session-less spans by trace instead. (Spec: never
        # fabricate gen_ai.conversation.id.)
        run_id = uuid.uuid4()
        handler.on_tool_start(
            _serialized("get_all_module_selectors"), "module_type=hero",
            run_id=run_id, name="get_all_module_selectors",
        )
        handler.on_tool_end("result", run_id=run_id)
        span = _find_span(span_exporter, "execute_tool get_all_module_selectors")
        assert "gen_ai.conversation.id" not in span.attributes, (
            "orphan tool run fabricated a session id: "
            f"{span.attributes.get('gen_ai.conversation.id')}"
        )

    def test_manual_tool_span_required_attrs(
        self,
        sdk: StructSDK,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        tool_name = "my_tool"
        with sdk.tool(name=tool_name):
            pass

        span = _find_span(span_exporter, f"execute_tool {tool_name}")
        assert span.name == f"execute_tool {tool_name}", "span name must be 'execute_tool <tool>'"
        assert span.attributes["gen_ai.operation.name"] == "execute_tool"
        assert span.attributes["gen_ai.tool.name"] == tool_name


class TestInvokeAgentSpanConformance:
    """invoke_agent span — required attributes per OTel GenAI spec."""

    def test_manual_agent_span_required_attrs(
        self,
        sdk: StructSDK,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        agent_name = "my_agent"
        with sdk.agent(name=agent_name):
            pass

        span = _find_span(span_exporter, f"invoke_agent {agent_name}")
        assert span.name == f"invoke_agent {agent_name}", "span name must be 'invoke_agent <name>'"
        assert span.attributes["gen_ai.operation.name"] == "invoke_agent"
        assert span.attributes["gen_ai.agent.name"] == agent_name

    def test_langchain_agent_span_required_attrs(
        self,
        handler: StructCallbackHandler,
        span_exporter: _InMemorySpanExporter,
    ) -> None:
        run_id = uuid.uuid4()
        agent_name = "Orchestrator"
        handler.on_chain_start(
            _serialized("CompiledStateGraph"),
            {"messages": []},
            run_id=run_id,
            name=agent_name,
        )
        handler.on_chain_end({}, run_id=run_id)

        span = _find_span(span_exporter, f"invoke_agent {agent_name}")
        assert span.name == f"invoke_agent {agent_name}"
        assert span.attributes["gen_ai.operation.name"] == "invoke_agent"
        assert span.attributes["gen_ai.agent.name"] == agent_name


# ---------------------------------------------------------------------------
# C1 fix: log events must use gen_ai.provider.name, not gen_ai.system
# ---------------------------------------------------------------------------


class TestLogEventProviderKey:
    """Lock in the C1 fix: log events carry gen_ai.provider.name, not gen_ai.system.

    Covers both the LangChain handler path and the native-Anthropic
    ``messages.create`` path (the per-call operation.details event).
    """

    def test_langchain_message_events_use_provider_name_not_system(
        self,
        handler: StructCallbackHandler,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        """The operation.details event of a LangChain chat model call."""
        run_id = uuid.uuid4()
        # No parent agent span: the call is session-less. on_chat_model_start
        # buffers the input content whenever emit_events is True.
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="ping")]],
            run_id=run_id,
            invocation_params={"model": "claude-3-5-sonnet"},
        )
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="pong")),
            run_id=run_id,
        )

        records = log_exporter.get_finished_logs()
        assert records, "expected at least one log event"

        for record in records:
            attrs = dict(record.log_record.attributes or {})
            event_name = attrs.get("event.name", "")
            assert "gen_ai.provider.name" in attrs, (
                f"log event {event_name!r} missing gen_ai.provider.name"
            )
            assert "gen_ai.system" not in attrs, (
                f"log event {event_name!r} carries deprecated gen_ai.system "
                f"(C1 regression: should have been replaced with gen_ai.provider.name)"
            )
            # This run is an orphan chat (no parent agent, no thread_id, no
            # struct.agent) → session-less. The log event must OMIT
            # gen_ai.conversation.id (never a fabricated uuid, never a null
            # attribute), mirroring the span-side de-fabrication.
            assert "gen_ai.conversation.id" not in attrs, (
                f"orphan log event {event_name!r} carries a fabricated "
                f"conversation.id: {attrs.get('gen_ai.conversation.id')!r}"
            )

    def test_anthropic_message_events_use_provider_name_not_system(
        self,
        sdk: StructSDK,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        """The operation.details event of a native Anthropic ``messages.create``."""
        from struct_sdk.anthropic import _wrap_create
        from tests.mock_anthropic import MockAnthropicResponse

        choice_block = MagicMock()
        choice_block.type = "text"
        choice_block.text = "hi"
        response = MockAnthropicResponse(content=[choice_block])
        create = _wrap_create(
            lambda **kwargs: response,
            sdk.get_tracer("struct-sdk-anthropic"),
            sdk,
            sdk.get_logger("struct-sdk-anthropic"),
            is_async=False,
        )
        create(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hello"}])

        records = log_exporter.get_finished_logs()
        assert len(records) == 1, "expected one operation.details event per call"
        attrs = dict(records[0].log_record.attributes or {})
        assert attrs["event.name"] == "gen_ai.client.inference.operation.details"
        assert attrs["gen_ai.provider.name"] == "anthropic"
        assert "gen_ai.system" not in attrs, (
            "anthropic log event carries deprecated gen_ai.system "
            "(C1 regression: should have been replaced with gen_ai.provider.name)"
        )
        # No struct.agent scope: no fabricated conversation id.
        assert "gen_ai.conversation.id" not in attrs


class TestToolResultIsErrorParts:
    """tool_result is_error flag preserved in parts only when strictly bool True."""

    def test_dict_tool_result_is_error_preserved(self) -> None:
        from struct_sdk.anthropic import _content_to_parts

        parts = _content_to_parts([
            {
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": "entity not found",
                "is_error": True,
            },
            {"type": "tool_result", "tool_use_id": "toolu_2", "content": "ok"},
        ])
        assert parts[0] == {
            "type": "tool_call_response",
            "id": "toolu_1",
            "response": "entity not found",
            "is_error": True,
        }
        # Absent (not False) when the block doesn't carry the flag:
        assert "is_error" not in parts[1]

    def test_sdk_object_tool_result_is_error_preserved(self) -> None:
        from types import SimpleNamespace

        from struct_sdk.anthropic import _content_to_parts

        block = SimpleNamespace(
            type="tool_result",
            tool_use_id="toolu_3",
            content="boom",
            is_error=True,
        )
        parts = _content_to_parts([block])
        assert parts[0]["is_error"] is True

    def test_truthy_nonbool_is_error_not_preserved(self) -> None:
        from struct_sdk.anthropic import _content_to_parts

        parts = _content_to_parts([
            {"type": "tool_result", "tool_use_id": "t", "content": "x", "is_error": "yes"}
        ])
        assert "is_error" not in parts[0]

    def test_hostile_dict_get_does_not_poison_message_capture(self) -> None:
        """A dict subclass whose ``get`` raises for is_error must not blow
        up _content_to_parts — the whole payload would be replaced with []."""
        from struct_sdk.anthropic import _content_to_parts

        class HostileDict(dict):
            def get(self, key, default=None):
                if key == "is_error":
                    raise RuntimeError("hostile get")
                return super().get(key, default)

        block = HostileDict(
            type="tool_result", tool_use_id="t1", content="the result"
        )
        parts = _content_to_parts([block])
        assert parts[0]["type"] == "tool_call_response"
        assert parts[0]["response"] == "the result"
        assert "is_error" not in parts[0]

    def test_hostile_object_property_does_not_poison_message_capture(self) -> None:
        """A raising ``is_error`` property on an SDK-object-shaped block is
        treated as absent while the response is retained."""
        from struct_sdk.anthropic import _content_to_parts

        class HostileBlock:
            type = "tool_result"
            tool_use_id = "t2"
            content = "kept"

            @property
            def is_error(self):
                raise RuntimeError("hostile property")

        parts = _content_to_parts([HostileBlock()])
        assert parts[0]["type"] == "tool_call_response"
        assert parts[0]["response"] == "kept"
        assert "is_error" not in parts[0]
