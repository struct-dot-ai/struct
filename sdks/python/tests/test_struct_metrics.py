"""Struct's metrics in full-app mode: the reader on a host meter provider, and
Struct's own container and event-loop instruments.

Contracts covered here:

* Attach mode adds one Struct metric reader to the host's SDK MeterProvider, so
  the host's metrics reach Struct, unless a reader there already exports to
  Struct (for example ``struct_sdk.metric_reader()``). An SDK too old to add
  readers gets one WARNING naming the helper.
* ``instrumentation_options={"metrics": {"enabled": False}}`` adds no reader and
  starts none of Struct's own instruments.
* Struct's own instruments never reach the host's backend, and no other reader
  can reset them: in either mode they run on a Struct-only meter provider that
  is never global. In attach mode Struct's own spans also find the app's loop.
* Shutdown flushes Struct's reader and takes it off the host's provider, which
  the host's own shutdown would not cover.
* Struct's readers keep OpenTelemetry's records about their collections out of
  the host's logs (a host callback that raises), while the host's own readers
  keep theirs; a reader no provider took is stopped without a word.
* Every full-app process reports the largest event-loop delay per collection
  and, inside a container, CPU and memory against the container's limits.
* A failing cgroup read reports nothing and logs nothing.
"""

from __future__ import annotations

import asyncio
import gc
import logging
import os
import threading
import time
import weakref
from pathlib import Path
from typing import Any, Callable

import pytest
from opentelemetry import metrics, trace
from opentelemetry.sdk.metrics import AlwaysOffExemplarFilter, MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader, MetricExportResult
from opentelemetry.sdk.trace import TracerProvider

import struct_sdk
from struct_sdk import _metrics, core
from struct_sdk._container import ContainerReader
from struct_sdk.core import StructSDK

V2_CONTAINER = {
    "cgroup.controllers": "cpu memory\n",
    "cpu.stat": "usage_usec 2500000\n",
    "cpu.max": "200000 100000\n",
    "memory.current": "1073741824\n",
    "memory.max": "4294967296\n",
    "memory.stat": "inactive_file 100663296\n",
}


@pytest.fixture()
def sdk() -> StructSDK:
    return StructSDK()


@pytest.fixture()
def exported(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    """Every metric point Struct's exporters were asked to send, as (name, value, resource attributes)."""
    points: list[Any] = []

    def export(self: Any, data: Any, *args: Any, **kwargs: Any) -> MetricExportResult:
        for resource_metrics in data.resource_metrics:
            for scope_metrics in resource_metrics.scope_metrics:
                for metric in scope_metrics.metrics:
                    for point in metric.data.data_points:
                        value = getattr(point, "value", None)
                        points.append((metric.name, value, dict(resource_metrics.resource.attributes)))
        return MetricExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPMetricExporter, "export", export)
    return points


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(ingest_key="pk-test", service_name="checkout-api", environment="test",
             endpoint="http://localhost:4318", **kwargs)


def _struct_readers(provider: MeterProvider) -> list[Any]:
    return [reader for reader in _metrics.provider_readers(provider) if _metrics.exports_to_struct(reader)]


def _names(points: list[Any]) -> set[str]:
    return {name for name, _, _ in points}


def test_discarded_private_reader_stops_its_worker_without_thread_errors(monkeypatch):
    errors = []
    monkeypatch.setattr(threading, "excepthook", errors.append)
    reader = core._metric_reader("http://127.0.0.1:1", {}, restart_after_fork=False)
    stopped, worker = reader._shutdown_event, reader._daemon_thread
    reference = weakref.ref(reader)
    del reader
    gc.collect()
    assert reference() is None
    stopped.set()
    worker.join(3)
    assert not worker.is_alive()
    assert not errors


def _host_with_reader() -> tuple[MeterProvider, InMemoryMetricReader]:
    host_reader = InMemoryMetricReader()
    host = MeterProvider(metric_readers=[host_reader])
    metrics.set_meter_provider(host)
    return host, host_reader


