"""google-genai instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Exercises the REAL ``google.genai.Client`` (Gemini API and Vertex AI flavors)
with HTTP mocked at the httpx transport boundary (``HttpOptions.client_args`` /
``async_client_args``), the layer directly beneath the class-level patch.

In event modes a call's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``generate_content`` span, never as per-message events.
"""

from __future__ import annotations

import asyncio
import json
import logging
import threading
from typing import Any, AsyncIterator, Optional, Sequence

import httpx
import pytest
from google import genai
from google.genai import types
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.google_genai as struct_google
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    _pending_tool_calls,
    suppress_genai_token,
    reset_genai,
)
from tests.fault_injection import ThrowingSpan, make_throwing_tracer
from tests.framework_calls import framework_call_ends_on_another_task

ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]
OPERATION_DETAILS = "gen_ai.client.inference.operation.details"
CONTENT_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
)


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
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture(autouse=True)
def _restore() -> Any:
    yield
    struct_google.unpatch()
    _patched_integrations.clear()


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_google.unpatch()
        _patched_integrations.clear()
        sdk = StructSDK()
        sdk.init(
            ingest_key="pk-test-key",
            service_name="test-agent",
            endpoint="http://localhost:4318",
            content_capture=mode,
            auto_instrument=False,
        )
        sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
        sdk._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
        return sdk

    return make


# ---------------------------------------------------------------------------
# A mocked Gemini API
# ---------------------------------------------------------------------------


def _body(parts: list[dict[str, Any]], finish: str = "STOP") -> dict[str, Any]:
    return {
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": finish, "index": 0}],
        "usageMetadata": {
            "promptTokenCount": 100,
            "cachedContentTokenCount": 40,
            "candidatesTokenCount": 10,
            "thoughtsTokenCount": 3,
            "totalTokenCount": 113,
        },
        "modelVersion": "gemini-3.0-flash-001",
        "responseId": "resp-g1",
    }


