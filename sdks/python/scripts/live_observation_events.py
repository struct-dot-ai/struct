"""Release-build walkthrough of native Observation events.

Public `struct.init()` with a release native extension (no test surface), encoded standalone
events installed through the configuration client, and a local receiver that decodes the native
wire. The run uses a synthetic key and loopback HTTP. Each section prints one JSON line. The
script exits nonzero if any check fails.

Build the release extension from `sdks/native` using the root `rust-toolchain.toml`.
This leaves the module next to the Python source the SDK's venv imports.
Run both commands from the repository root:

    (cd sdks/native && uv run --no-sync --with maturin==1.16.0 \\
        maturin develop --manifest-path native/Cargo.toml --release --locked)
    sdks/python/.venv/bin/python \\
        sdks/python/scripts/live_observation_events.py --revision "$(git rev-parse HEAD)"

`--faults` injects batch seed and native-write faults through hooks that exist only in a build made
with `--features adapter-test-surface`, never in a published wheel; it needs that build, and the
other sections need the release build.

`--delivery` runs only the `delivery` section: the `X-Struct-Delivery` value the configuration
poller would send, read before any batch, while batches are answered 503, and after recovery, with
the value delivered and the user agent of every batch.

`--bridge` loads ddtrace's OpenTelemetry bridge (`DD_TRACE_OTEL_ENABLED=true`, nothing sent) before
OpenTelemetry, and runs only the `bridge` section: the capture policy read natively through the
bridge, a watched link of its route refused and recovered, and, with temporalio installed, Temporal's
own sandbox importer applied on another thread as around a workflow activation. It needs `ddtrace`
(and `temporalio`) in the venv.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import importlib
import json
import resource as process_resource
import signal
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

if "--bridge" in sys.argv:
    # Before OpenTelemetry's context loads, so ddtrace makes its bridge the runtime context.
    import importlib as _importlib
    import os

    for name, value in {"DD_TRACE_OTEL_ENABLED": "true", "DD_TRACE_AGENT_URL": "http://127.0.0.1:9",
                        "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
                        "DD_REMOTE_CONFIGURATION_ENABLED": "false",
                        "DD_TRACE_STARTUP_LOGS": "false"}.items():
        os.environ.setdefault(name, value)
    _importlib.import_module("ddtrace.opentelemetry")

from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from struct_sdk import core
from struct_sdk._observations.config import ConfigLimits, apply_package, parse_descriptor
from struct_sdk._observations.poller import ObservationConfigClient
from struct_sdk._observations.runtime import ObservationRuntime
from struct_sdk_native import _native, sil

from _observation_spans import canonical, event_items

EVENT = "live.returned"
TEXT_EVENT = "live.text"
FAILED_EVENT = "live.failed"
ROOT = Path(__file__).resolve().parents[3]
FAILURES: list[str] = []


class Receiver:
    """Decode native batches and startup health logs. While `down`, answer 503."""

    def __init__(self) -> None:
        self.events: list = []
        self.texts: list = []
        self.failures: list = []
        self.health: list = []
        self.encodings: list[bytes] = []
        self.errors: list[str] = []
        self.down = False
        self.requests = 0
        self.agents: set[str] = set()
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers["Content-Length"]))
                owner.requests += 1
                if self.path == "/v1/observations/batches":
                    owner.agents.add(self.headers.get("User-Agent", ""))
                if owner.down:
                    self.send_response(503)
                    self.end_headers()
                    return
                if body.startswith(b"\x1f\x8b"):
                    body = gzip.decompress(body)
                native = self.path == "/v1/observations/batches"
                log_body = body if self.path == "/v1/logs" else None
                if native:
                    try:
                        log_body, _, _, _ = _native.decode_observation_batch(body, owner.encodings)
                    except ValueError as error:
                        try:
                            _native.decode_metric_batch(body, [])
                        except ValueError:
                            owner.errors.append(str(error))
                            self.send_error(400)
                            return
                if log_body is not None:
                    request = ExportLogsServiceRequest.FromString(log_body)
                    for resource_logs in request.resource_logs:
                        for scope_logs in resource_logs.scope_logs:
                            for record in scope_logs.log_records:
                                captured = {EVENT: owner.events, TEXT_EVENT: owner.texts,
                                            FAILED_EVENT: owner.failures}.get(record.event_name)
                                if captured is None:
                                    owner.health.append(record)
                                elif native:
                                    captured.append(record)
                                else:
                                    owner.errors.append(f"{record.event_name} arrived on {self.path}")
                self.send_response(200)
                self.send_header("Content-Type", "application/x-protobuf")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *_args: object) -> None:
                return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"


def check(name: str, ok: bool, detail: object = None) -> None:
    if not ok:
        FAILURES.append(f"{name}: {detail}")


def rss_mib() -> float:
    peak = process_resource.getrusage(process_resource.RUSAGE_SELF).ru_maxrss
    # Peak resident memory: bytes on macOS, KiB on Linux.
    return peak / (1024 * 1024 if sys.platform == "darwin" else 1024)


def wait_for(check_done, seconds: float = 30) -> bool:
    deadline = time.monotonic() + seconds
    while not check_done():
        if time.monotonic() > deadline:
            return False
        time.sleep(0.02)
    return True


def configuration(*artifacts: dict, encodings: dict[str, list[dict]]) -> object:
    """The configuration the client would apply for one baseline Observation of each artifact."""
    template = json.loads((ROOT / "contracts/sil/config/full/descriptor.json").read_text())
    records = [
        {"kind": "definition", "artifact": artifact, "encodings": encodings[artifact["definition_id"]]}
        for artifact in artifacts
    ]
    records += [
        {"kind": "observation", "observationId": f"work{n}", "incarnation": "inc", "enabled": True,
         "stopSerial": 0, "baselineRevision": 1,
         "memberships": [{"definitionId": artifact["definition_id"], "token": f"member{n}",
                          "owner": {"kind": "baseline"}, "retirementGeneration": 0}]}
        for n, artifact in enumerate(artifacts)
    ]
    raw = b"".join(json.dumps(r).encode() + b"\n" for r in records)
    compressed = gzip.compress(raw)
    template.update(compressedBytes=len(compressed), decodedBytes=len(raw),
                    payloadSha256=hashlib.sha256(compressed).hexdigest(),
                    result={"revision": 1, "artifactId": "artifact_1"}, head={"revision": 1})
    descriptor = parse_descriptor(json.dumps(template).encode(), service="acme-api",
                                  environment="production", limits=ConfigLimits())
    return apply_package(None, descriptor, compressed, request_started=1000.0, limits=ConfigLimits())


def start(receiver: Receiver):
    """Public init against the receiver, then the definition installed by a controller tick."""
    folder = Path(tempfile.mkdtemp(prefix="live-events-"))
    # `dive` lives under a long path, as installed packages do, so 16 frames pass 4 KB of trace.
    deep = folder / ("d" * 120) / ("e" * 120)
    deep.mkdir(parents=True)
    (deep / "live_events_dive.py").write_text(
        "def dive(depth, message):\n    if depth == 0:\n        raise ValueError(message)\n"
        "    dive(depth - 1, message)\n"
    )
    (folder / "live_events_app.py").write_text(
        "from live_events_dive import dive\n\n\n"
        "def run(value):\n    return value\n\n\ndef text(value):\n    return value\n\n\n"
        "def fail(message):\n    dive(40, message)\n"
    )
    sys.path.insert(0, str(deep))
    sys.path.insert(0, str(folder))
    app = importlib.import_module("live_events_app")
    # No config server: the client never polls, and its state is set below as a poll would set it.
    ObservationConfigClient.start = lambda self: None
    ObservationRuntime.start = lambda self: None
    sdk = core.StructSDK()
    sdk.init("rk-synthetic", endpoint=receiver.url, api_url="http://127.0.0.1:1",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    assert owner is not None and owner._native_events is not None, "native events not armed"
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": EVENT, "attributes": {"value": {"field": "value"}}}}}
    text = {"target": {"module": app.__name__, "symbol": "text"}, "at": {"event": "return"},
            "capture": {"value": {"read": "result", "type": "string"}},
            "when": {"ne": [{"field": "value"}, "skip"]},
            "emit": {"event": {"name": TEXT_EVENT, "attributes": {"value": {"field": "value"}}}}}
    failed = {"target": {"module": app.__name__, "symbol": "fail"}, "at": {"event": "unwind"},
              "capture": {"message": {"read": "exception.message", "type": "string"},
                          "trace": {"read": "exception.stacktrace", "type": "string"}},
              "emit": {"event": {"name": FAILED_EVENT, "attributes": {"message": {"field": "message"},
                                                                     "trace": {"field": "trace"}}}}}
    artifacts = [json.loads(sil.compile_definition(json.dumps(d).encode()).new_artifact().artifact_json)
                 for d in (definition, text, failed)]
    encodings = {artifact["definition_id"]: event_items(artifact) for artifact in artifacts}
    receiver.encodings = [
        canonical(item["definition"]).encode() for items in encodings.values() for item in items
    ]
    owner.client._current = configuration(*artifacts, encodings=encodings)
    owner.tick()
    return sdk, owner, app


class SoftTimeLimit(Exception):
    """A plain `Exception` a job runner's `SIGALRM` handler raises, as Celery's
    `SoftTimeLimitExceeded` is."""


def on_alarm(signum, frame) -> None:
    raise SoftTimeLimit("soft time limit")


def alarm_inside() -> None:
    """Arms a 1 ms alarm and spins until the handler raises inside this very call."""
    signal.setitimer(signal.ITIMER_REAL, 0.001)
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        pass
    raise AssertionError("the alarm never fired")


def native_stats(owner) -> dict:
    return dict(owner._native_events.native.stats())


def flush(owner, timeout: float = 10) -> bool:
    """Waits until everything the native queue took so far has its outcome."""
    native = owner._native_events.native
    return bool(native.wait(native.mark(), timeout))


def outcome(owner, name: str) -> int:
    """How many records ended with ``name``: refused at admission or lost (the native queue's
    counts), or Rust delivery's answer."""
    native = owner._native_events.native
    delivered = native.delivery_stats().get("outcomes", {})
    return native.stats().get(name, 0) + sum(n for (o, _), n in delivered.items() if o == name)