def _reader_threads() -> set[threading.Thread]:
    return {thread for thread in threading.enumerate() if thread.name == "OtelPeriodicExportingMetricReader"}


def _flush_struct(sdk: StructSDK) -> None:
    state = sdk._full_app
    assert state is not None
    for reader in (state.host_metric_reader,):
        if reader is not None:
            reader.force_flush()
    for provider in (state.struct_meter_provider, sdk._meter_provider):
        if provider is not None:
            provider.force_flush()


# ---------------------------------------------------------------------------
# Attach mode: one reader on the host's provider
# ---------------------------------------------------------------------------


def test_attach_mode_sends_the_hosts_metrics_through_one_struct_reader(
    sdk: StructSDK, exported: list[Any]
) -> None:
    host, _ = _host_with_reader()

    _init(sdk)
    metrics.get_meter("host.app").create_counter("orders.placed").add(3)
    _flush_struct(sdk)

    assert metrics.get_meter_provider() is host
    assert len(_struct_readers(host)) == 1
    assert ("orders.placed", 3) in {(name, value) for name, value, _ in exported}


def test_attach_mode_adds_no_reader_when_one_already_exports_to_struct(sdk: StructSDK) -> None:
    host = MeterProvider(metric_readers=[struct_sdk.metric_reader(ingest_key="pk-host")])
    metrics.set_meter_provider(host)

    _init(sdk)

    assert len(_struct_readers(host)) == 1
    assert sdk._full_app is not None and sdk._full_app.host_metric_reader is None


