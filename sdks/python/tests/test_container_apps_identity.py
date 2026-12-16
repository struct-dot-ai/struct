"""Azure Container Apps identity on what Struct exports.

Contracts covered here:

* On Azure Container Apps (``CONTAINER_APP_NAME`` set by the platform) Struct's
  resource carries ``cloud.provider=azure``, ``cloud.platform=azure.container_apps``,
  ``container_app``, ``container_app_revision`` and ``replica``; elsewhere none of them.
* ``OTEL_RESOURCE_ATTRIBUTES`` wins over the detected values.
* In attach mode the keys, with the host, OS and runtime keys when missing, go
  on Struct's copy of the host's spans, logs and metrics, on Container Apps or
  not. The host's resource never changes, and its own keys win on a clash.
* The runtime keys have the values OpenTelemetry's process detector writes.
"""

from __future__ import annotations

import logging
import threading
from typing import Any, Sequence

import pytest
from opentelemetry import _logs, trace
from opentelemetry.instrumentation.logging.handler import LoggingHandler
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import MetricExportResult
from opentelemetry.sdk.resources import ProcessResourceDetector, Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult

from struct_sdk import core
from struct_sdk._otel_logs import LogRecordExportResult
from struct_sdk.core import StructSDK

ACA = {
    "CONTAINER_APP_NAME": "checkout-api",
    "CONTAINER_APP_REVISION": "checkout-api--r7",
    "CONTAINER_APP_REPLICA_NAME": "checkout-api--r7-5d8f9c",
}
RUNTIME_KEYS = ("process.runtime.name", "process.runtime.version", "process.runtime.description")
HOST_KEYS = ("host.name", "host.arch", "os.type")
IDENTITY = {
    "cloud.provider": "azure",
    "cloud.platform": "azure.container_apps",
    "container_app": "checkout-api",
    "container_app_revision": "checkout-api--r7",
    "replica": "checkout-api--r7-5d8f9c",
}


@pytest.fixture()
def sdk() -> StructSDK:
    return StructSDK()


@pytest.fixture()
def on_container_apps(monkeypatch: pytest.MonkeyPatch) -> None:
    for name, value in ACA.items():
        monkeypatch.setenv(name, value)


class _Exported:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.spans: list[Any] = []
        self.logs: list[Any] = []
        self.metrics: list[Any] = []


@pytest.fixture()
def exported(monkeypatch: pytest.MonkeyPatch) -> _Exported:
    """What Struct's OTLP exporters were asked to send, after Struct's own export views."""
    cap = _Exported()

    def spans(self: Any, items: Sequence[Any], *a: Any, **k: Any) -> SpanExportResult:
        with cap.lock:
            cap.spans.extend(items)
        return SpanExportResult.SUCCESS

    def logs(self: Any, items: Sequence[Any], *a: Any, **k: Any) -> LogRecordExportResult:
        with cap.lock:
            cap.logs.extend(items)
        return LogRecordExportResult.SUCCESS

    def metrics(self: Any, data: Any, *a: Any, **k: Any) -> MetricExportResult:
        with cap.lock:
            cap.metrics.append(data)
        return MetricExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPSpanExporter, "export", spans)
    monkeypatch.setattr(core.OTLPLogExporter, "export", logs)
    monkeypatch.setattr(core.OTLPMetricExporter, "export", metrics)
    return cap


class _HostSpans(SpanExporter):
    def __init__(self) -> None:
        self.spans: list[Any] = []

    def export(self, spans: Sequence[Any]) -> SpanExportResult:
        self.spans.extend(spans)
        return SpanExportResult.SUCCESS


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(ingest_key="pk-test", service_name="checkout-api", environment="test",
             endpoint="http://localhost:4318", **kwargs)


def _log_resource(item: Any) -> Resource:
    resource = getattr(item, "resource", None)
    return resource if resource is not None else item.log_record.resource


def test_container_apps_identity_is_on_structs_resource(sdk: StructSDK, on_container_apps: None) -> None:
    _init(sdk, auto_instrument=False)

    attributes = sdk._tracer_provider.resource.attributes
    assert {key: attributes.get(key) for key in IDENTITY} == IDENTITY


def test_no_container_apps_identity_elsewhere(sdk: StructSDK, monkeypatch: pytest.MonkeyPatch) -> None:
    for name in ACA:
        monkeypatch.delenv(name, raising=False)

    _init(sdk, auto_instrument=False)

    attributes = sdk._tracer_provider.resource.attributes
    assert not any(key in attributes for key in IDENTITY)


