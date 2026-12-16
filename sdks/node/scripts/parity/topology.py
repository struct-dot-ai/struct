"""Cross-language parity harness -- Python side.

Drives ``StructCallbackHandler`` directly (bypassing LangChain itself) with a
fixed, scripted topology, then dumps a normalized JSON description of every
emitted span to stdout. ``topology.ts`` drives the equivalent TS handler with
the SAME run-id/tool-call-id literals so the two dumps can be deep-compared
byte-for-byte (module ``compare.mjs``) after normalization.

Topology (identical to topology.ts -- see that file's docstring):
  invoke_agent "omni" (session S)
    -> chat#1 model "m"            returns tool_calls [read_file:toolu_1, read_file:toolu_2]
    -> execute_tool read_file (toolu_1)
    -> execute_tool read_file (toolu_2)
    -> chat#2 model "m"            final answer, no tool calls
    -> invoke_agent "bi" (nested)
         -> chat#3 model "m"

Run ids and tool-call ids are fixed literals shared with topology.ts.

This script lives under the TS package's scripts/parity/ (not under
sdks/python) so touching it never trips struct-sdk-python's
version-bump release gate. It imports struct_sdk unmodified via
``uv run --project ../python``.
"""

from __future__ import annotations

import json
import re
import threading
import uuid
from types import SimpleNamespace
from typing import Any, Sequence

import struct_sdk
from struct_sdk.langchain import StructCallbackHandler
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

# Fixed run/tool-call ids -- MUST match topology.ts's literals exactly.
RUN_OMNI = uuid.UUID("00000000-0000-0000-0000-000000000001")
RUN_CHAT1 = uuid.UUID("00000000-0000-0000-0000-000000000002")
RUN_TOOL1 = uuid.UUID("00000000-0000-0000-0000-000000000003")
RUN_TOOL2 = uuid.UUID("00000000-0000-0000-0000-000000000004")
RUN_CHAT2 = uuid.UUID("00000000-0000-0000-0000-000000000005")
RUN_BI = uuid.UUID("00000000-0000-0000-0000-000000000006")
RUN_CHAT3 = uuid.UUID("00000000-0000-0000-0000-000000000007")
RUN_TOOL3 = uuid.UUID("00000000-0000-0000-0000-000000000008")

TOOLU_1 = "toolu_1"
TOOLU_2 = "toolu_2"
TOOLU_3 = "toolu_3"
SESSION = "S"
MODEL = "m"

_CONTENT_ATTR_KEYS = {
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
}


class _Mem(SpanExporter):
    """In-process span collector -- pattern lifted from
    struct-sdk-python's own test suite (demo_h2_literal_keepalive.py's
    ``_Mem``: subclass SpanExporter, collect ReadableSpans, return SUCCESS).
    Used instead of InMemorySpanExporter purely for this script's
    independence from opentelemetry-sdk's test-only export surface (which IS
    confirmed present as a runtime dep here, but this keeps the exporter
    trivially inspectable)."""

    def __init__(self) -> None:
        self.spans: list[ReadableSpan] = []
        self._lock = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def shutdown(self) -> None:  # pragma: no cover - not exercised
        pass


_MESSAGE_CLASS_CACHE: dict[str, type] = {}


def _fake_message(kind: str, content: str, **extra: Any) -> Any:
    """A minimal fake LangChain-message-like object. ``_message_to_role_and_parts``
    in langchain.py keys off ``type(msg).__name__`` (HumanMessage/AIMessage/...),
    so we build a small dynamically-named class per kind (cached) rather than
    relying on a dict (dicts take a different, role-keyed branch) or trying to
    reassign ``__class__`` on a ``SimpleNamespace`` instance (unsupported)."""
    cls_name = {"human": "HumanMessage", "ai": "AIMessage", "tool": "ToolMessage"}[kind]
    cls = _MESSAGE_CLASS_CACHE.get(cls_name)
    if cls is None:
        cls = type(cls_name, (SimpleNamespace,), {})
        _MESSAGE_CLASS_CACHE[cls_name] = cls
    return cls(content=content, **extra)