def test_an_sdk_that_cannot_add_readers_gets_one_warning_naming_the_helper(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    host, _ = _host_with_reader()
    monkeypatch.delattr(MeterProvider, "add_metric_reader")

    _init(sdk)

    warnings = [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert len(warnings) == 1
    assert warnings[0].name == "struct_sdk.metrics"
    assert "struct_sdk.metric_reader" in warnings[0].getMessage()
    assert _struct_readers(host) == []


def test_a_log_handler_that_raises_during_init_does_not_cost_structs_own_instruments(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, failing_log_handler: Callable[..., None]
) -> None:
    # Struct warns that it can't add a reader to the app's provider, and only then starts its own.
    _host_with_reader()
    monkeypatch.delattr(MeterProvider, "add_metric_reader")
    failing_log_handler("struct_sdk", level=logging.WARNING)

    _init(sdk)

    assert sdk._full_app is not None and sdk._full_app.struct_meter_provider is not None


def test_turning_metrics_off_adds_no_reader_and_starts_no_struct_instruments(sdk: StructSDK) -> None:
    host, _ = _host_with_reader()

    _init(sdk, instrumentation_options={"metrics": {"enabled": False}})

    state = sdk._full_app
    assert state is not None
    assert _struct_readers(host) == []
    assert (state.struct_meter_provider, state.runtime) == (None, None)


def test_struct_instruments_never_reach_the_hosts_backend(sdk: StructSDK, exported: list[Any]) -> None:
    host, host_reader = _host_with_reader()
    trace.set_tracer_provider(TracerProvider())

    async def app() -> None:
        _init(sdk)
        # A host span on the app's loop is how the delay probe finds it.
        with trace.get_tracer("host.app").start_as_current_span("request"):
            pass
        sdk._full_app.runtime.delay.probe_once()
        await asyncio.sleep(0.01)

    asyncio.run(app())
    _flush_struct(sdk)

    host_data = host_reader.get_metrics_data()
    host_names = {
        metric.name
        for resource_metrics in (host_data.resource_metrics if host_data else [])
        for scope_metrics in resource_metrics.scope_metrics
        for metric in scope_metrics.metrics
    }
    assert "struct.asyncio.eventloop.delay.max" in _names(exported)
    assert not any(name.startswith(("struct.", "container.")) for name in host_names)
    assert metrics.get_meter_provider() is host


def test_shutdown_flushes_struct_reader_and_takes_it_off_the_host(
    sdk: StructSDK, exported: list[Any], caplog: pytest.LogCaptureFixture
) -> None:
    host, _ = _host_with_reader()
    _init(sdk)
    metrics.get_meter("host.app").create_counter("orders.placed").add(2)

    sdk._shutdown()

    assert ("orders.placed", 2) in {(name, value) for name, value, _ in exported}
    assert _struct_readers(host) == []
    caplog.set_level(logging.DEBUG)
    host.shutdown()
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]


def test_a_failing_host_callback_logs_through_the_hosts_reader_but_not_structs(
    sdk: StructSDK, exported: list[Any], caplog: pytest.LogCaptureFixture
) -> None:
    host, host_reader = _host_with_reader()

    def unavailable(options: Any) -> list[Any]:
        raise OSError("sensor unavailable")

    metrics.get_meter("host.app").create_observable_gauge("host.work", callbacks=[unavailable])
    _init(sdk)
    caplog.set_level(logging.DEBUG)

    host_reader.get_metrics_data()  # the host's own reader keeps its diagnostic
    assert [r.getMessage() for r in caplog.records if r.levelno >= logging.ERROR] == [
        "Callback failed for instrument host.work."
    ]
    caplog.clear()
    _flush_struct(sdk)  # Struct's reader runs the same callback
    sdk._shutdown()  # and once more in its final collection

    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert any(
        r.name == "struct_sdk" and "Callback failed for instrument host.work" in r.getMessage()
        for r in caplog.records
    )


def test_in_owned_mode_a_failing_app_callback_logs_through_the_app(
    sdk: StructSDK, exported: list[Any], caplog: pytest.LogCaptureFixture
) -> None:
    def unavailable(options: Any) -> list[Any]:
        raise OSError("sensor unavailable")

    _init(sdk)
    metrics.get_meter("host.app").create_observable_gauge("host.work", callbacks=[unavailable])
    metrics.get_meter_provider().force_flush()  # type: ignore[attr-defined]

    [record] = [r for r in caplog.records if r.levelno >= logging.ERROR]
    assert record.getMessage() == "Callback failed for instrument host.work."
    assert record.name.startswith("opentelemetry.sdk.metrics")


def test_a_log_handler_that_raises_never_ends_owned_modes_metric_loop(
    sdk: StructSDK, exported: list[Any], monkeypatch: pytest.MonkeyPatch, failing_log_handler: Callable[..., None]
) -> None:
    """In owned mode OpenTelemetry reports the app's gauges to the app's own log handlers: one that
    raises, from inside a collection, and one that takes too long, from the reader's loop."""

    def unavailable(options: Any) -> list[Any]:
        raise OSError("sensor unavailable")

    _init(sdk)
    meter = metrics.get_meter("host.app")
    meter.create_observable_gauge("host.work", callbacks=[unavailable])
    failing_log_handler(None, level=logging.WARNING)

    meter.create_counter("orders.placed").add(3)
    metrics.get_meter_provider().force_flush()  # type: ignore[attr-defined]
    assert ("orders.placed", 3) in {(name, value) for name, value, _ in exported}

    [reader] = _struct_readers(metrics.get_meter_provider())  # type: ignore[arg-type]
    reader._export_timeout_millis = 0  # Any gauge takes too long for the loop's collection.
    rounds = iter([False, True])  # One of those, then the loop's end, which collects a last time.
    monkeypatch.setattr(reader._shutdown_event, "wait", lambda timeout: next(rounds))
    meter.create_counter("orders.shipped").add(2)
    reader._ticker()
    assert ("orders.shipped", 2) in {(name, value) for name, value, _ in exported}


@pytest.mark.parametrize("host_provider", [True, False], ids=["attach", "owned"])
def test_a_reader_no_provider_took_is_stopped_without_a_word(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture, host_provider: bool
) -> None:
    if host_provider:
        # The host passes its own exemplar filter; Struct's provider reads the variable.
        metrics.set_meter_provider(MeterProvider(exemplar_filter=AlwaysOffExemplarFilter()))
    monkeypatch.setenv("OTEL_METRICS_EXEMPLAR_FILTER", "not-a-filter")
    caplog.set_level(logging.DEBUG)
    before = _reader_threads()

    _init(sdk)
    sdk._shutdown()

    assert _reader_threads() - before == set()
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING and r.name.startswith("opentelemetry")]


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_fork_while_the_logger_lock_is_held_never_hangs_the_child() -> None:
    """Struct's collections and exports take this lock to filter OpenTelemetry's
    loggers; a child forked while another thread held it gets a fresh one."""
    with core._exporter_loggers_lock:
        pid = os.fork()
        if pid == 0:  # child: a new logger makes the next scope rescan under the lock
            logging.getLogger(f"tests.after_fork.{os.getpid()}")
            with core._struct_export_scope():
                pass
            os._exit(0)
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            assert os.waitstatus_to_exitcode(status) == 0
            return
        time.sleep(0.05)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    raise AssertionError("the forked child hung on the logger lock")


