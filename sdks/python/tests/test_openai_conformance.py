"""OpenAI Responses API instrumentation — OTel GenAI conformance tests.

Exercises the REAL ``openai.OpenAI`` / ``openai.AsyncOpenAI`` clients with HTTP
mocked at the httpx transport boundary (``httpx.MockTransport``) — the layer
directly beneath the class-level patch in ``struct_sdk.openai``. Mocking at the
client-method level (``client.responses.create = Mock(...)``) would bypass the
patch entirely and prove nothing; the transport mock is the lowest layer any
instrumentor could hook, so a span asserted here is a span a customer gets.

No network calls, no API keys (the placeholder key never leaves the process —
the transport is mocked).

Coverage
--------
- chat span shape for sync and async clients: span name ``chat {model}``,
  ``gen_ai.operation.name``/``gen_ai.provider.name``/``gen_ai.request.model``,
  request attributes, usage attributes (incl. the nested
  ``gen_ai.usage.cache_read.input_tokens`` key Struct's ingest views require),
  response metadata, CLIENT kind, OK status.
- ``gen_ai.conversation.id`` propagation from an enclosing ``struct.agent()``
  scope — and NO fabricated conversation id outside one.
- Chat span parents under the enclosing ``invoke_agent`` span.
- Error path: a failed API call ends the span with ERROR status and
  ``error.type``, and the customer's exception re-raises unchanged.
- ``stream=True`` with a non-Stream result (``with_raw_response``) returns it
  untouched; real streams are covered in ``test_openai_streaming.py`` and Chat
  Completions in ``test_openai_chat_conformance.py``.
- Framework suppression (``is_genai_suppressed``): no duplicate chat span.
- Double-patch guard and unpatch restoration.
- function_call → ``@struct.tool()`` ``gen_ai.tool.call.id`` auto-linkage.
- Fault isolation: a broken span never breaks or replaces the customer's call.
"""

from __future__ import annotations

import json
import logging
import threading
from typing import Any, Sequence

import httpx
import openai
import pytest
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
from tests.fault_injection import ThrowingSpan, make_throwing_tracer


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


def _make_sdk(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    content_capture: ContentCaptureMode | None = None,
) -> Any:
    # Restore pristine Responses classes first: a previous test (or test file)
    # may have left them patched with a wrapper bound to ITS StructSDK
    # instance's tracer — init() below must re-patch against THIS instance.
    struct_openai.unpatch()
    _patched_integrations.clear()
    s = StructSDK()
    s.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=content_capture,
    )
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    # Log-record capture: without this the message-content events would export
    # into the void and no test could observe them — the exact infra gap that
    # let the OpenAI content bug ship. Wire an in-memory log exporter to the
    # SAME isolated LoggerProvider the SDK emits gen_ai events on.
    s._logger_provider.add_log_record_processor(  # type: ignore[union-attr]
        SimpleLogRecordProcessor(log_exporter)
    )
    return s


