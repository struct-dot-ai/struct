"""Public `struct.init()` capturing coroutines, generators and context managers, end to end.

Only public init installs capture. This process also runs the two HTTP services it talks to,
on loopback: a stand-in for the authenticated config API, which serves a package of real
compiled artifacts with their span and event encodings, and a receiver that keeps what the SDK
sends: the application's own spans as OTLP, and the Observations' spans and events as the format-2
batches Rust delivery posts, read back here with the codec (``decode_observation_spans``,
``decode_observation_batch``). The config client, discovery, native hooks and span capture, the
output adapter and every export path are the real ones. Nothing is published, stored or queried;
storage and the server's publication path have their own acceptance run.

Struct installs the tracer provider here, so it is the only tracer and each Observation span is
also OpenTelemetry's current span while it is open: the application's spans nest under it, and the
checks compare every span's parent, the application's and the Observation's, by ID.

Run with the release native module, without `adapter-test-surface`:

    python scripts/live_observation_suspension.py --revision "$(git rev-parse HEAD)"

It prints one JSON document of decoded evidence and exits non-zero if a check fails.
"""

from __future__ import annotations

import argparse
import asyncio
import gc
import gzip
import hashlib
import json
import logging
import platform
import sys
import tempfile
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib import import_module
from pathlib import Path
from threading import Lock, Thread

from opentelemetry import trace
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest
from struct_sdk import struct
from struct_sdk_native import _native, sil

# This folder's shared helpers (it is on the path when a script runs from here).
from _observation_spans import canonical, decorate, event_items, span_items

APP = '''
import asyncio
from contextlib import asynccontextmanager, contextmanager

from opentelemetry import trace

tracer = trace.get_tracer("live-app")


async def query(order):
    await asyncio.sleep(0.02)
    return order * 2


async def handle(order, gate=None):
    first = await query(order)
    with tracer.start_as_current_span("customer.db"):
        if gate is not None:
            await gate.wait()
        second = await query(first)
    return second


def rows(count):
    for index in range(count):
        with tracer.start_as_current_span("row.load"):
            pass
        yield index
    return count


def batches(count):
    """Keeps the application's own span open across its first yield."""
    with tracer.start_as_current_span("batch.open"):
        yield 0
    for index in range(1, count):
        yield index


async def stream(count):
    for index in range(count):
        await asyncio.sleep(0.001)
        yield index


@contextmanager
def transaction(order):
    with tracer.start_as_current_span("customer.transaction"):
        yield order


@asynccontextmanager
async def session(order):
    await asyncio.sleep(0.001)
    try:
        yield order
    finally:
        await asyncio.sleep(0.001)
'''

TARGETS = {
    "handle": "order",
    "rows": "count",
    "stream": "count",
    "batches": "count",
    "transaction": "order",
    "session": "order",
}