def test_a_host_callback_outlasting_shutdown_never_holds_the_reader_registry(
    sdk: StructSDK, exported: list[Any], caplog: pytest.LogCaptureFixture
) -> None:
    host = MeterProvider()
    metrics.set_meter_provider(host)
    collecting, release = threading.Event(), threading.Event()

    def slow(options: Any) -> list[Any]:
        collecting.set()
        release.wait(10)
        return []

    metrics.get_meter("host.app").create_observable_gauge("host.slow", callbacks=[slow])
    _init(sdk, shutdown_timeout_seconds=0.2)
    caplog.set_level(logging.DEBUG)
    unrelated: list[MeterProvider] = []
    try:
        sdk._shutdown()  # Struct's final collection is still inside the host callback
        assert collecting.wait(5)
        built = threading.Event()

        def build() -> None:
            unrelated.append(MeterProvider(metric_readers=[InMemoryMetricReader()], shutdown_on_exit=False))
            built.set()

        threading.Thread(target=build, daemon=True).start()
        assert built.wait(2), "a new MeterProvider waited for Struct's final collection"
    finally:
        release.set()
    deadline = time.monotonic() + 5
    while _struct_readers(host) and time.monotonic() < deadline:
        time.sleep(0.02)
    assert _struct_readers(host) == []  # taken off once that collection ended
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]
    for provider in unrelated:
        provider.shutdown()


def test_shutting_down_a_provider_someone_else_shut_down_logs_nothing(
    sdk: StructSDK, caplog: pytest.LogCaptureFixture
) -> None:
    _init(sdk)
    state = sdk._full_app
    assert state is not None and state.struct_meter_provider is not None
    state.struct_meter_provider.shutdown()  # for example a harness that shuts every provider down
    caplog.set_level(logging.DEBUG)

    sdk._shutdown()

    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]


# ---------------------------------------------------------------------------
# Struct's own instruments, in every full-app process
# ---------------------------------------------------------------------------


def test_owned_mode_reports_the_largest_event_loop_delay(sdk: StructSDK, exported: list[Any]) -> None:
    async def app() -> None:
        _init(sdk)  # inside the app's loop, so the probe watches it
        sdk._full_app.runtime.delay.probe_once()
        time.sleep(0.3)  # the app blocks its loop; the probe waits behind it
        await asyncio.sleep(0)

    asyncio.run(app())
    _flush_struct(sdk)

    delays = [value for name, value, _ in exported if name == "struct.asyncio.eventloop.delay.max"]
    assert delays and max(delays) >= 0.3


def test_attach_mode_watches_the_loop_structs_own_spans_run_on(sdk: StructSDK, exported: list[Any]) -> None:
    _host_with_reader()  # a host with a meter provider only
    _init(sdk)  # synchronous: no loop runs yet

    async def app() -> None:
        async with sdk.agent(name="checkout"):  # Struct's own span, on Struct's provider
            pass
        sdk._full_app.runtime.delay.probe_once()
        time.sleep(0.3)
        await asyncio.sleep(0)

    asyncio.run(app())
    _flush_struct(sdk)

    delays = [value for name, value, _ in exported if name == "struct.asyncio.eventloop.delay.max"]
    assert delays and max(delays) >= 0.3