@pytest.fixture()
def sdk(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> Any:
    s = _make_sdk(span_exporter, log_exporter, ContentCaptureMode.EVENT_ONLY)
    yield s
    struct_openai.unpatch()
    _patched_integrations.clear()


# ---------------------------------------------------------------------------
# Log-record decoding helpers
# ---------------------------------------------------------------------------

_OPERATION_DETAILS = "gen_ai.client.inference.operation.details"


def _plain(value: Any) -> Any:
    """OTel stores sequence attribute values as tuples; compare them as lists."""
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    return value


def _details(log_exporter: InMemoryLogExporter) -> list[dict[str, Any]]:
    """The attributes of every operation.details event, in emission order."""
    out: list[dict[str, Any]] = []
    for record in log_exporter.get_finished_logs():
        attrs = dict(record.log_record.attributes or {})
        if attrs.get("event.name") == _OPERATION_DETAILS:
            out.append({k: _plain(v) for k, v in attrs.items()})
    return out


def _detail(log_exporter: InMemoryLogExporter) -> dict[str, Any]:
    """The single operation.details event of a one-call test."""
    details = _details(log_exporter)
    assert len(details) == 1, f"expected one operation.details event, got {len(details)}"
    return details[0]


def _input_messages(detail: dict[str, Any], role: str) -> list[dict[str, Any]]:
    return [m for m in detail.get("gen_ai.input.messages", []) if m["role"] == role]


# ---------------------------------------------------------------------------
# Transport-mocked real clients
# ---------------------------------------------------------------------------


def _responses_api_body(
    model: str = "gpt-5.5", output: list[dict[str, Any]] | None = None
) -> dict[str, Any]:
    """A minimal, schema-valid OpenAI Responses API JSON payload."""
    return {
        "id": "resp_abc123",
        "object": "response",
        "created_at": 1_700_000_000,
        "status": "completed",
        "model": model,
        "output": output
        if output is not None
        else [
            {
                "type": "message",
                "id": "msg_1",
                "status": "completed",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "hi there", "annotations": []}
                ],
            }
        ],
        "usage": {
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 0},
            "output_tokens": 10,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 110,
        },
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
        "incomplete_details": None,
        "instructions": "sys",
        "metadata": {},
        "temperature": 1.0,
        "top_p": 1.0,
    }


def _make_sync_client(
    body: dict[str, Any] | None = None, status_code: int = 200
) -> openai.OpenAI:
    def handler(request: httpx.Request) -> httpx.Response:
        if status_code >= 400:
            return httpx.Response(status_code, json={"error": {"message": "boom"}})
        return httpx.Response(status_code, json=body or _responses_api_body())

    http_client = httpx.Client(transport=httpx.MockTransport(handler))
    # max_retries=0: error-path tests must observe the FIRST failure, not
    # openai's retry loop.
    return openai.OpenAI(
        api_key="sk-test-not-real", http_client=http_client, max_retries=0
    )


def _make_async_client(
    body: dict[str, Any] | None = None, status_code: int = 200
) -> openai.AsyncOpenAI:
    async def handler(request: httpx.Request) -> httpx.Response:
        if status_code >= 400:
            return httpx.Response(status_code, json={"error": {"message": "boom"}})
        return httpx.Response(status_code, json=body or _responses_api_body())

    http_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    return openai.AsyncOpenAI(
        api_key="sk-test-not-real", http_client=http_client, max_retries=0
    )


# ---------------------------------------------------------------------------
# Span shape — sync and async clients
# ---------------------------------------------------------------------------


def _assert_chat_span_shape(span: ReadableSpan) -> None:
    attrs = span.attributes
    assert attrs is not None
    assert span.name == "chat gpt-5.5", "span name must be 'chat <model>'"
    assert span.kind == SpanKind.CLIENT
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-5.5"
    # Usage: OpenAI's input_tokens is INCLUSIVE of cached tokens — must be
    # reported as-is (100), never re-added (140 would double-count).
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.output_tokens"] == 10
    # Nested key — the exact name Struct's ingest views aggregate on.
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert "gen_ai.usage.cache_read_input_tokens" not in attrs, (
        "flat incubating-semconv cache key must not be emitted — ingest views "
        "key on the nested form only"
    )
    # Default fixture has cache_write_tokens=0, so the attribute is omitted
    # (emitted only when > 0, mirroring cache_read).
    assert "gen_ai.usage.cache_creation.input_tokens" not in attrs, (
        "cache-write attr must be absent when no tokens were written"
    )
    # Default fixture has reasoning_tokens=0, so the attribute is omitted
    # (emitted only when > 0, mirroring cache_read).
    assert "gen_ai.usage.reasoning.output_tokens" not in attrs
    assert attrs["gen_ai.response.model"] == "gpt-5.5"
    assert attrs["gen_ai.response.id"] == "resp_abc123"
    assert attrs["gen_ai.response.finish_reasons"] == ("completed",)
    assert span.status.status_code == StatusCode.OK


