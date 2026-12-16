"""Exercise real Azure OpenAI structured parsing without an external API."""

from __future__ import annotations

import inspect
import json
from typing import Any

import openai
import pytest
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.trace.sampling import ALWAYS_ON
from pydantic import BaseModel, ValidationError, with_config
from typing_extensions import TypedDict

from struct_sdk import openai as instrumentation
from struct_sdk.core import (
    StructSDK,
    _pending_tool_calls,
    reset_genai,
    suppress_genai_token,
)

if int(openai.__version__.split(".")[0]) >= 3:
    import httpx2 as httpx
else:
    import httpx


class Answer(BaseModel):
    value: int


class LocalSDK(StructSDK):
    def __init__(self, provider: TracerProvider) -> None:
        super().__init__()
        self.provider = provider
        self._initialized = True

    def get_tracer(self, name: str = "struct-sdk") -> Any:
        return self.provider.get_tracer(name)


@pytest.fixture
def spans():
    exporter = InMemorySpanExporter()
    provider = TracerProvider(sampler=ALWAYS_ON)
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    sdk = LocalSDK(provider)
    instrumentation.patch(sdk)
    exporter.test_sdk = sdk
    try:
        yield exporter
    finally:
        instrumentation.unpatch()
        provider.shutdown()


def _transport(*, tool_response=None, service_tier=None, content='{"value": 42}'):
    requests = []

    def respond(request):
        requests.append(request)
        return httpx.Response(
            200,
            json={
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4o",
                **({"service_tier": service_tier} if service_tier is not None else {}),
                "choices": [
                    {
                        "index": 0,
                        "message": (
                            tool_response(len(requests))
                            if tool_response is not None
                            else {"role": "assistant", "content": content}
                        ),
                        "finish_reason": "tool_calls"
                        if tool_response is not None
                        else "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": 31,
                    "completion_tokens": 7,
                    "total_tokens": 38,
                    "prompt_tokens_details": {"cached_tokens": 11},
                },
            },
        )

    return httpx.MockTransport(respond), requests


_CLIENT = {
    "azure_endpoint": "https://unit-test.openai.azure.com",
    "api_key": "synthetic",
    "api_version": "2024-10-21",
    "max_retries": 0,
}
_REQUEST = {
    "model": "customer-deployment",
    "messages": [{"role": "user", "content": "Return a number"}],
}


def _assert_usage(spans, result, requests):
    assert result.choices[0].message.parsed == Answer(value=42)
    assert len(requests) == 1
    assert (
        requests[0].url.path
        == "/openai/deployments/customer-deployment/chat/completions"
    )
    (span,) = spans.get_finished_spans()
    assert span.name == "chat customer-deployment"
    assert span.attributes["gen_ai.output.type"] == "json"
    assert span.attributes["gen_ai.provider.name"] == "azure.ai.openai"
    assert span.attributes["gen_ai.request.model"] == "customer-deployment"
    assert span.attributes["gen_ai.response.model"] == "gpt-4o"
    assert (
        span.attributes["gen_ai.usage.input_tokens"] == result.usage.prompt_tokens == 31
    )
    assert (
        span.attributes["gen_ai.usage.output_tokens"]
        == result.usage.completion_tokens
        == 7
    )
    assert span.attributes["gen_ai.usage.cache_read.input_tokens"] == 11


def test_azure_beta_parse_records_usage_once(spans):
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        result = client.beta.chat.completions.parse(**_REQUEST, response_format=Answer)
    _assert_usage(spans, result, requests)


@pytest.mark.asyncio
async def test_async_azure_parse_records_usage_once(spans):
    transport, requests = _transport()
    async with openai.AsyncAzureOpenAI(
        **_CLIENT,
        http_client=httpx.AsyncClient(transport=transport, trust_env=False),
    ) as client:
        resource = client.chat.completions
        if not hasattr(resource, "parse"):
            resource = client.beta.chat.completions
        result = await resource.parse(**_REQUEST, response_format=Answer)
    _assert_usage(spans, result, requests)


def test_azure_parse_respects_framework_suppression(spans):
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        token = suppress_genai_token()
        try:
            result = client.beta.chat.completions.parse(
                **_REQUEST, response_format=Answer
            )
        finally:
            reset_genai(token)
    assert result.choices[0].message.parsed == Answer(value=42)
    assert len(requests) == 1
    assert not spans.get_finished_spans()


def test_azure_parse_preserves_host_exception(spans, monkeypatch):
    error = RuntimeError("host transport failure")

    def fail(*args, **kwargs):
        raise error

    monkeypatch.setattr(instrumentation, "_set_chat_usage_attrs", fail)
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        result = client.beta.chat.completions.parse(**_REQUEST, response_format=Answer)
        assert result.choices[0].message.parsed == Answer(value=42)
        # Force a request on the same parsed resource. The original exception
        # instance must cross the wrapper without being changed.
        monkeypatch.setattr(client.beta.chat.completions, "_post", fail)
        with pytest.raises(RuntimeError) as exc:
            client.beta.chat.completions.parse(**_REQUEST, response_format=Answer)
    assert exc.value is error
    assert len(requests) == 1
    assert len(spans.get_finished_spans()) == 2


def test_azure_create_and_parse_unpatch(spans):
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        client.chat.completions.create(**_REQUEST)
        (span,) = spans.get_finished_spans()
        assert span.attributes["gen_ai.usage.input_tokens"] == 31
        assert "gen_ai.output.type" not in span.attributes
        instrumentation.unpatch()
        result = client.beta.chat.completions.parse(**_REQUEST, response_format=Answer)
    assert result.choices[0].message.parsed == Answer(value=42)
    assert len(requests) == 2
    assert len(spans.get_finished_spans()) == 1


@pytest.mark.parametrize("overflow", [False, True])
def test_azure_parse_bounds_unmatched_tool_ids_and_keeps_fifo(spans, overflow):
    limit = 256
    count = limit + 1 if overflow else 2

    def response(index):
        name = "search"
        return {
            "role": "assistant",
            "tool_calls": [
                {
                    "type": "function",
                    "id": f"call_{index}",
                    "function": {"name": name, "arguments": "{}"},
                }
            ],
        }

    def strict_tool(name):
        return {
            "type": "function",
            "function": {
                "name": name,
                "strict": True,
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": False,
                },
            },
        }

    transport, requests = _transport(tool_response=response)
    token = _pending_tool_calls.set(None)
    try:
        with openai.AzureOpenAI(
            **_CLIENT,
            http_client=httpx.Client(transport=transport, trust_env=False),
        ) as client:
            for _ in range(count):
                name = "search"
                client.beta.chat.completions.parse(
                    **_REQUEST, tools=[strict_tool(name)]
                )

        # All requests parsed in one persistent context without any tool wrappers.
        assert len(requests) == count
        pending = _pending_tool_calls.get()
        assert pending is not None
        assert sum(map(len, pending.values())) == (0 if overflow else count)
        assert pending.overflowed is overflow

        assert all(
            "gen_ai.output.type" not in span.attributes
            for span in spans.get_finished_spans()
        )

        # In-order executions either have their own ID or no ID, never another ID.
        for _ in range(count):
            with spans.test_sdk.tool(name="search"):
                pass
        if overflow:
            # A later producer using the shared queue cannot restart linkage in
            # this context once older outstanding positions are ambiguous.
            pending.enqueue([("search", "late")])
            with spans.test_sdk.tool(name="search"):
                pass
            with spans.test_sdk.tool(name="search", tool_call_id="explicit"):
                pass
            assert not pending
        ids = [
            span.attributes.get("gen_ai.tool.call.id")
            for span in spans.get_finished_spans()
            if span.name.startswith("execute_tool ")
        ]
        assert ids == (
            [None] * (count + 1) + ["explicit"]
            if overflow
            else [f"call_{i}" for i in range(1, count + 1)]
        )
    finally:
        _pending_tool_calls.reset(token)