def accepted(owner) -> int:
    return outcome(owner, "accepted")


def delivery_fields(owner) -> dict:
    header = owner._native_events.delivery_header() or ""
    return dict(part.split("=", 1) for part in header.split("; ") if "=" in part)


def delivery(receiver: Receiver, owner, app) -> dict:
    """`X-Struct-Delivery` through an outage: batches answered 503 until the receiver recovers,
    then the held record delivered with its value, every batch under the native user agent."""
    initial = delivery_fields(owner)
    check("no ok_age before a batch was accepted", "ok_age" not in initial, initial)
    receiver.down = True
    app.run(4242)
    check("the 503 reaches the status", wait_for(lambda: delivery_fields(owner).get("failure") == "http_503"),
          delivery_fields(owner))
    failing = delivery_fields(owner)
    check("probe answered while failing", failing.get("probe") == "ok", failing)
    check("no ok_age while failing", "ok_age" not in failing, failing)
    check("latest is the failure", failing.get("latest") == "failure", failing)
    check("failure age is nonnegative", float(failing.get("failure_age", -1)) >= 0, failing)
    receiver.down = False
    check("delivery recovers", wait_for(lambda: delivery_fields(owner).get("latest") == "ok"), delivery_fields(owner))
    check("recovery flush", flush(owner))
    recovered = delivery_fields(owner)
    check("ok and failure ages are nonnegative",
          float(recovered.get("ok_age", -1)) >= 0 and float(recovered.get("failure_age", -1)) >= 0, recovered)
    check("probe still ok", recovered.get("probe") == "ok", recovered)
    stored = [a.value.int_value for r in receiver.events for a in r.attributes if a.key == "value"]
    check("the held record arrives with its value", stored == [4242], stored)
    check("every batch carries the native user agent", receiver.agents == {"struct-sdk-python-native"},
          receiver.agents)
    return {"section": "delivery", "initial": "; ".join(f"{k}={v}" for k, v in initial.items()),
            "while_failing": "; ".join(f"{k}={v}" for k, v in failing.items()),
            "after_recovery": "; ".join(f"{k}={v}" for k, v in recovered.items()),
            "stored_values": stored, "user_agents": sorted(receiver.agents),
            "accepted": accepted(owner), "requests": receiver.requests}


