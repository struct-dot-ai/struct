"""Observation conditions are bounded facts, separate from SDK setup snapshots."""
from dataclasses import replace
import os
import threading
from threading import Event

import pytest
from opentelemetry import context
from opentelemetry.context import _SUPPRESS_INSTRUMENTATION_KEY
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor

from struct_sdk._observations.health import HealthLimits, ObservationHealth
from struct_sdk._observations.self_metrics import ObservationMetrics
from struct_sdk._observations.poller import ConfigClientStatus, ObservationConfigClient
from ._health_records import RecordingSink, records
from .test_observation_config import server as _config_server, serve, fixture as config_fixture, client_for, wait_for

config_server = _config_server  # Reuse the maintained localhost config fixture.


@pytest.fixture
def health():
    sink = RecordingSink()
    clock = [0.0]
    reporter = ObservationHealth(clock=lambda: clock[0])
    reporter.attach(sink)
    yield reporter, sink, clock
    reporter.shutdown()


def test_each_reporter_numbers_its_records_from_one():
    """A new SDK start has a new reporter, numbering from one; the stream ID its native owner's
    batches carry is what tells two starts apart."""
    sink = RecordingSink()
    for _ in range(2):
        reporter = ObservationHealth()
        reporter.attach(sink)
        reporter.report("runtime", code="unsupported_capability")
        reporter.collect()
        reporter.shutdown()
    emitted = records(sink)
    assert [record.attributes["struct.observations.process_sequence"] for record in emitted] == [1, 1]


@pytest.mark.parametrize("native", ["absent", "sends_nothing"])
def test_without_a_native_queue_records_take_the_otel_logs_path_as_the_consumer_rebuilds_them(native):
    """No native module, or an owner that sends no compact batches: the same records go out as OTel
    log records, shaped as the consumer rebuilds the native ones, under this start's stream ID."""
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(shutdown_on_exit=False)
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    reporter = ObservationHealth(provider)
    if native == "sends_nothing":
        reporter.attach(lambda conditions, ids: None)
    try:
        reporter.report("binding:checkout:baseline", code="parameter_not_found", observation_id="checkout")
        reporter.report("owner:overlay-7", code="expired", observation_ids=("checkout", "cart"))
        reporter.collect()
        sent = [entry.log_record for entry in exporter.get_finished_logs()]
        assert [entry.instrumentation_scope.name for entry in exporter.get_finished_logs()] == ["struct.capture"] * 4
        rows = []
        streams = set()
        for record in sent:
            attributes = dict(record.attributes)
            uid = attributes.pop("log.record.uid")
            assert len(uid) == 32 and uid[12] == "4"
            streams.add(attributes.pop("struct.observations.stream_id"))
            assert record.body is None and record.trace_id == 0
            rows.append((record.event_name, record.severity_text, attributes))
        assert len(streams) == 1 and len(next(iter(streams))) == 32
        assert all(record.observed_timestamp == record.timestamp for record in sent)
        assert rows == [
            ("struct.observations.health", "WARN", {
                "struct.observations.observation_id": "checkout",
                "struct.observations.condition_key": "binding:checkout:baseline",
                "struct.observations.reason": "incompatible",
                "struct.observations.code": "parameter_not_found",
                "struct.observations.process_sequence": 1,
                "struct.observations.overflow_count": 0,
            }),
            ("struct.observations.health", "INFO", {
                "struct.observations.observation_id": "",
                "struct.observations.condition_key": "owner:overlay-7",
                "struct.observations.reason": "expired",
                "struct.observations.code": "expired",
                "struct.observations.process_sequence": 2,
                "struct.observations.overflow_count": 0,
            }),
            ("struct.observations.health.representative_id", "INFO", {
                "struct.observations.condition_key": "owner:overlay-7",
                "struct.observations.process_sequence": 2,
                "struct.observations.observation_id": "checkout",
            }),
            ("struct.observations.health.representative_id", "INFO", {
                "struct.observations.condition_key": "owner:overlay-7",
                "struct.observations.process_sequence": 2,
                "struct.observations.observation_id": "cart",
            }),
        ]
        assert reporter.stats().emission_failures == 0
    finally:
        reporter.shutdown()
        provider.shutdown()


def test_binding_failure_repeats_and_explicit_recovery_keep_identity(health):
    reporter, sink, clock = health
    reporter.report("binding:work", code="parameter_not_found", observation_id="work")
    reporter.collect()
    initial = records(sink)[0]
    assert initial.attributes == {
        "struct.observations.observation_id": "work",
        "struct.observations.condition_key": "binding:work",
        "struct.observations.reason": "incompatible",
        "struct.observations.code": "parameter_not_found",
        "struct.observations.process_sequence": 1,
        "struct.observations.overflow_count": 0,
    }
    assert initial.ids == []
    for _ in range(200):
        reporter.report("binding:work", code="parameter_not_found", observation_id="work")
    clock[0] = 239
    reporter.collect()
    assert len(records(sink)) == 1
    clock[0] = 240
    reporter.collect()
    assert len(records(sink)) == 2
    reporter.recover("binding:work")
    reporter.collect()
    recovered = records(sink)[-1]
    assert recovered.attributes["struct.observations.reason"] == "recovered"
    assert recovered.attributes["struct.observations.condition_key"] == initial.attributes["struct.observations.condition_key"]
    assert recovered.attributes["struct.observations.process_sequence"] > initial.attributes["struct.observations.process_sequence"]
    clock[0] = 480
    reporter.collect()
    assert len(records(sink)) == 3
    assert reporter.stats().conditions == 0
    assert reporter.stats().overflow == 0