def definition(symbol: str, argument: str) -> dict:
    return {
        "target": {"module": "live_suspension_app", "symbol": symbol},
        "start": {
            "at": {"event": "enter"},
            "capture": {"input": {"read": f"args['{argument}']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "emit": {
            "span": {
                "name": f"observed.{symbol}",
                "kind": "internal",
                "parent": "current",
                # From the start: a span the lifecycle ends without a return or an unwind (a
                # generator CPython 3.12.3 and 3.12.4 close silently) still names its call.
                "attributes": {"input": {"field": "input"}},
            }
        },
        "on": [
            {
                "at": {"event": "return"},
                "capture": {
                    "saved": {"read": "start['input']", "type": "int"},
                    "elapsed": {"read": "duration_ns", "type": "int"},
                },
                "emit": {
                    "event": {
                        "name": f"{symbol}.returned",
                        "attributes": {
                            "input": {"field": "saved"},
                            "duration_ns": {"field": "elapsed"},
                        },
                    },
                    "span_update": {
                        "target": "observation",
                        "attributes": {"input": {"field": "saved"}},
                    },
                },
            },
            {
                "at": {"event": "unwind"},
                "capture": {
                    "saved": {"read": "start['input']", "type": "int"},
                    "error": {"read": "exception.type", "type": "string"},
                },
                "emit": {
                    "event": {
                        "name": f"{symbol}.raised",
                        "attributes": {"exception.type": {"field": "error"}},
                    },
                    "span_update": {
                        "target": "observation",
                        "attributes": {
                            "input": {"field": "saved"},
                            "error.type": {"field": "error"},
                        },
                    },
                },
            },
        ],
    }


def package() -> tuple[bytes, bytes, dict, list[bytes]]:
    """The descriptor and gzip package the config API would serve for these observations, the
    span encodings it carries by ID, and its event encodings as the codec reads them."""
    records = []
    encodings = {}
    event_definitions = []
    for symbol, argument in TARGETS.items():
        source = json.dumps(definition(symbol, argument)).encode()
        artifact = json.loads(sil.compile_definition(source).new_artifact().artifact_json)
        items = span_items(artifact)
        events = event_items(artifact)
        encodings.update((item["id"], item["definition"]) for item in items)
        event_definitions.extend(canonical(item["definition"]).encode() for item in events)
        records.append({"kind": "definition", "artifact": artifact, "encodings": items + events})
        records.append(
            {
                "kind": "observation",
                "observationId": f"live-{symbol}",
                "incarnation": "inc",
                "enabled": True,
                "stopSerial": 0,
                "baselineRevision": 1,
                "memberships": [
                    {
                        "definitionId": artifact["definition_id"],
                        "token": f"member-{symbol}",
                        "owner": {"kind": "baseline"},
                        "retirementGeneration": 0,
                    }
                ],
            }
        )
    raw = b"".join(json.dumps(record).encode() + b"\n" for record in records)
    compressed = gzip.compress(raw)
    template = Path(__file__).resolve().parents[3] / "contracts/sil/config/full/descriptor.json"
    descriptor = json.loads(template.read_text())
    descriptor.update(
        compressedBytes=len(compressed),
        decodedBytes=len(raw),
        payloadSha256=hashlib.sha256(compressed).hexdigest(),
        result={"revision": 1, "artifactId": "artifact_1"},
        head={"revision": 1},
        serverNow=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    )
    return json.dumps(descriptor).encode(), compressed, encodings, event_definitions


BATCHES = "/v1/observations/batches"


class Services:
    """The loopback config API, OTLP receiver and Observation batch receiver. Bodies are kept as
    received, gzip removed."""

    def __init__(self) -> None:
        self.descriptor, self.compressed, self.encodings, self.event_definitions = package()
        self.received: dict[str, list[bytes]] = {"/v1/traces": [], "/v1/logs": [], BATCHES: []}
        self.requests: list[str] = []
        self.lock = Lock()
        services = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_: object) -> None:
                pass

            def answer(self, status: int, body: bytes = b"", **headers: str) -> None:
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                path = self.path.split("?")[0]
                with services.lock:
                    services.requests.append(f"GET {path}")
                if not self.headers.get("Authorization", "").startswith("Bearer "):
                    self.answer(401)
                elif path == "/api/observations/runtime/config":
                    if self.headers.get("If-None-Match") == '"live-1"':
                        self.answer(304)
                    else:
                        self.answer(200, services.descriptor, ETag='"live-1"')
                elif path == "/api/observations/runtime/artifacts/artifact_1":
                    self.answer(200, services.compressed)
                else:
                    self.answer(404)

            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                if self.headers.get("Content-Encoding") == "gzip":
                    body = gzip.decompress(body)
                path = self.path.split("?")[0]
                with services.lock:
                    services.requests.append(f"POST {path}")
                    if path in services.received:
                        services.received[path].append(body)
                self.answer(200)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        Thread(target=self.server.serve_forever, daemon=True).start()

    def observation_spans(self) -> tuple[list[dict], int]:
        """Every Observation span record the batches carried, decoded with the codec and named
        from the encodings, in the same shape as ``spans``; and how many batches carried any."""
        found, batches = [], 0
        with self.lock:
            bodies = list(self.received[BATCHES])
        for body in bodies:
            raw = gzip.decompress(body) if body[:2] == b"\x1f\x8b" else body
            try:
                decoded = _native.decode_observation_spans(raw)
            except ValueError:
                continue  # Not a format-2 batch.
            batches += bool(decoded)
            for record in decoded:
                span = decorate(record, self.encodings)
                found.append(
                    {
                        "scope": "observation",
                        "name": span["name"],
                        "trace_id": span["trace_id"],
                        "span_id": span["span_id"],
                        "parent_span_id": span["parent_span_id"] or "",
                        "duration_ms": round(span["duration_ns"] / 1e6, 3),
                        "attributes": span["attributes"],
                        "completion": span["completion"],
                        "status_code": span["status_code"],
                        "flags": span["flags"],
                    }
                )
        return found, batches

    def spans(self) -> list[dict]:
        """The OTLP spans: the application's and the driver's own, through Struct's provider."""
        found = []
        for body in self.received["/v1/traces"]:
            request = ExportTraceServiceRequest.FromString(body)
            for resource in request.resource_spans:
                for scope in resource.scope_spans:
                    for span in scope.spans:
                        found.append(
                            {
                                "scope": scope.scope.name,
                                "name": span.name,
                                "trace_id": span.trace_id.hex(),
                                "span_id": span.span_id.hex(),
                                "parent_span_id": span.parent_span_id.hex(),
                                "duration_ms": round(
                                    (span.end_time_unix_nano - span.start_time_unix_nano) / 1e6,
                                    3,
                                ),
                                "attributes": attributes(span.attributes),
                            }
                        )
        return found

    def events(self) -> list[dict]:
        """Every Observation event the format-2 batches carried, rebuilt as OTLP logs with the
        codec from the event encodings."""
        found = []
        with self.lock:
            bodies = list(self.received[BATCHES])
        for body in bodies:
            raw = gzip.decompress(body) if body[:2] == b"\x1f\x8b" else body
            try:
                logs, _, _, _ = _native.decode_observation_batch(raw, self.event_definitions)
            except ValueError:
                _native.decode_metric_batch(raw, [])  # Metric points; anything else fails the run.
                continue
            request = ExportLogsServiceRequest.FromString(logs)
            for resource in request.resource_logs:
                for scope in resource.scope_logs:
                    for record in scope.log_records:
                        found.append(
                            {
                                "scope": scope.scope.name,
                                "name": record.event_name,
                                "trace_id": record.trace_id.hex(),
                                "span_id": record.span_id.hex(),
                                "attributes": attributes(record.attributes),
                            }
                        )
        return found


def attributes(pairs: object) -> dict:
    values = {}
    for pair in pairs:  # type: ignore[attr-defined]
        kind = pair.value.WhichOneof("value")
        values[pair.key] = getattr(pair.value, kind) if kind else None
    return values


def wait_for(check: object, what: str) -> None:
    deadline = time.monotonic() + 30
    while not check():  # type: ignore[operator]
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.05)