def ring(receiver: Receiver, owner, app) -> dict:
    """The event ring: steady delivery, a burst after a quiet second, an outage that fills the
    queue and refuses at once, recovery that drains it, and admitted equal to delivered."""
    calls = 2000
    for i in range(calls):
        app.run(i)
    check("steady flush", flush(owner))
    steady = native_stats(owner)
    check("steady delivered", len(receiver.events) == steady["admitted"] == calls,
          (len(receiver.events), steady["admitted"]))
    check("steady values", sorted(a.value.int_value for r in receiver.events
                                  for a in r.attributes if a.key == "value") == list(range(calls)))

    time.sleep(1.5)  # quiet: the keeper's spare falls back to its floor
    owner.tick()  # the controller retires the headroom the steady phase left: a cold start
    before = native_stats(owner)
    for i in range(5000):
        app.run(i)
    burst = native_stats(owner)
    check("burst no unprovisioned", burst.get("queue_unprovisioned", 0) == before.get("queue_unprovisioned", 0),
          burst.get("queue_unprovisioned"))
    check("burst flush", flush(owner))

    receiver.down = True
    rss_before = rss_mib()
    refused_before = burst.get("queue_full", 0) + burst.get("queue_bytes_full", 0)
    started = time.perf_counter()
    outage_calls = 300_000
    for i in range(outage_calls):
        app.run(i)
    per_call_us = (time.perf_counter() - started) / outage_calls * 1e6
    full = native_stats(owner)
    refused = full.get("queue_full", 0) + full.get("queue_bytes_full", 0) - refused_before
    check("outage refuses at once", refused > 0, refused)
    check("outage accounting", full["admitted"] - burst["admitted"] + refused == outage_calls,
          (full["admitted"] - burst["admitted"], refused))
    receiver.down = False
    drained = wait_for(lambda: native_stats(owner)["outstanding_records"] == 0, 90)
    check("recovery drains", drained, native_stats(owner)["outstanding_records"])
    # The keeper releases drained segments. A controller tick also trims any excess idle spare.
    time.sleep(1.5)
    owner.tick()
    after = native_stats(owner)
    check("recovery releases drained ring segments",
          after["ring_segments_released"] > full.get("ring_segments_released", 0),
          after["ring_segments_released"])
    check("idle ring spare is within one segment of its target",
          after["ring_spare_bytes"] <= after["ring_spare_target"] + 256 * 1024,
          (after["ring_spare_bytes"], after["ring_spare_target"]))
    delivered = len(receiver.events)
    check("admitted equals delivered", delivered == after["admitted"] == accepted(owner),
          (delivered, after["admitted"], accepted(owner)))
    return {
        "section": "ring", "steady_delivered": steady["admitted"],
        "burst_queue_unprovisioned": burst.get("queue_unprovisioned", 0) - before.get("queue_unprovisioned", 0),
        "outage_calls": outage_calls, "outage_refused_at_once": refused,
        "outage_caller_us_per_call": round(per_call_us, 2),
        "admitted": after["admitted"], "delivered": delivered, "accepted_outcomes": accepted(owner),
        "peak_rss_mib": round(rss_mib(), 1), "peak_rss_growth_mib": round(rss_mib() - rss_before, 1),
        "ring_retired": after["ring_retired"], "ring_spare_bytes": after["ring_spare_bytes"],
        "ring_spare_target": after["ring_spare_target"],
        "ring_segments_faulted": after.get("ring_segments_faulted"),
        "ring_segments_released": after.get("ring_segments_released"),
    }


