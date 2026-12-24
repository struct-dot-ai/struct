"""The per-call ``gen_ai.client.inference.operation.details`` event.

In event content modes every integration buffers a model call's content and,
when the call's ``chat`` span ends, Struct writes ONE log record for that call:
linked to the span, severity DEBUG, carrying the span's provider, models,
response id, finish reasons, usage and session, plus the content as structured
values. Span modes keep the content on the span as JSON strings; ``none`` keeps
it nowhere.

Drives the real anthropic / openai / langchain-core / pydantic-ai clients with
HTTP mocked at the httpx transport (no network, no keys).
"""

from __future__ import annotations

import inspect
import json
import uuid
from typing import Any, Iterator

import anthropic
import httpx
import openai
import pytest
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs import export as log_export
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

import struct_sdk.anthropic as struct_anthropic
import struct_sdk.openai as struct_openai
import struct_sdk.pydantic_ai as struct_pai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations

# anthropic builds its clients on httpx, and newer releases on httpx2.
anthropic_httpx: Any = getattr(anthropic._base_client, "httpx2", httpx)

OPERATION_DETAILS = "gen_ai.client.inference.operation.details"
CONTENT_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
)
_LogExporter = getattr(log_export, "InMemoryLogRecordExporter", None) or log_export.InMemoryLogExporter


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------


class _Telemetry:
    def __init__(self) -> None:
        self.spans = InMemorySpanExporter()
        self.logs = _LogExporter()

    def chats(self) -> list[ReadableSpan]:
        return sorted(
            (s for s in self.spans.get_finished_spans() if s.name.startswith("chat")),
            key=lambda s: s.start_time or 0,
        )

    def chat(self) -> ReadableSpan:
        chats = self.chats()
        assert len(chats) == 1, [s.name for s in self.spans.get_finished_spans()]
        return chats[0]

    def records(self) -> list[Any]:
        # Only the separate Observation health stream is excluded. Unexpected
        # application/model records must still fail the exact-count assertions;
        # health delivery has its own contracts in test_observation_health.py.
        return [
            r.log_record for r in self.logs.get_finished_logs()
            if r.log_record.event_name != "struct.observations.health"
        ]

    def details(self) -> list[Any]:
        return [r for r in self.records() if r.body == OPERATION_DETAILS]

    def detail(self) -> Any:
        details = self.details()
        assert len(details) == 1, f"expected one operation.details event, got {len(details)}"
        assert len(self.records()) == 1, "the call wrote log records besides operation.details"
        return details[0]


def _restore() -> None:
    struct_anthropic.unpatch()
    struct_openai.unpatch()
    struct_pai.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _clean_patches(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    from pydantic_ai import Agent

    # These tests follow Struct's own span of a call. From 1.14.0 anthropic makes one as well.
    monkeypatch.setenv("ANTHROPIC_OPEN_TELEMETRY", "false")
    _restore()
    Agent.instrument_all(False)
    yield
    _restore()
    Agent.instrument_all(False)


@pytest.fixture()
def telemetry() -> _Telemetry:
    return _Telemetry()


def _sdk(telemetry: _Telemetry, mode: ContentCaptureMode = ContentCaptureMode.EVENT_ONLY) -> StructSDK:
    _restore()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=mode,
    )
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(telemetry.spans))  # type: ignore[union-attr]
    sdk._logger_provider.add_log_record_processor(  # type: ignore[union-attr]
        log_export.SimpleLogRecordProcessor(telemetry.logs)
    )
    return sdk


# ---------------------------------------------------------------------------
# Assertions
# ---------------------------------------------------------------------------


def _plain(value: Any) -> Any:
    """OTel stores sequence attribute values as tuples; compare them as lists."""
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    return value


def _attributes(record: Any) -> dict[str, Any]:
    return {k: _plain(v) for k, v in dict(record.attributes or {}).items()}


def _assert_structured(record: Any, *keys: str) -> None:
    raw = dict(record.attributes or {})
    for key in keys:
        assert key in raw, f"{key} missing from the event"
        assert isinstance(raw[key], (list, tuple)), f"{key} is {type(raw[key]).__name__}, not structured"


def _assert_linked(record: Any, span: ReadableSpan) -> None:
    assert record.body == OPERATION_DETAILS
    assert (record.attributes or {})["event.name"] == OPERATION_DETAILS
    assert record.severity_number == SeverityNumber.DEBUG
    assert record.severity_text == "DEBUG"
    assert record.trace_id == span.context.trace_id
    assert record.span_id == span.context.span_id
    assert record.timestamp == span.end_time


