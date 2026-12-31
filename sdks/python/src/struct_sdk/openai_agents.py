"""OpenAI Agents SDK auto-instrumentation via the SDK's own ``TracingProcessor`` API.

The Agents SDK reports every run through its tracing layer: a trace per
``Runner.run`` (or per ``with trace(...)`` block) and spans for agents, model
calls, function tools and handoffs. Struct registers one processor next to the
host's (``add_trace_processor``; OpenAI's own trace upload keeps running) and
maps those callbacks to OTel GenAI spans:

- trace            -> ``invoke_agent {workflow name}`` (INTERNAL)
- agent span       -> ``invoke_agent {agent name}`` (INTERNAL), nested
- response span    -> ``chat {model}`` (CLIENT), Responses API models
- generation span  -> ``chat {model}`` (CLIENT), Chat Completions / LiteLLM models
- function span    -> ``execute_tool {tool name}`` (INTERNAL)
- handoff span     -> ``execute_tool transfer_to_{agent}`` (INTERNAL); a handoff
  is a tool call in the model's view
- task / turn / guardrail / custom / MCP-list spans: no span of their own;
  their children nest under the nearest mapped ancestor.

The workflow root is an ``invoke_agent`` rather than the spec's
``invoke_workflow``: Struct groups a user interaction by its top-level
``invoke_agent`` span, and the agents a run hands off between are siblings
under the trace, so an ``invoke_workflow`` root would split one run into a turn
per agent. The LangChain handler maps a LangGraph graph to ``invoke_agent`` for
the same reason. Under a ``struct.agent()`` scope the manual span owns the run
and no root is emitted (twin suppression, as for LangChain).

Ownership and context
---------------------
Spans are parented explicitly from the processor's own span map (the
LangChain handler's pattern), and the trace root nests under the host span
that is current when the trace starts. While a model span is open it is the
current OTel span with ``struct.suppress_genai`` set, so the OpenAI/Anthropic
patches emit no duplicate ``chat`` span and the HTTP call's own spans nest
under it. While a tool or handoff span is open it is the current span, as
under ``struct.tool()``, so the tool body's spans nest under it. Both detaches
are task-affinity-safe (``reset_genai``): skipped when the span ends on a
different asyncio task, which only an abandoned streamed model call does.

Content
-------
Content exists only when the Agents SDK records it
(``RunConfig.trace_include_sensitive_data`` /
``OPENAI_AGENTS_TRACE_INCLUDE_SENSITIVE_DATA``, on by default), and is then
routed by Struct's ``ContentCaptureMode`` exactly like the OpenAI patch: a
model call's input messages, system instructions, tool definitions and output
messages are built once and handed to ``record_content`` before its ``chat``
span ends, so they reach the call's one ``operation.details`` record in
``event_only``/``span_and_event`` and the ``chat`` span's attributes in
``span_only``/``span_and_event``. Tool arguments/results and the agent prompt
preview are span attributes in every mode but ``none``. Usage is recorded in
every mode.

When tracing is disabled in the Agents SDK (``OPENAI_AGENTS_DISABLE_TRACING``,
``RunConfig(tracing_disabled=True)``) it creates no spans, so Struct sees none.

Auto-applied by ``struct.init()`` when the ``openai-agents`` distribution
provides the importable ``agents`` package (a customer's own top-level
``agents`` package is never imported).
"""

from __future__ import annotations

import json
import os
import re
import threading
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Optional

from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    safe_json,
    span_error_description,
    stamp_provider_once,
    truncate_and_serialize,
)
from struct_sdk._logging import own_logger
from struct_sdk._operation_details import record_content
from struct_sdk.openai import _is_number

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.openai_agents")

_DISTRIBUTION = "openai-agents"
_MODULE = "agents"
_TRACER_NAME = "struct-sdk-openai-agents"
_OTHER_ERROR = "_OTHER"

_active_processor: Optional["StructTracingProcessor"] = None


