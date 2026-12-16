"""Run an installed release wheel against a synthetic host, with actual ambient OTel context.

Install the native wheel and opentelemetry-api==1.45.1 in an isolated CPython 3.12, 3.13 or 3.14
environment, then run this file with --revision <source SHA>. No services, exports or customer data
are used.
"""

import argparse
import asyncio
import hashlib
import importlib
import importlib.metadata
import json
import platform
import sys
import tempfile
from pathlib import Path

from opentelemetry import context, trace
from struct_sdk_native import _native, plans, sil
from struct_sdk_native.lifecycle import Lifecycle, Observation
from struct_sdk_native._native import Discovery

SOURCE = """\
def handler(error):
    try:
        raise error
    except ValueError as caught:
        return caught

async def fetch(request, enabled):
    if enabled:
        body = await request.body()
        return body
    return "skipped"

def loop(n):
    total = 0
    for value in range(n):
        total += value
    return total
"""


def definition(event):
    symbol = (
        "handler" if event == "except" else "loop" if event == "location" else "fetch"
    )
    at = {"event": event}
    if event == "except":
        at["handler"] = {"source": "ValueError"}
        capture = {"kind": {"read": "exception.type", "type": "string"}}
    elif event == "location":
        at["location"] = {
            "line": 16,
            "column": 8,
            "source_digest": "sha256:" + hashlib.sha256(SOURCE.encode()).hexdigest(),
        }
        capture = {"value": {"read": "locals['value']", "type": "int"}}
    else:
        at["operation"] = {
            "kind": "await_assignment",
            "call": "request.body",
            "assign_to": "body",
        }
        capture = {"body": {"read": "locals['body']", "type": "string"}}
    return {
        "target": {"module": "_a7_host", "symbol": symbol},
        "at": at,
        "capture": capture,
        "emit": {
            "event": {
                "name": "a7." + event,
                "attributes": {name: {"field": name} for name in capture},
            }
        },
    }


def install(runtime, events, generation):
    items = []
    for event in events:
        source = definition(event)
        selected = Discovery().run([(event, True, [source])])[0]
        assert selected.outcome == "selected", selected
        lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
        assert lowered.reason is None, lowered.reason
        items.append(
            Observation(
                event,
                "inc",
                0,
                event,
                event,
                lowered.plan,
                selected.target.code_generation,
            )
        )
    prepared = runtime.prepare(
        items, generation=generation, publication_revision=generation
    )
    assert prepared is not None, runtime.reason
    assert runtime.activate(prepared), runtime.reason


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    assert sys.version_info[:2] in ((3, 12), (3, 13), (3, 14))
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), (
        "release wheel required"
    )
    records = []
    span = trace.NonRecordingSpan(trace.SpanContext(1, 2, False))
    token = context.attach(trace.set_span_in_context(span))
    ambient = context.get_current()

    def consume(record):
        assert context.get_current() is ambient
        records.append(record)

    with tempfile.TemporaryDirectory(prefix="struct-a7-host-") as directory:
        Path(directory, "_a7_host.py").write_text(SOURCE)
        sys.path.insert(0, directory)
        app = importlib.import_module("_a7_host")
        originals = {
            name: getattr(app, name).__code__ for name in ("handler", "fetch", "loop")
        }
        runtime = Lifecycle(consume)
        try:
            install(runtime, ["except", "before", "after", "location"], 1)
            error = ValueError("synthetic")
            assert app.handler(error) is error
            assert app.loop(3) == 3

            class Request:
                async def body(self):
                    await asyncio.sleep(0)
                    assert context.get_current() is ambient
                    return "value"

            assert asyncio.run(app.fetch(Request(), True)) == "value"
            count = len(records)
            assert asyncio.run(app.fetch(Request(), False)) == "skipped"
            assert len(records) == count
            assert [r.capture.event for r in records] == [
                "except",
                "location",
                "location",
                "location",
                "before",
                "after",
            ]
            assert records[-1].capture.fields[0][1:3] == ("value", "valid")
            runtime.stop("after", "inc", 1)
            records.clear()
            assert asyncio.run(app.fetch(Request(), True)) == "value"
            assert [r.capture.event for r in records] == ["before"]
            install(runtime, [], 2)
            assert all(
                getattr(app, name).__code__ is code for name, code in originals.items()
            )
            assert runtime.faults == 0
            snapshot = runtime.drain()
        finally:
            assert runtime.close()
            assert context.get_current() is ambient
            context.detach(token)
            sys.path.remove(directory)
            del sys.modules["_a7_host"]
    binary = Path(_native.__file__)
    print(
        json.dumps(
            {
                "revision": args.revision,
                "python": sys.version,
                "platform": platform.platform(),
                "native_version": importlib.metadata.version("struct-sdk-native"),
                "extension_path": str(binary),
                "extension_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "source_sha256": hashlib.sha256(SOURCE.encode()).hexdigest(),
                "snapshot": snapshot,
                "verified": [
                    "handler",
                    "await before/after",
                    "skipped branch",
                    "loop location",
                    "stop",
                    "retirement restores originals",
                    "ambient OTel context",
                    "release extension",
                ],
                "evidence": "installed native capture, synthetic host; no export or customer qualification",
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