def test_an_unchanged_condition_waits_for_the_heartbeat_and_a_change_goes_out_at_once(health):
    """Each process restates a standing condition every four minutes, not every pass: a 5-minute
    monitor window still holds one of its records. A new code, reason or set of representative
    IDs goes out on the next pass and restarts the heartbeat."""
    reporter, sink, clock = health
    assert HealthLimits().repeat_seconds == 240
    reporter.report("configuration", reason="configuration_forbidden", code="ingest_only_key")
    for second in range(0, 240):  # one controller pass a second, the same fact each time
        clock[0] = second
        reporter.report("configuration", reason="configuration_forbidden", code="ingest_only_key")
        reporter.collect()
    assert len(records(sink)) == 1
    clock[0] = 240
    reporter.collect()
    assert len(records(sink)) == 2

    clock[0] = 300  # the code changes: sent now, then not again until 300 + 240
    reporter.report("configuration", reason="configuration_forbidden", code="forbidden")
    reporter.collect()
    assert [r.attributes["struct.observations.code"] for r in records(sink)][-1] == "forbidden"
    clock[0] = 310  # the reason changes
    reporter.report("configuration", reason="configuration_unavailable", code="forbidden")
    reporter.collect()
    assert records(sink)[-1].attributes["struct.observations.reason"] == "configuration_unavailable"
    reporter.report("installation", code="install_failed", observation_ids=("a",))
    reporter.collect()
    clock[0] = 320  # the representative IDs change
    reporter.report("installation", code="install_failed", observation_ids=("a", "b"))
    reporter.collect()
    assert len(records(sink)) == 6
    assert records(sink)[-1].ids == ["a", "b"]
    assert records(sink)[-1].attributes["struct.observations.process_sequence"] == 6
    clock[0] = 330  # the Observation ID changes
    reporter.report("installation", code="install_failed", observation_ids=("a", "b"), observation_id="checkout")
    reporter.collect()
    assert records(sink)[-1].attributes["struct.observations.observation_id"] == "checkout"
    assert len(records(sink)) == 7
    clock[0] = 549
    reporter.collect()
    assert len(records(sink)) == 7
    clock[0] = 550  # each restates on its own heartbeat
    reporter.collect()
    assert len(records(sink)) == 8
    clock[0] = 569
    reporter.collect()
    assert len(records(sink)) == 8
    clock[0] = 570
    reporter.collect()
    assert len(records(sink)) == 9
    assert reporter.stats().overflow == 0


def test_a_refused_heartbeat_is_not_retried_and_the_next_one_goes_out_when_admission_returns(health):
    """Best-effort: a heartbeat the queue refuses is counted, not retried and not sent another
    way. Once admission returns, the condition goes out on the following heartbeat, 480 seconds
    after the last delivered record, with a later sequence."""
    reporter, sink, clock = health
    reporter.report("configuration", reason="configuration_forbidden", code="ingest_only_key")
    reporter.collect()
    assert reporter.stats().emission_failures == 0
    clock[0] = 240
    sink.answer = (0, 1)  # the whole heartbeat refused
    reporter.collect()
    assert reporter.stats().emission_failures == 1
    sink.answer = None  # admission restored
    for second in range(241, 480):
        clock[0] = second
        reporter.report("configuration", reason="configuration_forbidden", code="ingest_only_key")
        reporter.collect()
    assert len(sink.calls) == 2
    clock[0] = 480
    reporter.collect()
    assert len(sink.calls) == 3
    assert [r.attributes["struct.observations.process_sequence"] for r in records(sink)] == [1, 2, 3]
    assert reporter.stats().emission_failures == 1


def test_the_heartbeat_is_clamped_to_four_minutes():
    reporter = ObservationHealth(limits=HealthLimits(repeat_seconds=3600))
    assert reporter._limits.repeat_seconds == 240
    reporter = ObservationHealth(limits=HealthLimits(repeat_seconds=0))
    assert reporter._limits.repeat_seconds == 1


def _sent(sink):
    return [(r.attributes["struct.observations.condition_key"], r.attributes["struct.observations.reason"],
             r.attributes["struct.observations.process_sequence"]) for r in records(sink)]