def test_reasoning_output_tokens_emitted_when_present(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """Reasoning tokens (a subset of ``output_tokens``) surface as the OTel
    ``gen_ai.usage.reasoning.output_tokens`` attribute — observability only,
    never added to cost (``output_tokens`` already prices them at output rate)."""
    body = _responses_api_body()
    body["usage"]["output_tokens"] = 42
    body["usage"]["output_tokens_details"]["reasoning_tokens"] = 30
    client = _make_sync_client(body=body)
    with sdk.agent(name="conformance_probe", session_id="conv-reasoning"):
        client.responses.create(model="gpt-5.5", input="hello")
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert span.attributes["gen_ai.usage.reasoning.output_tokens"] == 30
    # Reported as a subset — output_tokens still carries the full count.
    assert span.attributes["gen_ai.usage.output_tokens"] == 42


def test_cache_write_tokens_emitted_when_present(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """Cache-write tokens surface as the ``gen_ai.usage.cache_creation.input_tokens``
    attribute (nested style, matching ``cache_read``) — the gpt-5.6 family charges
    cache writes at 1.25x the input rate, so this makes that spend visible in Struct."""
    body = _responses_api_body()
    body["usage"]["input_tokens_details"]["cache_write_tokens"] = 75
    client = _make_sync_client(body=body)
    with sdk.agent(name="conformance_probe", session_id="conv-cache-write"):
        client.responses.create(model="gpt-5.5", input="hello")
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert span.attributes["gen_ai.usage.cache_creation.input_tokens"] == 75


def test_sync_chat_span_required_attrs(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_sync_client()
    with sdk.agent(name="conformance_probe", session_id="conv-openai-sync"):
        resp = client.responses.create(
            model="gpt-5.5",
            input="hello",
            max_output_tokens=64,
            temperature=0.5,
            top_p=0.9,
        )

    # The customer's response object is untouched.
    assert resp.output[0].content[0].text == "hi there"  # type: ignore[union-attr]

    span = _find_span(span_exporter, "chat gpt-5.5")
    _assert_chat_span_shape(span)
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.conversation.id"] == "conv-openai-sync"
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.request.temperature"] == 0.5
    assert attrs["gen_ai.request.top_p"] == 0.9
    # A bare-string `input` counts as one message.
    assert attrs["struct.input.message_count"] == 1

    # The chat span parents under the enclosing invoke_agent span.
    agent_span = _find_span(span_exporter, "invoke_agent conformance_probe")
    assert span.parent is not None
    assert span.parent.span_id == agent_span.context.span_id  # type: ignore[union-attr]


@pytest.mark.asyncio
async def test_async_chat_span_required_attrs(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_async_client()
    async with sdk.agent(name="conformance_probe_async", session_id="conv-openai-async"):
        resp = await client.responses.create(
            model="gpt-5.5",
            input=[
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "hello"}]},
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "again"}]},
            ],
        )

    assert resp.output[0].content[0].text == "hi there"  # type: ignore[union-attr]

    span = _find_span(span_exporter, "chat gpt-5.5")
    _assert_chat_span_shape(span)
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.conversation.id"] == "conv-openai-async"
    # A list `input` counts its items.
    assert attrs["struct.input.message_count"] == 2


