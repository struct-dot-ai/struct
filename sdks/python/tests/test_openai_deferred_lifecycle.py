"""Deferred parse lifetimes through real clients, normal init and loopback OTLP.

Each fresh process compares an uninstrumented call with the installed SDK. Only
the HTTP transport is synthetic; its body can stop mid-JSON until released.
"""

from __future__ import annotations

import asyncio
import gc
import json
import logging
import subprocess
import sys
import weakref
from pathlib import Path

import pytest


_CASES = [
    "sync_lazy_close", "async_lazy_close", "sync_raw_release", "async_raw_release",
    "async_cross_task_success", "async_cross_task_cancel", "async_cross_task_read_error",
]


@pytest.mark.parametrize("case", _CASES)
def test_deferred_parse_lifecycle_over_otlp(case: str) -> None:
    result = subprocess.run(
        [sys.executable, str(Path(__file__).resolve()), case],
        check=False, capture_output=True, text=True, timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    print(result.stdout.strip())


def _wire_case(case: str) -> dict:
    from otlp_receiver import RecordingOTLPReceiver

    with RecordingOTLPReceiver() as receiver:
        return _run_case(case, receiver)


def _run_case(case: str, receiver) -> dict:
    import openai
    from pydantic import BaseModel

    if int(openai.__version__.split(".")[0]) >= 3:
        import httpx2 as httpx
    else:
        import httpx

    class Answer(BaseModel):
        value: int

    payload = json.dumps({
        "id": "chatcmpl-lifecycle", "object": "chat.completion", "created": 1,
        "model": "gpt-4o-2024-08-06",
        "choices": [{"index": 0, "finish_reason": "stop", "message": {
            "role": "assistant", "content": '{"value":7}',
        }}],
        "usage": {"prompt_tokens": 31, "completion_tokens": 7, "total_tokens": 38,
                  "prompt_tokens_details": {"cached_tokens": 11}},
    }).encode()
    split = len(payload) // 2
    request_options = {
        "model": "synthetic-deployment", "response_format": Answer,
        "messages": [{"role": "user", "content": "Return a number."}],
    }
    client_options = {
        "api_key": "synthetic-test-key", "azure_endpoint": "https://synthetic.openai.azure.com",
        "api_version": "2024-10-21", "max_retries": 0,
    }

    class SyncBody(httpx.SyncByteStream):
        def __init__(self):
            self.chunks = self.closes = 0

        def __iter__(self):
            for chunk in (payload[:split], payload[split:]):
                self.chunks += 1
                yield chunk

        def close(self):
            self.closes += 1

    class AsyncBody(httpx.AsyncByteStream):
        def __init__(self):
            self.chunks = self.closes = 0
            self.waiting, self.release = asyncio.Event(), asyncio.Event()
            self.error = httpx.ReadError("synthetic incomplete body")
            self.reader_task = None

        async def __aiter__(self):
            self.reader_task = asyncio.current_task().get_name()
            self.chunks += 1
            yield payload[:split]
            self.waiting.set()
            await self.release.wait()
            if case.endswith("read_error"):
                raise self.error
            self.chunks += 1
            yield payload[split:]

        async def aclose(self):
            self.closes += 1

    class Transport(httpx.MockTransport):
        def __init__(self, body):
            self.requests = []
            self.response = None
            self.closes = 0

            def respond(request):
                self.requests.append(json.loads(request.content))
                self.response = httpx.Response(
                    200, headers={"content-type": "application/json"}, stream=body,
                )
                return self.response

            super().__init__(respond)

        def close(self):
            self.closes += 1
            super().close()

        async def aclose(self):
            self.closes += 1
            await super().aclose()

    def summary(body, transport, outcome):
        assert transport.response.is_closed and body.closes == 1
        assert transport.closes == 1 and len(transport.requests) == 1
        return {
            "chunks_read": body.chunks, "body_closes": body.closes,
            "response_closed": transport.response.is_closed,
            "transport_closes": transport.closes,
            "request_bodies": transport.requests, **outcome,
        }

    def sync_call(checkpoint):
        body = SyncBody()
        transport = Transport(body)
        with openai.AzureOpenAI(
            **client_options,
            http_client=httpx.Client(transport=transport, trust_env=False),
        ) as client:
            resource = client.beta.chat.completions
            if case == "sync_lazy_close":
                manager = resource.with_streaming_response.parse(**request_options)
                with manager as raw:
                    assert body.chunks == 0 and not raw.http_response.is_closed
                    checkpoint(0)
                    raw.close()
                    raw.close()
                    assert body.chunks == 0
                    checkpoint(1)
                del manager
            else:
                raw = resource.with_raw_response.parse(**request_options)
                assert body.chunks == 2  # Raw responses eagerly read, but do not parse.
                checkpoint(0)
            released = weakref.ref(raw)
            del raw
            gc.collect()
            assert released() is None
            checkpoint(1)
        gc.collect()
        checkpoint(1)
        return summary(body, transport, {"result": None, "error": None}), released

    async def async_call(checkpoint):
        body = AsyncBody()
        transport = Transport(body)
        outcome = {"result": None, "error": None}
        async with openai.AsyncAzureOpenAI(
            **client_options,
            http_client=httpx.AsyncClient(transport=transport, trust_env=False),
        ) as client:
            resource = client.beta.chat.completions
            if case == "async_raw_release":
                body.release.set()
                raw = await resource.with_raw_response.parse(**request_options)
                assert body.chunks == 2
                checkpoint(0)
            else:
                async def create_on_a():
                    manager = resource.with_streaming_response.parse(**request_options)
                    return manager, await manager.__aenter__()

                manager, raw = await asyncio.create_task(create_on_a(), name="create-A")
                assert body.chunks == 0 and not raw.http_response.is_closed
                checkpoint(0)
                if case != "async_lazy_close":
                    async def parse_on_b(response):
                        return await response.parse()

                    parsing = asyncio.create_task(parse_on_b(raw), name="parse-B")
                    await asyncio.wait_for(body.waiting.wait(), timeout=5)
                    assert body.chunks == 1 and body.reader_task == "parse-B"
                    checkpoint(0)  # A partial body has no result or ended span yet.
                    if case.endswith("cancel"):
                        parsing.cancel("synthetic cancellation")
                    else:
                        body.release.set()
                    try:
                        result = await parsing
                    except BaseException as error:
                        outcome.update(error=type(error).__name__, error_args=error.args)
                        if case.endswith("read_error"):
                            assert error is body.error
                            outcome["original_error"] = True
                        else:
                            assert isinstance(error, asyncio.CancelledError)
                            assert parsing.cancelled()
                        error.__traceback__ = None  # Release host traceback refs before GC.
                    else:
                        assert case.endswith("success")
                        assert result.choices[0].message.parsed == Answer(value=7)
                        outcome["result"] = result.model_dump()
                    outcome["closed_before_cleanup"] = raw.http_response.is_closed
                    checkpoint(1)  # Error/cancel must end before close or GC helps.
                    del parsing
                await raw.close()
                await raw.close()
                if case == "async_lazy_close":
                    assert body.chunks == 0
                checkpoint(1)
                await manager.__aexit__(None, None, None)
                del manager
            released = weakref.ref(raw)
            del raw
            # Let completed tasks' result/wakeup handles release their references.
            await asyncio.sleep(0)
            gc.collect()
            if case == "async_raw_release":
                assert released() is None
            checkpoint(1)
        gc.collect()
        checkpoint(1)
        return summary(body, transport, outcome), released

    def exercise(checkpoint):
        result, released = asyncio.run(async_call(checkpoint)) if case.startswith("async") else sync_call(checkpoint)
        # Pydantic's type-resolution frame snapshots can retain locals until the
        # host call returns. Check final release after that frame has exited.
        gc.collect()
        assert released() is None
        checkpoint(1)
        return result

    baseline = exercise(lambda _count: None)
    messages = []

    class LogCapture(logging.Handler):
        def emit(self, record):
            messages.append(record.getMessage())

    capture = LogCapture()
    logging.getLogger().addHandler(capture)
    from struct_sdk import struct

    endpoint = receiver.endpoint
    struct.init(
        ingest_key="synthetic-test-key", service_name="deferred-parse-lifecycle",
        endpoint=endpoint, api_url=endpoint, content_capture="none",
    )

    spans = receiver.spans

    checkpoints = []

    def checkpoint(expected):
        assert struct.ai_tracer_provider.force_flush(timeout_millis=5000)
        checkpoints.append(len(spans()))
        assert len(spans()) == expected

    try:
        observed = exercise(checkpoint)
        gc.collect()
        checkpoint(1)
    finally:
        struct.shutdown()
        logging.getLogger().removeHandler(capture)

    assert observed == baseline
    (span,) = spans()  # Including every export received after cleanup and shutdown.
    attrs = {a.key: getattr(a.value, a.value.WhichOneof("value")) for a in span.attributes}
    assert span.kind == 3 and span.end_time_unix_nano > span.start_time_unix_nano > 0
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "azure.ai.openai"
    assert attrs["gen_ai.output.type"] == "json"
    assert "gen_ai.request.stream" not in attrs
    assert not any(k.startswith("gen_ai.response.time") for k in attrs)
    assert not any(k in attrs for k in ("gen_ai.input.messages", "gen_ai.output.messages"))
    expected_error = "CancelledError" if case.endswith("cancel") else "ReadError" if case.endswith("read_error") else None
    assert span.status.code == (2 if expected_error else 1)
    assert attrs.get("error.type") == expected_error
    if case.endswith("success"):
        assert attrs["gen_ai.response.model"] == "gpt-4o-2024-08-06"
        assert attrs["gen_ai.usage.input_tokens"] == 31
        assert attrs["gen_ai.usage.output_tokens"] == 7
        assert attrs["gen_ai.usage.cache_read.input_tokens"] == 11
    else:
        assert not any(k.startswith("gen_ai.usage.") for k in attrs)
    assert not any("detach" in msg.lower() and "context" in msg.lower() for msg in messages)
    report = {
        "case": case, "openai": openai.__version__, "upstream": "synthetic",
        "host_unchanged": True, "ended_client_spans": 1, "checkpoints": checkpoints,
        "error_type": expected_error, "chunks_read": observed["chunks_read"],
        "body_closes": observed["body_closes"], "transport_closes": observed["transport_closes"],
        "response_closed": observed["response_closed"], "detach_errors": 0,
        "usage_recorded": case.endswith("success"), "streaming_timing_recorded": False,
    }
    print(json.dumps(report), flush=True)
    return report


if __name__ == "__main__":
    _wire_case(sys.argv[1])
