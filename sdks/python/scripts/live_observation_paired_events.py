"""The last Python outputs, natively, against a built release wheel and a loopback receiver.

A real ``struct_sdk.StructSDK`` sends to a local HTTP receiver that accepts Observation
batches. Configuration snapshots are applied directly, as the configuration client
would after a poll (no Struct server); the test suite's snapshot and encoding helpers build them.
Each scenario prints what it expected and what the receiver got, and the script exits non-zero on
any mismatch:

- paired events with encodings: compact records, enclosed by the pair's span, no Python consumer;
- a point with an event and a span update, with encodings: the event compact, the update on the span;
- paired events without encodings: native refuses their layouts, so none is captured (there is
  no other path), never the host's logger, and the Observation reports `encoding_unavailable`;
- the pair's Observation removed while it is open: both events still compact;
- a stop while the start event's context is read: no event.

Run from ``sdks/python`` with the release wheels and pytest installed:
  python scripts/live_observation_paired_events.py --revision <SHA>
"""

from __future__ import annotations

import argparse
import json
import platform
import sys
import threading
import types
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import pytest  # noqa: E402 - the suite's helpers import it
from opentelemetry import context, trace  # noqa: E402
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor  # noqa: E402
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags  # noqa: E402
from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES  # noqa: E402
from struct_sdk_native import _native  # noqa: E402

from tests.test_observation_compact_events import _conditions, starting  # noqa: E402
from tests.test_observation_events_native import ENDED, events, install, paired  # noqa: E402
from tests.test_observation_spans_native import compiled, spans  # noqa: E402

APP = """
def run(value, body=None):
    if body is not None:
        body()
    return value

def inner(value):
    return value
"""


def application():
    module = types.ModuleType("_observation_span_app")
    exec(compile(APP, "/app/observation_spans.py", "exec"), module.__dict__)
    sys.modules[module.__name__] = module
    return module


def routes(session, prefix="work."):
    return sorted({signal for signal, record in session.records() if record["name"].startswith(prefix)})


def consumer_calls(monkeypatch):
    """The lifecycle records that reach Python, which emits nothing for any of them."""
    from struct_sdk._observations import runtime

    calls = []
    original = runtime._no_python_output

    def counted(record):
        calls.append(record.definition_id)
        return original(record)

    monkeypatch.setattr(runtime, "_no_python_output", counted)
    return calls


def scenario(name, expected, actual, results, session):
    # One SDK instance at a time: the next scenario's calls must not reach this one's Observations.
    session.instance.shutdown()
    ok = expected == actual
    results.append({"scenario": name, "expected": expected, "actual": actual, "ok": ok})
    print(json.dumps(results[-1], sort_keys=True, default=str))


class Proxy:
    """A wrapper span read through its own ``get_span_context()``, which
    blocks until released."""

    def __init__(self, wrapped, entered, release):
        self.__wrapped__, self.entered, self.release = wrapped, entered, release

    @property
    def __class__(self):
        return type(self.__wrapped__)

    def get_span_context(self):
        self.entered.set()
        self.release.wait(10)
        return self.__wrapped__.get_span_context()