def test_no_conversation_id_outside_agent_scope(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    # Spec: never fabricate gen_ai.conversation.id — a standalone call outside
    # any struct.agent() scope is session-less.
    client = _make_sync_client()
    client.responses.create(model="gpt-5.5", input="hello")

    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert "gen_ai.conversation.id" not in span.attributes


# ---------------------------------------------------------------------------
# Error path — span ends with ERROR, customer exception unchanged
# ---------------------------------------------------------------------------


def test_sync_error_sets_error_status_and_reraises(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_sync_client(status_code=500)
    with pytest.raises(openai.InternalServerError):
        client.responses.create(model="gpt-5.5", input="hello")

    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 1, "the failed call's span must end exactly once"
    span = spans[0]
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes is not None
    assert span.attributes["error.type"] == "InternalServerError"
    # No usage attributes on a failed call.
    assert "gen_ai.usage.input_tokens" not in span.attributes


@pytest.mark.asyncio
async def test_async_error_sets_error_status_and_reraises(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_async_client(status_code=500)
    with pytest.raises(openai.InternalServerError):
        await client.responses.create(model="gpt-5.5", input="hello")

    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "InternalServerError"


# ---------------------------------------------------------------------------
# Streaming and suppression pass-through
# ---------------------------------------------------------------------------


def test_stream_true_non_stream_result_passes_through_unchanged(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    # Wrapper-level: stream=True calls reach the original method with
    # arguments intact. Only a real openai.Stream is wrapped (streaming
    # lifecycle: test_openai_streaming.py); anything else — e.g. the raw HTTP
    # response of with_raw_response — comes back verbatim and its span ends
    # at return, with no response attributes.
    sentinel = object()
    seen: dict[str, Any] = {}

    def original(**kwargs: Any) -> Any:
        seen.update(kwargs)
        return sentinel

    tracer = sdk.get_tracer("struct-sdk-openai")
    wrapped = struct_openai._wrap_create(original, tracer, sdk, None, is_async=False)

    result = wrapped(model="gpt-5.5", input="hello", stream=True)

    assert result is sentinel, "a non-Stream result must be returned untouched"
    assert seen["stream"] is True
    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 1
    assert spans[0].attributes is not None
    assert spans[0].attributes["gen_ai.request.stream"] is True
    assert "gen_ai.usage.input_tokens" not in spans[0].attributes


def test_suppressed_call_emits_no_duplicate_span(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    # When a framework layer (LangChain handler) owns the chat span, the
    # provider patch must not create a second one — same dedup contract as the
    # Anthropic integration.
    from struct_sdk.core import reset_genai, suppress_genai_token

    client = _make_sync_client()
    pair = suppress_genai_token()
    try:
        resp = client.responses.create(model="gpt-5.5", input="hello")
    finally:
        reset_genai(pair)

    assert resp.output[0].content[0].text == "hi there"  # type: ignore[union-attr]
    assert _find_spans(span_exporter, "chat ") == []


# ---------------------------------------------------------------------------
# Patch lifecycle — idempotence and restoration
# ---------------------------------------------------------------------------


def test_patch_is_idempotent(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    from openai.resources.responses import Responses

    # Second patch is a no-op via the module-level flag...
    struct_openai.patch(sdk)
    # ...and even with the flag cleared, the per-method guard prevents
    # wrapping a wrapper.
    openai.__struct_patched = False  # type: ignore[attr-defined]
    struct_openai.patch(sdk)
    openai.__struct_patched = True  # type: ignore[attr-defined]

    original = Responses.create.__struct_original__  # type: ignore[attr-defined]
    assert not getattr(original, "__struct_wrapped__", False), (
        "double-patching wrapped the wrapper"
    )

    client = _make_sync_client()
    client.responses.create(model="gpt-5.5", input="hello")
    assert len(_find_spans(span_exporter, "chat gpt-5.5")) == 1


def test_unpatch_restores_original_methods(sdk: StructSDK) -> None:
    from openai.resources.responses import AsyncResponses, Responses

    assert getattr(Responses.create, "__struct_wrapped__", False)
    assert getattr(AsyncResponses.create, "__struct_wrapped__", False)

    struct_openai.unpatch()

    assert not getattr(Responses.create, "__struct_wrapped__", False)
    assert not getattr(AsyncResponses.create, "__struct_wrapped__", False)
    assert not getattr(openai, "__struct_patched", False)


# ---------------------------------------------------------------------------
# function_call → @struct.tool() linkage
# ---------------------------------------------------------------------------


def test_function_call_links_tool_span_call_id(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    body = _responses_api_body(
        output=[
            {
                "type": "function_call",
                "id": "fc_item_1",
                "call_id": "call_123",
                "name": "get_weather",
                "arguments": '{"city": "SF"}',
                "status": "completed",
            }
        ]
    )
    client = _make_sync_client(body=body)

    with sdk.agent(name="tool_probe", session_id="conv-tool-link"):
        client.responses.create(model="gpt-5.5", input="weather?")
        with sdk.tool(name="get_weather"):
            pass

    tool_span = _find_span(span_exporter, "execute_tool get_weather")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_123", (
        "execute_tool span must auto-link to the originating function_call's "
        "call_id (the id a function_call_output echoes), not the item id"
    )


# ---------------------------------------------------------------------------
# Fault isolation — a broken span never breaks the customer's call
# ---------------------------------------------------------------------------


def test_broken_span_never_breaks_customer_call(
    sdk: StructSDK, caplog: pytest.LogCaptureFixture
) -> None:
    real_tracer = sdk.get_tracer("struct-sdk-openai")
    throwing_tracer = make_throwing_tracer(
        real_tracer,
        lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
    )

    response = object()  # opaque — attribute extraction is _safe-wrapped too
    wrapped = struct_openai._wrap_create(
        lambda **kwargs: response, throwing_tracer, sdk, None, is_async=False
    )

    with caplog.at_level(logging.WARNING, logger="struct_sdk"):
        result = wrapped(model="gpt-5.5", input="hello")

    assert result is response, "instrumentation fault must not replace the response"
    loud = [
        r for r in caplog.records
        if r.levelno >= logging.WARNING and r.name.startswith("struct_sdk")
    ]
    assert not loud, (
        "SDK emitted WARN/ERROR on a self-suppressed fault (must stay silent): "
        f"{[(r.name, r.levelname, r.getMessage()) for r in loud]}"
    )


# ---------------------------------------------------------------------------
# Message-content capture — the per-call operation.details event
#
# In event modes a Responses call's content arrives as ONE
# ``gen_ai.client.inference.operation.details`` log record, with the messages as
# structured values: user/assistant/tool turns in ``gen_ai.input.messages`` (in
# order), the system prompt in ``gen_ai.system_instructions`` and the choice in
# ``gen_ai.output.messages``. These assert role + parts, proving an OpenAI turn
# carries the same populated content an Anthropic turn does.
# ---------------------------------------------------------------------------


def test_user_message_event_from_input_item(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client()
    with sdk.agent(name="content_probe", session_id="conv-content"):
        client.responses.create(
            model="gpt-5.5",
            instructions="you are helpful",
            input=[
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "what is 2+2?"}]},
            ],
        )

    detail = _detail(log_exporter)
    users = _input_messages(detail, "user")
    assert users == [{"role": "user",
                      "parts": [{"type": "text", "content": "what is 2+2?"}]}]
    # The event carries provider + conversation.id.
    assert detail["gen_ai.provider.name"] == "openai"
    assert detail["gen_ai.conversation.id"] == "conv-content"


def test_omitted_request_params_are_not_attributes(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    # The OpenAI Agents SDK passes the client's ``omit`` / ``NOT_GIVEN``
    # sentinels for unset settings; they are not attribute values.
    caplog.set_level(logging.DEBUG)
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input="hi",
        temperature=openai.omit,
        top_p=openai.NOT_GIVEN,
        max_output_tokens=openai.omit,
        instructions=openai.omit,
        tools=openai.omit,
    )

    attrs = _find_span(span_exporter, "chat").attributes
    for key in ("gen_ai.request.temperature", "gen_ai.request.top_p", "gen_ai.request.max_tokens"):
        assert key not in attrs
    assert [r.getMessage() for r in caplog.records if r.levelno >= logging.WARNING] == []


def test_message_item_without_type_is_a_message(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    # ``type`` is optional on Responses message items; the OpenAI Agents SDK
    # sends ``{"role", "content"}`` only.
    client = _make_sync_client()
    with sdk.agent(name="content_probe", session_id="conv-content"):
        client.responses.create(
            model="gpt-5.5", input=[{"role": "user", "content": "what is 2+2?"}]
        )

    detail = _detail(log_exporter)
    assert _input_messages(detail, "user") == [
        {"role": "user", "parts": [{"type": "text", "content": "what is 2+2?"}]}
    ]
    agent = _find_span(span_exporter, "invoke_agent")
    assert json.loads(agent.attributes["gen_ai.input.messages"]) == [
        {"role": "user", "parts": [{"type": "text", "content": "what is 2+2?"}]}
    ]


def test_system_message_event_from_instructions_is_index_zero(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        instructions="the system prompt",
        input=[
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "hi"}]},
        ],
    )

    detail = _detail(log_exporter)
    # instructions are the system instructions, not an input message.
    assert detail["gen_ai.system_instructions"] == [
        {"type": "text", "content": "the system prompt"}
    ]
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["user"]


def test_function_call_input_item_becomes_assistant_message_with_tool_call(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    # A persisted assistant-side function_call item in the input window maps to
    # a FLATTENED assistant input message carrying a tool_call part (id=call_id,
    # arguments=json.loads), after the user turn it answers.
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "weather?"}]},
            {"type": "function_call", "call_id": "call_abc",
             "name": "get_weather", "arguments": '{"city": "SF"}'},
        ],
    )

    messages = _detail(log_exporter)["gen_ai.input.messages"]
    assert [m["role"] for m in messages] == ["user", "assistant"]
    assert messages[-1]["parts"] == [{
        "type": "tool_call",
        "name": "get_weather",
        "id": "call_abc",
        "arguments": {"city": "SF"},
    }]