def _provided_by_distribution() -> bool:
    """True when the importable top-level ``agents`` package is the one the
    ``openai-agents`` distribution installed. ``agents`` is a common name for an
    application's own package; finding the spec does not import it."""
    from importlib import metadata, util

    try:
        dist = metadata.distribution(_DISTRIBUTION)
        spec = util.find_spec(_MODULE)
    except Exception:  # noqa: BLE001 — a broken path entry means "not ours"
        return False
    if spec is None or not spec.origin:
        return False
    expected = os.path.realpath(str(dist.locate_file(f"{_MODULE}/__init__.py")))
    return os.path.realpath(spec.origin) == expected


def get_tracing_processor() -> Optional["StructTracingProcessor"]:
    """Struct's registered Agents processor, or None before ``struct.init()``.

    For apps that replace the Agents processor list after ``struct.init()``:
    ``set_trace_processors([my_processor, get_tracing_processor()])`` keeps
    Struct's spans.
    """
    return _active_processor


def patch(sdk: StructSDK) -> None:
    """Register Struct's processor with the Agents SDK. Raises ImportError when
    ``openai-agents`` is not installed."""
    global _active_processor

    if not _provided_by_distribution():
        raise ImportError("openai-agents is not installed")
    from agents.tracing import TracingProcessor, add_trace_processor

    if _active_processor is not None:
        return

    class RegisteredProcessor(StructTracingProcessor, TracingProcessor):
        """``StructTracingProcessor``, which must import without the Agents SDK, plus
        the Agents SDK's do-nothing default for every callback Struct has no use
        for. From 0.27.0 that SDK looks each one up on the processor's class and
        logs an error when it is missing."""

    # Python won't create a processor that lacks a required callback. If a later
    # release adds one, use the body it inherits rather than record no runs.
    RegisteredProcessor.__abstractmethods__ = frozenset()
    processor = RegisteredProcessor(
        sdk,
        sdk.get_tracer(_TRACER_NAME),
        sdk.get_logger(_TRACER_NAME) if sdk.emit_events else None,
    )
    add_trace_processor(processor)
    _active_processor = processor


def unpatch() -> None:
    """Remove Struct's processor, keeping every other registered processor."""
    global _active_processor

    processor = _active_processor
    _active_processor = None
    if processor is None:
        return
    try:
        from agents.tracing import get_trace_provider, set_trace_processors

        multi = getattr(get_trace_provider(), "_multi_processor", None)
        current = tuple(getattr(multi, "_processors", ()))
        set_trace_processors([p for p in current if p is not processor])
    except Exception:  # noqa: BLE001
        logger.debug("Failed to unregister the OpenAI Agents processor", exc_info=True)


# ---------------------------------------------------------------------------
# Processor state
# ---------------------------------------------------------------------------


@dataclass
class _Run:
    """One Agents trace."""

    # The root invoke_agent span we own, or None (twin-suppressed / failed).
    span: Optional[trace.Span]
    # What top-level children nest under: our root, the manual struct.agent()
    # span, or the host span current at trace start.
    parent: Optional[trace.Span]
    # Nearest invoke_agent for provider stamping and the prompt preview.
    agent: Optional[trace.Span]
    session_id: Optional[str]
    # Tool call ids from model outputs, by tool name, first in first out
    # (function spans carry no call id).
    pending_tool_calls: dict[str, list[str]] = field(default_factory=dict)
    # Open span ids in start order (a dict keeps insertion order): abandoned
    # spans unwind newest first, so each detach restores the context its own
    # attach saw.
    open_spans: dict[str, None] = field(default_factory=dict)
    failed: bool = False


@dataclass
class _Entry:
    """One Agents span."""

    trace_id: str
    kind: str  # "agent" | "chat" | "tool" | "pass"
    span: Optional[trace.Span]
    parent: Optional[trace.Span]
    agent: Optional[trace.Span]
    nests_under_root: bool = False
    # (token, task) of the context attached while this span is open.
    attached: Any = None


def _span_type(agents_span: Any) -> Optional[str]:
    return getattr(getattr(agents_span, "span_data", None), "type", None)


