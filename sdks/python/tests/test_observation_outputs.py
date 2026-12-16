"""An output binding resolves a verified artifact once, for native registration: its actions and
the selected target's ``code.*`` facts. Every Observation output is captured natively from it."""

import json
from types import SimpleNamespace

import pytest
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

from struct_sdk._observations.native_events import NativeEvents, NativeLimits
from struct_sdk._observations.outputs import CodeTarget, output_binding


@pytest.fixture
def pipeline():
    """The host's own OpenTelemetry providers, for tests that check an Observation output never
    reaches them."""
    spans, logs = InMemorySpanExporter(), InMemoryLogRecordExporter()
    reader = InMemoryMetricReader()
    tp = TracerProvider(shutdown_on_exit=False)
    lp = LoggerProvider(shutdown_on_exit=False)
    mp = MeterProvider(metric_readers=[reader], shutdown_on_exit=False)
    tp.add_span_processor(SimpleSpanProcessor(spans))
    lp.add_log_record_processor(SimpleLogRecordProcessor(logs))
    yield SimpleNamespace(traces=tp, logs=lp, metrics=mp, spans=spans, events=logs, reader=reader)
    tp.shutdown()
    lp.shutdown()
    mp.shutdown()


def artifact(emit, outputs):
    return {
        "definition_id": "def-1",
        "definition": {
            "target": {"module": "acme", "symbol": "run"},
            "at": {"event": "return"},
            "capture": {},
            "emit": emit,
        },
        "outputs": [{"action_path": path, "output_id": output} for path, output in outputs],
    }


# A metric beside an event makes a multi-output definition, bound here: a standalone event is
# registered by the native installer alone.
BESIDE = {
    "event": {"name": "result", "severity": "warn", "attributes": {"value": {"field": "n"}, "region": "us"}},
    "metrics": [{"name": "work.count", "type": "counter", "unit": "{call}", "value": 1}],
}
OUTPUTS = [("/emit/event", "out-event"), ("/emit/metrics/0", "out-metric")]


def test_a_binding_resolves_its_actions_and_code_facts_once():
    binding = output_binding(artifact(BESIDE, OUTPUTS), CodeTarget("run", "/app/acme.py", 10), (1, "obs-1", "member-1"))
    assert binding.key == (1, "obs-1", "member-1") and binding.definition_id == "def-1"
    assert binding.code == {"code.function.name": "acme.run", "code.file.path": "/app/acme.py", "code.line.number": 10}
    event, metric = binding.actions["/emit/event"], binding.actions["/emit/metrics/0"]
    assert (event.output_id, event.kind, event.prefix) == ("out-event", "event", "")
    assert event.spec is BESIDE["event"] or event.spec == BESIDE["event"]
    assert (metric.output_id, metric.kind) == ("out-metric", "metric")
    assert binding.has_events


def test_a_target_without_a_file_or_line_names_only_its_function():
    binding = output_binding(
        artifact({"metrics": BESIDE["metrics"]}, OUTPUTS[1:]), CodeTarget("Job.run", None, None), (2, "obs-1", "m")
    )
    assert binding.code == {"code.function.name": "acme.Job.run"}
    assert not binding.has_events


def test_paired_rules_capture_under_their_own_prefix():
    paired = {
        "definition_id": "def-2",
        "definition": {
            "target": {"module": "acme", "symbol": "run"},
            "start": {"at": {"event": "enter"}, "capture": {}},
            "end": {"events": ["return", "unwind"]},
            "emit": {"span": {"name": "work", "kind": "internal", "parent": "current"}},
            "on": [{"at": {"event": "return"}, "capture": {}, "emit": {"event": {"name": "done"}}}],
        },
        "outputs": [
            {"action_path": "/emit/span", "output_id": "out-span"},
            {"action_path": "/on/0/emit/event", "output_id": "out-done"},
        ],
    }
    binding = output_binding(paired, CodeTarget("run", "/app/acme.py", 3), (1, "obs-1", "m"))
    done = binding.actions["/on/0/emit/event"]
    assert (done.output_id, done.kind, done.prefix, done.spec) == ("out-done", "event", "/on/0/capture/", {"name": "done"})
    assert (binding.actions["/emit/span"].kind, binding.actions["/emit/span"].prefix) == ("span", "")


def test_an_artifact_that_is_not_the_verified_shape_raises():
    """The slice that binds it fails and is retried; nothing is half bound."""
    with pytest.raises((KeyError, TypeError, IndexError, ValueError)):
        output_binding(artifact(BESIDE, [("/emit/missing", "x")]), CodeTarget("run", None, None), (1, "o", "m"))


def test_the_native_layout_names_each_event_output_and_its_code_facts():
    events = NativeEvents(None, ("*secret*",), NativeLimits(), None)
    binding = output_binding(artifact(BESIDE, OUTPUTS), CodeTarget("run", "/app/acme.py", 10), (1, "obs-1", "m"))
    (layout,) = json.loads(events.layout(binding))
    assert (layout["path"], layout["output"], layout["name"], layout["severity"]) == (
        "/emit/event", "out-event", "result", "WARN")
    assert dict(layout["code"]) == binding.code
    assert (layout["count_limit"], layout["length_limit"]) == (128, 4096)
    # One event alone is a single layout; an attribute neither a field nor a plain value has none.
    single = output_binding(artifact({"event": BESIDE["event"]}, OUTPUTS[:1]), CodeTarget("run", None, None), (1, "o", "m"))
    assert json.loads(events.layout(single))["output"] == "out-event"
    odd = {"event": {"name": "x", "attributes": {"value": {"nested": {"field": "n"}}}}}
    assert events.layout(output_binding(artifact(odd, OUTPUTS[:1]), CodeTarget("run", None, None), (1, "o", "m"))) is None
    # A binding with no event outputs has no layout at all.
    metrics_only = output_binding(artifact({"metrics": BESIDE["metrics"]}, OUTPUTS[1:]), CodeTarget("run", None, None), (1, "o", "m"))
    assert events.layout(metrics_only) is None