def test_function_call_output_input_item_becomes_tool_message(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    # A function_call_output item maps to a tool input message with a
    # tool_call_response part echoing the call_id.
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "function_call_output", "call_id": "call_abc",
             "output": "sunny, 72F"},
        ],
    )

    tools = _input_messages(_detail(log_exporter), "tool")
    assert tools == [{
        "role": "tool",
        "parts": [{
            "type": "tool_call_response",
            "id": "call_abc",
            "response": "sunny, 72F",
        }],
    }]


def test_choice_event_from_response_output_text(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client()  # default body: assistant output_text "hi there"
    client.responses.create(model="gpt-5.5", input="hello")

    outputs = _detail(log_exporter)["gen_ai.output.messages"]
    assert outputs == [{
        "role": "assistant",
        "parts": [{"type": "text", "content": "hi there"}],
        "finish_reason": "stop",  # status "completed" -> "stop"
    }]


def test_choice_event_includes_function_call_tool_call_part(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    body = _responses_api_body(
        output=[
            {"type": "message", "id": "msg_1", "status": "completed",
             "role": "assistant",
             "content": [{"type": "output_text", "text": "calling tool", "annotations": []}]},
            {"type": "function_call", "id": "fc_1", "call_id": "call_xyz",
             "name": "search", "arguments": '{"q": "otel"}', "status": "completed"},
        ]
    )
    client = _make_sync_client(body=body)
    client.responses.create(model="gpt-5.5", input="search otel")

    parts = _detail(log_exporter)["gen_ai.output.messages"][0]["parts"]
    assert {"type": "text", "content": "calling tool"} in parts
    tool_calls = [p for p in parts if p.get("type") == "tool_call"]
    assert tool_calls == [{
        "type": "tool_call", "name": "search", "id": "call_xyz",
        "arguments": {"q": "otel"},
    }]


def test_input_image_maps_to_blob_part(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    b64 = "A" * 400  # oversized so we can assert the 256-char cap + marker
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "what is this?"},
                {"type": "input_image",
                 "image_url": f"data:image/png;base64,{b64}"},
            ]},
        ],
    )

    parts = _input_messages(_detail(log_exporter), "user")[0]["parts"]
    blob = [p for p in parts if p.get("type") == "blob"]
    assert len(blob) == 1
    assert blob[0]["modality"] == "image"
    assert blob[0]["mime_type"] == "image/png"
    # Never embed the full payload: capped at 256 chars + "..." ellipsis.
    assert blob[0]["content"] == "A" * 256 + "..."
    assert "base64" not in blob[0]  # no raw data-URL leakage as a field