class StructTracingProcessor:
    """Agents SDK ``TracingProcessor`` that emits OTel GenAI spans.

    The Agents SDK calls processors synchronously and logs any exception they
    raise at ERROR, so every callback body runs under ``_safe``.
    """

    def __init__(self, sdk: StructSDK, tracer: trace.Tracer, otel_logger: Any) -> None:
        self._sdk = sdk
        self._tracer = tracer
        self._logger = otel_logger
        self._lock = threading.Lock()
        self._traces: dict[str, _Run] = {}
        self._spans: dict[str, _Entry] = {}

    # ── TracingProcessor interface ──────────────────────────────────────────

    def on_trace_start(self, trace: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: self._trace_start(trace), site="openai_agents.on_trace_start")

    def on_trace_end(self, trace: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: self._trace_end(trace), site="openai_agents.on_trace_end")

    def on_span_start(self, span: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: self._span_start(span), site="openai_agents.on_span_start")

    def on_span_end(self, span: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: self._span_end(span), site="openai_agents.on_span_end")

    def shutdown(self) -> None:
        from struct_sdk.core import _safe

        def sweep() -> None:
            with self._lock:
                trace_ids = list(self._traces)
            for trace_id in trace_ids:
                self._close_trace(trace_id)

        _safe(sweep, site="openai_agents.shutdown")

    def force_flush(self) -> None:
        # Struct's own batch processor exports on its schedule; an Agents flush
        # must not block on Struct's ingest.
        pass

    # ── Traces ──────────────────────────────────────────────────────────────

    def _trace_start(self, agents_trace: Any) -> None:
        from struct_sdk.core import _current_session_id, _manual_agent_active, _safe

        trace_id = getattr(agents_trace, "trace_id", None)
        if not trace_id:
            return
        with self._lock:
            if trace_id in self._traces:
                return
        manual = _manual_agent_active.get(None)
        session_id = _current_session_id.get(None) or _string(getattr(agents_trace, "group_id", None))
        if manual is not None:
            run = _Run(span=None, parent=manual, agent=manual, session_id=session_id)
        else:
            host = trace.get_current_span()
            run = _Run(span=None, parent=host, agent=None, session_id=session_id)
            name = _string(getattr(agents_trace, "name", None)) or "agent"

            def create() -> None:
                span = self._tracer.start_span(
                    f"invoke_agent {name}",
                    kind=trace.SpanKind.INTERNAL,
                    context=trace.set_span_in_context(host),
                )
                run.span = run.parent = run.agent = span

            _safe(create, site="openai_agents.trace_start.create_span")
            if run.span is not None:
                root = run.span

                def set_attrs() -> None:
                    root.set_attribute("gen_ai.operation.name", "invoke_agent")
                    root.set_attribute("gen_ai.agent.name", name)
                    if session_id:
                        root.set_attribute("gen_ai.conversation.id", session_id)

                _safe(set_attrs, site="openai_agents.trace_start.attrs")
        with self._lock:
            self._traces[trace_id] = run

    def _trace_end(self, agents_trace: Any) -> None:
        trace_id = getattr(agents_trace, "trace_id", None)
        if trace_id:
            self._close_trace(trace_id)

    def _adopt_trace(self, trace_id: str) -> _Run:
        """A span of a trace whose start this processor never saw (it was
        registered mid-trace): track the trace with no root span of its own, so
        its spans nest under the current span and end when the trace ends or at
        shutdown."""
        from struct_sdk.core import _current_session_id, _manual_agent_active

        manual = _manual_agent_active.get(None)
        run = _Run(
            span=None,
            parent=manual if manual is not None else trace.get_current_span(),
            agent=manual,
            session_id=_current_session_id.get(None),
        )
        with self._lock:
            return self._traces.setdefault(trace_id, run)

    def _close_trace(self, trace_id: str) -> None:
        from struct_sdk.core import _safe

        with self._lock:
            run = self._traces.pop(trace_id, None)
            leftovers = [
                self._spans.pop(span_id)
                for span_id in reversed(list(run.open_spans if run else ()))
                if span_id in self._spans
            ]
        for entry in leftovers:
            # A top-level agent that never finished means the run did not.
            if run is not None and entry.kind == "agent" and entry.nests_under_root:
                run.failed = True
            self._abandon(entry)
        if run is None or run.span is None:
            return
        root = run.span
        if run.failed:
            _safe(lambda: _mark_error(root, "agent run failed"), site="openai_agents.trace_end.status")
        else:
            _safe(lambda: root.set_status(StatusCode.OK), site="openai_agents.trace_end.status")
        _safe(root.end, site="openai_agents.trace_end.end")

    def _abandon(self, entry: _Entry) -> None:
        """End a span its trace outlived."""
        from struct_sdk.core import _safe, reset_genai

        if entry.attached is not None:
            _safe(lambda: reset_genai(entry.attached), site="openai_agents.abandon.detach")
        span = entry.span
        if span is None:
            return
        _safe(
            lambda: _mark_error(span, "span did not finish before its trace ended"),
            site="openai_agents.abandon.status",
        )
        _safe(span.end, site="openai_agents.abandon.end")

    # ── Spans ───────────────────────────────────────────────────────────────

    def _span_start(self, agents_span: Any) -> None:
        span_id = getattr(agents_span, "span_id", None)
        trace_id = getattr(agents_span, "trace_id", None)
        if not span_id or not trace_id:
            return
        with self._lock:
            run = self._traces.get(trace_id)
            parent_entry = self._spans.get(getattr(agents_span, "parent_id", None) or "")
        if run is None:
            run = self._adopt_trace(trace_id)
        if parent_entry is not None:
            parent, agent = parent_entry.parent, parent_entry.agent
        elif run is not None:
            parent, agent = run.parent, run.agent
        else:
            parent, agent = trace.get_current_span(), None
        nests_under_root = run is not None and parent is run.span and run.span is not None

        data = agents_span.span_data
        kind = {
            "agent": "agent",
            "response": "chat",
            "generation": "chat",
            "function": "tool",
            "handoff": "tool",
        }.get(_span_type(agents_span) or "", "pass")
        entry = _Entry(trace_id=trace_id, kind=kind, span=None, parent=parent, agent=agent)
        if kind == "agent":
            entry.nests_under_root = nests_under_root
            self._start_agent(entry, data, run)
        elif kind == "chat":
            self._start_chat(entry, data, run)
        elif kind == "tool":
            self._start_tool(entry, data, run)
        with self._lock:
            self._spans[span_id] = entry
            if run is not None:
                run.open_spans[span_id] = None

    def _span_end(self, agents_span: Any) -> None:
        from struct_sdk.core import _safe, reset_genai

        span_id = getattr(agents_span, "span_id", None)
        with self._lock:
            entry = self._spans.pop(span_id or "", None)
            run = self._traces.get(entry.trace_id) if entry is not None else None
            if run is not None:
                run.open_spans.pop(span_id or "", None)
        if entry is None:
            return
        # Detach before any telemetry work (task-safe: skipped on a foreign task).
        if entry.attached is not None:
            pair = entry.attached
            _safe(lambda: reset_genai(pair), site="openai_agents.span_end.detach")
        span = entry.span
        if span is None:
            return
        data = agents_span.span_data
        tool_error = False
        if entry.kind == "chat":
            _safe(lambda: self._finish_chat(span, entry, data, run), site="openai_agents.chat.finish")
        elif entry.kind == "tool":

            def finish_tool() -> None:
                nonlocal tool_error
                tool_error = self._finish_tool(span, data, run)

            _safe(finish_tool, site="openai_agents.tool.finish")

        error = getattr(agents_span, "error", None)
        if error:
            message = _string(error.get("message") if isinstance(error, dict) else None) or "error"
            # The Agents SDK's error message can quote tool input: span text only in
            # span-content modes.
            _safe(
                lambda: _mark_error(span, span_error_description(self._sdk, message, "error")),
                site="openai_agents.span_end.error",
            )
            if entry.kind == "agent" and entry.nests_under_root and run is not None:
                run.failed = True
        elif tool_error:
            _safe(lambda: span.set_attribute("error.type", "tool_error"), site="openai_agents.tool.error_type")
            _safe(
                lambda: span.set_status(StatusCode.ERROR, "tool returned is_error=true"),
                site="openai_agents.tool.error_status",
            )
        else:
            _safe(lambda: span.set_status(StatusCode.OK), site="openai_agents.span_end.ok")
        _safe(span.end, site="openai_agents.span_end.end")

    # ── Agent spans ─────────────────────────────────────────────────────────

    def _start_agent(self, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        from struct_sdk.core import _safe

        name = _string(getattr(data, "name", None)) or "agent"
        span = self._start_span(f"invoke_agent {name}", trace.SpanKind.INTERNAL, entry.parent)
        if span is None:
            return
        entry.span = entry.parent = entry.agent = span
        session_id = run.session_id if run is not None else None

        def set_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", "invoke_agent")
            span.set_attribute("gen_ai.agent.name", name)
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)

        _safe(set_attrs, site="openai_agents.agent.attrs")

    # ── Model spans ─────────────────────────────────────────────────────────

    def _start_chat(self, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        from struct_sdk.core import _safe

        is_generation = getattr(data, "type", None) == "generation"
        model = _string(getattr(data, "model", None)) if is_generation else None
        config = _mapping(getattr(data, "model_config", None)) if is_generation else {}
        provider = _generation_provider(model, config) if is_generation else "openai"
        # Detection => propagation before any child telemetry.
        _safe(lambda: self._stamp_provider(entry, run, provider), site="openai_agents.chat.stamp_provider")

        span = self._start_span(f"chat {model}" if model else "chat", trace.SpanKind.CLIENT, entry.parent)
        if span is None:
            return
        entry.span = entry.parent = span
        session_id = run.session_id if run is not None else None

        def set_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", "chat")
            span.set_attribute("gen_ai.provider.name", provider)
            if model:
                span.set_attribute("gen_ai.request.model", model)
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            _set_request_attrs(span, config)

        _safe(set_attrs, site="openai_agents.chat.attrs")
        # This processor owns the chat span: the provider patches must not emit
        # a second one for the HTTP call made inside it, and that call's own
        # spans (full-app HTTP client spans) nest under it.
        entry.attached = _attach(span, suppress_genai=True)

    def _stamp_provider(self, entry: _Entry, run: Optional[_Run], provider: str) -> None:
        stamp_provider_once(entry.agent, provider)
        if run is not None and run.agent is not entry.agent:
            stamp_provider_once(run.agent, provider)

    def _finish_chat(self, span: trace.Span, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        # Runs before the span ends, so the content recorded here reaches the
        # call's operation.details record, which takes its session from the span.
        if getattr(data, "type", None) == "response":
            self._finish_response(span, entry, data, run)
        else:
            self._finish_generation(span, entry, data, run)

    def _finish_response(self, span: trace.Span, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        from struct_sdk import openai as oa
        from struct_sdk.core import _safe

        sdk = self._sdk
        provider = "openai"
        response = getattr(data, "response", None)
        if response is None:
            _set_usage(span, _mapping(getattr(data, "usage", None)))
            response_id = _string(getattr(data, "_response_id", None))
            if response_id:
                span.set_attribute("gen_ai.response.id", response_id)
            return

        model = _string(getattr(response, "model", None))
        # The span is named by the requested model, which the OpenAI patch
        # records at call time (the Agents span does not carry it); the
        # response's resolved model names it only when that is missing.
        attributes = getattr(span, "attributes", None) or {}
        if model and not attributes.get("gen_ai.request.model"):
            _safe(lambda: span.update_name(f"chat {model}"), site="openai_agents.response.name")
        _set_request_attrs(
            span,
            {
                "temperature": getattr(response, "temperature", None),
                "top_p": getattr(response, "top_p", None),
                "max_tokens": getattr(response, "max_output_tokens", None),
            },
        )
        input_items = getattr(data, "input", None)
        instructions = getattr(response, "instructions", None)
        # Content: on the span and/or the call's operation.details record.
        if sdk.capture_content:
            if input_items is not None:
                record_content(sdk, span, "gen_ai.input.messages", oa._to_input_messages(input_items))
            if instructions:
                record_content(sdk, span, "gen_ai.system_instructions", oa._to_system_instructions(instructions))
            tools = getattr(response, "tools", None)
            if tools:
                record_content(sdk, span, "gen_ai.tool.definitions", safe_json([_plain(t) for t in tools]))
            self._preview_prompt(entry, run, oa._last_user_parts(input_items))

        oa._set_response_attrs(span, sdk, response, self._logger, provider)
        if getattr(response, "usage", None) is None:
            _set_usage(span, _mapping(getattr(data, "usage", None)))
        if run is not None:
            for item in getattr(response, "output", None) or []:
                if oa._get(item, "type") == "function_call":
                    self._queue_tool_call(run, oa._get(item, "name"), oa._get(item, "call_id"))

    def _finish_generation(self, span: trace.Span, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        from struct_sdk import openai as oa

        sdk = self._sdk
        _set_usage(span, _mapping(getattr(data, "usage", None)))

        messages = [m for m in (getattr(data, "input", None) or []) if isinstance(m, dict)]
        output_messages, finish_reason, response_model, response_id = _generation_output(
            getattr(data, "output", None)
        )
        if response_model:
            span.set_attribute("gen_ai.response.model", response_model)
        if response_id:
            span.set_attribute("gen_ai.response.id", response_id)
        if finish_reason:
            span.set_attribute("gen_ai.response.finish_reasons", [finish_reason])
        if run is not None:
            for message in output_messages:
                for part in message["parts"]:
                    if part.get("type") == "tool_call":
                        self._queue_tool_call(run, part.get("name"), part.get("id"))

        # Content: on the span and/or the call's operation.details record.
        # Chat messages keep their system turns in the input messages (chat history).
        if sdk.capture_content:
            mapped = [oa._chat_message_to_role_and_parts(m) for m in messages]
            if mapped:
                record_content(
                    sdk,
                    span,
                    "gen_ai.input.messages",
                    truncate_and_serialize([{"role": r, "parts": p} for r, p in mapped]),
                )
            if output_messages:
                record_content(sdk, span, "gen_ai.output.messages", truncate_and_serialize(output_messages))
            last_user = next((p for r, p in reversed(mapped) if r == "user"), None)
            self._preview_prompt(entry, run, last_user)

    def _preview_prompt(self, entry: _Entry, run: Optional[_Run], parts: Optional[list[dict[str, Any]]]) -> None:
        if not parts:
            return
        for agent in {id(a): a for a in (entry.agent, run.agent if run else None) if a is not None}.values():
            _set_once(agent, "gen_ai.input.messages", truncate_and_serialize([{"role": "user", "parts": parts}]))

    def _queue_tool_call(self, run: _Run, name: Any, call_id: Any) -> None:
        if isinstance(name, str) and name and isinstance(call_id, str) and call_id:
            with self._lock:
                run.pending_tool_calls.setdefault(name, []).append(call_id)

    # ── Tool spans ──────────────────────────────────────────────────────────

    def _start_tool(self, entry: _Entry, data: Any, run: Optional[_Run]) -> None:
        from struct_sdk.core import _safe

        # A handoff's target agent is only filled in after its span starts;
        # the span is named and linked to its call when it ends.
        handoff = getattr(data, "type", None) == "handoff"
        name = None if handoff else (_string(getattr(data, "name", None)) or "tool")
        span = self._start_span(
            f"execute_tool {name}" if name else "execute_tool", trace.SpanKind.INTERNAL, entry.parent
        )
        if span is None:
            return
        entry.span = entry.parent = span
        session_id = run.session_id if run is not None else None

        def set_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", "execute_tool")
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            if name:
                self._name_tool(span, name, run)

        _safe(set_attrs, site="openai_agents.tool.attrs")
        # The tool body's own spans (customer code, HTTP, MCP calls) nest under
        # this span, as under struct.tool().
        entry.attached = _attach(span, suppress_genai=False)

    def _name_tool(self, span: trace.Span, name: str, run: Optional[_Run]) -> None:
        span.set_attribute("gen_ai.tool.name", name)
        call_id: Optional[str] = None
        if run is not None:
            with self._lock:
                queued = run.pending_tool_calls.get(name)
                if queued:
                    call_id = queued.pop(0)
        if call_id:
            span.set_attribute("gen_ai.tool.call.id", call_id)

    def _finish_tool(self, span: trace.Span, data: Any, run: Optional[_Run]) -> bool:
        """Record tool arguments/result; True when the result signals failure."""
        from struct_sdk.core import _safe, _tool_result_signals_error

        if getattr(data, "type", None) == "handoff":
            name = _handoff_tool_name(_string(getattr(data, "to_agent", None)) or "agent")
            _safe(lambda: span.update_name(f"execute_tool {name}"), site="openai_agents.handoff.name")
            self._name_tool(span, name, run)
            return False
        arguments = getattr(data, "input", None)
        output = getattr(data, "output", None)
        if self._sdk.capture_content:
            if arguments is not None:
                _safe(
                    lambda: span.set_attribute(
                        "gen_ai.tool.call.arguments", json.dumps(arguments, default=str)[:8192]
                    ),
                    site="openai_agents.tool.arguments",
                )
            if output is not None:
                _safe(
                    lambda: span.set_attribute(
                        "gen_ai.tool.call.result", json.dumps(output, default=str)[:8192]
                    ),
                    site="openai_agents.tool.result",
                )
        return output is not None and _tool_result_signals_error(output)

    # ── Helpers ─────────────────────────────────────────────────────────────

    def _start_span(self, name: str, kind: trace.SpanKind, parent: Optional[trace.Span]) -> Optional[trace.Span]:
        from struct_sdk.core import _safe

        created: list[trace.Span] = []

        def start() -> None:
            context = trace.set_span_in_context(parent) if parent is not None else None
            created.append(self._tracer.start_span(name, kind=kind, context=context))

        _safe(start, site="openai_agents.start_span")
        return created[0] if created else None


# ---------------------------------------------------------------------------
# Context
# ---------------------------------------------------------------------------


def _attach(span: trace.Span, *, suppress_genai: bool) -> Any:
    """Make ``span`` current, optionally with ``struct.suppress_genai`` set, in
    one attach. Returns the ``(token, task)`` pair ``reset_genai`` detaches on
    the same asyncio task only, or None when attaching failed."""
    from opentelemetry import context as otel_context

    from struct_sdk.core import _GENAI_SUPPRESS_KEY, _current_task_or_none

    try:
        ctx = otel_context.get_current()
        if suppress_genai:
            ctx = otel_context.set_value(_GENAI_SUPPRESS_KEY, True, ctx)
        task = _current_task_or_none()
        return otel_context.attach(trace.set_span_in_context(span, ctx)), task
    except Exception:  # noqa: BLE001 — never fail the host call on instrumentation
        return None


# ---------------------------------------------------------------------------
# Attribute helpers
# ---------------------------------------------------------------------------


def _string(value: Any) -> Optional[str]:
    return value if isinstance(value, str) and value else None


def _mapping(value: Any) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def _plain(value: Any) -> Any:
    dump = getattr(value, "model_dump", None)
    if callable(dump):
        try:
            return dump(exclude_none=True)
        except Exception:  # noqa: BLE001
            return str(value)
    return value


def _set_request_attrs(span: trace.Span, config: dict[str, Any]) -> None:
    if _is_number(config.get("temperature")):
        span.set_attribute("gen_ai.request.temperature", config["temperature"])
    if _is_number(config.get("top_p")):
        span.set_attribute("gen_ai.request.top_p", config["top_p"])
    if isinstance(config.get("max_tokens"), int) and not isinstance(config.get("max_tokens"), bool):
        span.set_attribute("gen_ai.request.max_tokens", config["max_tokens"])
    for key, attribute in (
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        if _is_number(config.get(key)):
            span.set_attribute(attribute, config[key])


def _int(value: Any) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _set_usage(span: trace.Span, usage: dict[str, Any]) -> None:
    """Usage from the Agents SDK's span dict. ``input_tokens`` is already the
    inclusive total; cached reads/writes and reasoning tokens are sub-counts."""
    if not usage:
        return
    if "input_tokens" in usage:
        span.set_attribute("gen_ai.usage.input_tokens", _int(usage.get("input_tokens")))
    if "output_tokens" in usage:
        span.set_attribute("gen_ai.usage.output_tokens", _int(usage.get("output_tokens")))
    input_details = _mapping(usage.get("input_tokens_details"))
    output_details = _mapping(usage.get("output_tokens_details"))
    if _int(input_details.get("cached_tokens")):
        span.set_attribute("gen_ai.usage.cache_read.input_tokens", _int(input_details.get("cached_tokens")))
    if _int(input_details.get("cache_write_tokens")):
        span.set_attribute(
            "gen_ai.usage.cache_creation.input_tokens", _int(input_details.get("cache_write_tokens"))
        )
    if _int(output_details.get("reasoning_tokens")):
        span.set_attribute(
            "gen_ai.usage.reasoning.output_tokens", _int(output_details.get("reasoning_tokens"))
        )


def _set_once(span: Any, key: str, value: str) -> None:
    attributes = getattr(span, "attributes", None) or {}
    if not attributes.get(key):
        span.set_attribute(key, value)


def _mark_error(span: trace.Span, message: str) -> None:
    span.set_attribute("error.type", _OTHER_ERROR)
    span.set_status(StatusCode.ERROR, message)


# LiteLLM model prefixes -> gen_ai.provider.name well-known values.
_LITELLM_PROVIDERS = {
    "anthropic": "anthropic",
    "azure": "azure.ai.openai",
    "azure_ai": "azure.ai.inference",
    "bedrock": "aws.bedrock",
    "cohere": "cohere",
    "deepseek": "deepseek",
    "gemini": "gcp.gemini",
    "groq": "groq",
    "mistral": "mistral_ai",
    "openai": "openai",
    "perplexity": "perplexity",
    "vertex_ai": "gcp.vertex_ai",
    "watsonx": "ibm.watsonx.ai",
    "xai": "x_ai",
}


def _generation_provider(model: Optional[str], config: dict[str, Any]) -> str:
    """Best-knowledge provider for a Chat Completions / LiteLLM model call."""
    from urllib.parse import urlparse

    from struct_sdk import openai as oa

    if config.get("model_impl") == "litellm" and model and "/" in model:
        prefix = model.split("/", 1)[0]
        return _LITELLM_PROVIDERS.get(prefix, prefix)
    host = urlparse(str(config.get("base_url") or "")).hostname or ""
    for matches, provider in oa._HOST_RULES:
        if matches(host):
            return provider
    return "openai"


def _generation_output(output: Any) -> tuple[list[dict[str, Any]], Optional[str], Optional[str], Optional[str]]:
    """``(assistant messages, finish reason, response model, response id)`` from
    a generation span's ``output``: Chat Completions message dicts, or a
    Responses ``Response`` dump on the streamed path."""
    from struct_sdk import openai as oa

    messages: list[dict[str, Any]] = []
    finish_reason: Optional[str] = None
    model: Optional[str] = None
    response_id: Optional[str] = None
    for item in output or []:
        if not isinstance(item, dict):
            continue
        if isinstance(item.get("output"), list):
            parts: list[dict[str, Any]] = []
            for out in item["output"]:
                parts.extend(oa._output_item_to_choice_parts(out))
            messages.append({"role": "assistant", "parts": parts})
            finish_reason = finish_reason or _string(item.get("status"))
            model = model or _string(item.get("model"))
            response_id = response_id or _string(item.get("id"))
            continue
        role, parts = oa._chat_message_to_role_and_parts(item)
        message: dict[str, Any] = {"role": role, "parts": parts}
        reason = _string(item.get("finish_reason"))
        if reason:
            finish_reason = finish_reason or reason
            message["finish_reason"] = _chat_finish_reason(reason)
        messages.append(message)
    return messages, finish_reason, model, response_id


def _chat_finish_reason(reason: Optional[str]) -> str:
    if reason in ("stop", "length", "tool_calls", "content_filter"):
        return reason
    if reason == "completed":
        return "stop"
    return "stop" if not reason else reason


def _handoff_tool_name(agent_name: str) -> str:
    """The Agents SDK's default handoff tool name, ``transfer_to_<agent>``."""
    try:
        from agents.util._transforms import transform_string_function_style

        return str(transform_string_function_style(f"transfer_to_{agent_name}"))
    except Exception:  # noqa: BLE001
        return re.sub(r"[^a-z0-9_]", "_", f"transfer_to_{agent_name}".lower().replace(" ", "_"))

