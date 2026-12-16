"""Copied-context races through real sync clients and normal init/OTLP export.

Each case runs in a fresh process so it also works against an installed wheel.
The line tracer only pauses scheduling; provider replies are synthetic. The
legacy pause sites retain a deterministic reproduction against the pre-fix wheel.
"""

from __future__ import annotations

import asyncio
import json
import linecache
import subprocess
import sys
import threading
from pathlib import Path

import pytest


@pytest.mark.parametrize("scenario", ["prune", "limit"])
def test_copied_context_queue_over_otlp(scenario: str) -> None:
    result = subprocess.run(
        [sys.executable, str(Path(__file__).resolve()), scenario],
        check=False, capture_output=True, text=True, timeout=40,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def _wire_case(scenario: str) -> dict:
    from otlp_receiver import RecordingOTLPReceiver

    with RecordingOTLPReceiver() as receiver:
        return _run_case(scenario, receiver)


def _run_case(scenario: str, receiver) -> dict:
    import openai
    from struct_sdk import struct
    from struct_sdk.core import _pending_tool_calls

    if int(openai.__version__.split(".")[0]) >= 3:
        import httpx2 as httpx
    else:
        import httpx

    request_bodies = []
    host_results = {}
    labels = ["seed", "A", "B", "C"] if scenario == "prune" else ["seed", "A", "B", "late"]

    def pairs(label):
        if label == "seed" and scenario == "limit":
            return [("search", f"seed_{i}") for i in range(255)]
        name = "other" if label == "A" and scenario == "prune" else "search"
        return [(name, f"call_{label}")]

    def upstream(request):
        body = json.loads(request.content)
        request_bodies.append(body)
        label = body["messages"][0]["content"]
        return httpx.Response(200, json={
            "id": f"chatcmpl-{label}", "object": "chat.completion", "created": 1,
            "model": "gpt-4o-2024-08-06",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": None,
                "tool_calls": [{"id": call_id, "type": "function", "function": {
                    "name": name, "arguments": '{"value":7}',
                }} for name, call_id in pairs(label)],
            }}],
            "usage": {"prompt_tokens": 31, "completion_tokens": 7, "total_tokens": 38},
        })

    def call(label):
        name = pairs(label)[0][0]
        with openai.AzureOpenAI(
            api_key="synthetic-test-key", azure_endpoint="https://synthetic.openai.azure.com",
            api_version="2024-10-21", max_retries=0,
            http_client=httpx.Client(transport=httpx.MockTransport(upstream), trust_env=False),
        ) as client:
            result = client.beta.chat.completions.parse(
                model="synthetic-deployment", messages=[{"role": "user", "content": label}],
                tools=[{"type": "function", "function": {
                    "name": name, "strict": True, "parameters": {
                        "type": "object", "properties": {"value": {"type": "integer"}},
                        "required": ["value"], "additionalProperties": False,
                    },
                }}],
            )
        assert [t.function.parsed_arguments for t in result.choices[0].message.tool_calls] == [
            {"value": 7} for _ in pairs(label)
        ]
        return result.model_dump()

    baseline = {label: call(label) for label in labels}
    baseline_requests = list(request_bodies)
    request_bodies.clear()
    endpoint = receiver.endpoint
    struct.init(
        ingest_key="synthetic-test-key", service_name="pending-queue-concurrency",
        endpoint=endpoint, api_url=endpoint, content_capture="none",
    )
    a_paused, b_attempted, b_queued, release, execute_b = [threading.Event() for _ in range(5)]
    counts = []

    def wait(event):
        assert event.wait(10), "deterministic scheduling gate timed out"

    async def exercise():
        async with struct.agent(name=f"queue-{scenario}"):
            host_results["seed"] = call("seed")
            queue = _pending_tool_calls.get()
            synchronized = hasattr(queue, "enqueue")
            if scenario == "prune":
                with struct.tool(name="search"):
                    pass
                # Old code retains this empty entry. Fixed consumption removes it.
                assert not queue.get("search")
            counts.append(sum(map(len, queue.values())))

            def worker(label):
                paused = False

                def trace(frame, event, _arg):
                    nonlocal paused
                    function = frame.f_code.co_name
                    if function not in {"_queue_pending_tool_calls", "enqueue"}:
                        return trace
                    if event == "line":
                        line = linecache.getline(frame.f_code.co_filename, frame.f_lineno).strip()
                        counts.append(sum(map(len, queue.values())))
                        if not paused and label == "B" and synchronized and line == "with self._lock:":
                            paused = True
                            b_attempted.set()
                        point = (
                            line == "for name, call_id in pairs:" if synchronized else
                            line == "del pending[name]" if scenario == "prune" else
                            line == "for name, ids in list(pending.items()):"
                        )
                        if not paused and point:
                            paused = True
                            if label == "A":
                                a_paused.set()
                                wait(release)
                            elif scenario == "limit":
                                b_attempted.set()
                                wait(release)
                    return trace

                sys.settrace(trace)
                try:
                    host_results[label] = call(label)
                finally:
                    sys.settrace(None)
                if label == "B":
                    b_queued.set()
                    if scenario == "prune":
                        wait(execute_b)
                        with struct.tool(name="search"):
                            pass

            a = asyncio.create_task(asyncio.to_thread(worker, "A"))
            b = None
            try:
                await asyncio.to_thread(wait, a_paused)
                b = asyncio.create_task(asyncio.to_thread(worker, "B"))
                if synchronized or scenario == "limit":
                    await asyncio.to_thread(wait, b_attempted)
                else:
                    # B deletes/recreates the entry while A holds its stale snapshot.
                    await asyncio.to_thread(wait, b_queued)
                release.set()
                await a
                await asyncio.to_thread(wait, b_queued)
                if scenario == "prune":
                    host_results["C"] = await asyncio.to_thread(call, "C")
                    execute_b.set()
                    await b
                    with struct.tool(name="search"):
                        pass
                else:
                    await b
                    counts.append(sum(map(len, queue.values())))
                    after_writes = (sum(map(len, queue.values())), queue.overflowed)
                    host_results["late"] = call("late")
                    with struct.tool(name="search"):
                        pass
                    with struct.tool(name="search", tool_call_id="explicit"):
                        pass
                return {"synchronized": synchronized, "retained": sum(map(len, queue.values())),
                        "after_writes": after_writes if scenario == "limit" else None,
                        "overflowed": queue.overflowed, "max_retained": max(counts)}
            finally:
                release.set()
                execute_b.set()
                await asyncio.gather(*([a, b] if b is not None else [a]), return_exceptions=True)

    try:
        report = asyncio.run(exercise())
        assert struct.ai_tracer_provider.force_flush(timeout_millis=5000)
    finally:
        struct.shutdown()

    spans = receiver.spans()
    def attrs(span):
        return {a.key: getattr(a.value, a.value.WhichOneof("value")) for a in span.attributes}
    chats = [s for s in spans if attrs(s).get("gen_ai.operation.name") == "chat"]
    tools = [s for s in spans if attrs(s).get("gen_ai.operation.name") == "execute_tool"]
    linked_ids = [attrs(s).get("gen_ai.tool.call.id") for s in tools]
    host_unchanged = host_results == baseline and sorted(request_bodies, key=str) == sorted(baseline_requests, key=str)
    report.update({"scenario": scenario, "openai": openai.__version__, "host_unchanged": host_unchanged,
                   "chat_spans": len(chats), "tool_ids": linked_ids, "upstream": "synthetic"})
    print(json.dumps(report), flush=True)
    assert host_unchanged
    assert len(chats) == len(labels) == len({s.span_id for s in chats})
    assert {attrs(s)["gen_ai.response.id"] for s in chats} == {f"chatcmpl-{label}" for label in labels}
    assert all(s.kind == 3 and s.end_time_unix_nano > s.start_time_unix_nano for s in chats)
    assert all(attrs(s)["gen_ai.provider.name"] == "azure.ai.openai" for s in chats)
    assert all(attrs(s)["gen_ai.response.model"] == "gpt-4o-2024-08-06" for s in chats)
    assert all(attrs(s)["gen_ai.usage.input_tokens"] == 31 and attrs(s)["gen_ai.usage.output_tokens"] == 7 for s in chats)
    if scenario == "prune":
        assert linked_ids == ["call_seed", "call_B", "call_C"]
    else:
        assert report["max_retained"] <= 256
        assert report["after_writes"] == (0, True)
        assert report["retained"] == 0 and report["overflowed"]
        assert linked_ids == [None, "explicit"]
    return report


if __name__ == "__main__":
    _wire_case(sys.argv[1])