def main() -> None:
    # AI-only: the TypeScript SDK has no full-app mode, so HTTP and log
    # telemetry would only add Python-side spans to the comparison.
    struct_sdk.struct.init(
        ingest_key="pk-test",
        service_name="parity-harness",
        endpoint="http://localhost:4318",
        auto_instrument=False,
        # TypeScript's default content mode; Python's default is NONE.
        content_capture=struct_sdk.ContentCaptureMode.EVENT_ONLY,
    )
    mem = _Mem()
    tracer_provider = struct_sdk.struct._tracer_provider
    assert tracer_provider is not None, "struct.init() must set up a TracerProvider"
    tracer_provider.add_span_processor(SimpleSpanProcessor(mem))

    tracer = struct_sdk.struct.get_tracer("struct-sdk-langchain")
    otel_logger = (
        struct_sdk.struct.get_logger("struct-sdk-langchain")
        if struct_sdk.struct.emit_events
        else None
    )
    handler = StructCallbackHandler(struct_sdk.struct, tracer, otel_logger)

    # -- invoke_agent "omni" --------------------------------------------------
    handler.on_chain_start(
        {"id": ["langchain", "graph", "CompiledStateGraph"]},
        {"messages": [_fake_message("human", "please read two files")]},
        run_id=RUN_OMNI,
        parent_run_id=None,
        metadata={"thread_id": SESSION},
        name="omni",
    )

    # -- chat#1 -> tool_calls [read_file:toolu_1, read_file:toolu_2] --------
    handler.on_chat_model_start(
        {"id": ["langchain", "chat_models", "ChatAnthropic"]},
        [[_fake_message("human", "please read two files")]],
        run_id=RUN_CHAT1,
        parent_run_id=RUN_OMNI,
        metadata={"thread_id": SESSION},
        invocation_params={"model": MODEL, "temperature": 0.5},
    )
    handler.on_llm_end(
        SimpleNamespace(
            generations=[
                [
                    SimpleNamespace(
                        text="",
                        message=_fake_message(
                            "ai",
                            "",
                            tool_calls=[
                                {"name": "read_file", "id": TOOLU_1, "args": {"path": "a.txt"}},
                                {"name": "read_file", "id": TOOLU_2, "args": {"path": "b.txt"}},
                                {"name": "lookup", "id": TOOLU_3, "args": {"entity": "x"}},
                            ],
                            usage_metadata={"input_tokens": 10, "output_tokens": 5},
                            response_metadata={
                                "model_name": MODEL,
                                "finish_reason": "tool_calls",
                                "id": "resp_1",
                            },
                            id="resp_1",
                        ),
                    )
                ]
            ]
        ),
        run_id=RUN_CHAT1,
    )

    # -- execute_tool read_file (toolu_1) ------------------------------------
    handler.on_tool_start(
        {"id": ["langchain", "tools", "StructuredTool"], "name": "read_file"},
        json.dumps({"path": "a.txt"}),
        run_id=RUN_TOOL1,
        parent_run_id=RUN_OMNI,
        metadata={"thread_id": SESSION},
        inputs={"path": "a.txt"},
        name="read_file",
        tool_call_id=TOOLU_1,
    )
    handler.on_tool_end("contents of a.txt", run_id=RUN_TOOL1)

    # -- execute_tool read_file (toolu_2) ------------------------------------
    handler.on_tool_start(
        {"id": ["langchain", "tools", "StructuredTool"], "name": "read_file"},
        json.dumps({"path": "b.txt"}),
        run_id=RUN_TOOL2,
        parent_run_id=RUN_OMNI,
        metadata={"thread_id": SESSION},
        inputs={"path": "b.txt"},
        name="read_file",
        tool_call_id=TOOLU_2,
    )
    handler.on_tool_end("contents of b.txt", run_id=RUN_TOOL2)

    # -- execute_tool lookup (toolu_3) -- fails BY VALUE (status="error") ----
    # Exercises the tool_error path (ERROR status + error.type="tool_error")
    # so parity actually asserts the in-band failure contract. Plain dict,
    # NOT a langchain_core ToolMessage -- the harness is framework-independent
    # and the SDK helpers are duck-typed by design.
    handler.on_tool_start(
        {"id": ["langchain", "tools", "StructuredTool"], "name": "lookup"},
        json.dumps({"entity": "x"}),
        run_id=RUN_TOOL3,
        parent_run_id=RUN_OMNI,
        metadata={"thread_id": SESSION},
        inputs={"entity": "x"},
        name="lookup",
        tool_call_id=TOOLU_3,
    )
    handler.on_tool_end(
        {"status": "error", "content": "entity not found", "tool_call_id": TOOLU_3},
        run_id=RUN_TOOL3,
    )

    # -- chat#2 -> final answer, no tool calls -------------------------------
    handler.on_chat_model_start(
        {"id": ["langchain", "chat_models", "ChatAnthropic"]},
        [[_fake_message("human", "please read two files")]],
        run_id=RUN_CHAT2,
        parent_run_id=RUN_OMNI,
        metadata={"thread_id": SESSION},
        invocation_params={"model": MODEL, "temperature": 0.5},
    )
    handler.on_llm_end(
        SimpleNamespace(
            generations=[
                [
                    SimpleNamespace(
                        text="done",
                        message=_fake_message(
                            "ai",
                            "Both files read.",
                            usage_metadata={"input_tokens": 20, "output_tokens": 8},
                            response_metadata={
                                "model_name": MODEL,
                                "finish_reason": "end_turn",
                                "id": "resp_2",
                            },
                            id="resp_2",
                        ),
                    )
                ]
            ]
        ),
        run_id=RUN_CHAT2,
    )

    # -- invoke_agent "bi" (nested subagent under omni) ----------------------
    handler.on_chain_start(
        {"id": ["langchain", "graph", "CompiledStateGraph"]},
        {"messages": [_fake_message("human", "summarize")]},
        run_id=RUN_BI,
        parent_run_id=RUN_OMNI,
        metadata=None,
        name="bi",
    )

    # -- chat#3 (under "bi") --------------------------------------------------
    handler.on_chat_model_start(
        {"id": ["langchain", "chat_models", "ChatAnthropic"]},
        [[_fake_message("human", "summarize")]],
        run_id=RUN_CHAT3,
        parent_run_id=RUN_BI,
        metadata=None,
        invocation_params={"model": MODEL, "temperature": 0.5},
    )
    handler.on_llm_end(
        SimpleNamespace(
            generations=[
                [
                    SimpleNamespace(
                        text="summary",
                        message=_fake_message(
                            "ai",
                            "Summary.",
                            usage_metadata={"input_tokens": 6, "output_tokens": 3},
                            response_metadata={
                                "model_name": MODEL,
                                "finish_reason": "end_turn",
                                "id": "resp_3",
                            },
                            id="resp_3",
                        ),
                    )
                ]
            ]
        ),
        run_id=RUN_CHAT3,
    )

    handler.on_chain_end({}, run_id=RUN_BI)
    handler.on_chain_end({}, run_id=RUN_OMNI)

    normalized = _normalize_spans(mem.spans)
    print(json.dumps(normalized, indent=2))