def test_a_failure_that_clears_before_the_next_pass_is_sent_and_then_recovered(health):
    """Report a failure before its recovery even if both happen between collection passes."""
    reporter, sink, _ = health
    reporter.report("binding:work", code="parameter_not_found")
    reporter.recover("binding:work")
    reporter.recover("binding:work")
    reporter.collect()
    assert _sent(sink) == [("binding:work", "incompatible", 1), ("binding:work", "recovered", 2)]
    assert [r.attributes["struct.observations.overflow_count"] for r in records(sink)] == [0, 0]
    assert reporter.stats().conditions == 0 and reporter.stats().overflow == 0


def test_a_configuration_failure_and_its_recovery_within_one_pass_are_both_sent(health):
    reporter, sink, _ = health
    failing = ConfigClientStatus(running=True, reason="configuration_unavailable", code="http_503", successful_poll_sequence=3)
    reporter.record_config(failing)
    reporter.record_config(replace(failing, reason=None, code=None, successful_poll_sequence=4))
    reporter.collect()
    assert _sent(sink) == [("configuration", "configuration_unavailable", 1), ("configuration", "recovered", 2)]
    assert records(sink)[0].attributes["struct.observations.code"] == "http_503"


def test_changes_of_several_conditions_are_sent_in_the_order_they_happened(health):
    reporter, sink, clock = health
    reporter.report("a", code="install_failed")
    reporter.report("b", code="pending_import", observation_ids=("x",))
    reporter.recover("a")
    reporter.report("b", code="install_failed", observation_ids=("x", "y"))
    reporter.report("a", code="parameter_not_found")
    reporter.collect()
    assert _sent(sink) == [("a", "installation_failed", 1), ("b", "target_pending", 2), ("a", "recovered", 3),
                           ("b", "installation_failed", 4), ("a", "incompatible", 5)]
    assert [r.ids for r in records(sink)] == [[], ["x"], [], ["x", "y"], []]
    # The standing ones then wait for their heartbeat, from this pass.
    clock[0] = 239
    reporter.collect()
    assert len(records(sink)) == 5
    clock[0] = 240
    reporter.collect()
    assert sorted(_sent(sink)[5:]) == [("a", "incompatible", 6), ("b", "installation_failed", 7)]


def test_past_256_waiting_changes_a_condition_sends_its_latest_state_after_them():
    """129 report-and-clear pairs for one condition, then another: 256 changes in order, then the
    first condition's latest state and the other condition; three dropped changes counted."""
    sink = RecordingSink()
    reporter = ObservationHealth()
    reporter.attach(sink)
    try:
        for i in range(129):
            reporter.report("configuration", reason="configuration_unavailable", code=f"http_{500 + i}")
            reporter.recover("configuration")
        reporter.report("other", code="install_failed")
        reporter.collect()
        sent = _sent(sink)
        assert len(sent) == 258
        assert [reason for _, reason, _ in sent[:256]] == ["configuration_unavailable", "recovered"] * 128
        assert [records(sink)[i].attributes["struct.observations.code"] for i in range(0, 256, 2)] == [f"http_{500 + i}" for i in range(128)]
        assert sorted(sent[256:]) == [("configuration", "recovered", 257), ("other", "installation_failed", 258)]
        assert {r.attributes["struct.observations.overflow_count"] for r in records(sink)} == {3}
        assert [seq for _, _, seq in sent] == list(range(1, 259))
        assert reporter.stats().conditions == 1
        reporter.collect()
        assert len(records(sink)) == 258
    finally:
        reporter.shutdown()


def test_a_change_past_the_queues_byte_charge_sends_the_latest_state_after_those_waiting():
    sink = RecordingSink()
    reporter = ObservationHealth(limits=HealthLimits(max_bytes=4096))
    reporter.attach(sink)
    try:
        first = tuple(f"first-{i:040d}" for i in range(32))
        second = tuple(f"second-{i:040d}" for i in range(32))
        reporter.report("installation", code="install_failed", observation_ids=first)
        reporter.report("installation", code="install_failed", observation_ids=second)
        assert reporter.stats().overflow == 1
        reporter.collect()
        assert [r.ids for r in records(sink)] == [list(first), list(second)]
        assert reporter.stats().conditions == 1
    finally:
        reporter.shutdown()


class _HeldSink(RecordingSink):
    """A sink that holds the first call until released, or raises on every call."""

    def __init__(self, raising=False):
        super().__init__()
        self.entered = Event()
        self.release = Event()
        self.raising = raising

    def __call__(self, conditions, ids):
        if self.raising:
            raise RuntimeError("queue broken")
        if not self.calls:
            self.entered.set()
            assert self.release.wait(10)
        return super().__call__(conditions, ids)


def _collect_held(reporter, sink):
    pass_ = threading.Thread(target=reporter.collect)
    pass_.start()
    assert sink.entered.wait(10)
    return pass_