def test_non_data_url_image_maps_to_uri_part(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": "https://example.com/cat.png"},
            ]},
        ],
    )
    parts = _input_messages(_detail(log_exporter), "user")[0]["parts"]
    assert parts == [{
        "type": "uri", "modality": "image", "uri": "https://example.com/cat.png",
    }]


def test_reasoning_input_item_emits_no_event_and_no_encrypted_content(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    # reasoning items are skipped entirely; encrypted_content is NEVER emitted.
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "think"}]},
            {"type": "reasoning", "id": "rs_1",
             "encrypted_content": "SECRET-ENCRYPTED-BLOB",
             "summary": []},
        ],
    )

    # Only the user turn: no assistant/tool message for the reasoning item.
    detail = _detail(log_exporter)
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["user"]
    # The encrypted blob must appear nowhere in the emitted event.
    dumped = json.dumps(detail)
    assert "SECRET-ENCRYPTED-BLOB" not in dumped
    assert "encrypted_content" not in dumped


def test_bare_string_input_emits_user_message(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client()
    client.responses.create(model="gpt-5.5", input="just a string")
    assert _detail(log_exporter)["gen_ai.input.messages"] == [
        {"role": "user", "parts": [{"type": "text", "content": "just a string"}]}
    ]


def test_user_prompt_propagates_to_parent_agent_span(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
) -> None:
    client = _make_sync_client()
    with sdk.agent(name="prop_probe", session_id="conv-prop"):
        client.responses.create(
            model="gpt-5.5",
            input=[
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "first"}]},
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "the last user turn"}]},
            ],
        )

    agent_span = _find_span(span_exporter, "invoke_agent prop_probe")
    assert agent_span.attributes is not None
    raw = agent_span.attributes.get("gen_ai.input.messages")
    assert raw is not None, "parent agent span must carry the propagated user prompt"
    parsed = json.loads(raw)
    # Only the LAST user message is propagated (clean prompt preview).
    assert parsed == [{"role": "user",
                       "parts": [{"type": "text", "content": "the last user turn"}]}]