def _assert_copied_from_span(record: Any, span: ReadableSpan) -> None:
    """Every non-content gen_ai.*/server.* attribute the event carries matches the span."""
    attributes = _attributes(record)
    span_attributes = {k: _plain(v) for k, v in dict(span.attributes or {}).items()}
    for key in (
        "gen_ai.operation.name",
        "gen_ai.provider.name",
        "gen_ai.request.model",
        "gen_ai.response.model",
        "gen_ai.response.id",
        "gen_ai.response.finish_reasons",
        "gen_ai.conversation.id",
        "gen_ai.request.max_tokens",
        "gen_ai.request.temperature",
        "gen_ai.request.top_p",
        "gen_ai.request.top_k",
        "gen_ai.request.stop_sequences",
        "gen_ai.request.frequency_penalty",
        "gen_ai.request.presence_penalty",
        "gen_ai.output.type",
    ):
        if key in span_attributes:
            assert attributes[key] == span_attributes[key], key
    for key, value in span_attributes.items():
        if key.startswith("gen_ai.usage.") or key.startswith("server."):
            assert attributes[key] == value, key


# ---------------------------------------------------------------------------
# Transport-mocked clients
# ---------------------------------------------------------------------------


def _anthropic_message(**overrides: Any) -> dict[str, Any]:
    body = {
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-5-5",
        "content": [{"type": "text", "text": "Rainy in Paris."}],
        "stop_reason": "end_turn",
        "stop_sequence": None,
        "usage": {"input_tokens": 12, "output_tokens": 5,
                  "cache_read_input_tokens": None, "cache_creation_input_tokens": None},
    }
    body.update(overrides)
    return body


def _anthropic_client(status: int = 200, body: dict[str, Any] | None = None) -> anthropic.Anthropic:
    def handler(request: anthropic_httpx.Request) -> anthropic_httpx.Response:
        if status >= 400:
            return anthropic_httpx.Response(status, json={"type": "error", "error": {"type": "api_error", "message": "boom"}})
        return anthropic_httpx.Response(200, json=body or _anthropic_message())

    return anthropic.Anthropic(api_key="test", max_retries=0, http_client=anthropic_httpx.Client(transport=anthropic_httpx.MockTransport(handler)))


def _sse(name: str, data: dict[str, Any]) -> bytes:
    return f"event: {name}\ndata: {json.dumps({'type': name, **data})}\n\n".encode()


def _anthropic_stream_client() -> anthropic.Anthropic:
    events = [
        _sse("message_start", {"message": {
            "id": "msg_stream_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 20, "output_tokens": 1},
        }}),
        _sse("content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}}),
        _sse("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": "Hello "}}),
        _sse("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": "world"}}),
        _sse("content_block_stop", {"index": 0}),
        _sse("message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None},
                               "usage": {"output_tokens": 7}}),
        _sse("message_stop", {}),
    ]
    return anthropic.Anthropic(api_key="test", max_retries=0, http_client=anthropic_httpx.Client(
        transport=anthropic_httpx.MockTransport(
            lambda r: anthropic_httpx.Response(200, headers={"content-type": "text/event-stream"}, content=b"".join(events)))))


def _responses_body(output: list[dict[str, Any]] | None = None) -> dict[str, Any]:
    return {
        "id": "resp_abc123",
        "object": "response",
        "created_at": 1_700_000_000,
        "status": "completed",
        "model": "gpt-5.5",
        "output": output if output is not None else [{
            "type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": "hi there", "annotations": []}],
        }],
        "usage": {
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 40},
            "output_tokens": 10,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 110,
        },
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
        "incomplete_details": None,
        "instructions": None,
        "metadata": {},
        "temperature": 1.0,
        "top_p": 1.0,
    }