def test_a_condition_retiring_while_the_sink_runs_still_counts_against_the_table():
    """An expired condition leaves the table when its pass takes it, but its record is still in
    flight: until the sink returns, a new condition can't take its place past the bound."""
    sink = _HeldSink()
    reporter = ObservationHealth(limits=HealthLimits(max_conditions=1))
    reporter.attach(sink)
    try:
        reporter.report("owner:overlay-7", code="expired", reason="expired")
        held = _collect_held(reporter, sink)
        reporter.report("b", code="install_failed")
        assert reporter.stats().overflow == 1 and reporter.stats().conditions == 0
        sink.release.set()
        held.join(10)
        reporter.report("b", code="install_failed")
        reporter.collect()
        assert _sent(sink) == [("owner:overlay-7", "expired", 1), ("b", "installation_failed", 2)]
        assert reporter.stats().overflow == 1
    finally:
        reporter.shutdown()


def _ids(tag):
    return tuple(f"{tag}-{i}-" + "x" * 120 for i in range(8))


def test_changes_in_flight_keep_their_charge_until_the_sink_returns_then_admission_resumes():
    """With a 4 KiB budget, two states of one key fit the queue and a third doesn't. A state
    reported while the first is in flight is admitted only within what is left: past it, it is
    counted once and sent as the latest state on the next pass, and later changes queue again."""
    sink = _HeldSink()
    reporter = ObservationHealth(limits=HealthLimits(max_bytes=4096))
    reporter.attach(sink)
    try:
        reporter.report("installation", code="install_failed", observation_ids=_ids("s1"))
        charge = reporter._transition_bytes
        assert 1200 < charge < 2048
        held = _collect_held(reporter, sink)
        reporter.report("installation", code="install_failed", observation_ids=_ids("s2"))
        assert reporter._transition_bytes > charge and reporter.stats().overflow == 0
        reporter.report("installation", code="install_failed", observation_ids=_ids("s3"))
        assert reporter.stats().overflow == 1
        sink.release.set()
        held.join(10)
        assert reporter._transition_bytes < 2 * charge
        reporter.collect()
        reporter.report("installation", code="install_failed", observation_ids=_ids("s4"))
        reporter.collect()
        reporter.collect()
        assert [r.ids[0][:3] for r in records(sink)] == ["s1-", "s2-", "s3-", "s4-"]
        assert [r.attributes["struct.observations.process_sequence"] for r in records(sink)] == [1, 2, 3, 4]
        assert reporter.stats().overflow == 1 and reporter._transition_bytes == 0
    finally:
        reporter.shutdown()


def test_a_sink_that_raises_frees_the_queue_counts_its_records_and_retries_nothing(caplog):
    sink = _HeldSink(raising=True)
    reporter = ObservationHealth(limits=HealthLimits(max_bytes=4096))
    reporter.attach(sink)
    try:
        reporter.report("installation", code="install_failed", observation_ids=_ids("s1"))
        reporter.collect()
        assert reporter.stats().emission_failures == 9 and reporter._transition_bytes == 0
        working = RecordingSink()
        reporter.attach(working)
        reporter.report("installation", code="install_failed", observation_ids=_ids("s2"))
        reporter.collect()
        reporter.collect()
        assert [r.ids[0][:3] for r in records(working)] == ["s2-"]
        assert not [r for r in caplog.records if r.levelno >= 30]
    finally:
        reporter.shutdown()


def test_a_change_another_thread_reports_while_the_sink_runs_is_sent_once_on_the_next_pass(health):
    reporter, sink, _ = health
    for i in range(128):
        reporter.report("a", code="install_failed")
        reporter.recover("a")
    reporter.report("k", code="install_failed")  # dropped: its latest state follows the queue

    def reenter(conditions, ids):
        if len(sink.calls) == 0:
            # Reports from the sink itself are suppressed; the controller thread's are not.
            worker = threading.Thread(target=reporter.report, args=("k",), kwargs={"code": "parameter_not_found"})
            worker.start()
            worker.join()
        return sink(conditions, ids)

    reporter.attach(reenter)
    reporter.collect()
    assert _sent(sink)[-1] == ("k", "installation_failed", 257)
    reporter.collect()
    reporter.collect()
    assert _sent(sink)[257:] == [("k", "incompatible", 258)]


def test_config_failure_recovers_only_on_success(health):
    reporter, sink, _ = health
    status = ConfigClientStatus(running=True, reason="configuration_forbidden", code="http_403", received_revision=4, head_revision=5)
    reporter.record_config(status)
    reporter.collect()
    attrs = records(sink)[0].attributes
    assert (attrs["struct.observations.reason"], attrs["struct.observations.code"]) == ("configuration_forbidden", "http_403")
    assert attrs["struct.observations.observation_id"] == ""
    reporter.record_config(replace(status, running=False))
    reporter.collect()
    assert len(records(sink)) == 1
    reporter.record_config(replace(status, reason=None, code=None, successful_poll_sequence=1))
    reporter.collect()
    assert records(sink)[-1].attributes["struct.observations.reason"] == "recovered"