def run_scenarios(begin, work, calls, results):
    # Paired events with encodings.
    session = begin()
    host_logs = InMemoryLogRecordExporter()
    session.instance._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(host_logs))
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact])
    work.run(4)
    [span] = spans(session)
    found = {r["name"]: r for r in events(session, 2)}
    span_ids = (span["span_id"], bytes.fromhex(span["span_id"]))
    scenario(
        "paired events with encodings",
        {"events": ["work.ended", "work.started"], "routes": [SIGNAL_OBSERVATION_BATCHES], "enclosed": True,
         "consumer_calls": 0, "host_logger_records": 0},
        {"events": sorted(found), "routes": routes(session),
         "enclosed": all(r["attributes"]["struct.capture.enclosing_span_id"][1] in span_ids for r in found.values()),
         "consumer_calls": calls.count(artifact["definition_id"]),
         "host_logger_records": len(host_logs.get_finished_logs())},
        results,
        session,
    )

    # A point with an event and a span update.
    session = begin()
    outer = compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": "work.run", "kind": "internal", "parent": "current"}},
    })
    point = compiled({
        "target": {"module": work.__name__, "symbol": "inner"}, "at": {"event": "enter"},
        "capture": {"value": {"read": "args['value']", "type": "int"}},
        "emit": {"event": {"name": "work.inner", "attributes": {"value": {"field": "value"}}},
                 "span_update": {"target": "current", "attributes": {"inner": {"field": "value"}}}},
    })
    install(session, [outer, point])
    work.run(1, lambda: work.inner(9))
    [record] = events(session, 1)
    [observed] = spans(session)
    scenario(
        "a point with an event and a span update",
        {"event": ["work.inner", 9], "routes": [SIGNAL_OBSERVATION_BATCHES], "span_update": [9], "consumer_calls": 0},
        {"event": [record["name"], record["attributes"]["value"][1]], "routes": routes(session),
         "span_update": [c["fields"] for c in observed["contributions"]][1],
         "consumer_calls": calls.count(point["definition_id"])},
        results,
        session,
    )

    # Paired events without encodings.
    session = begin()
    host_logs = InMemoryLogRecordExporter()
    session.instance._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(host_logs))
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact], events=False)
    work.run(5)
    found = events(session, 2, timeout=1.0)
    session.owner.tick()
    session.flush()
    # Native refuses the binding's event layouts: its events have no other path, so none is
    # captured, and its Observation says why. Its records reach Python, which emits nothing.
    scenario(
        "paired events without encodings",
        {"events": [], "routes": [], "consumer_calls": 2, "host_logger_records": 0,
         "condition": [["encoding_unavailable", "incompatible"]]},
        {"events": sorted(r["name"] for r in found), "routes": routes(session),
         "consumer_calls": calls.count(artifact["definition_id"]),
         "host_logger_records": len(host_logs.get_finished_logs()),
         "condition": [list(c) for c in _conditions(session, "events:work-" + artifact["definition_id"])]},
        results,
        session,
    )

    # The Observation removed while the pair is open.
    session = begin()
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact])
    work.run(3, lambda: install(session, []))
    found = {r["name"]: r for r in events(session, 2)}
    stats = session.stats()
    ended = found.get("work.ended")
    scenario(
        "Observation removed while the pair is open",
        {"events": ["work.ended", "work.started"], "ended_result": 3, "routes": [SIGNAL_OBSERVATION_BATCHES],
         "consumer_calls": 0, "open_keys_after": 0, "deferred_after": 0},
        {"events": sorted(found), "ended_result": ended["attributes"]["result"][1] if ended else None,
         "routes": routes(session), "consumer_calls": calls.count(artifact["definition_id"]),
         "open_keys_after": stats["open_invocation_keys"], "deferred_after": stats["deferred_unregistrations"]},
        results,
        session,
    )

    # A stop while the start event's context is read.
    session = begin()
    entered, release = threading.Event(), threading.Event()
    artifact = compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "emit": {"event": {"name": "work.started", "attributes": {"value": {"field": "value"}}}},
    })
    install(session, [artifact])
    wrapped = NonRecordingSpan(SpanContext(0x1234, 0x56, False, TraceFlags(1)))

    def call():
        token = context.attach(trace.set_span_in_context(Proxy(wrapped, entered, release)))
        try:
            work.run(6)
        finally:
            context.detach(token)

    worker = threading.Thread(target=call)
    worker.start()
    read_started = entered.wait(10)
    install(session, [artifact], revision=2, enabled=False, serial=1)
    release.set()
    worker.join(10)
    scenario(
        "stop while the context is read",
        {"read_started": True, "worker_done": True, "events": [], "consumer_calls": 0},
        {"read_started": read_started, "worker_done": not worker.is_alive(),
         "events": [r["name"] for r in events(session, 1, timeout=1.0)],
         "consumer_calls": calls.count(artifact["definition_id"])},
        results,
        session,
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    assert sys.version_info[:2] in ((3, 12), (3, 13)) or (3, 14, 5) <= sys.version_info < (3, 15)
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), "use a release wheel"
    print(json.dumps({"revision": args.revision, "python": platform.python_version(), "machine": platform.machine()}))
    results = []
    monkeypatch = pytest.MonkeyPatch()
    begin_gen = starting(monkeypatch)
    begin = next(begin_gen)
    try:
        run_scenarios(begin, application(), consumer_calls(monkeypatch), results)
    finally:
        next(begin_gen, None)
        monkeypatch.undo()
    failed = [r["scenario"] for r in results if not r["ok"]]
    print(json.dumps({"scenarios": len(results), "failed": failed}))
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