def test_resource_attributes_env_wins_over_container_apps_identity(
    sdk: StructSDK, on_container_apps: None, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "container_app=from-env")

    _init(sdk, auto_instrument=False)

    assert sdk._tracer_provider.resource.attributes["container_app"] == "from-env"
    assert sdk._tracer_provider.resource.attributes["replica"] == "checkout-api--r7-5d8f9c"


def test_attach_mode_puts_the_identity_on_structs_copy_of_host_spans_and_logs(
    sdk: StructSDK, on_container_apps: None, exported: _Exported
) -> None:
    host_resource = Resource({"service.name": "host-svc"})
    host_tp = TracerProvider(resource=host_resource)
    host_spans = _HostSpans()
    host_tp.add_span_processor(SimpleSpanProcessor(host_spans))
    trace.set_tracer_provider(host_tp)
    host_lp = LoggerProvider(resource=host_resource)
    _logs.set_logger_provider(host_lp)

    _init(sdk)
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    host_logger = logging.getLogger("host.app.identity")
    handler = LoggingHandler(logger_provider=host_lp)
    host_logger.addHandler(handler)
    try:
        host_logger.warning("host log")
    finally:
        host_logger.removeHandler(handler)
    host_tp.force_flush()
    host_lp.force_flush()

    [struct_span] = [s for s in exported.spans if s.name == "host-work"]
    span_resource = struct_span.resource.attributes
    assert {key: span_resource.get(key) for key in IDENTITY} == IDENTITY
    assert span_resource["host.name"]
    assert span_resource["service.name"] == "host-svc"
    log_resource = _log_resource(next(item for item in exported.logs)).attributes
    assert log_resource["container_app"] == "checkout-api"
    # The host's own copy is untouched.
    [host_span] = host_spans.spans
    assert "container_app" not in host_span.resource.attributes
    assert host_tp.resource is host_resource


def test_the_hosts_own_keys_win_on_structs_copy(
    sdk: StructSDK, on_container_apps: None, exported: _Exported
) -> None:
    host_tp = TracerProvider(resource=Resource({"service.name": "host-svc", "container_app": "from-host"}))
    trace.set_tracer_provider(host_tp)

    _init(sdk)
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    host_tp.force_flush()

    [struct_span] = [s for s in exported.spans if s.name == "host-work"]
    assert struct_span.resource.attributes["container_app"] == "from-host"
    assert struct_span.resource.attributes["replica"] == "checkout-api--r7-5d8f9c"


def test_struct_metric_exports_carry_the_identity(on_container_apps: None, exported: _Exported) -> None:
    core._set_export_identity()
    provider = MeterProvider(
        resource=Resource({"service.name": "host-svc"}),
        metric_readers=[core._metric_reader("http://localhost:4318", {"x-struct-ingest-key": "pk-test"})],
    )
    provider.get_meter("host.app").create_counter("orders.placed").add(1)
    provider.force_flush()
    provider.shutdown()

    resources = [rm.resource.attributes for data in exported.metrics for rm in data.resource_metrics]
    assert resources
    assert all(attributes["container_app"] == "checkout-api" for attributes in resources)
    assert all(attributes["service.name"] == "host-svc" for attributes in resources)


def test_runtime_keys_have_opentelemetrys_values(sdk: StructSDK) -> None:
    _init(sdk, auto_instrument=False)

    attributes = sdk._tracer_provider.resource.attributes
    detected = ProcessResourceDetector().detect().attributes
    assert {key: attributes[key] for key in RUNTIME_KEYS} == {key: detected[key] for key in RUNTIME_KEYS}
    assert all(attributes[key] for key in HOST_KEYS)


class _VersionInfo(tuple):
    """A ``sys.version_info`` stand-in: a 5-tuple with its named fields."""

    def __new__(cls, *fields: Any) -> "_VersionInfo":
        info = super().__new__(cls, fields)
        info.major, info.minor, info.micro, info.releaselevel, info.serial = fields
        return info


@pytest.mark.parametrize(
    ("fields", "expected"),
    [
        ((3, 13, 1, "final", 0), "3.13.1"),
        ((3, 14, 0, "alpha", 3), "3.14.0.alpha.3"),
        ((3, 14, 0, "beta", 1), "3.14.0.beta.1"),
        ((3, 14, 0, "candidate", 2), "3.14.0.candidate.2"),
    ],
)
def test_runtime_version_matches_opentelemetrys_for_releases_and_prereleases(
    monkeypatch: pytest.MonkeyPatch, fields: tuple[Any, ...], expected: str
) -> None:
    import sys

    monkeypatch.setattr(sys, "version_info", _VersionInfo(*fields))

    assert core._runtime_version() == expected
    assert ProcessResourceDetector().detect().attributes["process.runtime.version"] == expected