def struct_only(receiver: Receiver, owner, app) -> dict:
    """Events go only to Struct: the host's logger policy, changed at runtime, changes nothing,
    and a trace-context read that fails sends the event without context, counted."""
    from opentelemetry import trace
    from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor

    host = InMemoryLogRecordExporter()
    owner._sdk()._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(host))
    logger = owner._sdk()._logger_provider.get_logger("struct.capture")
    limit = logger._log_record_limits.max_log_record_attributes
    logger._logger_config.is_enabled = False
    logger._log_record_limits.max_log_record_attributes = 1
    patterns = core._redact_patterns
    core._redact_patterns = ("value",)
    first = len(receiver.events)
    admitted = native_stats(owner)["admitted"]
    try:
        for i in range(100):
            app.run(1000 + i)
    finally:
        logger._logger_config.is_enabled = True
        logger._log_record_limits.max_log_record_attributes = limit
        core._redact_patterns = patterns
    check("policy flush", flush(owner))
    changed = receiver.events[first:]
    check("delivered natively", native_stats(owner)["admitted"] - admitted == 100,
          native_stats(owner)["admitted"] - admitted)
    check("host policy changes nothing", len(changed) == 100 and all(
        any(a.key == "value" and a.value.int_value == 1000 + n for a in r.attributes)
        for n, r in enumerate(changed)), len(changed))
    host_seen = [r for r in host.get_finished_logs() if r.log_record.event_name == EVENT]
    check("the host processor sees no event", host_seen == [], len(host_seen))

    notes = native_stats(owner).get("context_unproven", 0)
    tracer = owner._sdk()._tracer_provider.get_tracer("host")
    original = trace.get_current_span

    def broken(*_args, **_kwargs):
        raise RuntimeError("host tracer fault")

    with tracer.start_as_current_span("request") as span:
        expected = span.get_span_context()
        app.run(1)
        trace.get_current_span = broken
        try:
            app.run(2)
        finally:
            trace.get_current_span = original
        owner.tick()  # a watched change ended the native context proof; the controller proves again
        app.run(3)
    check("fault flush", flush(owner))
    by_value = {a.value.int_value: r for r in receiver.events[-3:] for a in r.attributes if a.key == "value"}
    with_context = [v for v, r in sorted(by_value.items())
                    if (int.from_bytes(r.trace_id), int.from_bytes(r.span_id))
                    == (expected.trace_id, expected.span_id)]
    without = [v for v, r in sorted(by_value.items()) if not r.trace_id]
    unproven = native_stats(owner).get("context_unproven", 0) - notes
    check("context fault: sent without context, counted", with_context == [1, 3] and without == [2]
          and unproven == 1, (with_context, without, unproven))
    return {"section": "struct_only", "events_after_host_policy_change": len(changed),
            "host_processor_events": len(host_seen), "with_context": with_context,
            "without_context": without, "context_unproven": unproven}


def faults(receiver: Receiver, owner, app) -> dict:
    """Verify native write recovery and account for a missing batch seed on the test surface."""
    from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor

    host = InMemoryLogRecordExporter()
    owner._sdk()._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(host))
    since = len(receiver.events)
    before = outcome(owner, "snapshot_failed")
    native = owner._native_events.native
    returned = []

    _native._adapter_events_panic(True)
    try:
        returned.append(app.run(101))
    finally:
        _native._adapter_events_panic(False)
    returned.append(app.run(102))
    check("native write recovery flushes", flush(owner))
    snapshot_failed = outcome(owner, "snapshot_failed") - before
    recovered = values(receiver, since)
    check("native write panic is counted once", snapshot_failed == 1, snapshot_failed)
    check("native write recovers on the next call", recovered == [102], recovered)

    admitted = native_stats(owner)["admitted"]
    encoding_losses = outcome(owner, "encode_failed")
    _native._adapter_event_id_fail_fills(True)
    try:
        returned.append(app.run(103))
        # The flush mark hands the event to the batcher while seed generation is still failing.
        check("seed failure drains the marked event", flush(owner))
        check("marked event gets an encode outcome", wait_for(
            lambda: outcome(owner, "encode_failed") > encoding_losses, seconds=5,
        ))
    finally:
        _native._adapter_event_id_fail_fills(False)
    encode_failed = outcome(owner, "encode_failed") - encoding_losses
    check("batch seed failure loses one admitted record",
          native_stats(owner)["admitted"] - admitted == 1 and encode_failed == 1, encode_failed)
    reason = native.compact_off_reason()
    check("seed failure stops this owner", reason == "no_seed", reason)

    off_before = outcome(owner, "compact_off")
    returned.append(app.run(104))
    compact_off = outcome(owner, "compact_off") - off_before
    sent = values(receiver, since)
    host_seen = [r for r in host.get_finished_logs() if r.log_record.event_name == EVENT]
    check("the host's calls are unchanged", returned == [101, 102, 103, 104], returned)
    check("the stopped owner refuses further capture", compact_off == 1, compact_off)
    check("only the recovered write reaches the receiver", sent == [102], sent)
    check("no events reach the host processor", host_seen == [], len(host_seen))
    outstanding = owner._native_events.budget.outstanding()
    check("every reservation released", outstanding == (0, 0), outstanding)
    return {"section": "faults", "returned": returned, "snapshot_failed": snapshot_failed,
            "encode_failed": encode_failed, "compact_off": compact_off, "stop_reason": reason, "sent": sent,
            "host_processor_events": len(host_seen), "budget_outstanding": list(outstanding)}