@pytest.mark.parametrize(
    ("wire_type", "span_type"),
    [
        ("json_schema", "json"),
        ("json_object", "json"),
        ("text", "text"),
    ],
)
def test_azure_create_records_explicit_output_modality(spans, wire_type, span_type):
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        schema = {"name": "Answer", "schema": Answer.model_json_schema()}
        response_format = {"type": wire_type}
        if wire_type == "json_schema":
            response_format["json_schema"] = schema
        client.chat.completions.create(**_REQUEST, response_format=response_format)
    assert len(requests) == 1
    (span,) = spans.get_finished_spans()
    assert span.attributes["gen_ai.output.type"] == span_type


@pytest.mark.parametrize("n", [1, 2])
def test_azure_parse_records_explicit_request_and_response_metadata(spans, n):
    transport, requests = _transport(service_tier="default")
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        result = client.beta.chat.completions.parse(
            **_REQUEST, response_format=Answer, n=n, seed=0, service_tier="auto"
        )
    _assert_usage(spans, result, requests)
    (span,) = spans.get_finished_spans()
    assert span.attributes.get("gen_ai.request.choice.count") == (None if n == 1 else n)
    assert span.attributes["gen_ai.request.seed"] == 0
    assert span.attributes["gen_ai.request.service_tier"] == "auto"
    assert span.attributes["gen_ai.response.service_tier"] == "default"


@with_config({})
class DictAnswer(TypedDict):
    value: int


def test_azure_parse_accepts_pydantic_configured_typed_dict(spans):
    transport, requests = _transport()
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        result = client.beta.chat.completions.parse(
            **_REQUEST, response_format=DictAnswer
        )
    assert result.choices[0].message.parsed == {"value": 42}
    assert len(requests) == 1
    (span,) = spans.get_finished_spans()
    assert span.attributes["gen_ai.output.type"] == "json"