def test_another_reader_on_the_global_provider_cannot_hide_structs_delay(
    sdk: StructSDK, exported: list[Any]
) -> None:
    other = InMemoryMetricReader()

    async def app() -> None:
        _init(sdk)  # owned mode
        metrics.get_meter_provider().add_metric_reader(other)  # type: ignore[attr-defined]
        sdk._full_app.runtime.delay.probe_once()
        time.sleep(0.3)
        await asyncio.sleep(0)
        other.get_metrics_data()  # the app's own reader collects first

    asyncio.run(app())
    _flush_struct(sdk)

    delays = [value for name, value, _ in exported if name == "struct.asyncio.eventloop.delay.max"]
    assert delays and max(delays) >= 0.3
    other_data = other.get_metrics_data()
    other_names = {
        metric.name
        for resource_metrics in (other_data.resource_metrics if other_data else [])
        for scope_metrics in resource_metrics.scope_metrics
        for metric in scope_metrics.metrics
    }
    assert not any(name.startswith(("struct.", "container.")) for name in other_names)


@pytest.mark.parametrize("passed_in", [False, True], ids=["reader-added", "reader-passed-in"])
def test_a_meter_only_host_is_not_told_nothing_was_attached(
    sdk: StructSDK, caplog: pytest.LogCaptureFixture, passed_in: bool
) -> None:
    if passed_in:
        metrics.set_meter_provider(MeterProvider(metric_readers=[struct_sdk.metric_reader(ingest_key="pk-host")]))
    else:
        _host_with_reader()
    caplog.set_level(logging.INFO, logger="struct_sdk.auto")

    _init(sdk)

    assert sdk._full_app is not None
    assert (sdk._full_app.host_metric_reader is None) is passed_in
    assert not [r for r in caplog.records if "attached nothing" in r.getMessage()]


def _fake_container(monkeypatch: pytest.MonkeyPatch, root: Path, files: dict[str, str]) -> None:
    for relative, text in files.items():
        (root / relative).write_text(text)
    real_detect = ContainerReader.detect.__func__  # type: ignore[attr-defined]
    monkeypatch.setattr(ContainerReader, "detect", classmethod(lambda cls: real_detect(cls, str(root))))


def test_a_container_reports_cpu_and_memory_against_its_limits(
    sdk: StructSDK, exported: list[Any], monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    _fake_container(monkeypatch, tmp_path, V2_CONTAINER)

    _init(sdk)
    _flush_struct(sdk)

    values = {name: value for name, value, _ in exported}
    assert values["container.memory.usage"] == 1073741824
    assert values["container.memory.working_set"] == 1073741824 - 100663296
    assert values["container.memory.available"] == 4294967296 - (1073741824 - 100663296)
    assert values["struct.container.memory.limit"] == 4294967296
    assert values["struct.container.cpu.limit"] == 2.0
    assert "container.cpu.time" in values
    resource = next(attrs for name, _, attrs in exported if name == "container.memory.usage")
    assert resource["service.name"] == "checkout-api"


def test_outside_a_container_no_container_metric_is_reported(
    sdk: StructSDK, exported: list[Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(ContainerReader, "detect", classmethod(lambda cls: None))

    _init(sdk)
    _flush_struct(sdk)

    assert not any(name.startswith(("container.", "struct.container.")) for name in _names(exported))


def test_a_failing_cgroup_read_reports_nothing_and_logs_nothing(
    sdk: StructSDK, exported: list[Any], monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    _fake_container(monkeypatch, tmp_path, V2_CONTAINER)
    _init(sdk)

    def broken(self: Any) -> Any:
        raise OSError("cgroup gone")

    monkeypatch.setattr(ContainerReader, "sample", broken)
    caplog.set_level(logging.DEBUG)
    _flush_struct(sdk)

    assert not any(name.startswith(("container.", "struct.container.")) for name in _names(exported))
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]