def _span_id(s: ReadableSpan) -> int:
    """``ReadableSpan.context`` is always populated once a span is created via
    ``Tracer.start_span`` -- it's only ``Optional`` in the stub because the
    base ``Span`` protocol allows an uninitialized context. Every span this
    script's spans list contains came from a real ``start_span`` call, so the
    assert documents that invariant instead of silencing it."""
    ctx = s.context
    assert ctx is not None, "exported span is missing its SpanContext"
    return ctx.span_id


def _conversation_id(s: ReadableSpan) -> str | None:
    conv = (s.attributes or {}).get("gen_ai.conversation.id")
    return conv if isinstance(conv, str) else None


def _normalize_spans(spans: list[ReadableSpan]) -> list[dict[str, Any]]:
    op_by_id: dict[int, str] = {}
    for s in spans:
        op_by_id[_span_id(s)] = str((s.attributes or {}).get("gen_ai.operation.name", "unknown"))

    conv_first_seen: dict[str, int] = {}
    for s in spans:
        conv = _conversation_id(s)
        if conv is not None and conv not in conv_first_seen:
            conv_first_seen[conv] = len(conv_first_seen)

    records = []
    for s in spans:
        parent_id = s.parent.span_id if s.parent else None
        parent_op = op_by_id.get(parent_id, "root") if parent_id is not None else "root"
        conv = _conversation_id(s)
        conv_group = conv_first_seen.get(conv) if conv is not None else None
        attrs = s.attributes or {}
        attr_keys = sorted(
            k for k in attrs.keys()
            if re.match(r"^(gen_ai|struct)\.", k) and k not in _CONTENT_ATTR_KEYS
        )
        error_type = attrs.get("error.type")
        records.append(
            {
                "name_prefix": s.name.split(" ", 1)[0],
                "op": op_by_id.get(_span_id(s), "unknown"),
                "kind": s.kind.name,
                "parent_op": parent_op,
                "conv_group": conv_group,
                "attr_keys": attr_keys,
                # Span status name ("UNSET"/"OK"/"ERROR") + explicit error.type
                # read (the attr_keys regex deliberately excludes it) — keeps
                # the tool_error path asserted in lockstep with normalize.ts.
                "status": s.status.status_code.name,
                "error_type": error_type if isinstance(error_type, str) else None,
            }
        )

    records.sort(key=lambda r: (r["op"], r["name_prefix"], r["parent_op"], str(r["conv_group"])))
    return records


if __name__ == "__main__":
    main()