def recover_from_seed_failure(receiver: Receiver) -> dict:
    """Verify delivery through a fresh owner after the failed owner shuts down."""
    sdk, owner, app = start(receiver)
    since = len(receiver.events)
    try:
        check("host result with a fresh owner", app.run(105) == 105)
        check("fresh owner flushes", flush(owner))
        sent = values(receiver, since)
        check("fresh owner delivers", sent == [105], sent)
    finally:
        sdk.shutdown()
    outstanding = native_stats(owner)["outstanding_records"]
    check("fresh owner accounts for shutdown", outstanding == 0, outstanding)
    return {"section": "fault_recovery", "sent": sent, "outstanding_records": outstanding}


def values(receiver: Receiver, since: int) -> list[int]:
    return [a.value.int_value for r in receiver.events[since:] for a in r.attributes if a.key == "value"]


def health_reasons(owner, receiver: Receiver, key: str) -> list[str]:
    owner._sdk()._logger_provider.force_flush()
    return [next(a.value.string_value for a in r.attributes if a.key == "struct.observations.reason")
            for r in receiver.health
            if any(a.key == "struct.observations.condition_key" and a.value.string_value == key
                   for a in r.attributes)]


def policy(receiver: Receiver, owner, app) -> dict:
    """The capture policy read natively: suppression refuses, a watched change refuses and counts
    `policy_unproven` until a controller tick proves again, health reports and recovers it, and a
    Temporal workflow's loop is excluded."""
    import asyncio

    from opentelemetry import context

    before = dict(_native.policy_counts())
    since = len(receiver.events)
    app.run(1)
    token = context.attach(context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True))
    try:
        app.run(2)  # suppressed
    finally:
        context.detach(token)
    original = context.get_value
    context.get_value = lambda key, ctx=None: original(key, ctx)  # a watched module attribute
    try:
        app.run(3)  # the proof ended: refused and counted
        owner.tick()  # the controller cannot prove the changed route
        app.run(4)
    finally:
        context.get_value = original
    ticks = 0
    while not owner.lifecycle.arm_policy():
        ticks += 1
        check("policy re-arms within the backoff", ticks < 70, ticks)
        if ticks >= 70:
            break
    owner.tick()
    app.run(5)
    temporal = None
    try:
        import temporalio.workflow as workflow
    except ImportError:
        workflow = None
    if workflow is not None:
        owner.tick()  # Temporal loaded: proved again with its workflow check

        async def inside(marked: bool, value: int) -> None:
            loop = asyncio.get_running_loop()
            if marked:
                workflow._Runtime.set_on_loop(loop, object())
            try:
                app.run(value)
            finally:
                workflow._Runtime.set_on_loop(loop, None)

        asyncio.run(inside(False, 6))  # an ordinary loop: captured
        asyncio.run(inside(True, 7))  # a workflow's loop: excluded
        temporal = "temporalio"
    check("policy flush", flush(owner))
    seen = values(receiver, since)
    after = dict(_native.policy_counts())
    expected = [1, 5] + ([6] if temporal else [])
    check("only allowed captures are sent", seen == expected, seen)
    unproven = after["policy_unproven"] - before["policy_unproven"]
    check("refusals counted policy_unproven", unproven >= 2, unproven)
    reasons = health_reasons(owner, receiver, "capture_policy")
    check("capture_policy reported then recovered", reasons[-2:] == ["incompatible", "recovered"], reasons)
    return {"section": "policy", "sent": seen, "policy_unproven": unproven,
            "capture_policy_health": reasons, "ticks_to_re_arm": ticks, "temporal": temporal}