@pytest.mark.parametrize(
    ("machine", "expected"),
    [
        ("x86_64", "amd64"),
        ("AMD64", "amd64"),
        ("aarch64", "arm64"),
        ("arm64", "arm64"),
        ("i686", "x86"),
        ("armv7l", "arm32"),
        ("ppc64le", "ppc64"),
        ("s390x", "s390x"),
        ("riscv64", "riscv64"),
    ],
)
def test_host_arch_uses_opentelemetrys_values(
    monkeypatch: pytest.MonkeyPatch, machine: str, expected: str
) -> None:
    monkeypatch.setattr(core.platform, "machine", lambda: machine)

    assert core._host_and_runtime()["host.arch"] == expected


def test_a_host_arch_set_by_the_app_wins(sdk: StructSDK, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "host.arch=x86_64")

    _init(sdk, auto_instrument=False)

    assert sdk._tracer_provider.resource.attributes["host.arch"] == "x86_64"


def test_attach_mode_puts_the_host_and_runtime_on_structs_copy_off_container_apps(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, exported: _Exported
) -> None:
    for name in ACA:
        monkeypatch.delenv(name, raising=False)
    host_resource = Resource({"service.name": "host-svc"})
    host_tp = TracerProvider(resource=host_resource)
    host_spans = _HostSpans()
    host_tp.add_span_processor(SimpleSpanProcessor(host_spans))
    trace.set_tracer_provider(host_tp)
    host_lp = LoggerProvider(resource=host_resource)
    _logs.set_logger_provider(host_lp)

    _init(sdk)
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    host_logger = logging.getLogger("host.app.runtime")
    handler = LoggingHandler(logger_provider=host_lp)
    host_logger.addHandler(handler)
    try:
        host_logger.warning("host log")
    finally:
        host_logger.removeHandler(handler)
    host_tp.force_flush()
    host_lp.force_flush()

    detected = ProcessResourceDetector().detect().attributes
    [struct_span] = [s for s in exported.spans if s.name == "host-work"]
    log_resource = _log_resource(next(item for item in exported.logs)).attributes
    for resource in (struct_span.resource.attributes, log_resource):
        assert {key: resource.get(key) for key in RUNTIME_KEYS} == {key: detected[key] for key in RUNTIME_KEYS}
        assert all(resource.get(key) for key in HOST_KEYS)
        assert resource["service.name"] == "host-svc"
        assert not any(key in resource for key in IDENTITY)
        assert "process.command_args" not in resource
    # The host's own copy is untouched.
    [host_span] = host_spans.spans
    assert host_span.resource is host_resource
    assert host_tp.resource is host_resource


def test_the_hosts_runtime_keys_win_on_structs_copy(sdk: StructSDK, exported: _Exported) -> None:
    trace.set_tracer_provider(TracerProvider(resource=Resource(
        {"service.name": "host-svc", "process.runtime.name": "from-host"}
    )))

    _init(sdk)
    with trace.get_tracer("host.app").start_as_current_span("host-work"):
        pass
    trace.get_tracer_provider().force_flush()  # type: ignore[attr-defined]

    [struct_span] = [s for s in exported.spans if s.name == "host-work"]
    assert struct_span.resource.attributes["process.runtime.name"] == "from-host"
    assert struct_span.resource.attributes["process.runtime.version"]


def test_struct_metric_exports_carry_the_runtime_off_container_apps(
    monkeypatch: pytest.MonkeyPatch, exported: _Exported
) -> None:
    for name in ACA:
        monkeypatch.delenv(name, raising=False)
    core._set_export_identity()
    provider = MeterProvider(
        resource=Resource({"service.name": "host-svc"}),
        metric_readers=[core._metric_reader("http://localhost:4318", {"x-struct-ingest-key": "pk-test"})],
    )
    provider.get_meter("host.app").create_counter("orders.placed").add(1)
    provider.force_flush()
    provider.shutdown()

    resources = [rm.resource.attributes for data in exported.metrics for rm in data.resource_metrics]
    assert resources
    assert all(attributes["process.runtime.version"] for attributes in resources)
    assert all(attributes["service.name"] == "host-svc" for attributes in resources)