# ---------------------------------------------------------------------------
# Span-content mode (SPAN_ONLY) — attrs on the span, NO events
# ---------------------------------------------------------------------------


def test_span_only_mode_sets_content_attrs_and_no_events(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    # _make_sdk patches the Responses classes + wires the exporters as a side
    # effect; the returned instance isn't needed directly in this test.
    _make_sdk(span_exporter, log_exporter, ContentCaptureMode.SPAN_ONLY)
    try:
        client = _make_sync_client()
        client.responses.create(
            model="gpt-5.5",
            instructions="sys prompt",
            input=[
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "hello there"}]},
            ],
            tools=[{"type": "function", "name": "search",
                    "description": "d", "parameters": {}}],
        )

        span = _find_span(span_exporter, "chat gpt-5.5")
        attrs = span.attributes
        assert attrs is not None
        # Input messages on the span.
        input_msgs = json.loads(attrs["gen_ai.input.messages"])
        assert input_msgs == [{"role": "user",
                               "parts": [{"type": "text", "content": "hello there"}]}]
        # System instructions on the span.
        sys_instr = json.loads(attrs["gen_ai.system_instructions"])
        assert sys_instr == [{"type": "text", "content": "sys prompt"}]
        # Tool definitions on the span.
        assert "search" in attrs["gen_ai.tool.definitions"]
        # Output messages on the span.
        out_msgs = json.loads(attrs["gen_ai.output.messages"])
        assert out_msgs[0]["role"] == "assistant"
        assert {"type": "text", "content": "hi there"} in out_msgs[0]["parts"]

        # SPAN_ONLY emits NO log events.
        assert not log_exporter.get_finished_logs()
    finally:
        struct_openai.unpatch()
        _patched_integrations.clear()