def test_real_unconfigured_client_is_sampled_without_starting_it(health):
    reporter, sink, _ = health
    client = ObservationConfigClient(api_url=None, api_key=None, service=None, environment=None)
    client.start()
    reporter.record_config(client.status)
    reporter.collect()
    assert records(sink)[0].attributes["struct.observations.code"] == "not_configured"
    client.shutdown()


def test_failed_native_snapshot_does_not_clear_installation_failure(health):
    reporter, sink, _ = health
    reporter.record_installation({"generation": 2}, code="install_failed")
    reporter.collect()
    reporter.record_installation({})
    reporter.collect()
    assert len(records(sink)) == 1
    reporter.record_installation({"generation": 3}, code="cleanup_pending")
    reporter.collect()
    assert records(sink)[-1].attributes["struct.observations.reason"] == "recovered"


def test_restarting_config_client_waits_for_successful_304_before_recovery(health, config_server):
    reporter, sink, _ = health
    respond = serve(config_fixture("full"))
    config_server.respond = respond
    client = client_for(config_server, interval_seconds=.001)
    arrived, release = Event(), Event()
    try:
        client.start()
        wait_for(lambda: client.current is not None)
        cached = client.current
        client.shutdown()
        config_server.respond = lambda _: (403, {}, b"{}")
        client.start()
        wait_for(lambda: client.status.reason == "configuration_forbidden")
        reporter.record_config(client.status)
        reporter.collect()
        client.shutdown()

        def blocked(seen):
            arrived.set()
            assert release.wait(5)
            return respond(seen)
        config_server.respond = blocked
        client.start()
        assert arrived.wait(2)
        reporter.record_config(client.status)
        reporter.collect()
        assert len(records(sink)) == 1  # restarting alone cannot clear the refusal
        previous = client.status.successful_poll_sequence
        release.set()
        wait_for(lambda: client.status.successful_poll_sequence > previous)
        assert client.current is cached  # 304 is success without a new config revision
        reporter.record_config(client.status)
        reporter.collect()
        assert records(sink)[-1].attributes["struct.observations.reason"] == "recovered"
    finally:
        release.set()
        client.shutdown()


def test_native_fallback_reports_explicit_failure_without_a_snapshot(health, monkeypatch):
    from struct_sdk_native import lifecycle
    def missing_native(_):
        raise ModuleNotFoundError("native module unavailable")
    monkeypatch.setattr(lifecycle, "import_module", missing_native)
    runtime = lifecycle.Lifecycle(lambda _: None)
    reporter, sink, _ = health
    assert runtime.reason == "unsupported_capability" and runtime.drain() == {}
    reporter.record_installation(runtime.drain(), code=runtime.reason)
    reporter.collect()
    attrs = records(sink)[0].attributes
    assert attrs["struct.observations.reason"] == "incompatible"
    assert attrs["struct.observations.code"] == "unsupported_capability"


def test_bounds_refuse_new_conditions_without_evicting_existing_failures():
    sink = RecordingSink()
    reporter = ObservationHealth(limits=HealthLimits(max_conditions=2, max_bytes=4096))
    reporter.attach(sink)
    try:
        reporter.report("a", code="pending_import", observation_ids=tuple(f"id-{i}" for i in range(50)))
        reporter.report("b", code="install_failed")
        for i in range(1000):
            reporter.report(f"overflow-{i}", code="install_failed")
        stats = reporter.stats()
        assert stats.conditions <= 2 and stats.state_bytes <= 4096
        assert stats.overflow > 0
        reporter.collect()
        first = records(sink)[0]
        assert first.attributes["struct.observations.condition_key"] == "a"
        # Up to 32 representatives, each its own record under the condition's key and sequence.
        assert first.ids == [f"id-{i}" for i in range(32)]
        assert first.attributes["struct.observations.overflow_count"] == stats.overflow
    finally:
        reporter.shutdown()


def test_reporting_fault_and_reentrancy_do_not_report_health_about_health(health, caplog):
    reporter, sink, clock = health
    emitted = []

    def broken(conditions, ids):
        emitted.append(1)
        reporter.report("recursive", code="install_failed")
        raise RuntimeError("queue broken")
    reporter.attach(broken)
    reporter.report("a", code="install_failed")
    reporter.collect()
    assert len(emitted) == 1 and reporter.stats().conditions == 1
    assert reporter.stats().emission_failures == 1
    reporter.collect()
    assert len(emitted) == 1
    clock[0] = 240
    reporter.collect()
    assert len(emitted) == 2
    assert not [r for r in caplog.records if r.levelno >= 30]
    assert records(sink) == []