def workload(app: object, older: object) -> dict:
    """Real application work. Returns what the application itself saw."""
    tracer = trace.get_tracer("live-driver")
    seen: dict = {}

    async def request(order: int) -> int:
        with tracer.start_as_current_span(f"request-{order}") as parent:
            result = await app.handle(order)  # type: ignore[attr-defined]
            assert trace.get_current_span() is parent
            return result

    async def interleaved() -> list[int]:
        return await asyncio.gather(request(1), request(2), request(3))

    seen["interleaved_results"] = asyncio.run(interleaved())

    async def cancelled() -> str:
        gate = asyncio.Event()
        with tracer.start_as_current_span("request-cancelled") as parent:
            task = asyncio.ensure_future(app.handle(40, gate))  # type: ignore[attr-defined]
            await asyncio.sleep(0.05)
            task.cancel()
            try:
                await task
            except asyncio.CancelledError:
                assert trace.get_current_span() is parent
                return "cancelled"
        return "finished"

    seen["cancelled"] = asyncio.run(cancelled())

    async def unprepared() -> int:
        with tracer.start_as_current_span("request-older"):
            return await older  # type: ignore[misc]

    seen["older_result"] = asyncio.run(unprepared())

    with tracer.start_as_current_span("request-rows") as parent:
        consumed = []
        for row in app.rows(3):  # type: ignore[attr-defined]
            assert trace.get_current_span() is parent
            with tracer.start_as_current_span("consume.row"):
                time.sleep(0.01)
            consumed.append(row)
        partial = app.rows(50)  # type: ignore[attr-defined]
        consumed.append(next(partial))
        consumed.append(next(partial))
        assert trace.get_current_span() is parent
        partial.close()
        abandoned = app.rows(60)  # type: ignore[attr-defined]
        next(abandoned)
        del abandoned
        gc.collect()
        assert trace.get_current_span() is parent
    seen["rows"] = consumed

    async def streaming() -> list[int]:
        with tracer.start_as_current_span("request-stream") as parent:
            generator = app.stream(50)  # type: ignore[attr-defined]
            items = [await anext(generator), await anext(generator)]
            # Closed by another task, as a streaming response is on client disconnect.
            await asyncio.ensure_future(generator.aclose())
            assert trace.get_current_span() is parent
            return items

    seen["stream"] = asyncio.run(streaming())

    with tracer.start_as_current_span("request-transaction") as parent:
        with app.transaction(7) as value:  # type: ignore[attr-defined]
            with tracer.start_as_current_span("save.order"):
                pass
        failure = RuntimeError("payment declined")
        try:
            with app.transaction(8):  # type: ignore[attr-defined]
                raise failure
        except RuntimeError as caught:
            assert caught is failure
        assert trace.get_current_span() is parent
        seen["transaction"] = value

    async def sessions() -> str:
        with tracer.start_as_current_span("request-session") as parent:
            async with app.session(9):  # type: ignore[attr-defined]
                with tracer.start_as_current_span("session.body"):
                    await asyncio.sleep(0.001)
            try:
                async with app.session(10):  # type: ignore[attr-defined]
                    raise KeyError("missing")
            except KeyError:
                assert trace.get_current_span() is parent
                return "raised"
        return "returned"

    seen["session"] = asyncio.run(sessions())

    # The application's own span is open across the generator's first yield. The Observation
    # span's context is set and reset natively at each item yield, so the consumer keeps its own
    # span at every item and the application's span stays inside the generator.
    with tracer.start_as_current_span("request-batches") as parent:
        seen["batches"] = [
            [item, trace.get_current_span().name]  # type: ignore[attr-defined]
            for item in app.batches(3)  # type: ignore[attr-defined]
        ]
        with tracer.start_as_current_span("after.batches"):
            pass
        assert trace.get_current_span() is parent
    return seen