def bridge(receiver: Receiver, owner, app) -> dict:
    """The capture policy through ddtrace's OpenTelemetry bridge, read natively: the bridge's
    contexts carry only the span (so an attached suppress flag never shows, as the Python policy
    agrees); a watched link of the bridge's route refuses and counts `policy_unproven` until a tick
    proves again; and Temporal's real sandbox importer, applied on another thread around an
    activation, leaves captures elsewhere readable while a workflow-marked loop is excluded."""
    import asyncio

    import ddtrace
    import opentelemetry.trace as otel_trace
    from opentelemetry import context

    runtime = type(context._RUNTIME_CONTEXT).__name__
    check("ddtrace's bridge is the runtime context", runtime == "DDRuntimeContext", runtime)
    before = dict(_native.policy_counts())
    since = len(receiver.events)
    owner.tick()
    app.run(11)
    token = context.attach(context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True))
    try:
        app.run(12)  # the bridge keeps only the span: allowed, as the Python policy says
    finally:
        context.detach(token)
    original = otel_trace.set_span_in_context
    otel_trace.set_span_in_context = lambda span, ctx=None: original(span, ctx)  # on the bridge's route
    try:
        app.run(13)  # the proof ended: refused and counted
        owner.tick()  # the changed route cannot be proved
    finally:
        otel_trace.set_span_in_context = original
    ticks = 0
    while not owner.lifecycle.arm_policy():
        ticks += 1
        if ticks >= 70:
            break
    check("bridge policy re-arms within the backoff", ticks < 70, ticks)
    owner.tick()
    app.run(14)
    temporal = None
    try:
        import temporalio.workflow as workflow
        from temporalio.worker.workflow_sandbox._importer import Importer
        from temporalio.worker.workflow_sandbox._restrictions import RestrictionContext, SandboxRestrictions
    except ImportError:
        workflow = None
    if workflow is not None:
        owner.tick()  # Temporal loaded: proved again with its workflow check
        real = sys.modules
        entered, release, marked = threading.Event(), threading.Event(), []

        def activation() -> None:
            with Importer(SandboxRestrictions.default, RestrictionContext()).applied():
                async def step() -> None:
                    loop = asyncio.get_running_loop()
                    workflow._Runtime.set_on_loop(loop, object())
                    try:
                        app.run(16)  # the workflow's own loop: excluded by its marker
                    finally:
                        workflow._Runtime.set_on_loop(loop, None)
                    marked.append(True)

                asyncio.run(step())
                entered.set()
                release.wait(30)

        thread = threading.Thread(target=activation)
        thread.start()
        try:
            check("sandbox applied", entered.wait(30) and sys.modules is not real,
                  type(sys.modules).__name__)

            async def activity() -> None:
                app.run(15)  # an activity on the main thread while the activation runs: captured

            asyncio.run(activity())
        finally:
            release.set()
            thread.join(30)
        check("the workflow step ran", marked == [True], marked)
        check("sys.modules restored", sys.modules is real)
        temporal = workflow.__name__.split(".")[0]
    check("bridge flush", flush(owner))
    seen = values(receiver, since)
    after = dict(_native.policy_counts())
    expected = [11, 12, 14] + ([15] if temporal else [])
    check("only allowed captures are sent", seen == expected, seen)
    unproven = after["policy_unproven"] - before["policy_unproven"]
    check("refusals counted policy_unproven", unproven >= 1, unproven)
    reasons = health_reasons(owner, receiver, "capture_policy")
    check("capture_policy reported then recovered", reasons[-2:] == ["incompatible", "recovered"], reasons)
    return {"section": "bridge", "ddtrace": ddtrace.__version__, "runtime_context": runtime,
            "sent": seen, "policy_unproven": unproven, "capture_policy_health": reasons,
            "ticks_to_re_arm": ticks, "temporal": temporal}


def context(receiver: Receiver, owner, app) -> dict:
    """The trace context read natively on every event: nested spans' IDs; a watched change sends
    events without context, counted, until a controller tick proves again; health reports and
    recovers it."""
    from opentelemetry import trace

    tracer = owner._sdk()._tracer_provider.get_tracer("host")
    since = len(receiver.events)
    notes = native_stats(owner).get("context_unproven", 0)
    with tracer.start_as_current_span("outer") as outer:
        app.run(1)
        with tracer.start_as_current_span("inner") as inner:
            app.run(2)
        app.run(3)
    app.run(4)
    original = trace.get_current_span
    trace.get_current_span = lambda *a, **k: original(*a, **k)  # a watched route changes
    try:
        with tracer.start_as_current_span("changed"):
            app.run(5)
            owner.tick()  # the changed route cannot be proved
            app.run(6)
    finally:
        trace.get_current_span = original
    ticks = 0
    while True:
        owner.tick()
        with tracer.start_as_current_span("restored") as restored:
            app.run(7 + ticks)
        if owner._context_armed or ticks >= 70:
            break
        ticks += 1
    check("context flush", flush(owner))
    records = {a.value.int_value: r for r in receiver.events[since:] for a in r.attributes if a.key == "value"}

    def ids(value: int) -> tuple[int, int]:
        r = records[value]
        return int.from_bytes(r.trace_id), int.from_bytes(r.span_id)

    o, i = outer.get_span_context(), inner.get_span_context()
    check("nested spans' IDs", ids(1) == ids(3) == (o.trace_id, o.span_id) and ids(2) == (i.trace_id, i.span_id),
          (ids(1), ids(2), ids(3)))
    check("no span: no context", ids(4) == (0, 0), ids(4))
    check("a changed route: no context", ids(5) == ids(6) == (0, 0), (ids(5), ids(6)))
    last = restored.get_span_context()
    check("proved again: context back", ids(7 + ticks) == (last.trace_id, last.span_id), ids(7 + ticks))
    unproven = native_stats(owner).get("context_unproven", 0) - notes
    check("counted context_unproven", unproven >= 2, unproven)
    reasons = health_reasons(owner, receiver, "trace_context")
    check("trace_context reported then recovered", reasons[-2:] == ["incompatible", "recovered"], reasons)
    return {"section": "context", "nested_ids_match": True, "context_unproven": unproven,
            "trace_context_health": reasons, "ticks_to_re_arm": ticks}