def test_records_nothing_takes_or_the_queue_refuses_are_counted_as_emission_failures(health):
    reporter, sink, clock = health
    sink.answer = None
    reporter.report("a", code="install_failed", observation_ids=("x", "y"))
    sink.answer = (1, 2)  # one admitted, two refused (counted natively by reason too)
    reporter.collect()
    assert reporter.stats().emission_failures == 2
    sink.answer = None
    clock[0] = 240
    reporter.attach(lambda conditions, ids: None)  # no compact batches, and no logs path here
    reporter.collect()
    assert reporter.stats().emission_failures == 5


def test_once_the_native_queue_has_run_health_never_changes_path():
    """The logs path is only for a process where the native queue can't run at all: after it took
    a pass, records it no longer takes (compact turned off, closed) are counted, not sent there."""
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(shutdown_on_exit=False)
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    reporter = ObservationHealth(provider)
    try:
        reporter.attach(lambda conditions, ids: (len(conditions) + len(ids), 0))
        reporter.report("binding:a:baseline", code="parameter_not_found", observation_id="a")
        reporter.collect()
        reporter.attach(lambda conditions, ids: None)
        reporter.report("binding:b:baseline", code="parameter_not_found", observation_id="b")
        reporter.collect()
        assert exporter.get_finished_logs() == ()
        assert reporter.stats().emission_failures == 1
    finally:
        reporter.shutdown()
        provider.shutdown()


def test_a_string_with_no_utf8_form_is_refused_like_an_oversized_one(health):
    """Neither path can carry a lone surrogate: a key, code or Observation ID holding one refuses
    the condition (counted as overflow); a representative ID holding one is left out."""
    reporter, sink, _ = health
    reporter.report("binding:\ud800", code="parameter_not_found")
    reporter.report("binding:ok", code="parameter_not_found", observation_id="\udfff")
    assert reporter.stats().overflow == 2 and reporter.stats().conditions == 0
    reporter.report("owner:o", code="expired", observation_ids=("bad\ud800", "good"))
    reporter.collect()
    assert [record.ids for record in records(sink)] == [["good"]]


def test_health_fields_are_never_redacted_on_the_logs_path_but_a_hosts_attributes_are(monkeypatch):
    """The native queue never redacts Struct's own health fields, so the logs path (Struct's own
    log exporter) doesn't either. An attribute a host log processor added to a health record, and
    any other record's, still are."""
    from opentelemetry._logs import LogRecord as ApiLogRecord
    from opentelemetry.sdk._logs import ReadWriteLogRecord
    from struct_sdk._otel_logs import LogRecordExportResult
    from opentelemetry.sdk.resources import Resource
    from opentelemetry.sdk.util.instrumentation import InstrumentationScope

    from struct_sdk import core
    from struct_sdk._observations.health import (
        CONDITION_EVENT, CONDITION_FIELDS, DETAIL_FIELDS, ID_EVENT, ID_FIELDS, PREFIX, otel_records,
    )

    # The exporter's exemption names exactly the reporter's own fields.
    assert core._HEALTH_EVENTS == {CONDITION_EVENT, ID_EVENT}
    assert core._HEALTH_DETAIL_FIELDS == {PREFIX + name for name in (*DETAIL_FIELDS, "stream_id")} | {"log.record.uid"}
    assert core._HEALTH_FIELDS == {PREFIX + name for name in (*CONDITION_FIELDS, *ID_FIELDS, "stream_id")} | {"log.record.uid"}
    sent = []
    monkeypatch.setattr(core.OTLPLogExporter, "export", lambda self, batch, *a, **k: sent.extend(batch) or LogRecordExportResult.SUCCESS)
    scope = InstrumentationScope("struct.capture")
    health = otel_records([("work", "binding:work:baseline", "incompatible", "parameter_not_found", 1, 3)], [], "cd" * 16)[0]
    # As a host processor running before Struct's would leave it.
    health.attributes = {**health.attributes, "password": "hunter2", "user.email": "a@example.com", PREFIX + "detail": "private"}
    detail, = otel_records([], [], "cd" * 16, [("binding:work:baseline", 1, "builtin", "A built-in C function.")])
    detail.attributes = {**detail.attributes, "user.email": "a@example.com"}
    other = ApiLogRecord(timestamp=1, observed_timestamp=1, event_name="checkout.done", attributes={"user.id": "u1"})
    monkeypatch.setattr(core, "_redact_patterns", ("*id*", "*count*", "password", "user.email", "*detail*"))
    exporter = core._StructLogExporter(endpoint="http://127.0.0.1:1/v1/logs")
    batch = [ReadWriteLogRecord(record, resource=Resource({}), instrumentation_scope=scope) for record in (health, other, detail)]
    exporter.export(batch)
    copied, redacted, diagnostic = (item.log_record.attributes for item in sent)
    assert copied[PREFIX + "detail"] == diagnostic["user.email"] == "[REDACTED]"
    assert diagnostic[PREFIX + "detail_code"] == "builtin"
    assert diagnostic[PREFIX + "detail"] == "A built-in C function."
    assert copied["struct.observations.observation_id"] == "work"
    assert copied["struct.observations.stream_id"] == "cd" * 16
    assert copied["struct.observations.overflow_count"] == 3
    assert copied["password"] == copied["user.email"] == "[REDACTED]"
    assert redacted["user.id"] == "[REDACTED]"
    # The records themselves keep their values for every other exporter.
    assert health.attributes["password"] == "hunter2" and other.attributes["user.id"] == "u1"