def test_none_mode_emits_no_content_anywhere(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    _make_sdk(span_exporter, log_exporter, ContentCaptureMode.NONE)
    try:
        client = _make_sync_client()
        client.responses.create(
            model="gpt-5.5", instructions="sys", input="hello"
        )
        span = _find_span(span_exporter, "chat gpt-5.5")
        assert span.attributes is not None
        assert "gen_ai.input.messages" not in span.attributes
        assert "gen_ai.output.messages" not in span.attributes
        assert not log_exporter.get_finished_logs()
        # But the skeleton (usage/model) is still present.
        assert span.attributes["gen_ai.usage.input_tokens"] == 100
    finally:
        struct_openai.unpatch()
        _patched_integrations.clear()


def test_none_mode_does_not_copy_the_prompt_to_the_agent_span(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    sdk = _make_sdk(span_exporter, log_exporter, ContentCaptureMode.NONE)
    try:
        client = _make_sync_client()
        with sdk.agent(name="checkout", session_id="conv-none"):
            client.responses.create(model="gpt-5.5", input="refund A-1001")
        agent = _find_span(span_exporter, "invoke_agent checkout")
        assert agent.attributes is not None
        assert "gen_ai.input.messages" not in agent.attributes
    finally:
        struct_openai.unpatch()
        _patched_integrations.clear()


# ---------------------------------------------------------------------------
# Truncation — oversized content is capped with the marker
# ---------------------------------------------------------------------------


def test_oversized_content_is_truncated_with_marker(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    from struct_sdk._genai_content import _MAX_FIELD_SIZE, _TRUNCATION_MARKER

    big = "x" * (_MAX_FIELD_SIZE + 5000)
    client = _make_sync_client()
    client.responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": big}]},
        ],
    )

    users = _input_messages(_detail(log_exporter), "user")
    content = users[0]["parts"][0]["content"]
    assert content.endswith(_TRUNCATION_MARKER)
    assert len(content) == _MAX_FIELD_SIZE + len(_TRUNCATION_MARKER)


# ---------------------------------------------------------------------------
# Parity acceptance bar — same populated content as Anthropic
# ---------------------------------------------------------------------------


def test_openai_turn_emits_same_event_types_as_anthropic(
    sdk: StructSDK,
    log_exporter: InMemoryLogExporter,
) -> None:
    # Acceptance bar: an OpenAI turn emits the same single operation.details
    # event an Anthropic turn does, with populated (non-empty) system
    # instructions, user input and choice.
    client = _make_sync_client()
    with sdk.agent(name="parity_probe", session_id="conv-parity"):
        client.responses.create(
            model="gpt-5.5",
            instructions="be terse",
            input=[
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "ping"}]},
            ],
        )

    names = [
        dict(r.log_record.attributes or {}).get("event.name")
        for r in log_exporter.get_finished_logs()
    ]
    assert names == [_OPERATION_DETAILS]
    detail = _detail(log_exporter)
    assert detail["gen_ai.system_instructions"], "empty system instructions"
    users = _input_messages(detail, "user")
    assert users and all(m["parts"] for m in users), "user input with empty parts"
    outputs = detail["gen_ai.output.messages"]
    assert outputs and outputs[0]["parts"], "choice emitted with empty parts"