# CPython 3.12.3, 3.12.4 and 3.13.0 to 3.13.11 close or collect a generator suspended outside
# any `try` without a terminal event. The next drain retires it and ends its span as `stopped`.
SILENT_CLOSE = sys.version_info[:3] in ((3, 12, 3), (3, 12, 4)) or (
    (3, 13, 0) <= sys.version_info[:3] < (3, 13, 12)
)
OBSERVATION_SPANS = 5 + 3 + 1 + 1 + 2 + 2


def verify(
    host: list[dict], observed: list[dict], events: list[dict], seen: dict, unchanged: bool
) -> dict:
    """``host`` are the OTLP spans (the application's and the driver's), ``observed`` the
    Observation spans' records. Parents are looked up by ID across both."""
    spans = host + observed
    by_id = {span["span_id"]: span for span in spans}

    def named(name: str) -> list[dict]:
        return [span for span in spans if span["name"] == name]

    def parent(span: dict) -> str | None:
        found = by_id.get(span["parent_span_id"])
        return found["name"] if found else None

    def ended(span: dict) -> bool:
        return span["completion"] == "ended"

    checks: dict[str, bool] = {}
    handles = named("observed.handle")
    interleaved = sorted(
        (s for s in handles if s["attributes"].get("input") in (1, 2, 3)),
        key=lambda s: s["attributes"]["input"],
    )
    checks["application results unchanged"] = seen == {
        "interleaved_results": [4, 8, 12],
        "cancelled": "cancelled",
        "older_result": 800,
        "rows": [0, 1, 2, 0, 1],
        "stream": [0, 1],
        "transaction": 7,
        "session": "raised",
        # The consumer keeps its own span at every item.
        "batches": [[0, "request-batches"], [1, "request-batches"], [2, "request-batches"]],
    }
    checks["each interleaved task has its own span under its own request"] = [
        parent(s) for s in interleaved
    ] == ["request-1", "request-2", "request-3"] and len(
        {s["trace_id"] for s in interleaved}
    ) == 3
    checks["span duration covers both suspended waits"] = all(
        s["duration_ms"] >= 38 and ended(s) for s in interleaved
    )
    databases = [s for s in named("customer.db") if parent(s) == "observed.handle"]
    checks["the application's own span nests under each observed span"] = len(databases) == 5
    cancelled = [s for s in handles if s["attributes"].get("input") == 40]
    checks["a cancelled task ends its span once with the cancellation"] = (
        len(cancelled) == 1
        and cancelled[0]["attributes"]["error.type"] == "asyncio.exceptions.CancelledError"
        and parent(cancelled[0]) == "request-cancelled"
        and ended(cancelled[0])
    )
    older = [s for s in handles if s["attributes"].get("input") == 200]
    checks["a coroutine created before installation is captured from its first run"] = (
        len(older) == 1 and parent(older[0]) == "request-older" and ended(older[0])
    )
    checks["no observed function's code was changed"] = unchanged
    batches = named("observed.batches")
    checks["an application span held across a yield stays in the generator"] = (
        len(batches) == 1
        and ended(batches[0])
        and parent(batches[0]) == "request-batches"
        and [parent(s) for s in named("batch.open")] == ["observed.batches"]
        and [parent(s) for s in named("after.batches")] == ["request-batches"]
    )
    rows = sorted(named("observed.rows"), key=lambda s: s["attributes"]["input"])
    # Closed and collected while suspended: an unwind with GeneratorExit, or on CPython 3.12.3
    # and 3.12.4 no event at all, and the span ends `stopped` at the next drain.
    left = (None, "stopped") if SILENT_CLOSE else ("GeneratorExit", "ended")
    checks["generators end once: exhausted, closed and collected"] = [
        (s["attributes"]["input"], s["attributes"].get("error.type"), s["completion"], parent(s))
        for s in rows
    ] == [
        (3, None, "ended", "request-rows"),
        (50, *left, "request-rows"),
        (60, *left, "request-rows"),
    ]
    checks["a generator's span includes the consumer's time"] = rows[0]["duration_ms"] >= 28
    checks["the consumer's spans stay under the request, not the generator"] = {
        parent(s) for s in named("consume.row")
    } == {"request-rows"} and {parent(s) for s in named("row.load")} == {"observed.rows"}
    stream = named("observed.stream")
    checks["an async generator closed from another task ends once"] = (
        len(stream) == 1
        and stream[0]["attributes"]["error.type"] == "GeneratorExit"
        and parent(stream[0]) == "request-stream"
        and ended(stream[0])
    )
    transactions = sorted(named("observed.transaction"), key=lambda s: s["attributes"]["input"])
    checks["a context manager's span covers the with body, raising or not"] = (
        [(s["attributes"]["input"], s["attributes"].get("error.type")) for s in transactions]
        == [(7, None), (8, "RuntimeError")]
        and [parent(s) for s in transactions] == ["request-transaction"] * 2
        and [parent(s) for s in named("customer.transaction")] == ["observed.transaction"] * 2
        and [parent(s) for s in named("save.order")] == ["customer.transaction"]
    )
    sessions = sorted(named("observed.session"), key=lambda s: s["attributes"]["input"])
    checks["an async context manager's span covers the body across awaits"] = (
        [(s["attributes"]["input"], s["attributes"].get("error.type")) for s in sessions]
        == [(9, None), (10, "KeyError")]
        and [parent(s) for s in sessions] == ["request-session"] * 2
        and [parent(s) for s in named("session.body")] == ["observed.session"]
    )
    capture = [e for e in events if e["scope"] == "struct.capture"]
    returned = [e for e in capture if e["name"] == "handle.returned"]
    checks["events carry the start value, duration and their span's trace context"] = sorted(
        e["attributes"]["input"] for e in returned
    ) == [1, 2, 3, 200] and all(
        e["attributes"]["duration_ns"] >= 38_000_000
        and by_id[e["span_id"]]["name"] == "observed.handle"
        and by_id[e["span_id"]]["trace_id"] == e["trace_id"]
        for e in returned
    )
    checks["every Observation span ended exactly once"] = (
        len({s["span_id"] for s in observed}) == len(observed) == OBSERVATION_SPANS
    )
    checks["Observation spans are sampled and carry no invented status"] = all(
        s["flags"] & 1 and s["status_code"] == 0 for s in observed
    )
    checks["no Observation span went through a tracer provider"] = not [
        s for s in host if s["scope"] == "struct.capture" or s["name"].startswith("observed.")
    ]
    return checks


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    assert sys.version_info[:2] in ((3, 12), (3, 13)) or (3, 14, 5) <= sys.version_info < (3, 15)
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), "release native module required"

    noise: list[str] = []

    class Noise(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            if record.name.startswith(("struct_sdk", "opentelemetry")):
                noise.append(f"{record.name}: {record.getMessage()}")

    logging.getLogger().addHandler(Noise(level=logging.WARNING))
    with tempfile.TemporaryDirectory() as folder:
        (Path(folder) / "live_suspension_app.py").write_text(APP)
        sys.path.insert(0, folder)
        services = Services()
        # Before init, whose background discovery could otherwise install first.
        app = import_module("live_suspension_app")
        # Created before capture is installed, and first run after it.
        older = app.handle(200)
        # A context manager's code is the generator `contextlib` wraps.
        def code(name: str) -> object:
            function = getattr(app, name)
            return getattr(function, "__wrapped__", function).__code__

        originals = {name: code(name) for name in TARGETS}
        struct.init(
            "rk-live-synthetic",
            endpoint=services.url,
            api_url=services.url,
            service_name="acme-api",
            environment="production",
        )
        owner = struct._observation_runtime
        assert owner is not None and owner.lifecycle is not None
        wait_for(lambda: len(owner._bindings) == len(TARGETS), "installation")
        installed = owner.lifecycle.drain()
        seen = workload(app, older)
        unchanged = {name: code(name) for name in originals} == originals
        # The sweep that retires a generator closed with no exit event (CPython 3.12.3, 3.12.4).
        owner.lifecycle.drain()
        native = owner._native_events
        assert native is not None, "no native owner: Observation spans can't be captured"
        stats = native.native.stats()
        pending = stats.get("open_invocation_keys", 0)
        faults = owner.lifecycle.faults
        struct.shutdown()
        sys.path.remove(folder)
    # Rust delivery drained the ring within shutdown; the receiver may still be answering. A
    # shortfall is left to the checks, which report it.
    deadline = time.monotonic() + 10
    while len(services.observation_spans()[0]) < OBSERVATION_SPANS and time.monotonic() < deadline:
        time.sleep(0.05)
    host, events = services.spans(), services.events()
    observed, span_batches = services.observation_spans()
    checks = verify(host, observed, events, seen, unchanged)
    checks["no pending output state, no fault and no host log noise"] = (
        pending == 0 and faults == 0 and not noise
    )
    checks["every Observation span was written, none left open, every context reset"] = (
        stats["spans_started"] == stats["spans_written"] == OBSERVATION_SPANS
        and stats["spans_open"] == 0
        and stats["span_context_set_failed"] == stats["span_context_reset_failed"] == 0
    )
    names = {s["span_id"]: s["name"] for s in host + observed}
    evidence = {
        "revision": args.revision,
        "python": sys.version.split()[0],
        "platform": platform.platform(),
        "native": _native.native_version(),
        "native_module": _native.__file__,
        "installed_generation": installed["generation"],
        "config_requests": sorted(set(r for r in services.requests if r.startswith("GET /api/"))),
        # Rust delivery's one start probe of the batch route, then its batches.
        "delivery_probes": sum(r == f"GET {BATCHES}" for r in services.requests),
        "batch_posts": sum(r == f"POST {BATCHES}" for r in services.requests),
        "observation_span_batches": span_batches,
        "native_span_stats": {
            key: stats[key]
            for key in (
                "spans_started",
                "spans_written",
                "spans_open",
                "span_context_set_failed",
                "span_context_reset_failed",
            )
        },
        "application": seen,
        "checks": checks,
        "observation_spans": sorted(
            (
                {
                    "name": s["name"],
                    "parent": names.get(s["parent_span_id"]),
                    "duration_ms": s["duration_ms"],
                    "input": s["attributes"].get("input"),
                    "error.type": s["attributes"].get("error.type"),
                    "completion": s["completion"],
                    "status_code": s["status_code"],
                }
                for s in observed
            ),
            key=lambda s: (s["name"], s["input"] or 0),
        ),
        "host_spans": sorted(
            f"{s['name']} <- {names.get(s['parent_span_id'])}" for s in host
        ),
        "capture_events": sorted(
            f"{e['name']} {json.dumps(e['attributes'].get('input'))}"
            for e in events
            if e["scope"] == "struct.capture"
        ),
        "host_log_noise": noise,
    }
    print(json.dumps(evidence, indent=2, default=str))
    return 0 if all(checks.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