def test_long_representative_ids_each_travel_whole_or_not_at_all(health):
    reporter, sink, _ = health
    ids = tuple(f"{i}:" + "x" * 4000 for i in range(32)) + ("too-long:" + "y" * 4096,)
    reporter.report("large", code="parameter_not_found", observation_ids=ids[-1:] + ids)
    reporter.collect()
    sent = records(sink)[0]
    # The one past the record's string bound is left out whole, and the next 32 travel.
    assert sent.ids == list(ids[:32])
    assert all(len(value.encode("utf-8")) <= 4096 for value in sent.ids)


def test_suppression_and_inherited_pid_leave_no_reports_or_inherited_lock_use(health, monkeypatch):
    reporter, sink, _ = health
    token = context.attach(context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True))
    try:
        reporter.report("ignored", code="install_failed")
    finally:
        context.detach(token)
    assert reporter.stats().conditions == 0
    monkeypatch.setattr(os, "getpid", lambda: reporter._pid + 1)
    reporter.report("child", code="install_failed")
    reporter.collect()
    reporter.shutdown()
    assert records(sink) == []


def test_shutdown_does_not_wait_for_a_blocked_sink():
    entered, release = Event(), Event()

    def blocking(conditions, ids):
        entered.set()
        release.wait(5)
        return (len(conditions) + len(ids), 0)
    reporter = ObservationHealth()
    reporter.attach(blocking)
    worker = threading.Thread(target=reporter.collect, daemon=True)
    try:
        reporter.report("a", code="install_failed")
        worker.start()
        assert entered.wait(2)
        reporter.shutdown(timeout_seconds=0)
        assert reporter.stats().stopped
    finally:
        release.set()
        worker.join(3)
        reporter.shutdown()


def metric_points(metrics):
    """Each self-metric series the controller would report now: name -> [(attributes, value)]."""
    points = {}
    for name, attributes, value in metrics.entries():
        points.setdefault(name, []).append((dict(attributes), value))
    return points


class _Counts:
    """A native event owner's counts as the self-metrics read them: the queue's own and Rust
    delivery's."""

    def __init__(self):
        self.queue = {}
        self.delivered = {}

    def stats(self):
        return dict(self.queue)

    def delivery_stats(self):
        return dict(self.delivered)


def test_standard_metrics_count_processing_before_export_and_retries_once():
    native = _Counts()
    reports = []
    metrics = ObservationMetrics(native, reports.append)
    # Records still in the ring are neither processed nor exported yet.
    native.queue = {"admitted": 2, "queued_records": 2}
    points = metric_points(metrics)
    assert "otel.sdk.processor.log.processed" not in points and "otel.sdk.exporter.log.exported" not in points
    # Rust delivery took the batch; a retryable answer then an accepted one with a record rejected
    # is one export operation per record.
    native.delivered = {"outcomes": {("accepted", None): 1, ("rejected", None): 1}}
    points = metric_points(metrics)
    assert sum(value for _, value in points["otel.sdk.processor.log.processed"]) == 2
    exported = points["otel.sdk.exporter.log.exported"]
    assert sum(value for _, value in exported) == 2
    assert sorted((a.get("error.type", ""), value) for a, value in exported) == [("", 1), ("rejected", 1)]
    assert all(a["otel.component.type"] == "otlp_http_log_exporter" for a, _ in exported)
    assert all(
        a["otel.component.type"] == "struct_sdk_native._native.ObservationEvents"
        for a, _ in points["otel.sdk.processor.log.processed"]
    )
    # Refused at admission: processed with its cause, never exported.
    native.queue = {"queue_bytes_full": 3, "compact_off": 1}
    processed = {a.get("error.type", ""): value for a, value in metric_points(metrics)["otel.sdk.processor.log.processed"]}
    assert processed == {"": 2, "queue_full": 3, "compact_off": 1}
    metrics.record_capture({"admitted": 3, "refused_count": 1, "refused_bytes": 2})
    # Each controller pass reports every counter's cumulative value to the native owner.
    assert reports and reports[-1] == metrics.entries()
    assert sum(value for _, value in metric_points(metrics)["struct.capture.refused"]) == 3
    assert "struct.capture.policy_unproven" not in metric_points(metrics)  # no invented zero
    metrics.record_capture({"admitted": 3, "refused_count": 1, "refused_bytes": 2, "policy_unproven": 7})
    assert [value for _, value in metric_points(metrics)["struct.capture.policy_unproven"]] == [7]
    # Native events sent without trace context, from the queue's notes.
    assert "struct.capture.context_unproven" not in metric_points(metrics)
    native.queue = {"context_unproven": 2, "context_empty": 5}
    points = metric_points(metrics)
    assert [value for _, value in points["struct.capture.context_unproven"]] == [2]
    assert [value for _, value in points["struct.capture.context_empty"]] == [5]