def _check_deferred_span(spans, invalid):
    (span,) = spans.get_finished_spans()
    assert span.attributes["gen_ai.output.type"] == "json"
    if invalid:
        assert span.status.status_code.name == "ERROR"
        assert span.attributes["error.type"] == "ValidationError"
    else:
        assert span.attributes["gen_ai.usage.input_tokens"] == 31
        assert span.attributes["gen_ai.usage.output_tokens"] == 7
        assert span.attributes["gen_ai.usage.cache_read.input_tokens"] == 11
    assert "gen_ai.request.stream" not in span.attributes
    assert "gen_ai.response.time_to_first_chunk" not in span.attributes


@pytest.mark.parametrize("invalid", [False, True])
@pytest.mark.parametrize("streaming_body", [False, True])
def test_azure_raw_parse_observes_when_sync_caller_parses(
    spans, invalid, streaming_body
):
    content = '{"value":"invalid"}' if invalid else '{"value":42}'
    transport, requests = _transport(content=content)

    def parse(raw):
        assert not spans.get_finished_spans()
        for _ in range(2):
            if invalid:
                with pytest.raises(ValidationError):
                    raw.parse()
            else:
                assert raw.parse().choices[0].message.parsed == Answer(value=42)

    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(transport=transport, trust_env=False),
    ) as client:
        beta = client.beta.chat.completions
        if streaming_body:
            with beta.with_streaming_response.parse(
                **_REQUEST, response_format=Answer
            ) as raw:
                parse(raw)
        else:
            raw = beta.with_raw_response.parse(**_REQUEST, response_format=Answer)
            parse(raw)
    assert len(requests) == 1
    _check_deferred_span(spans, invalid)


@pytest.mark.asyncio
@pytest.mark.parametrize("invalid", [False, True])
@pytest.mark.parametrize("streaming_body", [False, True])
async def test_azure_raw_parse_observes_when_async_caller_parses(
    spans, invalid, streaming_body
):
    content = '{"value":"invalid"}' if invalid else '{"value":42}'
    transport, requests = _transport(content=content)

    async def parse(raw):
        assert not spans.get_finished_spans()
        for _ in range(2):
            if invalid:
                with pytest.raises(ValidationError):
                    result = raw.parse()
                    if inspect.isawaitable(result):
                        await result
            else:
                result = raw.parse()
                if inspect.isawaitable(result):
                    result = await result
                assert result.choices[0].message.parsed == Answer(value=42)

    async with openai.AsyncAzureOpenAI(
        **_CLIENT,
        http_client=httpx.AsyncClient(transport=transport, trust_env=False),
    ) as client:
        beta = client.beta.chat.completions
        if streaming_body:
            async with beta.with_streaming_response.parse(
                **_REQUEST, response_format=Answer
            ) as raw:
                await parse(raw)
        else:
            raw = await beta.with_raw_response.parse(**_REQUEST, response_format=Answer)
            await parse(raw)
    assert len(requests) == 1
    _check_deferred_span(spans, invalid)


def _stream_transport(returned_tier):
    def respond(request):
        assert json.loads(request.content)["service_tier"] == "auto"
        chunk = {
            "id": "chatcmpl-stream",
            "model": "gpt-4o",
            "created": 1,
            "object": "chat.completion.chunk",
            "choices": [
                {"index": 0, "delta": {"content": "42"}, "finish_reason": "stop"}
            ],
        }
        if returned_tier is not None:
            chunk["service_tier"] = returned_tier
        return httpx.Response(
            200,
            content=f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n",
            headers={"Content-Type": "text/event-stream"},
        )

    return httpx.MockTransport(respond)


def _assert_service_tier(spans, chunks, returned_tier):
    assert [x.choices[0].delta.content for x in chunks] == ["42"]
    (span,) = spans.get_finished_spans()
    assert span.attributes["gen_ai.request.service_tier"] == "auto"
    assert span.attributes.get("gen_ai.response.service_tier") == returned_tier


@pytest.mark.parametrize("returned_tier", [None, "default"])
def test_azure_sync_stream_records_only_returned_service_tier(spans, returned_tier):
    with openai.AzureOpenAI(
        **_CLIENT,
        http_client=httpx.Client(
            transport=_stream_transport(returned_tier), trust_env=False
        ),
    ) as client:
        chunks = list(
            client.chat.completions.create(**_REQUEST, stream=True, service_tier="auto")
        )
    _assert_service_tier(spans, chunks, returned_tier)


@pytest.mark.asyncio
@pytest.mark.parametrize("returned_tier", [None, "default"])
async def test_azure_async_stream_records_only_returned_service_tier(
    spans, returned_tier
):
    async with openai.AsyncAzureOpenAI(
        **_CLIENT,
        http_client=httpx.AsyncClient(
            transport=_stream_transport(returned_tier), trust_env=False
        ),
    ) as client:
        stream = await client.chat.completions.create(
            **_REQUEST, stream=True, service_tier="auto"
        )
        chunks = [chunk async for chunk in stream]
    _assert_service_tier(spans, chunks, returned_tier)