def _openai_client(status: int = 200, body: dict[str, Any] | None = None) -> openai.OpenAI:
    def handler(request: httpx.Request) -> httpx.Response:
        if status >= 400:
            return httpx.Response(status, json={"error": {"message": "boom"}})
        return httpx.Response(200, json=body or _responses_body())

    return openai.OpenAI(api_key="sk-test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(handler)))


def _respond(client: openai.OpenAI) -> Any:
    return client.responses.create(
        model="gpt-5.5",
        instructions="Be brief.",
        input=[{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
        tools=[{"type": "function", "name": "search", "description": "d", "parameters": {}}],
    )


# ---------------------------------------------------------------------------
# 1. One event per call, per integration
# ---------------------------------------------------------------------------


def test_anthropic_create_writes_one_linked_event_with_structured_content(telemetry: _Telemetry) -> None:
    sdk = _sdk(telemetry)
    create = _anthropic_client().messages.create
    # Newer releases take no sampling settings.
    sampling = {"top_k": 40} if "top_k" in inspect.signature(create).parameters else {}
    with sdk.agent(name="weather", session_id="conv-1"):
        create(
            **sampling,
            model="claude-opus-5-5",
            max_tokens=256,
            stop_sequences=["END"],
            system="Be brief.",
            messages=[{"role": "user", "content": "Weather in Paris?"}],
            tools=[{"name": "get_weather", "description": "d", "input_schema": {"type": "object"}}],
        )

    span = telemetry.chat()
    record = telemetry.detail()
    assert (span.attributes or {}).get("gen_ai.request.top_k") == sampling.get("top_k")
    assert _plain((span.attributes or {})["gen_ai.request.stop_sequences"]) == ["END"]
    _assert_linked(record, span)
    _assert_copied_from_span(record, span)
    _assert_structured(record, *CONTENT_KEYS)
    attributes = _attributes(record)
    assert attributes["gen_ai.operation.name"] == "chat"
    assert attributes["gen_ai.provider.name"] == "anthropic"
    assert attributes["gen_ai.request.model"] == "claude-opus-5-5"
    assert attributes["gen_ai.response.model"] == "claude-opus-5-5"
    assert attributes["gen_ai.response.id"] == "msg_01"
    assert attributes["gen_ai.response.finish_reasons"] == ["end_turn"]
    assert attributes["gen_ai.conversation.id"] == "conv-1"
    assert attributes["gen_ai.usage.input_tokens"] == 12
    assert attributes["gen_ai.usage.output_tokens"] == 5
    assert attributes["gen_ai.input.messages"] == [
        {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]}
    ]
    assert attributes["gen_ai.system_instructions"] == [{"type": "text", "content": "Be brief."}]
    assert attributes["gen_ai.tool.definitions"][0]["name"] == "get_weather"
    output = attributes["gen_ai.output.messages"]
    assert [m["role"] for m in output] == ["assistant"]
    assert output[0]["parts"] == [{"type": "text", "content": "Rainy in Paris."}]
    assert output[0]["finish_reason"]
    # event_only: nothing on the span.
    for key in CONTENT_KEYS:
        assert key not in (span.attributes or {})


def test_anthropic_messages_stream_writes_one_event_when_the_stream_ends(telemetry: _Telemetry) -> None:
    _sdk(telemetry)
    with _anthropic_stream_client().messages.stream(
        model="claude-opus-5-5", max_tokens=256, messages=[{"role": "user", "content": "hi"}]
    ) as stream:
        final = stream.get_final_message()

    span = telemetry.chat()
    record = telemetry.detail()
    _assert_linked(record, span)
    _assert_copied_from_span(record, span)
    _assert_structured(record, "gen_ai.input.messages", "gen_ai.output.messages")
    attributes = _attributes(record)
    assert attributes["gen_ai.provider.name"] == "anthropic"
    assert attributes["gen_ai.response.id"] == final.id == "msg_stream_1"
    assert attributes["gen_ai.response.finish_reasons"] == ["end_turn"]
    assert attributes["gen_ai.usage.output_tokens"] == 7
    assert attributes["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "hi"}]}]
    assert attributes["gen_ai.output.messages"][0]["parts"] == [{"type": "text", "content": "Hello world"}]


@pytest.mark.parametrize("api", ["messages.stream", "create(stream=True)"])
def test_an_anthropic_stream_records_its_tool_definitions(telemetry: _Telemetry, api: str) -> None:
    _sdk(telemetry)
    tools = [{"name": "lookup", "description": "Look up a city", "input_schema": {"type": "object"}}]
    client = _anthropic_stream_client()
    request: dict[str, Any] = {
        "model": "claude-opus-5-5", "max_tokens": 256, "messages": [{"role": "user", "content": "hi"}], "tools": tools,
    }
    if api == "messages.stream":
        with client.messages.stream(**request) as stream:
            stream.get_final_message()
    else:
        for _ in client.messages.create(stream=True, **request):
            pass

    attributes = _attributes(telemetry.detail())
    assert attributes["gen_ai.tool.definitions"] == tools


def test_openai_responses_create_writes_one_linked_event_with_structured_content(telemetry: _Telemetry) -> None:
    _sdk(telemetry)
    _respond(_openai_client())

    span = telemetry.chat()
    record = telemetry.detail()
    _assert_linked(record, span)
    _assert_copied_from_span(record, span)
    _assert_structured(record, *CONTENT_KEYS)
    attributes = _attributes(record)
    assert attributes["gen_ai.provider.name"] == "openai"
    assert attributes["gen_ai.request.model"] == attributes["gen_ai.response.model"] == "gpt-5.5"
    assert attributes["gen_ai.response.id"] == "resp_abc123"
    assert attributes["gen_ai.response.finish_reasons"] == ["completed"]
    assert attributes["gen_ai.usage.input_tokens"] == 100
    assert attributes["gen_ai.usage.output_tokens"] == 10
    assert attributes["gen_ai.usage.cache_read.input_tokens"] == 40
    assert attributes["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "hello"}]}]
    assert attributes["gen_ai.output.messages"] == [
        {"role": "assistant", "parts": [{"type": "text", "content": "hi there"}], "finish_reason": "stop"}
    ]


@pytest.mark.parametrize("structured_output", [False, True])
def test_langchain_chat_model_call_writes_one_linked_event(
    telemetry: _Telemetry, structured_output: bool,
) -> None:
    # The handler is driven the way LangChain calls it, with duck-typed messages:
    # langchain itself may be absent (or unimportable) where this suite runs.
    from tests.test_otel_conformance import _make_llm_result, _make_message, _serialized

    from struct_sdk.langchain import StructCallbackHandler

    sdk = _sdk(telemetry)
    handler = StructCallbackHandler(sdk, sdk.get_tracer("struct-sdk-langchain"), sdk.get_logger("struct-sdk-langchain"))
    run_id = uuid.uuid4()
    handler.on_chat_model_start(
        _serialized("ChatAnthropic", module_path="langchain_anthropic"),
        [[_make_message("SystemMessage", content="Be brief."), _make_message("HumanMessage", content="Weather in Paris?")]],
        run_id=run_id,
        invocation_params={
            "model": "claude-opus-5-5",
            "top_k": 40,
            "stop": ["END"],
            "frequency_penalty": 0.2,
            "presence_penalty": 0.3,
            **({"tool_choice": {"type": "tool", "name": "Weather"}} if structured_output else {}),
        },
    )
    handler.on_llm_end(
        _make_llm_result(_make_message(
            "AIMessage",
            content="Rainy in Paris.",
            tool_calls=[{"name": "Weather", "args": {"forecast": "rain"}, "id": "call_weather"}]
            if structured_output else [],
            id="lc-run-1",
            usage_metadata={"input_tokens": 9, "output_tokens": 4, "total_tokens": 13},
            response_metadata={"finish_reason": "stop", "model_name": "claude-opus-5-5"},
        )),
        run_id=run_id,
    )

    span = telemetry.chat()
    record = telemetry.detail()
    span_attributes = dict(span.attributes or {})
    for key, expected in {
        "gen_ai.request.top_k": 40,
        "gen_ai.request.stop_sequences": ["END"],
        "gen_ai.request.frequency_penalty": 0.2,
        "gen_ai.request.presence_penalty": 0.3,
    }.items():
        assert _plain(span_attributes[key]) == expected, key
    if structured_output:
        assert span_attributes["gen_ai.output.type"] == "json"
    else:
        assert "gen_ai.output.type" not in span_attributes
        assert "gen_ai.output.type" not in _attributes(record)
    _assert_linked(record, span)
    _assert_copied_from_span(record, span)
    _assert_structured(record, "gen_ai.input.messages", "gen_ai.output.messages")
    attributes = _attributes(record)
    assert attributes["gen_ai.provider.name"] == "anthropic"
    assert attributes["gen_ai.request.model"] == "claude-opus-5-5"
    assert attributes["gen_ai.usage.input_tokens"] == 9
    assert attributes["gen_ai.usage.output_tokens"] == 4
    assert attributes["gen_ai.response.finish_reasons"] == ["stop"]
    users = [m for m in attributes["gen_ai.input.messages"] if m["role"] == "user"]
    assert users == [{"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]}]
    output = attributes["gen_ai.output.messages"]
    assert output[0]["role"] == "assistant"
    assert {"type": "text", "content": "Rainy in Paris."} in output[0]["parts"]


# ---------------------------------------------------------------------------
# 2-4. Content modes
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("outcome", ["answer", "error"])
def test_langchain_keeps_an_oversized_multipart_prompt(telemetry: _Telemetry, outcome: str) -> None:
    """Ten 15,000-character text blocks pass the 128 KiB cap: the record keeps the
    leading whole parts as valid structured content, on success and on error."""
    from tests.test_otel_conformance import _make_llm_result, _make_message, _serialized

    from struct_sdk.langchain import StructCallbackHandler

    sdk = _sdk(telemetry)
    handler = StructCallbackHandler(sdk, sdk.get_tracer("struct-sdk-langchain"), sdk.get_logger("struct-sdk-langchain"))
    run_id = uuid.uuid4()
    blocks = [{"type": "text", "text": f"{i}" * 15_000} for i in range(10)]
    handler.on_chat_model_start(
        _serialized("ChatAnthropic", module_path="langchain_anthropic"),
        [[_make_message("HumanMessage", content=blocks)]],
        run_id=run_id,
        invocation_params={"model": "claude-opus-5-5"},
    )
    if outcome == "answer":
        handler.on_llm_end(_make_llm_result(_make_message("AIMessage", content="ok")), run_id=run_id)
    else:
        handler.on_llm_error(RuntimeError("provider down"), run_id=run_id)

    attributes = _attributes(telemetry.detail())
    [message] = attributes["gen_ai.input.messages"]
    assert message["role"] == "user" and message["parts"]
    assert message["parts"][0]["content"].startswith("0" * 100)


def test_span_and_event_puts_content_on_the_span_and_the_event(telemetry: _Telemetry) -> None:
    _sdk(telemetry, ContentCaptureMode.SPAN_AND_EVENT)
    _respond(_openai_client())

    span = telemetry.chat()
    record = telemetry.detail()
    _assert_linked(record, span)
    _assert_structured(record, *CONTENT_KEYS)
    attributes = _attributes(record)
    for key in CONTENT_KEYS:
        on_span = (span.attributes or {})[key]
        assert isinstance(on_span, str), f"{key} on the span must be a JSON string"
        assert json.loads(on_span) == attributes[key], key


def test_span_only_writes_no_log_records(telemetry: _Telemetry) -> None:
    _sdk(telemetry, ContentCaptureMode.SPAN_ONLY)
    _respond(_openai_client())
    _anthropic_client().messages.create(
        model="claude-opus-5-5", max_tokens=16, messages=[{"role": "user", "content": "hi"}]
    )

    assert len(telemetry.chats()) == 2
    for span in telemetry.chats():
        assert isinstance((span.attributes or {})["gen_ai.input.messages"], str)
    assert telemetry.records() == []


def test_none_writes_no_log_records_and_no_span_content(telemetry: _Telemetry) -> None:
    _sdk(telemetry, ContentCaptureMode.NONE)
    _respond(_openai_client())
    _anthropic_client().messages.create(
        model="claude-opus-5-5", max_tokens=16, system="sys", messages=[{"role": "user", "content": "hi"}]
    )

    assert len(telemetry.chats()) == 2
    for span in telemetry.chats():
        for key in CONTENT_KEYS:
            assert key not in (span.attributes or {}), key
        assert "gen_ai.usage.input_tokens" in (span.attributes or {})
    assert telemetry.records() == []


# ---------------------------------------------------------------------------
# 5. Failed call
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("provider", ["openai", "anthropic"])
def test_a_failed_call_writes_error_type_with_input_and_no_output(telemetry: _Telemetry, provider: str) -> None:
    _sdk(telemetry)
    with pytest.raises(Exception) as raised:
        if provider == "openai":
            _respond(_openai_client(status=500))
        else:
            _anthropic_client(status=500).messages.create(
                model="claude-opus-5-5", max_tokens=16, messages=[{"role": "user", "content": "hi"}]
            )

    span = telemetry.chat()
    record = telemetry.detail()
    _assert_linked(record, span)
    attributes = _attributes(record)
    assert attributes["error.type"] == type(raised.value).__name__
    assert attributes["error.type"] == (span.attributes or {})["error.type"]
    assert attributes["gen_ai.input.messages"]
    assert "gen_ai.output.messages" not in attributes


# ---------------------------------------------------------------------------
# 6. 128 KiB cap
# ---------------------------------------------------------------------------


def test_an_oversized_history_is_capped_to_whole_messages(telemetry: _Telemetry) -> None:
    from struct_sdk._genai_content import _MAX_FIELD_SIZE

    _sdk(telemetry)
    history = [
        {"role": "user" if i % 2 == 0 else "assistant", "content": f"turn {i} " + "x" * (_MAX_FIELD_SIZE - 100)}
        for i in range(20)
    ]
    history.append({"role": "user", "content": "last"})
    _anthropic_client().messages.create(model="claude-opus-5-5", max_tokens=16, messages=history)

    messages = _attributes(telemetry.detail())["gen_ai.input.messages"]
    assert isinstance(messages, list) and messages
    assert len(json.dumps(messages)) <= 128 * 1024
    assert len(messages) < len(history), "the history was not capped"
    for message in messages:  # whole elements only: every kept message is complete
        assert message["role"] in ("user", "assistant")
        assert message["parts"] and all(
            part["type"] == "text" and isinstance(part["content"], str) for part in message["parts"]
        )


# ---------------------------------------------------------------------------
# 7. pydantic-ai in event_only
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_pydantic_ai_event_only_moves_chat_content_to_one_event_per_request(telemetry: _Telemetry) -> None:
    from tests.test_pydantic_ai import _weather_agent

    _sdk(telemetry)
    result = await _weather_agent().run("Weather in Paris?")
    assert result.output == "Rainy in Paris."

    spans = telemetry.spans.get_finished_spans()
    chats = telemetry.chats()
    assert len(chats) == 2
    for chat in chats:
        for key in CONTENT_KEYS:
            assert key not in (chat.attributes or {}), f"{key} stayed on {chat.name}"
    agent = next(s for s in spans if s.name == "invoke_agent assistant")
    assert "pydantic_ai.all_messages" not in (agent.attributes or {})
    assert "final_result" not in (agent.attributes or {})
    tool = next(s for s in spans if s.name == "execute_tool get_weather")
    assert "Paris" in str((tool.attributes or {})["gen_ai.tool.call.arguments"])
    assert "rainy in Paris" in str((tool.attributes or {})["gen_ai.tool.call.result"])

    details = telemetry.details()
    assert len(details) == 2, "one operation.details event per model request"
    assert sorted(r.span_id for r in details) == sorted(c.context.span_id for c in chats)
    by_span = {r.span_id: r for r in details}
    first, second = (by_span[c.context.span_id] for c in chats)
    for record, chat in ((first, chats[0]), (second, chats[1])):
        _assert_linked(record, chat)
        _assert_structured(record, "gen_ai.input.messages", "gen_ai.output.messages")
    first_attributes, second_attributes = _attributes(first), _attributes(second)
    assert "Weather in Paris?" in json.dumps(first_attributes["gen_ai.input.messages"])
    assert "Be brief." in json.dumps(first_attributes.get("gen_ai.system_instructions", ""))
    assert "get_weather" in json.dumps(first_attributes["gen_ai.output.messages"])
    assert "Rainy in Paris." in json.dumps(second_attributes["gen_ai.output.messages"])


# ---------------------------------------------------------------------------
# 8. Null values are preserved and encode
# ---------------------------------------------------------------------------


def test_null_values_in_content_are_kept_and_encode(telemetry: _Telemetry) -> None:
    """Tool arguments and schemas carry nulls; the record keeps them, and the OTLP
    log encoder accepts them in structured values."""
    _sdk(telemetry)
    tool_call = _responses_body(output=[{
        "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "search",
        "arguments": '{"q": null}', "status": "completed",
    }])
    _openai_client(body=tool_call).responses.create(
        model="gpt-5.5",
        input=[
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "call_0", "name": "search", "arguments": '{"q": null}'},
            {"type": "function_call_output", "call_id": "call_0", "output": "none found"},
        ],
        tools=[{"type": "function", "name": "search", "description": None, "parameters": {"q": None}}],
    )
    _anthropic_client(body=_anthropic_message(content=[
        {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"q": None}},
    ], stop_reason="tool_use")).messages.create(
        model="claude-opus-5-5",
        max_tokens=16,
        messages=[{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": None}]}],
        tools=[{"name": "lookup", "description": None, "input_schema": {"type": "object"}}],
    )

    from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs

    details = telemetry.details()
    assert len(details) == 2
    openai_input = details[0].attributes["gen_ai.input.messages"]
    calls = [p for m in openai_input for p in m["parts"] if p.get("type") == "tool_call"]
    assert calls and calls[0]["arguments"] == {"q": None}
    anthropic_output = details[1].attributes["gen_ai.output.messages"]
    assert anthropic_output[0]["parts"][0]["arguments"] == {"q": None}
    encode_logs(telemetry.logs.get_finished_logs())  # does not raise


# ---------------------------------------------------------------------------
# 9. Buffer hygiene (review findings): sampled-out spans, abandoned spans, failures
# ---------------------------------------------------------------------------


def test_a_sampled_out_span_keeps_nothing(telemetry: _Telemetry) -> None:
    """A non-recording span never reaches a processor, so it never takes content."""
    from opentelemetry import trace

    import struct_sdk._operation_details as details_module

    sdk = _sdk(telemetry)
    span = trace.NonRecordingSpan(
        trace.SpanContext(trace_id=0xABC, span_id=0xDEF, is_remote=False, trace_flags=trace.TraceFlags(0))
    )
    details_module.record_content(sdk, span, "gen_ai.input.messages", [{"role": "user", "parts": []}])
    assert getattr(span, details_module._CONTENT_ATTR, None) is None
    assert len(details_module._live_spans) == 0


def test_content_lives_on_the_span_and_goes_with_it(telemetry: _Telemetry) -> None:
    """Nothing global holds a call's content: a span that never ends (an abandoned
    run) is collected with its content, and an ended span keeps none."""
    import gc
    import weakref

    import struct_sdk._operation_details as details_module

    sdk = _sdk(telemetry)
    tracer = sdk._tracer_provider.get_tracer("test")  # type: ignore[union-attr]
    abandoned = tracer.start_span("chat abandoned", attributes={"gen_ai.operation.name": "chat"})
    details_module.record_content(sdk, abandoned, "gen_ai.input.messages", [{"role": "user", "parts": []}])
    assert getattr(abandoned, details_module._CONTENT_ATTR)
    ref = weakref.ref(abandoned)
    del abandoned
    gc.collect()
    assert ref() is None

    live = tracer.start_span("chat live", attributes={"gen_ai.operation.name": "chat"})
    details_module.record_content(sdk, live, "gen_ai.input.messages", [{"role": "user", "parts": [{"type": "text", "content": "q"}]}])
    live.end()
    assert getattr(live, details_module._CONTENT_ATTR) is None
    [record] = telemetry.details()
    assert record.span_id == live.get_span_context().span_id


def test_an_sdk_without_the_ending_hook_still_writes_the_record(
    telemetry: _Telemetry, monkeypatch: pytest.MonkeyPatch
) -> None:
    """opentelemetry-sdk before 1.40 never calls ``_on_ending``: the record is written
    from ``on_end`` through the weak live-span index, which then lets the span go."""
    import struct_sdk._operation_details as details_module

    monkeypatch.setattr(details_module, "_ENDING_HOOK", False)
    sdk = _sdk(telemetry)
    tracer = sdk._tracer_provider.get_tracer("test")  # type: ignore[union-attr]
    span = tracer.start_span("chat old-sdk", attributes={"gen_ai.operation.name": "chat"})
    details_module.record_content(sdk, span, "gen_ai.input.messages", [{"role": "user", "parts": [{"type": "text", "content": "q"}]}])
    span.end()
    [record] = telemetry.details()
    assert record.span_id == span.get_span_context().span_id
    assert record.attributes["gen_ai.input.messages"][0]["parts"][0]["content"] == "q"
    assert len(details_module._live_spans) == 0


def test_values_otlp_cannot_hold_are_kept_losslessly(telemetry: _Telemetry) -> None:
    """An integer beyond int64 and a lone surrogate in tool arguments would make the
    encoder drop the whole attribute: they become their decimal string and JSON
    escape, and the assistant text beside them survives encoding."""
    from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs

    _sdk(telemetry)
    body = json.dumps(_anthropic_message(content=[
        {"type": "text", "text": "Looking it up."},
        {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"big": 2**64, "odd": "\ud800", "n": None}},
    ], stop_reason="tool_use")).encode()  # ensure_ascii: the surrogate travels escaped, as from a real API
    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=anthropic_httpx.Client(transport=anthropic_httpx.MockTransport(
        lambda r: anthropic_httpx.Response(200, headers={"content-type": "application/json"}, content=body))))
    client.messages.create(model="claude-opus-5-5", max_tokens=16, messages=[{"role": "user", "content": "hi"}])
    record = telemetry.detail()
    parts = record.attributes["gen_ai.output.messages"][0]["parts"]
    assert parts[0]["content"] == "Looking it up."
    assert parts[1]["arguments"] == {"big": str(2**64), "odd": "\\ud800", "n": None}
    encoded = encode_logs(telemetry.logs.get_finished_logs())
    assert "Looking it up." in encoded.SerializeToString().decode("utf-8", "replace")

def test_tool_definitions_alone_write_no_record(telemetry: _Telemetry) -> None:
    """A failed pydantic-ai request buffers only tool definitions: no near-empty record."""
    import struct_sdk._operation_details as details_module

    sdk = _sdk(telemetry)
    span = sdk._tracer_provider.get_tracer("test").start_span(  # type: ignore[union-attr]
        "chat failing", attributes={"gen_ai.operation.name": "chat"}
    )
    details_module.record_content(sdk, span, "gen_ai.tool.definitions", [{"type": "function", "name": "t"}])
    span.end()
    assert telemetry.details() == []


@pytest.mark.asyncio
async def test_pydantic_ai_event_only_keeps_exception_text_off_spans(telemetry: _Telemetry) -> None:
    """Content capture is on for event modes, but an error's message can quote
    the prompt: only the exception type reaches pydantic-ai's spans."""
    from pydantic_ai import Agent
    from pydantic_ai.models.function import FunctionModel

    def fail(messages: Any, info: Any) -> Any:
        raise ValueError("leaked SECRET PROMPT TEXT")

    _sdk(telemetry)
    with pytest.raises(ValueError):
        await Agent(FunctionModel(fail), name="failing").run("q")
    for span in telemetry.spans.get_finished_spans():
        assert "SECRET" not in (span.status.description or ""), span.name
        for event in span.events:
            assert "SECRET" not in json.dumps(dict(event.attributes or {}), default=str), span.name


def test_encoding_never_grows_content_past_the_cap(telemetry: _Telemetry) -> None:
    """Large integers become quoted strings, which can push a capped value over
    128 KiB: the cap is applied again after encoding."""
    import struct_sdk._operation_details as details_module
    from struct_sdk._genai_content import _MAX_CONTENT_SIZE

    from struct_sdk._genai_content import truncate_and_serialize

    tools = [{"name": f"t{i}", "parameters": {"enum": [2**64 + j for j in range(40)]}} for i in range(400)]
    # The precondition: capped once it fits, but encoding pushes it over the cap.
    once = json.loads(truncate_and_serialize(tools))
    assert len(json.dumps(details_module._encodable(once))) > _MAX_CONTENT_SIZE
    structured = details_module._structured(tools)
    assert len(json.dumps(structured)) <= _MAX_CONTENT_SIZE
    assert structured and structured[0]["parameters"]["enum"][0] == str(2**64)


@pytest.mark.skipif(not hasattr(__import__("os"), "fork"), reason="needs fork")
def test_a_fork_while_the_lock_is_held_never_hangs_the_child(telemetry: _Telemetry) -> None:
    """Another thread holds the content lock at fork time: the child's next record
    must not block (the child gets a fresh lock)."""
    import os

    import struct_sdk._operation_details as details_module

    sdk = _sdk(telemetry)
    tracer = sdk._tracer_provider.get_tracer("test")  # type: ignore[union-attr]
    with details_module._lock:
        pid = os.fork()
        if pid == 0:  # child: buffer and end a call, then exit 0 if nothing hung
            span = tracer.start_span("chat child", attributes={"gen_ai.operation.name": "chat"})
            details_module.record_content(sdk, span, "gen_ai.input.messages", [{"role": "user", "parts": []}])
            span.end()
            os._exit(0)
    deadline = __import__("time").monotonic() + 10
    while __import__("time").monotonic() < deadline:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            assert os.waitstatus_to_exitcode(status) == 0
            return
        __import__("time").sleep(0.05)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    raise AssertionError("the forked child hung on the content lock")


def test_the_record_carries_the_otlp_event_name(telemetry: _Telemetry) -> None:
    """The conventions name the event through OTLP's event_name; the body keeps the
    same name for Struct's readers."""
    import struct_sdk._operation_details as details_module

    _sdk(telemetry)
    _anthropic_client().messages.create(model="claude-opus-5-5", max_tokens=16, messages=[{"role": "user", "content": "hi"}])
    record = telemetry.detail()
    assert record.body == OPERATION_DETAILS
    if details_module._LOG_RECORD_HAS_EVENT_NAME:
        assert record.event_name == OPERATION_DETAILS


def test_keys_otlp_cannot_hold_never_merge(telemetry: _Telemetry) -> None:
    """Tool arguments with keys ``"\\ud800"`` (a lone surrogate) and ``"\\\\ud800"`` (its
    escape, spelled out) stay distinct: the object is kept whole as escaped JSON text,
    and the message around it stays structured."""
    from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs

    _sdk(telemetry)
    body = json.dumps(_anthropic_message(content=[
        {"type": "text", "text": "Looking it up."},
        {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"\ud800": 1, "\\ud800": 2}},
    ], stop_reason="tool_use")).encode()
    client = anthropic.Anthropic(api_key="test", max_retries=0, http_client=anthropic_httpx.Client(transport=anthropic_httpx.MockTransport(
        lambda r: anthropic_httpx.Response(200, headers={"content-type": "application/json"}, content=body))))
    client.messages.create(model="claude-opus-5-5", max_tokens=16, messages=[{"role": "user", "content": "hi"}])
    record = telemetry.detail()
    parts = record.attributes["gen_ai.output.messages"][0]["parts"]
    assert parts[0]["content"] == "Looking it up."
    arguments = parts[1]["arguments"]
    assert isinstance(arguments, str) and json.loads(arguments) == {"\ud800": 1, "\\ud800": 2}
    encode_logs(telemetry.logs.get_finished_logs())  # does not raise
