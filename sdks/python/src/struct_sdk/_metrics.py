"""Struct's own metrics in full-app mode.

Attach mode (the host installed an OpenTelemetry provider) changes nothing the
host owns. It adds one metric reader to the host's SDK ``MeterProvider`` so the
host's metrics also reach Struct (``MeterProvider.add_metric_reader``,
opentelemetry-sdk 1.43 and later), unless a reader there already exports to
Struct. In either mode, Struct's own instruments (container CPU and memory,
event-loop delay) run on a meter provider Struct owns and never installs
globally: nothing new reaches the host's backend, and only Struct's reader
collects them, which their per-collection maximum and sample rely on.
OpenTelemetry's records about these readers' collections, such as a host
callback that raises, go to DEBUG under ``struct_sdk``; the host's own readers
keep theirs.
"""

from __future__ import annotations

import threading
from typing import Any, Mapping, Optional

from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import MetricReader
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import SpanProcessor

from struct_sdk._container import ContainerMetrics, ContainerReader
from struct_sdk._event_loop import EventLoopDelay
from struct_sdk._logging import own_logger
from struct_sdk._pool import PoolMetrics
from struct_sdk.core import (
    DEFAULT_ENDPOINT,
    _contain_logged,
    _metric_reader,
    _new_metric_reader,
    _StructMetricReader,
    _struct_export_scope,
)

logger = own_logger("struct_sdk.metrics")

INGEST_KEY_HEADER = "x-struct-ingest-key"
RUNTIME_METER = "struct_sdk.runtime"


def metric_reader(ingest_key: str, *, endpoint: str = DEFAULT_ENDPOINT) -> MetricReader:
    """A metric reader that exports to Struct, for a ``MeterProvider`` you build.

    With opentelemetry-sdk 1.43 or later ``struct.init()`` adds this reader to
    your provider itself. On older releases, pass it in when you create the
    provider, for example
    ``configure_azure_monitor(metric_readers=[struct_sdk.metric_reader(ingest_key="pk-...")])``.
    ``struct.init()`` then adds no second reader, and your provider's shutdown
    flushes and stops this one.
    """
    return _metric_reader(endpoint, {INGEST_KEY_HEADER: ingest_key})


def _names(headers: Any) -> list[str]:
    if isinstance(headers, Mapping):
        return [str(name).lower() for name in headers.keys()]
    if isinstance(headers, (list, tuple)):
        return [str(item[0]).lower() for item in headers if isinstance(item, (list, tuple)) and item]
    return []


def _header_names(exporter: Any) -> set[str]:
    """Header names an OTLP exporter sends. Where they live varies by release:
    the exporter itself, its HTTP client (1.45), or its requests session."""
    names: set[str] = set()
    for holder in (exporter, getattr(exporter, "_client", None), getattr(exporter, "_session", None)):
        for attribute in ("_headers", "headers"):
            names.update(_names(getattr(holder, attribute, None)))
    return names


def exports_to_struct(reader: Any, metrics_endpoint: Optional[str] = None) -> bool:
    """Whether a reader's exporter sends Struct's ingest key header, or posts to
    Struct's metrics endpoint."""
    exporter = getattr(reader, "_exporter", None)
    if INGEST_KEY_HEADER in _header_names(exporter):
        return True
    endpoint = getattr(exporter, "_endpoint", None) or getattr(getattr(exporter, "_client", None), "_endpoint", None)
    return metrics_endpoint is not None and endpoint == metrics_endpoint


def provider_readers(provider: MeterProvider) -> list[Any]:
    """The readers registered with this provider, passed in or added.

    Not ``_all_metric_readers``: that set is shared by every provider in the
    process. Releases keep the provider's own readers in its measurement
    consumer's storages, and constructor readers on the provider too.
    """
    readers: list[Any] = []
    consumer = getattr(provider, "_measurement_consumer", None)
    for candidate in (
        *(getattr(consumer, "_reader_storages", None) or ()),
        *(getattr(provider, "_metric_readers", None) or ()),
        *(getattr(getattr(provider, "_sdk_config", None), "metric_readers", None) or ()),
    ):
        if all(candidate is not seen for seen in readers):
            readers.append(candidate)
    return readers


def attach_host_reader(host: Any, endpoint: str, headers: dict[str, str], *, restart_after_fork: bool = True) -> Optional[MetricReader]:
    """Add a Struct reader to the host's SDK ``MeterProvider``; ``None`` when none was added."""
    if not isinstance(host, MeterProvider):
        return None
    metrics_endpoint = f"{endpoint.rstrip('/')}/v1/metrics"
    if any(
        exports_to_struct(reader, metrics_endpoint)
        and not (isinstance(reader, _StructMetricReader) and reader._abandoned)
        for reader in provider_readers(host)
    ):
        logger.debug("The host's meter provider already exports to Struct; adding no reader")
        return None
    add = getattr(host, "add_metric_reader", None)
    if add is None:
        logger.warning(
            "Struct cannot add its metric reader to this host's MeterProvider (that needs "
            "opentelemetry-sdk 1.43 or later), so the host's metrics are not sent to Struct. "
            "Pass struct_sdk.metric_reader(ingest_key=...) in the provider's metric_readers to send them."
        )
        return None
    with _new_metric_reader(endpoint, headers, restart_after_fork=restart_after_fork) as reader:
        add(reader)
    return reader