class _Gemini:
    def __init__(
        self,
        parts: Optional[list[dict[str, Any]]] = None,
        status_code: int = 200,
        body: Optional[dict[str, Any]] = None,
        block_after: Optional[int] = None,
    ) -> None:
        self.parts = parts or [{"text": "Rainy in Paris."}]
        self.status_code = status_code
        self.body = body
        self.requests: list[dict[str, Any]] = []
        self.release: Optional[asyncio.Event] = None
        self.entered = asyncio.Event()
        # Async requests after the first ``block_after`` wait on ``release``.
        self.block_after = block_after
        self._async_requests = 0
        # A collected genai.Client closes its HTTP client: keep them alive.
        self._clients: list[genai.Client] = []

    def _respond(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(json.loads(request.content))
        if self.status_code >= 400:
            return httpx.Response(
                self.status_code, json={"error": {"code": self.status_code, "message": "boom", "status": "INTERNAL"}}
            )
        return httpx.Response(200, json=self.body or _body(self.parts))

    async def _arespond(self, request: httpx.Request) -> httpx.Response:
        self._async_requests += 1
        if self.block_after is not None and self._async_requests > self.block_after:
            if self.release is None:
                self.release = asyncio.Event()
            self.entered.set()
            await self.release.wait()
        else:
            self.entered.set()
            if self.release is not None and self.block_after is None:
                await self.release.wait()
        return self._respond(request)

    def client(self, vertexai: bool = False) -> genai.Client:
        options = types.HttpOptions(
            client_args={"transport": httpx.MockTransport(self._respond)},
            async_client_args={"transport": httpx.MockTransport(self._arespond)},
        )
        if vertexai:
            from google.oauth2.credentials import Credentials

            client = genai.Client(
                vertexai=True,
                project="demo-project",
                location="us-central1",
                credentials=Credentials(token="test-not-real"),  # type: ignore[no-untyped-call]
                http_options=options,
            )
        else:
            client = genai.Client(api_key="test-not-real", http_options=options)
        self._clients.append(client)
        return client


def _config(**extra: Any) -> types.GenerateContentConfig:
    return types.GenerateContentConfig(
        system_instruction="Be brief.", temperature=0.2, top_p=0.9, top_k=20, max_output_tokens=64, **extra
    )


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _spans(exporter: _InMemorySpanExporter, prefix: str = "generate_content") -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _one(exporter: _InMemorySpanExporter, prefix: str = "generate_content") -> ReadableSpan:
    spans = _spans(exporter, prefix)
    assert len(spans) == 1, [s.name for s in exporter.get_finished_spans()]
    return spans[0]


def _plain(value: Any) -> Any:
    """OTel stores sequence attribute values as tuples; compare them as lists."""
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    return value


def _call_detail(log_exporter: InMemoryLogExporter, span: ReadableSpan) -> dict[str, Any]:
    """The ONE ``operation.details`` record of the call ``span`` records.

    Asserts every log record is an operation.details record (no per-message
    ``gen_ai.*.message`` / ``gen_ai.choice`` events), exactly one is linked to
    ``span``, it was written when the span ended, and its content is
    structured. Returns its attributes, sequences as lists.
    """
    records = [r.log_record for r in log_exporter.get_finished_logs()]
    assert all(r.body == OPERATION_DETAILS for r in records), [r.body for r in records]
    linked = [r for r in records if r.span_id == span.context.span_id]
    assert len(linked) == 1, f"expected one operation.details record for the call, got {len(linked)}"
    record = linked[0]
    assert record.trace_id == span.context.trace_id
    assert record.timestamp == span.end_time
    assert record.severity_number == SeverityNumber.DEBUG
    raw = dict(record.attributes or {})
    assert raw["event.name"] == OPERATION_DETAILS
    for key in CONTENT_KEYS:
        if key in raw:
            assert isinstance(raw[key], (list, tuple)), f"{key} is not structured"
    return {k: _plain(v) for k, v in raw.items()}


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if (r.levelno >= logging.WARNING and not r.name.startswith("google"))
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("asynchronous", [False, True])
def test_generate_content_span_shape(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool
) -> None:
    make_sdk()
    client = _Gemini().client()
    if asynchronous:
        response = asyncio.run(
            client.aio.models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=_config())
        )
    else:
        response = client.models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=_config())

    assert response.text == "Rainy in Paris."
    span = _one(span_exporter)
    attrs = span.attributes
    assert span.name == "generate_content gemini-3.0-flash"
    assert span.kind == SpanKind.CLIENT
    assert span.status.status_code == StatusCode.OK
    assert attrs["gen_ai.operation.name"] == "generate_content"
    assert attrs["gen_ai.provider.name"] == "gcp.gemini"
    assert attrs["gen_ai.request.model"] == "gemini-3.0-flash"
    assert attrs["gen_ai.request.temperature"] == 0.2
    assert attrs["gen_ai.request.top_p"] == 0.9
    assert attrs["gen_ai.request.top_k"] == 20
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.response.model"] == "gemini-3.0-flash-001"
    # Older google-genai releases do not parse responseId; when parsed, it is set.
    assert attrs.get("gen_ai.response.id") == response.response_id
    assert attrs["gen_ai.response.finish_reasons"] == ("STOP",)
    # promptTokenCount already includes the cached tokens (inclusive total);
    # thoughts are output tokens the response also bills for.
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert attrs["gen_ai.usage.output_tokens"] == 13
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
    assert "gen_ai.conversation.id" not in attrs