def wrapper(receiver: Receiver, owner, app) -> dict:
    """A span wrapped in a `wrapt` proxy is read through its own
    `get_span_context()`: each event carries the wrapped span's IDs. A soft time limit the host's
    `SIGALRM` handler raises inside that call reaches the host, and that event goes without
    context, counted."""
    import wrapt
    from opentelemetry import context, trace

    class Wrapped(wrapt.ObjectProxy):
        alarm = False

        def get_span_context(self):
            if Wrapped.alarm:
                alarm_inside()
            return self.__wrapped__.get_span_context()

    tracer = owner._sdk()._tracer_provider.get_tracer("host")
    since = len(receiver.events)
    notes = native_stats(owner).get("context_unproven", 0)
    host_saw = False
    previous = signal.signal(signal.SIGALRM, on_alarm)
    try:
        with tracer.start_as_current_span("wrapped") as inner:
            token = context.attach(trace.set_span_in_context(Wrapped(inner)))
            try:
                app.run(21)
                Wrapped.alarm = True
                try:
                    app.run(22)
                    for _ in range(10_000):
                        pass  # given back here, on the main thread, after the hook
                except SoftTimeLimit:
                    host_saw = True
                finally:
                    Wrapped.alarm = False
            finally:
                context.detach(token)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    check("wrapper flush", flush(owner))
    records = {a.value.int_value: r for r in receiver.events[since:] for a in r.attributes if a.key == "value"}
    ids = inner.get_span_context()
    got = (int.from_bytes(records[21].trace_id), int.from_bytes(records[21].span_id))
    check("wrapper span: the wrapped span's IDs", got == (ids.trace_id, ids.span_id), got)
    check("the host received its soft time limit", host_saw)
    check("an interrupted read: no context", records[22].trace_id == b"", records[22].trace_id)
    unproven = native_stats(owner).get("context_unproven", 0) - notes
    check("the interrupted read counted", unproven == 1, unproven)
    return {"section": "wrapper", "wrapped_ids_match": got == (ids.trace_id, ids.span_id),
            "host_received_soft_time_limit": host_saw, "context_unproven": unproven}


def truncation(receiver: Receiver, owner, app) -> dict:
    """A captured string over the 4 KB read limit is sent cut at a character and marked
    `truncated`, and a `!=` against a short literal is decided; an exception keeps its message's
    start and its innermost frames."""
    notes = native_stats(owner).get("truncated", 0)
    long = "a" + "é" * 5000  # 10,001 bytes of UTF-8
    app.text(long)
    try:
        app.fail("x" * 5000)
    except ValueError:
        pass
    check("truncation flush", flush(owner))
    check("one text event", len(receiver.texts) == 1, len(receiver.texts))
    check("one failure event", len(receiver.failures) == 1, len(receiver.failures))
    text = {a.key: a.value for a in receiver.texts[-1].attributes}
    value = text["value"].string_value
    check("cut at a character", long.startswith(value) and len(value.encode()) == 4095, len(value.encode()))
    check("marked truncated", json.loads(text["struct.capture.field_states"].string_value) == {"value": "truncated"})
    failure = {a.key: a.value for a in receiver.failures[-1].attributes}
    message, trace = failure["message"].string_value, failure["trace"].string_value
    check("the message's start", message == "x" * 4096, len(message))
    lines = trace.splitlines()
    check("the innermost frames that fit", lines[0] == "Traceback (most recent call last):"
          and "omitted" in lines[1] and len(lines) - 2 < 16
          and lines[-1].endswith(" in dive") and len(trace.encode()) <= 4096, lines[:2] + lines[-1:])
    check("both cut and marked truncated",
          json.loads(failure["struct.capture.field_states"].string_value)
          == {"message": "truncated", "trace": "truncated"})
    counted = native_stats(owner).get("truncated", 0) - notes
    check("cut records counted truncated", counted == 2, counted)
    return {"section": "truncation", "text_bytes_sent": len(value.encode()), "message_bytes_sent": len(message),
            "trace_frames_kept": len(lines) - 2, "truncated_note": counted}