def detach_host_reader(host: MeterProvider, reader: MetricReader, timeout_millis: int) -> None:
    """Shut Struct's reader down, then take it off the host's provider.

    The host's own ``shutdown()`` and ``force_flush()`` cover only the readers
    passed to its constructor. Shutting the reader down while it is still
    registered makes its final collection export normally;
    ``remove_metric_reader`` then unhooks it and shuts it down a second time,
    and OpenTelemetry's "Can't shutdown multiple times" warning moves to DEBUG
    under ``struct_sdk``, as Struct's other export diagnostics do.

    A host callback can keep that final collection running past the budget.
    ``remove_metric_reader`` would then wait for it while holding
    OpenTelemetry's process-wide reader lock, which every new ``MeterProvider``
    takes, so the reader is taken off once that collection ends instead.
    """
    _contain_logged(lambda: reader.shutdown(timeout_millis=timeout_millis), site="metrics.host_reader.shutdown")

    def remove() -> None:
        with _struct_export_scope():
            host.remove_metric_reader(reader)

    collecting = getattr(reader, "_daemon_thread", None)
    if isinstance(collecting, threading.Thread) and collecting.is_alive():

        def remove_when_collected() -> None:
            collecting.join()
            _contain_logged(remove, site="metrics.host_reader.remove")

        def start() -> None:
            threading.Thread(target=remove_when_collected, name="struct-sdk-reader-removal", daemon=True).start()

        _contain_logged(start, site="metrics.host_reader.deferred_remove")
        return
    _contain_logged(remove, site="metrics.host_reader.remove")


def shut_down_once(provider: MeterProvider, timeout_millis: int) -> None:
    """Shut Struct's own provider down. Something else may get there first (a
    test harness, an app that shut down every provider it found), and
    OpenTelemetry's "shutdown can only be called once" warning then moves to
    DEBUG under ``struct_sdk``."""
    with _struct_export_scope():
        try:
            provider.shutdown(timeout_millis=timeout_millis)
        finally:
            # OTel consumes its provider's one-shot shutdown before checking the
            # deadline; at zero budget it never calls the readers. Explicitly stop
            # any remaining Struct reader without a final collection/export.
            for reader in provider_readers(provider):
                if isinstance(reader, _StructMetricReader) and not reader._shutdown:
                    reader._abandoned = True
                    _contain_logged(lambda: reader.shutdown(timeout_millis=0), site="metrics.private_reader.abandon")


def struct_meter_provider(resource: Resource, endpoint: str, headers: dict[str, str], *, restart_after_fork: bool = True) -> MeterProvider:
    """The provider for Struct's own instruments, in either mode; never installed globally."""
    with _new_metric_reader(endpoint, headers, restart_after_fork=restart_after_fork) as reader:
        return MeterProvider(
            resource=resource,
            metric_readers=[reader],
            # StructSDK's bounded shutdown owns exit, as for Struct's other providers.
            shutdown_on_exit=False,
        )


class RuntimeMetrics:
    """Container, event-loop and connection-pool instruments on one Struct meter provider."""

    def __init__(self, delay: EventLoopDelay, pools: Optional[PoolMetrics] = None) -> None:
        self.delay = delay
        self.pools = pools

    @classmethod
    def start(cls, meter_provider: MeterProvider) -> "RuntimeMetrics":
        meter = meter_provider.get_meter(RUNTIME_METER)
        container = ContainerReader.detect()
        if container is not None:
            ContainerMetrics(container).register(meter)
        delay = EventLoopDelay()
        delay.register(meter)
        # The loop init() runs in, if any; span starts find the rest.
        delay.watch_running_loop()
        return cls(delay, PoolMetrics.start(meter))

    def watch_running_loop(self) -> None:
        # Runs inside span starts: never raise (a thread can fail to start).
        try:
            self.delay.watch_running_loop()
        except Exception:
            pass

    def stop(self) -> None:
        self.delay.stop()
        if self.pools is not None:
            self.pools.stop()


class LoopWatchingSpanProcessor(SpanProcessor):
    """Watches the event loop each recording span starts on, so the delay probe
    finds the app's loops without being told. An unsampled span never reaches
    a processor, so when no span is sampled only the loop ``init()`` runs in is
    watched. Cheap: one identity check per span."""

    def __init__(self, runtime: RuntimeMetrics) -> None:
        self._runtime = runtime

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        self._runtime.watch_running_loop()