def test_vertex_ai_client_reports_the_vertex_provider(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    _Gemini().client(vertexai=True).models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    assert _one(span_exporter).attributes["gen_ai.provider.name"] == "gcp.vertex_ai"


@pytest.mark.asyncio
async def test_struct_agent_session_parent_and_provider(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    client = _Gemini().client()
    async with sdk.agent(name="planner", session_id="sess-g"):
        await client.aio.models.generate_content(model="gemini-3.0-flash", contents="Weather?")

    span = _one(span_exporter)
    agent = _one(span_exporter, "invoke_agent planner")
    assert span.attributes["gen_ai.conversation.id"] == "sess-g"
    assert span.parent is not None and span.parent.span_id == agent.context.span_id
    assert agent.attributes["gen_ai.provider.name"] == "gcp.gemini"


def test_function_calls_queue_tool_call_ids(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    client = _Gemini(parts=[{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}, "id": "fc-1"}}]).client()

    with sdk.agent(name="planner"):
        client.models.generate_content(model="gemini-3.0-flash", contents="Weather?")
        pending = _pending_tool_calls.get()
        assert pending == {"get_weather": ["fc-1"]}

        @sdk.tool(name="get_weather")
        def get_weather(city: str) -> str:
            return "rainy"

        get_weather(city="Paris")

    tool = _one(span_exporter, "execute_tool get_weather")
    assert tool.attributes["gen_ai.tool.call.id"] == "fc-1"


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("mode", ALL_MODES)
def test_content_follows_the_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    client = _Gemini(parts=[{"text": "Calling."}, {"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}}]).client()
    contents = [
        types.Content(role="user", parts=[types.Part(text="Weather in Paris?")]),
        types.Content(role="model", parts=[types.Part(function_call=types.FunctionCall(name="lookup", args={"q": "x"}))]),
        types.Content(
            role="user",
            parts=[types.Part(function_response=types.FunctionResponse(name="lookup", response={"ok": True}))],
        ),
    ]
    tools = [types.Tool(function_declarations=[types.FunctionDeclaration(name="get_weather", description="Weather.")])]
    client.models.generate_content(model="gemini-3.0-flash", contents=contents, config=_config(tools=tools))

    span = _one(span_exporter)
    attrs = span.attributes
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    event_content = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    for key in CONTENT_KEYS:
        assert (key in attrs) is span_content, key
    expected = {
        "gen_ai.input.messages": [
            {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]},
            {"role": "assistant", "parts": [{"type": "tool_call", "name": "lookup", "arguments": {"q": "x"}}]},
            {"role": "tool", "parts": [{"type": "tool_call_response", "response": {"ok": True}}]},
        ],
        "gen_ai.system_instructions": [{"type": "text", "content": "Be brief."}],
        "gen_ai.tool.definitions": [{"type": "function", "name": "get_weather", "description": "Weather."}],
        "gen_ai.output.messages": [
            {
                "role": "assistant",
                "parts": [
                    {"type": "text", "content": "Calling."},
                    {"type": "tool_call", "name": "get_weather", "arguments": {"city": "Paris"}},
                ],
                "finish_reason": "stop",
            }
        ],
    }
    if span_content:
        assert {key: json.loads(attrs[key]) for key in CONTENT_KEYS} == expected
    if event_content:
        # One operation.details record for the call: its content structured,
        # its skeleton copied from the generate_content span.
        detail = _call_detail(log_exporter, span)
        assert {key: detail[key] for key in CONTENT_KEYS} == expected
        assert detail["gen_ai.operation.name"] == "generate_content"
        assert detail["gen_ai.provider.name"] == "gcp.gemini"
        assert detail["gen_ai.request.model"] == "gemini-3.0-flash"
        assert detail["gen_ai.response.model"] == "gemini-3.0-flash-001"
        assert detail["gen_ai.response.finish_reasons"] == ["STOP"]
        assert detail["gen_ai.usage.input_tokens"] == 100
        assert detail["gen_ai.usage.reasoning.output_tokens"] == 3
    else:
        assert log_exporter.get_finished_logs() == ()
    # Usage never depends on the mode.
    assert attrs["gen_ai.usage.input_tokens"] == 100


def test_request_shapes_google_accepts_are_normalized_without_touching_the_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    import copy

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    api = _Gemini()
    client = api.client()
    loose = [
        "Weather in Paris?",
        types.Part(function_call=types.FunctionCall(name="get_weather", args={"city": "Paris"})),
        types.Part(function_response=types.FunctionResponse(name="get_weather", response={"ok": True})),
    ]
    nested = [["first", "second"], "third"]
    camel = [
        {"role": "user", "parts": [{"text": "hi"}]},
        {"role": "model", "parts": [{"functionCall": {"name": "lookup", "args": {"myArg": 1}}}]},
    ]
    uploaded = [types.File(name="files/abc", uri="https://example.test/files/abc", mime_type="image/png"), "Describe it."]
    config = {"systemInstruction": "Be brief.", "topP": 0.5, "maxOutputTokens": 9}
    calls = [loose, nested, camel, uploaded]
    before = copy.deepcopy((calls, config))
    for contents in calls:
        client.models.generate_content(model="gemini-3.0-flash", contents=contents, config=config)
    assert (calls, config) == before

    spans = _spans(span_exporter)
    inputs = [json.loads(s.attributes["gen_ai.input.messages"]) for s in spans]
    assert inputs[0] == [
        {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]},
        {"role": "assistant", "parts": [{"type": "tool_call", "name": "get_weather", "arguments": {"city": "Paris"}}]},
        {"role": "tool", "parts": [{"type": "tool_call_response", "response": {"ok": True}}]},
    ]
    assert inputs[1] == [
        {"role": "user", "parts": [{"type": "text", "content": "first"}, {"type": "text", "content": "second"}]},
        {"role": "user", "parts": [{"type": "text", "content": "third"}]},
    ]
    assert inputs[2] == [
        {"role": "user", "parts": [{"type": "text", "content": "hi"}]},
        {"role": "assistant", "parts": [{"type": "tool_call", "name": "lookup", "arguments": {"myArg": 1}}]},
    ]
    assert inputs[3] == [
        {
            "role": "user",
            "parts": [
                {"type": "uri", "modality": "image", "uri": "https://example.test/files/abc", "mime_type": "image/png"},
                {"type": "text", "content": "Describe it."},
            ],
        }
    ]
    for span in spans:
        assert json.loads(span.attributes["gen_ai.system_instructions"]) == [{"type": "text", "content": "Be brief."}]
        assert span.attributes["gen_ai.request.top_p"] == 0.5
        assert span.attributes["gen_ai.request.max_tokens"] == 9


def test_tool_definitions_are_genai_tool_definitions(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)

    def lookup(query: str) -> str:
        """Look something up."""
        return "found"

    # Real annotations: google-genai 1.12 cannot parse this module's string ones.
    lookup.__annotations__ = {"query": str, "return": str}

    tools = [
        types.Tool(
            function_declarations=[
                types.FunctionDeclaration(
                    name="get_weather",
                    description="Weather.",
                    parameters=types.Schema(
                        type="OBJECT", properties={"city": types.Schema(type="STRING")}, required=["city"]
                    ),
                )
            ]
        ),
        types.Tool(google_search=types.GoogleSearch()),
        {"functionDeclarations": [{"name": "forecast", "parameters": {"type": "OBJECT"}}]},
        lookup,
    ]
    _Gemini().client().models.generate_content(
        model="gemini-3.0-flash",
        contents="Weather?",
        config=types.GenerateContentConfig(
            tools=tools, automatic_function_calling=types.AutomaticFunctionCallingConfig(disable=True)
        ),
    )

    definitions = json.loads(_one(span_exporter).attributes["gen_ai.tool.definitions"])
    assert definitions[:3] == [
        {
            "type": "function",
            "name": "get_weather",
            "description": "Weather.",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
        },
        {"type": "google_search", "name": "google_search"},
        {"type": "function", "name": "forecast", "parameters": {"type": "object"}},
    ]
    assert definitions[3]["type"] == "function"
    assert definitions[3]["name"] == "lookup"
    assert definitions[3]["description"] == "Look something up."
    assert definitions[3]["parameters"]["properties"]["query"]["type"] == "string"
    for definition in definitions:
        assert isinstance(definition.get("type"), str) and isinstance(definition.get("name"), str)


@pytest.mark.parametrize("mode", ALL_MODES)
def test_every_candidate_is_captured_with_its_own_finish_reason(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    body = _body([])
    body["candidates"] = [
        {"content": {"role": "model", "parts": [{"text": "first"}]}, "finishReason": "STOP", "index": 0},
        {
            "content": {
                "role": "model",
                "parts": [{"text": "second"}, {"functionCall": {"name": "get_weather", "args": {}, "id": "fc-2"}}],
            },
            "finishReason": "MAX_TOKENS",
            "index": 1,
        },
    ]
    with sdk.agent(name="planner"):
        _Gemini(body=body).client().models.generate_content(
            model="gemini-3.0-flash", contents="Weather?", config=types.GenerateContentConfig(candidate_count=2)
        )
        # Only the first candidate is the answer the caller acts on.
        assert not (_pending_tool_calls.get() or {}).get("get_weather")

    span = _one(span_exporter)
    attrs = span.attributes
    assert attrs["gen_ai.response.finish_reasons"] == ("STOP", "MAX_TOKENS")
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    event_content = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    assert ("gen_ai.output.messages" in attrs) is span_content
    if span_content:
        output = json.loads(attrs["gen_ai.output.messages"])
        assert [(m["parts"][0]["content"], m["finish_reason"]) for m in output] == [("first", "stop"), ("second", "length")]
    if event_content:
        # One record for the call, one output message per candidate.
        output = _call_detail(log_exporter, span)["gen_ai.output.messages"]
        assert [(m["parts"][0]["content"], m["finish_reason"]) for m in output] == [("first", "stop"), ("second", "length")]
    else:
        assert log_exporter.get_finished_logs() == ()


@pytest.mark.parametrize("mode", [ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_ONLY])
def test_output_messages_follow_the_candidate_index(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    body = _body([])
    body["candidates"] = [
        {"content": {"role": "model", "parts": [{"text": "second"}]}, "finishReason": "MAX_TOKENS", "index": 1},
        {"content": {"role": "model", "parts": [{"text": "first"}]}, "finishReason": "STOP", "index": 0},
    ]
    _Gemini(body=body).client().models.generate_content(
        model="gemini-3.0-flash", contents="Weather?", config=types.GenerateContentConfig(candidate_count=2)
    )

    span = _one(span_exporter)
    if mode is ContentCaptureMode.EVENT_ONLY:
        output = _call_detail(log_exporter, span)["gen_ai.output.messages"]
    else:
        output = json.loads(span.attributes["gen_ai.output.messages"])
    assert [(m["parts"][0]["content"], m["finish_reason"]) for m in output] == [("first", "stop"), ("second", "length")]


@pytest.mark.parametrize(
    "raw, expected",
    [
        ("STOP", "stop"),
        ("MAX_TOKENS", "length"),
        ("SAFETY", "content_filter"),
        ("IMAGE_PROHIBITED_CONTENT", "content_filter"),
        ("UNEXPECTED_TOOL_CALL", "unexpected_tool_call"),
        ("TOO_MANY_TOOL_CALLS", "too_many_tool_calls"),
        ("OTHER", "other"),
    ],
)
def test_unmapped_finish_reasons_keep_the_provider_reason(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, raw: str, expected: str
) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    _Gemini(body=_body([{"text": "x"}], finish=raw)).client().models.generate_content(
        model="gemini-3.0-flash", contents="Weather?"
    )
    attrs = _one(span_exporter).attributes
    assert json.loads(attrs["gen_ai.output.messages"])[0]["finish_reason"] == expected
    assert attrs["gen_ai.response.finish_reasons"] == (raw,)


def test_blob_previews_are_base64_with_their_modality(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    import base64

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    png = b"\x89PNG\r\n"
    large = bytes(range(256)) * 3
    contents = [
        types.Part(inline_data=types.Blob(data=png, mime_type="image/png")),
        types.Part(inline_data=types.Blob(data=large, mime_type="audio/wav")),
        types.Part(inline_data=types.Blob(data=b"%PDF", mime_type="application/pdf")),
        types.Part(file_data=types.FileData(file_uri="https://example.test/document.pdf", mime_type="application/pdf")),
        "Describe these.",
    ]
    _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents=contents)

    parts = json.loads(_one(span_exporter).attributes["gen_ai.input.messages"])[0]["parts"]
    assert parts[0] == {
        "type": "blob",
        "modality": "image",
        "mime_type": "image/png",
        "content": base64.b64encode(png).decode(),
    }
    assert parts[1]["modality"] == "audio"
    assert base64.b64decode(parts[1]["content"], validate=True) == large[:256]
    assert parts[1]["struct.truncated"] is True
    assert parts[2]["modality"] == "document"
    assert parts[3]["modality"] == "document"
    assert parts[3]["uri"] == "https://example.test/document.pdf"


@pytest.mark.parametrize("mode", ALL_MODES)
def test_thoughts_are_never_sent(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    contents = [
        types.Content(role="user", parts=[types.Part(text="Weather in Paris?")]),
        types.Content(
            role="model",
            parts=[types.Part(text="SECRET-REQUEST-THOUGHT", thought=True), types.Part(text="Checking.")],
        ),
        types.Content(role="user", parts=[types.Part(text="And tomorrow?")]),
    ]
    api = _Gemini(parts=[
        {"text": "SECRET-RESPONSE-THOUGHT", "thought": True},
        {"functionCall": {"name": "get_weather", "id": "SECRET-THOUGHT-CALL", "args": {}}, "thought": True},
        {"text": "Rain again."},
    ])
    api.client().models.generate_content(model="gemini-3.0-flash", contents=contents, config=_config())

    with sdk.tool(name="get_weather"):
        pass

    attrs = _one(span_exporter).attributes
    exported = json.dumps([dict(s.attributes or {}) for s in span_exporter.get_finished_spans()])
    exported += json.dumps([dict(r.log_record.attributes or {}) for r in log_exporter.get_finished_logs()], default=str)
    assert "SECRET-REQUEST-THOUGHT" not in exported
    assert "SECRET-RESPONSE-THOUGHT" not in exported
    assert "SECRET-THOUGHT-CALL" not in exported
    # The thoughts still count as reasoning output tokens.
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
    assert attrs["gen_ai.usage.output_tokens"] == 13
    if mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        assert "Checking." in attrs["gen_ai.input.messages"]
        assert "Rain again." in attrs["gen_ai.output.messages"]
    if mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        detail = _call_detail(log_exporter, _one(span_exporter))
        assert detail["gen_ai.input.messages"][1] == {
            "role": "assistant", "parts": [{"type": "text", "content": "Checking."}],
        }
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rain again."}], "finish_reason": "stop"}
        ]
    else:
        assert log_exporter.get_finished_logs() == ()


def test_no_content_is_mapped_when_capture_is_off(make_sdk: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    make_sdk(ContentCaptureMode.NONE)
    calls: list[str] = []
    for name in ("_messages", "_system_parts", "_tool_definitions", "_parts"):
        original = getattr(struct_google, name)

        def spy(*args: Any, _name: str = name, _original: Any = original, **kwargs: Any) -> Any:
            calls.append(_name)
            return _original(*args, **kwargs)

        monkeypatch.setattr(struct_google, name, spy)
    _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=_config())
    assert calls == []


# ---------------------------------------------------------------------------
# Owner per span
# ---------------------------------------------------------------------------


def test_a_framework_that_owns_the_call_suppresses_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _Gemini()
    pair = suppress_genai_token()
    try:
        response = api.client().models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    finally:
        reset_genai(pair)
    assert response.text == "Rainy in Paris."
    assert len(api.requests) == 1
    assert _spans(span_exporter) == []


@pytest.mark.asyncio
async def test_a_call_after_a_frameworks_own_has_a_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    await framework_call_ends_on_another_task()
    await _Gemini().client().aio.models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    assert len(_spans(span_exporter)) == 1


@pytest.mark.parametrize("scope", ["gcp.vertex.agent", "opentelemetry.instrumentation.google_genai"])
def test_an_outer_inference_span_from_adk_or_the_upstream_library_owns_the_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, scope: str
) -> None:
    sdk = make_sdk()
    outer = sdk._tracer_provider.get_tracer(scope)  # type: ignore[union-attr]
    with outer.start_as_current_span(
        "generate_content gemini-3.0-flash", attributes={"gen_ai.operation.name": "generate_content"}
    ):
        _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents="Weather?")

    assert [s.instrumentation_scope.name for s in _spans(span_exporter)] == [scope]


def test_an_outer_inference_span_that_is_not_recording_does_not_suppress(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    # AI-only mode with ADK and no host OpenTelemetry: ADK traces through the
    # global no-op tracer, so its span records nothing and Struct's does.
    with otel_trace.NoOpTracer().start_as_current_span("generate_content x"):
        _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    assert len(_spans(span_exporter)) == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("full_app", [False, True])
@pytest.mark.parametrize("asynchronous", [False, True])
async def test_ddtrace_owned_google_calls_are_left_alone_only_in_full_app_mode(
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    full_app: bool,
    asynchronous: bool,
) -> None:
    from google.genai.models import AsyncModels, Models
    from struct_sdk import _auto

    original_sync, original_async = Models.generate_content, AsyncModels.generate_content
    calls: list[str] = []

    def native_sync(*args: Any, **kwargs: Any) -> Any:
        calls.append("sync")
        return original_sync(*args, **kwargs)

    async def native_async(*args: Any, **kwargs: Any) -> Any:
        calls.append("async")
        return await original_async(*args, **kwargs)

    monkeypatch.setattr(Models, "generate_content", native_sync)
    monkeypatch.setattr(AsyncModels, "generate_content", native_async)
    monkeypatch.setattr(_auto, "_ddtrace_instrumented", lambda: {"google_genai"})
    # This test exercises init's ownership selection, not global-provider setup.
    monkeypatch.setattr(_auto, "enable", lambda *args, **kwargs: None)
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", auto_instrument=full_app)
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))
    client = _Gemini().client()
    if asynchronous:
        result = await client.aio.models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    else:
        result = client.models.generate_content(model="gemini-3.0-flash", contents="Weather?")

    assert result.text == "Rainy in Paris."
    assert calls == ["async" if asynchronous else "sync"]
    assert len(_spans(span_exporter)) == (0 if full_app else 1)
    if full_app:
        assert Models.generate_content is native_sync
        assert AsyncModels.generate_content is native_async


def test_a_host_upstream_instrumentor_is_left_alone(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    from google.genai.models import Models

    original = Models.generate_content

    def marked(*args: Any, **kwargs: Any) -> Any:
        return original(*args, **kwargs)

    marked.__wrapped__ = original  # type: ignore[attr-defined]
    marked.__code__ = marked.__code__.replace(co_filename="/x/opentelemetry/instrumentation/google_genai/generate_content.py")
    monkeypatch.setattr(Models, "generate_content", marked)

    struct_google.patch(_bare_sdk())
    assert Models.generate_content is marked


def _bare_sdk() -> StructSDK:
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", auto_instrument=False)
    return sdk


def test_streaming_passes_through_without_a_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    api = _Gemini()
    client = api.client()
    stream = client.models.generate_content_stream(model="gemini-3.0-flash", contents="Weather?")
    assert stream is not None
    assert _spans(span_exporter) == []


# ---------------------------------------------------------------------------
# Errors and fault isolation
# ---------------------------------------------------------------------------


def test_api_errors_re_raise_unchanged_and_mark_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    from google.genai import errors

    make_sdk(ContentCaptureMode.EVENT_ONLY)
    with pytest.raises(errors.ServerError):
        _Gemini(status_code=500).client().models.generate_content(model="gemini-3.0-flash", contents="Weather?")

    span = _one(span_exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "ServerError"
    # The call's record still carries what was sent, and the error; no output.
    detail = _call_detail(log_exporter, span)
    assert detail["error.type"] == "ServerError"
    assert detail["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "Weather?"}]}]
    assert "gen_ai.output.messages" not in detail


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_spans_never_break_the_call(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_google.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_google.patch(sdk)

    response = _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=_config())
    assert response.text == "Rainy in Paris."
    assert _loud_records(caplog) == []


@pytest.mark.parametrize("hook", ["_messages", "_system_parts", "_tool_definitions", "_parts", "_finish_reason"])
def test_a_failing_content_mapper_never_changes_the_result(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
    monkeypatch: pytest.MonkeyPatch,
    hook: str,
) -> None:
    from google.genai import errors

    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    ran: list[str] = []

    def broken(*args: Any, **kwargs: Any) -> Any:
        ran.append(hook)
        raise RuntimeError(f"{hook} boom")

    monkeypatch.setattr(struct_google, hook, broken)
    tools = [types.Tool(function_declarations=[types.FunctionDeclaration(name="get_weather")])]
    config = _config(tools=tools)

    response = _Gemini().client().models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=config)
    assert response.text == "Rainy in Paris."
    assert ran, f"{hook} never ran"

    struct_google.unpatch()
    with pytest.raises(errors.ServerError) as bare:
        _Gemini(status_code=500).client().models.generate_content(model="gemini-3.0-flash", contents="Weather?")
    struct_google.patch(make_sdk(ContentCaptureMode.SPAN_AND_EVENT))
    monkeypatch.setattr(struct_google, hook, broken)
    with pytest.raises(errors.ServerError) as traced:
        _Gemini(status_code=500).client().models.generate_content(model="gemini-3.0-flash", contents="Weather?", config=config)
    assert (type(traced.value), str(traced.value), traced.value.code) == (type(bare.value), str(bare.value), bare.value.code)
    assert _loud_records(caplog) == []
    assert [s.status.status_code for s in _spans(span_exporter)][-1] == StatusCode.ERROR


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and serving model
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_cancel_mid_call_ends_the_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    api = _Gemini()
    api.release = asyncio.Event()
    client = api.client()
    task = asyncio.create_task(client.aio.models.generate_content(model="gemini-3.0-flash", contents="hi"))
    await asyncio.wait_for(api.entered.wait(), timeout=5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    span = _one(span_exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "CancelledError"
    assert _loud_records(caplog) == []
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    from tests.asgi_disconnect import stream_until_disconnect

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    # The first model call answers; the second is still waiting on the API
    # when the client goes away.
    api = _Gemini(block_after=1)
    client = api.client()
    finished: list[bool] = []
    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            async with sdk.agent(name="support", session_id="sse-1"):
                for _ in range(20):
                    response = await client.aio.models.generate_content(model="gemini-3.0-flash", contents="hi")
                    yield f"data: {response.text}\n\n"
            finished.append(True)

        return StreamingResponse(events(), media_type="text/event-stream")

    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)

    assert sent == 1 and finished == []
    assert api._async_requests == 2  # the second call was in flight at the disconnect
    spans = span_exporter.get_finished_spans()
    ids = [s.context.span_id for s in spans]
    assert len(ids) == len(set(ids))
    calls = _spans(span_exporter)
    assert [c.status.status_code for c in calls] == [StatusCode.OK, StatusCode.ERROR]
    assert calls[1].attributes["error.type"] == "CancelledError"
    # One operation.details record per call: the cancelled one has its input
    # and the error, and no output.
    answered, cancelled = (_call_detail(log_exporter, c) for c in calls)
    assert answered["gen_ai.output.messages"][0]["parts"] == [{"type": "text", "content": "Rainy in Paris."}]
    assert answered["gen_ai.conversation.id"] == cancelled["gen_ai.conversation.id"] == "sse-1"
    assert cancelled["error.type"] == "CancelledError"
    assert "gen_ai.output.messages" not in cancelled
    agent = _one(span_exporter, "invoke_agent support")
    assert all(c.parent is not None and c.parent.span_id == agent.context.span_id for c in calls)
    assert _loud_records(caplog) == []
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Google ADK — its own generate_content span owns the model call
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_adk_run_gets_one_inference_span(make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch) -> None:
    pytest.importorskip("google.adk")
    from google.adk.agents import LlmAgent
    from google.adk.models.google_llm import Gemini
    from google.adk.runners import Runner
    from google.adk.sessions import InMemorySessionService

    sdk = make_sdk()
    # ADK traces through the global provider: owned full-app mode makes it Struct's.
    otel_trace.set_tracer_provider(sdk._tracer_provider)  # type: ignore[arg-type]
    monkeypatch.setenv("GOOGLE_API_KEY", "test-not-real")
    api = _Gemini()
    model = Gemini(model="gemini-3.0-flash")
    monkeypatch.setattr(type(model), "api_client", property(lambda self: api.client()))

    agent = LlmAgent(name="weather", model=model, instruction="Be brief.")
    sessions = InMemorySessionService()
    await sessions.create_session(app_name="demo", user_id="u1", session_id="adk-1")
    runner = Runner(agent=agent, app_name="demo", session_service=sessions)
    async for _ in runner.run_async(
        user_id="u1", session_id="adk-1", new_message=types.Content(role="user", parts=[types.Part(text="hi")])
    ):
        pass

    inference = [s for s in span_exporter.get_finished_spans() if (s.attributes or {}).get("gen_ai.operation.name") == "generate_content"]
    assert len(inference) == 1
    assert inference[0].instrumentation_scope.name == "gcp.vertex.agent"
    assert len(api.requests) == 1