def test_queue_shutdown_counts_as_processor_loss_without_fabricating_export():
    native = _Counts()
    native.queue = {"shutdown_abandoned": 1}
    points = metric_points(ObservationMetrics(native, None))
    assert sum(value for _, value in points.get("otel.sdk.exporter.log.exported", [])) == 0
    processed = points["otel.sdk.processor.log.processed"]
    assert [(a["error.type"], value) for a, value in processed] == [("already_shutdown", 1)]


@pytest.mark.parametrize("final_cause", ["503", "requests.exceptions.ReadTimeout", "other"])
def test_exporter_metric_preserves_final_retry_failure_cause(final_cause):
    """Rust delivery names a batch that ran out of retries by its last failure's error type."""
    native = _Counts()
    native.delivered = {"outcomes": {("retry_exhausted", final_cause): 1}}
    points = metric_points(ObservationMetrics(native, None))["otel.sdk.exporter.log.exported"]
    assert [(a["error.type"], value) for a, value in points] == [(final_cause, 1)]


def test_no_native_owner_reports_no_export_series():
    assert metric_points(ObservationMetrics(None, None)) == {}


def test_the_capture_policy_condition_is_reported_once_and_recovered_by_a_later_proof(health):
    """While no proof of the native policy read stands, captures are refused `policy_unproven`:
    that is reported once as `capture_policy`, and a later standing proof recovers it."""
    from types import SimpleNamespace

    from struct_sdk import core
    from struct_sdk._observations.runtime import ObservationRuntime

    reporter, sink, _ = health
    owner = ObservationRuntime(core.StructSDK())
    owner.health = reporter
    answers = iter([False, False, True, True])
    owner.lifecycle = SimpleNamespace(arm_policy=lambda: next(answers))
    for _ in range(4):
        ObservationRuntime._arm_capture_policy(owner)
        reporter.collect()
    emitted = [r.attributes for r in records(sink)
               if r.attributes["struct.observations.condition_key"] == "capture_policy"]
    assert [(r["struct.observations.reason"], r["struct.observations.code"]) for r in emitted] == [
        ("incompatible", "policy_unproven"), ("recovered", "policy_unproven")]


def test_a_stopping_runtime_neither_proves_the_policy_nor_changes_its_condition(health):
    """While the runtime stops, a closing lifecycle captures nothing: no proof is attempted, and
    the `capture_policy` condition is neither reported nor recovered on its account."""
    from types import SimpleNamespace

    from struct_sdk import core
    from struct_sdk._observations.runtime import ObservationRuntime

    reporter, sink, _ = health
    owner = ObservationRuntime(core.StructSDK())
    owner.health = reporter
    calls = []
    owner.lifecycle = SimpleNamespace(arm_policy=lambda: calls.append("arm") or False)
    ObservationRuntime._arm_capture_policy(owner)  # no proof stands: reported
    owner._stop.set()
    owner.lifecycle = SimpleNamespace(arm_policy=lambda: calls.append("arm") or True)
    ObservationRuntime._arm_capture_policy(owner)  # stopping: not proved, not recovered
    reporter.collect()
    emitted = [r.attributes for r in records(sink)
               if r.attributes["struct.observations.condition_key"] == "capture_policy"]
    assert calls == ["arm"]
    assert [r["struct.observations.reason"] for r in emitted] == ["incompatible"]


def test_the_trace_context_condition_is_reported_once_and_recovered_by_a_later_proof(health):
    """While no proof of the native trace-context read stands, events go without trace context,
    counted `context_unproven`: reported once as `trace_context`, recovered by a later proof."""
    from types import SimpleNamespace

    from struct_sdk import core
    from struct_sdk._observations.runtime import ObservationRuntime

    reporter, sink, _ = health
    owner = ObservationRuntime(core.StructSDK())
    owner.health = reporter
    answers = iter([False, False, True, True])
    owner._native_events = SimpleNamespace(arm_context=lambda: next(answers))
    for _ in range(4):
        ObservationRuntime._arm_trace_context(owner)
        reporter.collect()
    emitted = [r.attributes for r in records(sink)
               if r.attributes["struct.observations.condition_key"] == "trace_context"]
    assert [(r["struct.observations.reason"], r["struct.observations.code"]) for r in emitted] == [
        ("incompatible", "context_unproven"), ("recovered", "context_unproven")]


def test_observation_health_spawns_no_dedicated_thread():
    reporter = ObservationHealth()
    try:
        assert not hasattr(reporter, "start")
        assert not hasattr(reporter, "_thread")
        assert not any(t.name == "struct-observation-health" for t in threading.enumerate())
    finally:
        reporter.shutdown()