def ddtrace_source(receiver: Receiver, owner, app) -> dict:
    """With ddtrace loaded at `init()`: each event reads ddtrace's current span, a failing read
    sends no context and counts, and a Ctrl-C raised inside ddtrace reaches the host."""
    from importlib.metadata import version as installed

    import ddtrace

    tracer = getattr(sys.modules.get("ddtrace.trace"), "tracer", None) or ddtrace.tracer
    check("ddtrace is the source", owner._native_events.trace_source == "ddtrace",
          owner._native_events.trace_source)
    since = len(receiver.events)
    notes = native_stats(owner).get("context_unproven", 0)
    with tracer.trace("outer") as outer:
        app.run(1)
        with tracer.trace("inner") as inner:
            app.run(2)
    app.run(3)
    # The reader holds ddtrace's bound `current_span`, which asks the context provider each call:
    # a fault there is a fault inside ddtrace's public API, as the reader meets it.
    provider = tracer.context_provider

    def failing():
        raise RuntimeError("ddtrace fault")

    provider.active = failing
    try:
        app.run(4)
    finally:
        del provider.active

    def interrupted():
        raise KeyboardInterrupt

    host_saw_ctrl_c = False
    provider.active = interrupted
    try:
        try:
            app.run(5)
        finally:
            del provider.active
        for _ in range(100):  # time for an interrupt that arrives late to show
            time.sleep(0.01)
    except KeyboardInterrupt:
        host_saw_ctrl_c = True
    previous = signal.signal(signal.SIGALRM, on_alarm)
    host_saw_soft_limit = False
    provider.active = alarm_inside
    try:
        try:
            app.run(6)
            for _ in range(10_000):
                pass
        except SoftTimeLimit:
            host_saw_soft_limit = True
    finally:
        del provider.active
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    check("ddtrace flush", flush(owner))
    records = {a.value.int_value: r for r in receiver.events[since:] for a in r.attributes if a.key == "value"}

    def ids(value: int) -> tuple[int, int]:
        r = records[value]
        return int.from_bytes(r.trace_id), int.from_bytes(r.span_id)

    check("outer span IDs", ids(1) == (outer.trace_id, outer.span_id), (ids(1), outer.trace_id))
    check("inner span IDs", ids(2) == (inner.trace_id, inner.span_id), ids(2))
    check("no span", ids(3) == (0, 0), ids(3))
    check("a failing read: no context", ids(4) == ids(5) == ids(6) == (0, 0), (ids(4), ids(5), ids(6)))
    unproven = native_stats(owner).get("context_unproven", 0) - notes
    check("failures counted", unproven == 3, unproven)
    check("the host received its Ctrl-C", host_saw_ctrl_c)
    check("the host received its soft time limit", host_saw_soft_limit)
    return {"section": "ddtrace", "ddtrace": installed("ddtrace"), "context_unproven": unproven,
            "host_received_ctrl_c": host_saw_ctrl_c, "host_received_soft_time_limit": host_saw_soft_limit}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    parser.add_argument("--faults", action="store_true",
                        help="inject batch seed and native-write faults (adapter-test-surface build)")
    parser.add_argument("--bridge", action="store_true",
                        help="ddtrace's OpenTelemetry bridge and Temporal's sandbox (needs ddtrace)")
    parser.add_argument("--ddtrace", action="store_true", help="load ddtrace before init()")
    parser.add_argument("--delivery", action="store_true",
                        help="X-Struct-Delivery and the user agent through a 503 outage and recovery")
    args = parser.parse_args()
    if args.ddtrace:
        importlib.import_module("ddtrace")  # loaded before init(), as a host using ddtrace would
    assert sys.version_info[:2] in ((3, 12), (3, 13)) or (3, 14, 5) <= sys.version_info < (3, 15)
    test_surface = hasattr(_native, "_adapter_events_panic")
    assert test_surface == args.faults, "--faults needs the adapter-test-surface build; otherwise a release build"
    receiver = Receiver()
    sdk, owner, app = start(receiver)
    print(json.dumps({"revision": args.revision, "python": sys.version.split()[0],
                      "platform": sys.platform, "native": Path(_native.__file__).name}))
    if args.faults:
        sections = (faults,)
    elif args.bridge:
        sections = (bridge,)
    elif args.ddtrace:
        sections = (ddtrace_source,)
    elif args.delivery:
        sections = (delivery,)
    else:
        sections = (ring, struct_only, policy, context, wrapper, truncation)
    for section in sections:
        print(json.dumps(section(receiver, owner, app)))
    sdk.shutdown()
    if args.faults:
        print(json.dumps(recover_from_seed_failure(receiver)))
    final = native_stats(owner)
    check("shutdown accounts for every record", final["outstanding_records"] == 0, final)
    check("receiver decoded native batches", not receiver.errors, receiver.errors)
    print(json.dumps({"section": "shutdown", "outstanding_records": final["outstanding_records"],
                      "shutdown_abandoned": final.get("shutdown_abandoned", 0)}))
    for failure in FAILURES:
        print("FAILED", failure)
    print("PASSED" if not FAILURES else "FAILED")
    return 1 if FAILURES else 0


if __name__ == "__main__":
    sys.exit(main())
