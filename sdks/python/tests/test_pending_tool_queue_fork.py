"""A queue held by a vanished worker must never block a forked host call."""

from __future__ import annotations

import contextvars
import gc
import json
import linecache
import os
import select
import signal
import subprocess
import sys
import threading
import time
import traceback

import pytest


@pytest.mark.skipif(sys.platform != "linux", reason="bounded Linux fork probe")
@pytest.mark.parametrize("scenario", ["fresh", "retained"])
def test_inherited_queue_never_blocks_openai_after_fork(scenario):
    result = subprocess.run(
        [sys.executable, __file__, scenario], check=False,
        capture_output=True, text=True, timeout=40,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    print(result.stdout.strip())


def _wait_for_child(pid, read_fd):
    deadline = time.monotonic() + 8
    data = b""
    status = None
    timed_out = False
    while time.monotonic() < deadline:
        if select.select([read_fd], [], [], 0.02)[0]:
            data += os.read(read_fd, 65536)
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            break
    else:
        timed_out = True
        os.kill(pid, signal.SIGKILL)
        _, status = os.waitpid(pid, 0)
    while True:
        chunk = os.read(read_fd, 65536)
        if not chunk:
            break
        data += chunk
    os.close(read_fd)
    return timed_out, os.waitstatus_to_exitcode(status), [json.loads(line) for line in data.splitlines()]


def _wire_case(scenario):
    import openai
    from opentelemetry import trace
    from otlp_receiver import RecordingOTLPReceiver
    from struct_sdk import struct
    from struct_sdk.core import StructSDK, _PendingToolCallQueue, _pending_tool_calls

    if int(openai.__version__.split(".")[0]) >= 3:
        import httpx2 as httpx
    else:
        import httpx

    requests = {}

    def call(label, *, raw=False):
        name = "other" if label == "worker" else "search"

        def upstream(request):
            requests[label] = json.loads(request.content)
            return httpx.Response(200, json={
                "id": f"chatcmpl-{label}", "object": "chat.completion", "created": 1,
                "model": "gpt-4o-2024-08-06",
                "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                    "role": "assistant", "content": None, "tool_calls": [{
                        "id": f"call_{label}", "type": "function", "function": {
                            "name": name, "arguments": '{"value":7}',
                        },
                    }],
                }}],
                "usage": {"prompt_tokens": 31, "completion_tokens": 7, "total_tokens": 38},
            })

        with openai.AzureOpenAI(
            api_key="synthetic-test-key", azure_endpoint="https://synthetic.openai.azure.com",
            api_version="2024-10-21", max_retries=0,
            http_client=httpx.Client(transport=httpx.MockTransport(upstream), trust_env=False),
        ) as client:
            resource = client.beta.chat.completions
            if raw:
                resource = resource.with_raw_response
            return resource.parse(
                model="synthetic-deployment", messages=[{"role": "user", "content": label}],
                tools=[{"type": "function", "function": {
                    "name": name, "strict": True, "parameters": {
                        "type": "object", "properties": {"value": {"type": "integer"}},
                        "required": ["value"], "additionalProperties": False,
                    },
                }}],
            )

    baseline = {name: call(name).model_dump() for name in ("parent", "worker", "child", "retained", "fresh")}
    baseline_requests = dict(requests)
    requests.clear()
    held, release = threading.Event(), threading.Event()
    worker_results = []
    retained = None

    with RecordingOTLPReceiver() as receiver:
        struct.init(
            ingest_key="synthetic-test-key", service_name="queue-fork-parent",
            endpoint=receiver.endpoint, api_url=receiver.endpoint, content_capture="none",
        )
        try:
            with struct.agent(name="parent", session_id="parent-session"):
                assert call("parent").model_dump() == baseline["parent"]
                queue = _pending_tool_calls.get()
                if scenario == "retained":
                    retained = call("retained", raw=True)
                assert struct.ai_tracer_provider.force_flush(timeout_millis=5000)

                def worker():
                    assert _pending_tool_calls.get() is queue
                    paused = False

                    def pause(frame, event, _arg):
                        nonlocal paused
                        if (not paused and event == "line" and frame.f_code.co_name == "enqueue"
                                and linecache.getline(frame.f_code.co_filename, frame.f_lineno).strip() == "for name, call_id in pairs:"):
                            paused = True  # Inside the real queue's critical section.
                            held.set()
                            assert release.wait(20)
                        return pause

                    sys.settrace(pause)
                    try:
                        worker_results.append(call("worker").model_dump())
                    finally:
                        sys.settrace(None)

                thread = threading.Thread(target=contextvars.copy_context().run, args=(worker,), daemon=True)
                thread.start()
                try:
                    assert held.wait(10)
                    before = {name: list(ids) for name, ids in queue.items()}
                    assert before == {"search": ["call_parent"]}
                    read_fd, write_fd = os.pipe()
                    started = time.monotonic()
                    pid = os.fork()
                    if pid == 0:
                        os.close(read_fd)

                        def send(message):
                            os.write(write_fd, (json.dumps(message) + "\n").encode())

                        try:
                            if scenario == "retained":
                                # An ambient reset cannot repair the queue retained
                                # by this raw response's captured Context.
                                _pending_tool_calls.set(_PendingToolCallQueue())
                            send({"stage": "provider"})
                            result = retained.parse() if retained is not None else call("child")
                            label = "retained" if retained is not None else "child"
                            assert result.model_dump() == baseline[label]
                            assert result.choices[0].message.tool_calls[0].function.parsed_arguments == {"value": 7}
                            assert requests[label] == baseline_requests[label]
                            send({"stage": "consume"})
                            assert queue.consume("search") is None
                            assert queue.consume("search", "call_parent") is None
                            assert dict(queue) == before

                            # A separately initialized child SDK uses the documented
                            # AI-only mode, leaving inherited global providers alone.
                            child_sdk = StructSDK()
                            child_sdk.init(
                                ingest_key="synthetic-test-key", service_name="queue-fork-child",
                                endpoint=receiver.endpoint, api_url=receiver.endpoint,
                                content_capture="none", auto_instrument=False,
                            )

                            def linked_id(explicit=None):
                                with child_sdk.tool(name="search", tool_call_id=explicit):
                                    return trace.get_current_span().attributes.get("gen_ai.tool.call.id")

                            assert linked_id() is None
                            assert linked_id("child-explicit") == "child-explicit"
                            with child_sdk.agent(name="fresh-child", session_id="child-session"):
                                assert _pending_tool_calls.get() is not queue
                                assert call("fresh").model_dump() == baseline["fresh"]
                                assert requests["fresh"] == baseline_requests["fresh"]
                                assert linked_id() == "call_fresh"
                                assert linked_id() is None
                            assert dict(queue) == before
                            assert child_sdk.ai_tracer_provider.force_flush(timeout_millis=2000)
                            assert struct.ai_tracer_provider.force_flush(timeout_millis=2000)
                            child_sdk.shutdown()
                            send({"stage": "done", "host_unchanged": True,
                                  "inherited_ids_unavailable": True, "fresh_scope_id": "call_fresh",
                                  "explicit_id": "child-explicit"})
                        except BaseException as error:
                            send({"stage": "error", "type": type(error).__name__,
                                  "line": traceback.extract_tb(error.__traceback__)[-1].lineno})
                            os._exit(1)
                        os._exit(0)  # Do not tear down the parent's copied receiver.

                    os.close(write_fd)
                    timed_out, code, child = _wait_for_child(pid, read_fd)
                    unchanged = dict(queue) == before
                    report = {"scenario": scenario, "openai": openai.__version__,
                              "child_deadline_seconds": 8, "child_timed_out": timed_out,
                              "child_exit_code": code, "child": child,
                              "elapsed_seconds": round(time.monotonic() - started, 3),
                              "parent_queue_unchanged": unchanged, "upstream": "synthetic"}
                    print(json.dumps(report), flush=True)
                    assert not timed_out and code == 0 and child[-1]["stage"] == "done"
                    assert unchanged
                finally:
                    release.set()
                    thread.join(timeout=5)
                assert not thread.is_alive()
                assert worker_results == [baseline["worker"]]
                assert dict(queue) == {"search": ["call_parent"], "other": ["call_worker"]}
                with struct.tool(name="search", tool_call_id="parent-explicit"):
                    pass
                assert queue["search"] == ["call_parent"]
                with struct.tool(name="search"):
                    pass
                with struct.tool(name="other"):
                    pass
                assert not queue
            del retained
            gc.collect()
            assert struct.ai_tracer_provider.force_flush(timeout_millis=5000)
        finally:
            release.set()
            struct.shutdown()

        def attrs(span):
            return {a.key: getattr(a.value, a.value.WhichOneof("value")) for a in span.attributes}

        spans = receiver.spans()
        tool_ids = [attrs(s).get("gen_ai.tool.call.id") for s in spans
                    if attrs(s).get("gen_ai.operation.name") == "execute_tool"]
        assert {"child-explicit", "call_fresh", "parent-explicit", "call_parent", "call_worker"} <= set(tool_ids)
        assert tool_ids.count(None) == 2
        chats = [s for s in spans if attrs(s).get("gen_ai.response.id")]
        assert len(chats) == 4
        assert {attrs(s)["gen_ai.response.id"] for s in chats} == {
            "chatcmpl-parent", "chatcmpl-worker", "chatcmpl-fresh",
            "chatcmpl-retained" if scenario == "retained" else "chatcmpl-child",
        }
        assert all(s.kind == 3 and s.end_time_unix_nano > s.start_time_unix_nano for s in chats)
        assert all(attrs(s)["gen_ai.provider.name"] == "azure.ai.openai" for s in chats)
        assert all(attrs(s)["gen_ai.usage.input_tokens"] == 31 and attrs(s)["gen_ai.usage.output_tokens"] == 7 for s in chats)
        assert all(not {"gen_ai.input.messages", "gen_ai.output.messages"} & attrs(s).keys() for s in spans)
        report.update(wire_client_responses=len(chats), wire_tool_ids=tool_ids, parent_fifo_preserved=True)
        print(json.dumps(report), flush=True)
        return report


if __name__ == "__main__":
    _wire_case(sys.argv[1])
