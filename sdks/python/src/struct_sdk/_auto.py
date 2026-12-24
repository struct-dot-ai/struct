"""Full-app mode — the default of ``struct.init()`` (``auto_instrument=False`` opts out).

APM-style instrumentation on top of the GenAI SDK: HTTP servers and clients,
databases, queues, app logs (``logging`` and structlog) and process metrics,
using the OpenTelemetry contrib instrumentors the customer has installed
(``struct-sdk[auto]``).

Ownership is decided for each signal on its own, from the host's global providers:

* A signal the host left unset: Struct installs its provider globally, and turns
  on the instrumentation for that signal.
* A signal the host set (Azure Monitor, its own OpenTelemetry): Struct adds its
  exporter to the host's SDK provider, if it is one, and instruments nothing for
  that signal — the host owns its instrumentation, sampling and lifecycle.
  A log or meter provider ddtrace installed (``DD_LOGS_OTEL_ENABLED``,
  ``DD_METRICS_OTEL_ENABLED``) gets no Struct exporter unless the app passes
  ``copy_ddtrace_otel=True`` or sets ``STRUCT_COPY_DDTRACE_OTEL=true``.

In either mode Struct's own metrics (container CPU and memory, event-loop
delay) run on a Struct-only meter provider that is never installed globally.

Pre-fork servers must call ``struct.init()`` in each worker: the instance id
and process metrics bind to the process that ran it.
"""

from __future__ import annotations

import codecs
import copy
import functools
import io
import json
import logging
import os
import select
import signal
import sys
import threading
import warnings
from dataclasses import dataclass, field
from importlib.metadata import PackageNotFoundError, entry_points, version
from typing import TYPE_CHECKING, Any, Callable, Mapping, Optional

from opentelemetry import context, metrics, trace
from opentelemetry.context import _SUPPRESS_INSTRUMENTATION_KEY, Context
from opentelemetry.propagators.textmap import TextMapPropagator
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.trace import SpanProcessor, TracerProvider

from struct_sdk import _metrics, _otel_logs
from struct_sdk._otel_logs import LoggerProvider, LogRecordProcessor
from struct_sdk.core import (
    _StructBatchLogRecordProcessor,
    _body_value,
    _contain_logged,
    _log_processor,
    _new_metric_reader,
    _safe,
    _span_processor,
    _suppressed,
)

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = logging.getLogger("struct_sdk.auto")

# Entry-point names registered by opentelemetry-instrumentation-* packages.
SUPPORTED_INSTRUMENTATIONS = (
    # Azure Monitor OpenTelemetry distro parity
    "django",
    "fastapi",
    "flask",
    "httpx",
    "psycopg2",
    "requests",
    "urllib",
    "urllib3",
    # Commonly instrumented beyond Azure's list
    "starlette",
    "aiohttp-client",
    "aiohttp-server",
    "asyncpg",
    "psycopg",
    "pymysql",
    "mysql",
    "pymongo",
    "redis",
    "sqlalchemy",
    "celery",
    "botocore",
    "grpc_client",
    "grpc_server",
    "grpc_aio_client",
    "grpc_aio_server",
    "confluent_kafka",
    "aiokafka",
    "kafka",
    "pika",
    "aio-pika",
    "structlog",
    "system_metrics",
    # Context propagation into threads and thread pools; uncaught exceptions.
    "threading",
    "exceptions",
    # Second entry points registered by packages above (aiobotocore by the
    # botocore instrumentor, httpx 2.x by the httpx instrumentor).
    "aiobotocore",
    "httpx2",
    "sqlite3",
    "mysqlclient",
    "aiopg",
    "pymssql",
    "cassandra",
    "tortoiseorm",
    "pymemcache",
    "tornado",
    "falcon",
    "pyramid",
    "jinja2",
)

# SQLAlchemy's query spans duplicate the driver instrumentors' (asyncpg,
# psycopg, ...) for every statement; opt in for ORM-level spans instead.
DISABLED_BY_DEFAULT = frozenset({"sqlalchemy"})

# Entries that create no spans, so they never collide with another tracer.
_NOT_SPAN_INSTRUMENTATIONS = frozenset({"structlog", "system_metrics", "threading", "exceptions"})

# ddtrace integration names where they differ from the entry-point name.
_DDTRACE_INTEGRATIONS = {
    "langchain_core": "langchain",
    "aiohttp-client": "aiohttp",
    "aiohttp-server": "aiohttp",
    "psycopg2": "psycopg",
    "mysqlclient": "mysqldb",
    "confluent_kafka": "kafka",
    "grpc_client": "grpc",
    "grpc_server": "grpc",
    "grpc_aio_client": "grpc",
    "grpc_aio_server": "grpc",
    "aio-pika": "aio_pika",
    # ddtrace's "kafka" patches confluent-kafka; OpenTelemetry's "kafka" is
    # kafka-python, which ddtrace does not instrument.
    "kafka": "kafka-python",
}

# Transports beneath clients ddtrace patches: instrumenting one would overwrite
# the traceparent ddtrace wrote on the same request. contrib's botocore and
# aiobotocore instrumentors both write their X-Ray header in botocore's shared
# Endpoint.prepare_request, so either one touches the other's requests.
_TRANSPORT_BENEATH = {
    "urllib3": ("requests", "botocore"),
    "aiobotocore": ("botocore",),
    "botocore": ("aiobotocore",),
}

# Next to ddtrace these still record spans but propagate nothing, so Datadog's
# context stays the only one the request carries.
_QUIET_NEXT_TO_DDTRACE = frozenset({"botocore", "aiobotocore"})

# Services whose contrib extensions write the global propagator's context into
# the Lambda Invoke payload or SNS message attributes in before_service_call,
# outside the instrumentor's propagator; that is all their before_service_call
# does.
_AWS_MESSAGE_PROPAGATING_SERVICES = frozenset({"lambda", "sns"})


class _NoPropagation(TextMapPropagator):
    """Writes nothing and reads nothing: a quiet AWS instrumentor's fallback when
    contrib's request hook is not where ``instrument()`` puts it."""

    def extract(self, carrier: Any, context: Optional[Context] = None, getter: Any = None) -> Context:
        return context if context is not None else Context()

    def inject(self, carrier: Any, context: Optional[Context] = None, setter: Any = None) -> None:
        pass

    @property
    def fields(self) -> set[str]:
        return set()

# Non-entry-point options handled here rather than by a contrib instrumentor.
LOGGING = "logging"
AZURE_SDK = "azure_sdk"
# Struct's metric reader on a host provider and Struct's own container and
# event-loop instruments.
METRICS = "metrics"
# Group switch for all GenAI library integrations (`core._GENAI_INTEGRATIONS`).
GENAI = "genai"

# Not ``exception``: it calls the module-level ``error`` (wrapped here), so a
# wrapper of its own would put two Struct frames under one record.
_LOGGING_MODULE_FUNCTIONS = (
    "debug", "info", "warning", "error", "critical", "fatal", "log",
)

# The standard OpenTelemetry switch, read the same way as opentelemetry-instrument
# and the Azure Monitor distro: comma-separated option names, or "*" for all.
OTEL_PYTHON_DISABLED_INSTRUMENTATIONS = "OTEL_PYTHON_DISABLED_INSTRUMENTATIONS"


@dataclass
class FullAppState:
    """What full-app mode added to the process, for ``StructSDK`` shutdown."""

    log_handler: Optional[logging.Handler] = None
    restore_logging_config: Optional[Callable[[], None]] = None
    host_processors: list[Any] = field(default_factory=list)
    host_meter_provider: Optional[MeterProvider] = None
    host_metric_reader: Optional[Any] = None
    # The provider for Struct's own instruments, in either mode; never global.
    struct_meter_provider: Optional[MeterProvider] = None
    runtime: Optional[_metrics.RuntimeMetrics] = None
    attached_tracer_provider: Optional[TracerProvider] = None

    def watch_running_loop(self) -> None:
        if self.runtime is not None:
            self.runtime.watch_running_loop()

    def shutdown(self, timeout_millis: int) -> None:
        if self.restore_logging_config is not None:
            self.restore_logging_config()
            self.restore_logging_config = None
        if self.log_handler is not None:
            logging.getLogger().removeHandler(self.log_handler)
            self.log_handler = None
        # The host provider shuts these down; shutting them down here would make
        # it log for every span the host ends afterwards.
        for processor in self.host_processors:
            processor.force_flush(timeout_millis)
        runtime, self.runtime = self.runtime, None
        if runtime is not None:
            runtime.stop()
        host, reader = self.host_meter_provider, self.host_metric_reader
        self.host_meter_provider = self.host_metric_reader = None
        if host is not None and reader is not None:
            _metrics.detach_host_reader(host, reader, timeout_millis)
        provider, self.struct_meter_provider = self.struct_meter_provider, None
        if provider is not None and not getattr(provider, "_shutdown", False):
            _contain_logged(lambda: _metrics.shut_down_once(provider, timeout_millis), site="auto.metrics.shutdown")


def attach_host_tracing(sdk: "StructSDK") -> None:
    """Attach Struct to the host's SDK tracer provider, if it has one, and use that provider for the
    GenAI spans, as any library would. Runs before the GenAI patches ask for
    their tracers. A failure here leaves the GenAI spans on Struct's own provider."""
    state = FullAppState()
    sdk._full_app = state
    host = trace.get_tracer_provider()
    if not isinstance(host, TracerProvider):
        return
    from struct_sdk import core
    from struct_sdk._operation_details import OperationDetailsProcessor

    budget = sdk._shutdown_timeout_seconds
    # In this order: the metadata stamps a span before Struct's exporter copies it, and an
    # operation.details record is written as its span ends.
    for extra in (core._MetadataSpanProcessor(), OperationDetailsProcessor(sdk)):
        host.add_span_processor(_HostAttachedSpanProcessor(extra, budget))
    processor = _HostAttachedSpanProcessor(
        _span_processor(sdk._endpoint, {"x-struct-ingest-key": sdk._ingest_key}),
        budget,
        watch_loop=state.watch_running_loop,
        exports=True,
    )
    _add_to_host(host.add_span_processor, processor)
    state.host_processors.append(processor)
    state.attached_tracer_provider = host
    sdk._ai_tracer_provider = host


def enable(sdk: "StructSDK", options: Mapping[str, Mapping[str, Any]]) -> None:
    """Decide each signal on its own: attach to a signal the host set, and
    install Struct's provider for one it left unset."""
    state = sdk._full_app if sdk._full_app is not None else FullAppState()
    sdk._full_app = state
    tracer_provider = sdk._tracer_provider
    logger_provider = sdk._logger_provider
    if tracer_provider is None or logger_provider is None:
        return
    headers = {"x-struct-ingest-key": sdk._ingest_key}

    host_tracer_provider = trace.get_tracer_provider()
    host_meter_provider = metrics.get_meter_provider()
    host_logger_provider = _otel_logs.api.get_logger_provider()
    options = _with_env_disabled(options)
    owns_traces = isinstance(host_tracer_provider, trace.ProxyTracerProvider)
    no_host = owns_traces and _is_unset(host_meter_provider) and _is_unset(host_logger_provider)
    # Next to a host's setup, a signal the app turned off stays unset. With no host, Struct's
    # providers are the app's pipeline and are global either way.
    owns_metrics = _is_unset(host_meter_provider) and (no_host or _enabled(options, METRICS))
    owns_logs = _is_unset(host_logger_provider) and (no_host or _enabled(options, LOGGING))
    budget = sdk._shutdown_timeout_seconds

    if isinstance(host_tracer_provider, TracerProvider) and state.attached_tracer_provider is not host_tracer_provider:
        # A provider set up after the GenAI patches took their tracers (importing a library can do
        # that), or one whose first attach failed: its spans still reach Struct, and the GenAI
        # spans stay on Struct's provider.
        def attach_spans() -> None:
            processor = _HostAttachedSpanProcessor(
                _span_processor(sdk._endpoint, headers), budget, watch_loop=state.watch_running_loop, exports=True
            )
            _add_to_host(host_tracer_provider.add_span_processor, processor)
            state.host_processors.append(processor)
            state.attached_tracer_provider = host_tracer_provider

        _safe(attach_spans, site="auto.host_spans.attach")

    if owns_traces:
        trace.set_tracer_provider(tracer_provider)
    if owns_metrics:
        # Struct is the app's own pipeline here, so OpenTelemetry's records about
        # collections (an app callback that raises) stay where the app expects them.
        with _new_metric_reader(sdk._endpoint, headers, isolate_collection=False) as reader:
            meter_provider = MeterProvider(
                resource=tracer_provider.resource,
                metric_readers=[reader],
                # StructSDK's bounded shutdown owns exit; the provider's own atexit hook
                # would block for its 30s default on a dead collector.
                shutdown_on_exit=False,
            )
        sdk._meter_provider = meter_provider
        metrics.set_meter_provider(meter_provider)
    if owns_logs:
        _otel_logs.api.set_logger_provider(logger_provider)

    # ddtrace's OpenTelemetry logs and metrics go to Datadog only, unless the app asks for a copy.
    left_to_ddtrace = () if sdk._copy_ddtrace_otel else tuple(
        signal for signal in _ddtrace_otel_signals() if _enabled(options, METRICS if signal == "metrics" else LOGGING)
    )
    if _enabled(options, METRICS):
        def attach_metrics() -> None:
            if isinstance(host_meter_provider, MeterProvider) and "metrics" not in left_to_ddtrace:
                state.host_metric_reader = _metrics.attach_host_reader(host_meter_provider, sdk._endpoint, headers)
                if state.host_metric_reader is not None:
                    state.host_meter_provider = host_meter_provider
            _start_struct_metrics(state, sdk._endpoint, tracer_provider, headers)

        _safe(attach_metrics, site="auto.metrics")
    if left_to_ddtrace:
        logger.info(
            "Struct sends no copy of the OpenTelemetry %s that ddtrace exports to Datadog. "
            "Pass copy_ddtrace_otel=True to struct.init() or set STRUCT_COPY_DDTRACE_OTEL=true to send Struct a copy.",
            " and ".join(left_to_ddtrace),
        )
    if (
        isinstance(host_logger_provider, LoggerProvider)
        and _enabled(options, LOGGING)
        and "logs" not in left_to_ddtrace
    ):
        log_processor = _ExportPathFilteringLogProcessor(_log_processor(sdk._endpoint, headers), budget)
        _add_to_host(host_logger_provider.add_log_record_processor, log_processor)
        state.host_processors.append(log_processor)

    signals = frozenset(
        name for name, owned in (("traces", owns_traces), ("metrics", owns_metrics), ("logs", owns_logs)) if owned
    )
    meter_provider = metrics.get_meter_provider()
    _after_ddtrace_patches(
        lambda: _instrument_libraries(tracer_provider, meter_provider, options, signals),
        site="auto.instrument",
        cancelled=lambda: sdk._activation_cancelled,
    )
    if owns_traces and _enabled(options, AZURE_SDK):
        _safe(_instrument_azure_sdk, site="auto.azure_sdk")
    if owns_logs and _enabled(options, LOGGING):
        def bridge() -> None:
            state.log_handler = _bridge_logging(logger_provider)
            state.restore_logging_config = _keep_through_logging_config(state.log_handler)

        _safe(bridge, site="auto.logging")

    if len(signals) == 3:
        return
    attached = len(state.host_processors) + (state.host_metric_reader is not None)
    if signals:
        # A host that sets one of these up after init() is refused by OpenTelemetry.
        logger.info(
            "Struct full-app mode installed its provider for %s, which the host left unset. "
            "Set up your own OpenTelemetry before struct.init() to keep a signal for yourself.",
            ", ".join(sorted(signals)),
        )
    elif attached:
        logger.debug("Host OpenTelemetry providers present; full-app mode attached %d exporters", attached)
    elif not left_to_ddtrace:
        logger.info(
            "Struct full-app mode attached nothing: the host's OpenTelemetry providers (%s) are "
            "not OpenTelemetry SDK providers, for example ddtrace with DD_TRACE_OTEL_ENABLED. "
            "AI spans still go to Struct.",
            type(host_tracer_provider).__name__,
        )


def _start_struct_metrics(
    state: FullAppState, endpoint: str, tracer_provider: TracerProvider, headers: dict[str, str]
) -> None:
    """Struct's own instruments, in either mode, on a meter provider of Struct's
    that is never global: only Struct's reader collects them, so each
    collection's maximum and cgroup sample cover the whole interval."""
    state.struct_meter_provider = _metrics.struct_meter_provider(tracer_provider.resource, endpoint, headers)
    state.runtime = _metrics.RuntimeMetrics.start(state.struct_meter_provider)
    # Struct's own spans (its GenAI spans, and everything in owned mode) find
    # the loops they run on.
    tracer_provider.add_span_processor(_metrics.LoopWatchingSpanProcessor(state.runtime))


def _is_unset(provider: Any) -> bool:
    # The API exposes no public "unset" check for meter and logger providers;
    # until one is installed it hands out these proxy classes.
    return type(provider).__name__ in ("_ProxyMeterProvider", "ProxyLoggerProvider")


def _with_env_disabled(
    options: Mapping[str, Mapping[str, Any]],
) -> dict[str, Mapping[str, Any]]:
    names = {n.strip() for n in os.environ.get(OTEL_PYTHON_DISABLED_INSTRUMENTATIONS, "").split(",")}
    names.discard("")
    if "*" in names:
        names.discard("*")
        names |= {*SUPPORTED_INSTRUMENTATIONS, AZURE_SDK, LOGGING, METRICS, GENAI}
    merged: dict[str, Mapping[str, Any]] = {name: {"enabled": False} for name in names}
    for name, library_options in options.items():
        merged[name] = {**merged.get(name, {}), **library_options}
    return merged


def _enabled(options: Mapping[str, Mapping[str, Any]], name: str) -> bool:
    return bool(options.get(name, {}).get("enabled", name not in DISABLED_BY_DEFAULT))


def _instrumentor_entry_points() -> list[Any]:
    return list(entry_points(group="opentelemetry_instrumentor"))


def _contrib_version() -> Optional[str]:
    try:
        return version("opentelemetry-instrumentation")
    except PackageNotFoundError:
        return None


def _contrib_can_check_dependencies() -> bool:
    """Releases before 0.49b0 check an instrumentor's target library through
    pkg_resources and fail on importlib.metadata entry points, so every
    instrumentor would be skipped silently."""
    installed = _contrib_version()
    if installed is None:
        return True
    try:
        from packaging.version import Version

        too_old = Version(installed) < Version("0.49b0")
    except Exception:
        return True
    if too_old:
        logger.info(
            "Struct full-app mode instruments no libraries: opentelemetry-instrumentation %s is "
            "older than 0.49b0, the first release whose dependency check Struct can use. Install "
            "struct-sdk[auto] or upgrade it.",
            installed,
        )
    return not too_old


def _signal_of(name: str) -> str:
    """The signal an instrumentor records. Struct turns one on only where that signal is its own."""
    if name == "system_metrics":
        return "metrics"
    return "logs" if name in ("structlog", "exceptions") else "traces"


def _instrument_libraries(
    tracer_provider: TracerProvider,
    meter_provider: Any,
    options: Mapping[str, Mapping[str, Any]],
    signals: frozenset[str],
) -> None:
    if not signals or not _contrib_can_check_dependencies():
        return
    available = {ep.name: ep for ep in _instrumentor_entry_points()}
    ddtrace_owned = _ddtrace_instrumented()
    left_to_ddtrace = []
    beside_ddtrace: list[str] = []
    for name in SUPPORTED_INSTRUMENTATIONS:
        entry_point = available.get(name)
        if entry_point is None or not _enabled(options, name) or _signal_of(name) not in signals:
            continue
        owned_by_ddtrace = _left_to_ddtrace(name, ddtrace_owned)
        if owned_by_ddtrace and name not in _QUIET_NEXT_TO_DDTRACE:
            if _target_installed(entry_point):
                left_to_ddtrace.append(name)
            continue
        kwargs = {k: v for k, v in options.get(name, {}).items() if k != "enabled"}
        # A propagator the app chose wins, and so does its propagation.
        quiet = owned_by_ddtrace and "propagator" not in kwargs

        def instrument(ep: Any = entry_point, kw: dict[str, Any] = kwargs, q: bool = quiet) -> None:
            # Reported only once Struct turned it on: a host's own instrumentor is kept as it is.
            if _instrument_one(ep, tracer_provider, meter_provider, kw, quiet=q) and q:
                beside_ddtrace.append(ep.name)

        _safe(instrument, site=f"auto.instrument.{name}")
    if left_to_ddtrace:
        logger.info(
            "Struct left %s to Datadog ddtrace, which instruments them or the clients above "
            "them, to avoid duplicate spans and conflicting trace headers.",
            ", ".join(sorted(left_to_ddtrace)),
        )
    # contrib's two AWS instrumentors share botocore's request hook, so another
    # one that propagates, with an app-set propagator or the host's own, also
    # writes the quiet client's HTTP headers.
    propagating = [
        name for name in sorted(_QUIET_NEXT_TO_DDTRACE - set(beside_ddtrace))
        if beside_ddtrace and _aws_instrumentor_propagates(available.get(name))
    ]
    if propagating:
        logger.info(
            "Struct traces %s alongside Datadog ddtrace without writing its trace context into "
            "SNS message attributes or Lambda payloads; its HTTP requests carry the headers %s's "
            "instrumentor writes through the request hook they share.",
            ", ".join(sorted(beside_ddtrace)),
            ", ".join(propagating),
        )
    elif beside_ddtrace:
        logger.info(
            "Struct traces %s alongside Datadog ddtrace without propagating its trace context "
            "(HTTP headers, SNS message attributes, Lambda payloads); a propagator in "
            "instrumentation_options turns it back on.",
            ", ".join(sorted(beside_ddtrace)),
        )


# The module a GenAI integration patches, where it differs from the integration's name.
_GENAI_MODULES = {"ag2": "autogen", "google_genai": "google.genai", "llama_index": "llama_index.core"}


def _genai_installed(name: str) -> bool:
    """Whether the library a GenAI integration patches is installed: ddtrace
    lists integrations it would patch on import, installed or not."""
    if name == "openai_agents":  # an app's own ``agents`` package is not the Agents SDK
        try:
            version("openai-agents")
            return True
        except PackageNotFoundError:
            return False
    import importlib.util

    try:
        return importlib.util.find_spec(_GENAI_MODULES.get(name, name)) is not None
    except (ImportError, ValueError):
        return False


def _aws_instrumentor_propagates(entry_point: Any) -> bool:
    """Whether this AWS instrumentor, not one Struct turned on quietly, is on
    with a propagator that writes headers."""
    if entry_point is None or not _target_installed(entry_point):
        return False
    try:
        instrumentor_class = entry_point.load()
    except Exception:
        return False
    instrumentor = instrumentor_class.__new__(instrumentor_class)
    return bool(instrumentor.is_instrumented_by_opentelemetry) and bool(
        getattr(getattr(instrumentor, "propagator", None), "fields", ())
    )


def _skip_before_service_call(*args: Any, **kwargs: Any) -> None:
    pass


def _quiet_aws_instrumentor(instrumentor: Any) -> None:
    """Make an AWS instrumentor Struct just turned on propagate nothing.

    contrib's request hook on botocore's shared ``Endpoint.prepare_request``
    only writes the X-Ray header, so it is removed: it is the outermost layer,
    just added by ``instrument()``. The instrumentor's own propagator is left
    as it is, so nothing has to be restored later and no hook can be left
    using a removed one. If the hook is not there, a propagator that writes
    nothing is the fallback.

    Its Lambda and SNS extensions skip before_service_call, which only writes
    context into the payload or message attributes: the payload goes out as the
    app wrote it, and nothing is logged about attribute limits. Only this
    instrumentor's own registry changes, so the other AWS client, the host's
    global propagator, and a later instrument() (which builds a new registry)
    are untouched."""
    import wrapt
    from botocore.endpoint import Endpoint  # type: ignore[import-untyped]

    hook = Endpoint.__dict__.get("prepare_request")
    if isinstance(hook, wrapt.FunctionWrapper) and getattr(hook._self_wrapper, "__self__", None) is instrumentor:
        Endpoint.prepare_request = hook.__wrapped__
    else:
        instrumentor.propagator = _NoPropagation()

    registry = instrumentor.extension_registry
    get_extension = registry.get_extension

    def quiet_get_extension(call_context: Any) -> Any:
        extension = get_extension(call_context)
        if call_context.service in _AWS_MESSAGE_PROPAGATING_SERVICES:
            extension.before_service_call = _skip_before_service_call
        return extension

    registry.get_extension = quiet_get_extension
    uninstrument = instrumentor.uninstrument

    def uninstrument_keeping_request_hooks(**kwargs: Any) -> Any:
        kept = Endpoint.__dict__.get("prepare_request")
        try:
            return uninstrument(**kwargs)
        finally:
            instrumentor.__dict__.pop("uninstrument", None)
            # contrib's uninstrument() unwraps the outermost request hook, and
            # this instrumentor no longer has one: put back what was there.
            setattr(Endpoint, "prepare_request", kept)

    instrumentor.uninstrument = uninstrument_keeping_request_hooks


def _left_to_ddtrace(name: str, ddtrace_owned: set[str]) -> bool:
    if name in _NOT_SPAN_INSTRUMENTATIONS or not ddtrace_owned:
        return False
    if "*" in ddtrace_owned:
        return True
    owners = (name, *_TRANSPORT_BENEATH.get(name, ()))
    return any(_DDTRACE_INTEGRATIONS.get(owner, owner) in ddtrace_owned for owner in owners)


def _ddtrace_instrumented() -> set[str]:
    """Integrations an active ddtrace instruments ("*" when it runs but can't
    say which). ddtrace patches libraries itself, outside OpenTelemetry, so a
    second instrumentor duplicates spans and both inject trace headers."""
    if "ddtrace" not in sys.modules:
        return set()
    try:
        from ddtrace._monkey import _get_patched_modules

        return set(_get_patched_modules())
    except Exception:
        return {"*"} if "ddtrace.bootstrap.sitecustomize" in sys.modules else set()


def _after_ddtrace_patches(run: Callable[[], None], *, site: str, cancelled: Callable[[], bool]) -> None:
    """Run ``run``, which asks ddtrace what it patched, once ddtrace can answer.

    ``ddtrace-run`` imports the next ``sitecustomize`` (``opentelemetry-instrument``'s, which
    starts Struct's zero-code distro) before its post-preload step patches libraries, so until
    that step ddtrace reports nothing patched. Inside that import ``run`` waits for the step,
    which follows the import before any app code, and is skipped if ``cancelled()`` by then
    (the app shut Struct down); everywhere else it runs now."""
    bootstrap = sys.modules.get("ddtrace.bootstrap.sitecustomize")
    register = getattr(sys.modules.get("ddtrace.bootstrap.preload"), "register_post_preload", None)
    if bootstrap is not None and not hasattr(bootstrap, "loaded") and callable(register):

        def deferred() -> None:
            if not cancelled():
                run()

        # Inside ddtrace's bootstrap nothing may escape: not a BaseException, nor a failing log handler.
        register(lambda: _contain_logged(deferred, site=site))
    else:
        _safe(run, site=site)


def _ddtrace_otel_signals() -> tuple[str, ...]:
    """The signals whose global OpenTelemetry provider ddtrace installed (``DD_METRICS_OTEL_ENABLED``
    from ddtrace 3.16, ``DD_LOGS_OTEL_ENABLED`` from 3.13), read from ddtrace's own record of having
    installed it. ddtrace sets a provider only while the global is unset, and OpenTelemetry's globals
    are set once, so that global is ddtrace's. ddtrace is never imported here."""
    flags = (
        ("metrics", "ddtrace.internal.opentelemetry.metrics", "DD_METRICS_PROVIDER_CONFIGURED"),
        ("logs", "ddtrace.internal.opentelemetry.logs", "DD_LOGS_PROVIDER_CONFIGURED"),
    )
    return tuple(name for name, module, flag in flags if getattr(sys.modules.get(module), flag, False) is True)


def _target_installed(entry_point: Any) -> bool:
    from opentelemetry.instrumentation.dependencies import get_dist_dependency_conflicts

    try:
        return get_dist_dependency_conflicts(entry_point.dist) is None
    except Exception:
        return False


def _instrument_one(
    entry_point: Any,
    tracer_provider: TracerProvider,
    meter_provider: Any,
    kwargs: dict[str, Any],
    quiet: bool = False,
) -> bool:
    """Whether Struct turned the instrumentor on."""
    from opentelemetry.instrumentation.dependencies import get_dist_dependency_conflicts

    # Checked before loading: BaseInstrumentor logs a missing target library at
    # ERROR, and the [auto] extra installs instrumentors for absent libraries.
    conflict = get_dist_dependency_conflicts(entry_point.dist)
    if conflict is not None:
        logger.debug("Skipping %s instrumentation: %s", entry_point.name, conflict)
        return False
    instrumentor_class = entry_point.load()
    # Instrumentors are singletons whose constructor resets their config; check
    # the shared instance before re-initializing one the host already owns.
    instrumentor = instrumentor_class.__new__(instrumentor_class)
    if instrumentor.is_instrumented_by_opentelemetry:
        return False
    if entry_point.name == "django" and _django_settings_missing():
        if not _only_launches_the_app():
            _contain_logged(lambda: _warn_once(_DJANGO_SETTINGS_MISSING), site="auto.django_settings_hint")
        return False
    if entry_point.name == "system_metrics":
        instrumentor.__init__(config=_process_metrics_config())
    else:
        instrumentor.__init__()
    instrumentor.instrument(
        skip_dep_check=True,
        tracer_provider=tracer_provider,
        meter_provider=meter_provider,
        **kwargs,
    )
    if entry_point.name == "structlog" and not _guard_structlog_processor(instrumentor_class):
        instrumentor.uninstrument()
        logger.debug("Skipping structlog instrumentation: processor not found")
        return False
    if quiet:
        _quiet_aws_instrumentor(instrumentor)
    logger.info("Auto-instrumented: %s", entry_point.name)
    return True


_DJANGO_SETTINGS_MISSING = (
    "Struct records no Django spans in this process: DJANGO_SETTINGS_MODULE was not set when Struct "
    "started, and turning on Django tracing then would replace the app's settings with empty ones. "
    "Set DJANGO_SETTINGS_MODULE in the process environment before the app starts. If this app "
    "doesn't use Django, add django to OTEL_PYTHON_DISABLED_INSTRUMENTATIONS to stop this warning."
)


def _django_settings_missing() -> bool:
    """Whether Django has no settings yet. OpenTelemetry's Django instrumentor reads them when it is
    turned on and, without them, configures Django with empty settings, which the app's own then
    can't replace. Django's generated manage.py and wsgi.py name the settings module only once the
    app runs, after a zero-code start or an early init(). Django is never imported here."""
    if os.environ.get("DJANGO_SETTINGS_MODULE"):
        return False
    conf = sys.modules.get("django.conf")
    return conf is None or not conf.settings.configured


def _only_launches_the_app() -> bool:
    """Whether this process is ``ddtrace-run`` or the first of an auto-reloading development
    server's two. Neither answers requests, and Struct starts, and decides about Django, again in
    the process that does.

    ``ddtrace-run`` runs the app's command in its own place, and there ddtrace may trace Django. The
    development server, Django's own or django-extensions', starts a second process, and there
    manage.py has named the settings module, so Struct traces Django."""
    # As typed: in a zero-code start, sys.argv has "-m" but not yet the name of the module.
    program, *arguments = sys.orig_argv[-len(sys.argv) :] or [""]
    program = os.path.basename(program)
    return program == "ddtrace-run" or (
        # Gunicorn's first argument is the app's module, which can be called runserver too.
        (program.endswith(".py") or program in ("django-admin", "django"))
        and arguments[:1] in (["runserver"], ["runserver_plus"])
        and "--noreload" not in arguments
        and "true" not in (os.environ.get("RUN_MAIN"), os.environ.get("WERKZEUG_RUN_MAIN"))
    )


@functools.lru_cache(maxsize=None)
def _warn_once(text: str) -> None:
    """``warnings.warn(text, UserWarning)``, but once per process and straight to stderr's file.

    Python prints a warning through ``sys.stderr``'s buffer, which keeps text that the file refuses,
    on a full disk for example, and tries it again as the process ends. If the file refuses it then
    too, the process exits with status 120 instead of the app's own. The app's warning filters, its
    ``warnings.showwarning`` hook and a stream it put in ``sys.stderr`` still decide what happens to
    the warning."""
    line = sys._getframe().f_lineno
    action = _warning_action(text, line)
    if action == "ignore":
        return
    if action == "error":
        raise UserWarning(text)
    stderr = sys.stderr
    file = getattr(stderr, "buffer", None)
    file = getattr(file, "raw", file)
    if (
        type(stderr) is io.TextIOWrapper
        and isinstance(file, io.FileIO)
        and warnings.showwarning is getattr(warnings, "_showwarning_orig", None)
        # An encoding such as UTF-16 marks where the text starts. Only the stream knows if it has done so.
        and codecs.getincrementalencoder(stderr.encoding)().getstate() == 0
    ):
        shown = io.StringIO()
        warnings.showwarning(UserWarning(text), UserWarning, __file__, line, shown, "")
        _write_or_move_on(file, shown.getvalue().encode(stderr.encoding, "backslashreplace"))
    else:
        warnings.showwarning(UserWarning(text), UserWarning, __file__, line, None, "")


def _warning_action(text: str, line: int) -> str:
    """What the app's warning filters do with a UserWarning of ``text`` from ``line`` of this module."""
    # Python 3.14 can keep filters per thread or task.
    filters: Any = getattr(warnings, "_get_filters", lambda: warnings.filters)()
    for action, message, category, module, only_line in filters:
        if (
            issubclass(UserWarning, category)
            and (message is None or message.match(text))
            and (module is None or module.match(__name__))
            and only_line in (0, line)
        ):
            return action
    return "default"


def _write_or_move_on(file: io.FileIO, data: bytes) -> None:
    """Write ``data`` from a thread of its own, and wait a second at most for it: a full pipe or socket
    holds up a write until its reader reads again, which may be never."""

    def write() -> None:
        if hasattr(select, "poll"):
            # Give up if the reader has gone, or if there is no room before the app goes on: it can then
            # close the file and open another one under the same number.
            poll = select.poll()
            poll.register(file, select.POLLOUT)
            ready = poll.poll(500)
            if not ready or ready[0][1] & (select.POLLERR | select.POLLHUP):
                return
        if not hasattr(signal, "sigtimedwait"):  # macOS and Windows
            file.write(data)
            return
        # The write can still send a signal, such as SIGPIPE if the reader leaves now. Hold it back in
        # this thread: an app that restored the signal's default action would end or stop there.
        signals = {signal.SIGPIPE, signal.SIGTTOU, signal.SIGXFSZ}
        before = signal.pthread_sigmask(signal.SIG_BLOCK, signals)
        try:
            file.write(data)
        finally:
            signal.sigtimedwait(signals, 0)
            signal.pthread_sigmask(signal.SIG_SETMASK, before)

    worker = threading.Thread(
        target=lambda: _contain_logged(write, site="auto.django_settings_hint"),
        name="struct-sdk-warning",
        daemon=True,
    )
    worker.start()
    worker.join(1)


def _guard_structlog_processor(instrumentor_class: Any) -> bool:
    """The contrib processor emits inside the app's structlog call unguarded,
    and also emits events structlog then hands to stdlib logging, which the
    logging bridge already exports."""
    try:
        from opentelemetry.instrumentation.structlog import _STRUCTLOG_RESERVED_KEYS
    except ImportError:
        return False
    processor = getattr(instrumentor_class, "_processor", None)
    if processor is None:
        return False
    contrib_class = type(processor)

    class _GuardedStructlogProcessor(contrib_class):  # type: ignore[valid-type, misc]
        def __call__(self, wrapped: Any, method_name: str, event_dict: Any) -> Any:
            if not isinstance(wrapped, logging.Logger):

                def emit() -> None:
                    if _from_export_path(getattr(wrapped, "name", "") or ""):
                        return
                    fields = {
                        k: v if k in _STRUCTLOG_RESERVED_KEYS else _attribute_value(v)
                        for k, v in event_dict.items()
                    }
                    contrib_class.__call__(self, wrapped, method_name, fields)

                _safe(emit, site="auto.structlog.emit")
            return event_dict

    # Swapped in place: the instrumentor re-inserts this same instance whenever
    # the app calls structlog.configure() later.
    processor.__class__ = _GuardedStructlogProcessor
    return True


_ATTRIBUTE_SCALARS = (bool, str, int, float)


def _attribute_value(value: Any) -> Any:
    """A log attribute value every supported OpenTelemetry SDK accepts silently.
    The SDK converts or drops other values itself but logs a WARNING into the
    host's logs for each one, on every call: newer releases for non-primitive
    types (UUIDs, datetimes), older ones for None, bytes, mixed-type sequences
    and mappings. None and bytes export as their str()."""
    if isinstance(value, _ATTRIBUTE_SCALARS):
        return value
    if isinstance(value, (list, tuple)) and all(
        isinstance(v, _ATTRIBUTE_SCALARS) and type(v) is type(value[0]) for v in value
    ):
        return value
    if isinstance(value, (Mapping, list, tuple)):
        try:
            return json.dumps(value, default=str)
        except (TypeError, ValueError):
            pass
    return str(value)


_LOG_RECORD_FIELDS = frozenset(vars(logging.LogRecord("", 0, "", 0, "", (), None))) | {
    "message",
    "asctime",
}


def _with_attribute_safe_extras(record: logging.LogRecord) -> logging.LogRecord:
    """A copy with exportable extras and body, so the host's other handlers
    keep seeing the original values."""
    changed = {
        key: converted
        for key, value in vars(record).items()
        if key not in _LOG_RECORD_FIELDS
        and not isinstance(value, _ATTRIBUTE_SCALARS)
        and (converted := _attribute_value(value)) is not value
    }
    if not isinstance(record.msg, str) and (body := _body_value(record.msg)) is not record.msg:
        changed["msg"] = body
    if not changed:
        return record
    clean = copy.copy(record)
    clean.__dict__.update(changed)
    return clean


def _process_metrics_config() -> dict[str, Any]:
    """Process and interpreter metrics only; host-wide system.* series are
    per-CPU/per-device and belong to infrastructure monitoring."""
    from opentelemetry.instrumentation.system_metrics import _DEFAULT_CONFIG

    config = {
        k: v for k, v in _DEFAULT_CONFIG.items() if k.startswith(("process.", "cpython."))
    }
    # Newer releases emit each process metric under both its current name and
    # the deprecated process.runtime.* name.
    if any(k.startswith("process.") and not k.startswith("process.runtime.") for k in config):
        config = {k: v for k, v in config.items() if not k.startswith("process.runtime.")}
    return config


def _instrument_azure_sdk() -> None:
    try:
        from azure.core.settings import settings
        from azure.core.tracing.ext.opentelemetry_span import OpenTelemetrySpan
    except ImportError:
        return
    if settings.tracing_implementation() is None:
        settings.tracing_implementation = OpenTelemetrySpan


def _from_export_path(logger_name: str) -> bool:
    """Records from the SDK, OpenTelemetry, or the export thread must not be
    exported again, or a failing export feeds itself."""
    return logger_name.startswith(("opentelemetry", "struct_sdk")) or bool(
        context.get_value(_SUPPRESS_INSTRUMENTATION_KEY)
    )


class _ExportPathFilter(logging.Filter):
    def filter(self, record: logging.LogRecord) -> bool:
        return not _from_export_path(record.name)


class _GuardedLogHandler(logging.Handler):
    """Caller-thread OTel translation with isolated, background export."""

    def __init__(self, inner: logging.Handler) -> None:
        super().__init__()
        self._inner = inner
        self.addFilter(_ExportPathFilter())
        from struct_sdk._observations.native_events import ddtrace_reader

        # A request ddtrace traces has no OpenTelemetry span when Struct left its framework to
        # ddtrace; its records carry ddtrace's IDs, read as Observation events read them.
        self._ddtrace_ids = ddtrace_reader()

    def createLock(self) -> None:
        # emit only enqueues. A Temporal async interrupt must not strand the
        # stdlib handler lock, blocking every later application log call.
        self.lock = None

    def handle(self, record: logging.LogRecord) -> Any:
        # Handler.handle takes the lock itself, and from Python 3.13 with no
        # check for None, so it would raise into the app's logging call.
        rv = self.filter(record)
        if isinstance(rv, logging.LogRecord):
            record = rv
        if rv:
            self.emit(record)
        return rv

    def emit(self, record: logging.LogRecord) -> None:
        _contain_logged(lambda: self._emit(_with_attribute_safe_extras(record)), site="auto.logging.emit")

    def _emit(self, record: logging.LogRecord) -> None:
        ddtrace_context = self._ddtrace_context()
        if ddtrace_context is None:
            self._inner.emit(record)
            return
        # Attached and detached within this call, so the translation reads it as the ambient span.
        token = context.attach(ddtrace_context)
        try:
            self._inner.emit(record)
        finally:
            context.detach(token)

    def _ddtrace_context(self) -> Optional[Context]:
        """ddtrace's current span, or the context it continued, as an OpenTelemetry context, when no
        OpenTelemetry span is current."""
        read = self._ddtrace_ids
        if read is None or trace.get_current_span().get_span_context().is_valid:
            return None
        try:
            trace_id, span_id, flags = read()
        except Exception:
            # The record still goes out, without IDs, even if a diagnostic handler fails too.
            try:
                _suppressed("auto.logging.ddtrace_ids")
            except BaseException:  # noqa: BLE001
                pass
            return None
        if not trace_id or not span_id:
            return None
        span_context = SpanContext(trace_id, span_id, is_remote=False, trace_flags=TraceFlags(flags))
        return trace.set_span_in_context(NonRecordingSpan(span_context))

    def flush(self) -> None:
        # logging.shutdown() also runs during dictConfig/fileConfig. The SDK's
        # bounded shutdown owns provider flushing, never a logging config call.
        pass


class _GuardedLogBridge(_GuardedLogHandler):
    """Root bridge that also preserves Python's implicit console behavior."""

    def handle(self, record: logging.LogRecord) -> Any:
        try:
            last_resort = logging.lastResort
            if last_resort is not None and record.levelno >= last_resort.level:
                self._print_like_python_without_us(record, last_resort)
        except Exception:
            _suppressed("auto.logging.last_resort")
        return super().handle(record)

    def _print_like_python_without_us(self, record: logging.LogRecord, last_resort: logging.Handler) -> None:
        # Logger.callHandlers counts the bridge as a handler, which would hide
        # lastResort. Module-level calls configure their console BEFORE level
        # filtering in _keep_through_logging_config; a Logger call itself does
        # not configure anything, including when that Logger is the root.
        current: Optional[logging.Logger] = logging.getLogger(record.name)
        while current is not None:
            if any(h is not self for h in current.handlers):
                return
            current = current.parent if current.propagate else None
        last_resort.handle(record)


def _shut_down_within(processor: Any, budget_seconds: float) -> None:
    """The host provider's own exit hook shuts down the processors Struct added
    to it, after Struct's bounded shutdown, without a time limit; an export
    retrying a slow endpoint would hold the host's process exit."""
    worker = threading.Thread(
        target=lambda: _safe(processor.shutdown, site="auto.host_processor.shutdown"),
        name="struct-sdk-host-processor-shutdown",
        daemon=True,
    )
    worker.start()
    worker.join(budget_seconds)


def _add_to_host(add: Callable[[Any], None], processor: Any) -> None:
    """Hand an exporting processor to a host provider. Its worker is already running, so one the
    host refused is closed here, within the processor's budget: nothing else will."""
    try:
        add(processor)
    except Exception:
        processor.shutdown()
        raise


class _HostAttachedSpanProcessor(SpanProcessor):
    """Struct's span processor on a host TracerProvider, whose own processor
    chain does not isolate faults: anything raised here would reach the
    customer's span calls."""

    def __init__(
        self,
        inner: SpanProcessor,
        budget_seconds: float,
        *,
        watch_loop: Optional[Callable[[], None]] = None,
        exports: bool = False,
    ) -> None:
        self._inner = inner
        self.exports = exports  # False for the processors that only enrich the host's spans
        self._budget_seconds = budget_seconds
        # Lets the event-loop delay probe find the loops the host's spans run on.
        self._watch_loop = watch_loop
        self._inner_on_ending = getattr(inner, "_on_ending", None)

    # These run inside every host span's start and end, so each calls its hook
    # directly, with _safe's containment inline instead of a closure per call.
    def on_start(self, span: Any, parent_context: Any = None) -> None:
        try:
            self._inner.on_start(span, parent_context=parent_context)
        except Exception:
            _suppressed("auto.host_spans.on_start")
        if self._watch_loop is not None:
            try:
                self._watch_loop()
            except Exception:
                _suppressed("auto.host_spans.watch_loop")

    def _on_ending(self, span: Any) -> None:
        if self._inner_on_ending is None:
            return
        try:
            self._inner_on_ending(span)
        except Exception:
            _suppressed("auto.host_spans.on_ending")

    def on_end(self, span: Any) -> None:
        try:
            self._inner.on_end(span)
        except Exception:
            _suppressed("auto.host_spans.on_end")

    def shutdown(self) -> None:
        _shut_down_within(self._inner, self._budget_seconds)

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        flushed = False

        def flush() -> None:
            nonlocal flushed
            flushed = self._inner.force_flush(timeout_millis)

        _contain_logged(flush, site="auto.host_spans.force_flush")
        return flushed


class _ExportPathFilteringLogProcessor(LogRecordProcessor):
    """Struct's processor on a host LoggerProvider: drops export-path records
    and never raises into the host's logging call."""

    def __init__(self, inner: LogRecordProcessor, budget_seconds: float) -> None:
        self._inner = inner
        self._budget_seconds = budget_seconds

    def _skip(self, record: Any) -> bool:
        scope = getattr(record, "instrumentation_scope", None)
        return _from_export_path(getattr(scope, "name", "") or "")

    def on_emit(self, log_record: Any) -> None:
        if not self._skip(log_record):
            try:
                self._inner.on_emit(log_record)
            except Exception:
                _suppressed("auto.host_logs.on_emit")

    # opentelemetry-sdk releases before on_emit call emit(log_data).
    def emit(self, log_data: Any) -> None:
        if not self._skip(log_data):
            _safe(lambda: self._inner.emit(log_data), site="auto.host_logs.emit")  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]

    def shutdown(self, timeout_millis: float = 30_000, **_kwargs: Any) -> None:
        _shut_down_within(self._inner, min(self._budget_seconds, max(0, timeout_millis) / 1000))

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        flushed = False

        def flush() -> None:
            nonlocal flushed
            flushed = self._inner.force_flush(timeout_millis)

        _contain_logged(flush, site="auto.host_logs.force_flush")
        return flushed


def _stacklevel_past_wrapper(stacklevel: Any) -> Any:
    """The stacklevel that names the same frame once one wrapper frame sits between
    the caller and a module-level logging function.

    3.11+ steps over logging's own frames and counts the rest, so the wrapper is one
    more level. 3.10 counts every frame from the module-level function, then skips
    logging's frames: level 1 lands on the wrapper unless it steps twice, and every
    higher level needs one more step for the wrapper.
    """
    if not isinstance(stacklevel, int):
        return stacklevel
    if sys.version_info >= (3, 11):
        return stacklevel + 1
    return max(stacklevel, 2) + 1


def _keep_through_logging_config(handler: logging.Handler) -> Callable[[], None]:
    """basicConfig() configures nothing while the root logger has a handler, and
    dictConfig(), fileConfig() and basicConfig(force=True) remove the root's
    handlers. Hide the bridge during each call, as contrib's logging handler
    does. Returns the undo, which shutdown runs."""
    import logging.config

    def hidden_during(configure: Callable[..., Any]) -> Callable[..., Any]:
        @functools.wraps(configure)
        def configure_without_bridge(*args: Any, **kwargs: Any) -> Any:
            # The same reentrant lock basicConfig/dictConfig use: removing the
            # bridge, configuring, and restoring it are one configuration step.
            with logging._lock:  # type: ignore[attr-defined]  # CPython's configuration RLock.  # ty: ignore[missing-attribute]
                root = logging.getLogger()
                hidden = handler in root.handlers
                if hidden:
                    root.removeHandler(handler)
                try:
                    return configure(*args, **kwargs)
                finally:
                    if hidden and handler not in root.handlers:
                        root.addHandler(handler)

        return configure_without_bridge

    def configure_before_filtering(log: Callable[..., Any]) -> Callable[..., Any]:
        @functools.wraps(log)
        def log_with_implicit_config(*args: Any, **kwargs: Any) -> Any:
            if logging.getLogger().handlers == [handler]:
                # Delegate console creation to Python, which serializes it and
                # rechecks for an existing handler under its configuration lock.
                logging.basicConfig()
            # This wrapper is outside logging.py, so account for its frame.
            kwargs["stacklevel"] = _stacklevel_past_wrapper(kwargs.get("stacklevel", 1))
            return log(*args, **kwargs)

        return log_with_implicit_config

    patched = []
    for module, name in (
        (logging, "basicConfig"),
        (logging.config, "dictConfig"),
        (logging.config, "fileConfig"),
    ):
        original = getattr(module, name)
        wrapper = hidden_during(original)
        setattr(module, name, wrapper)
        patched.append((module, name, original, wrapper))

    for name in _LOGGING_MODULE_FUNCTIONS:
        original = getattr(logging, name)
        wrapper = configure_before_filtering(original)
        setattr(logging, name, wrapper)
        patched.append((logging, name, original, wrapper))

    def restore() -> None:
        for module, name, original, wrapper in patched:
            if getattr(module, name) is wrapper:
                setattr(module, name, original)

    return restore


def _logging_handler(logger_provider: LoggerProvider, *, root_bridge: bool = False) -> logging.Handler:
    handler: logging.Handler
    try:
        from opentelemetry.instrumentation.logging.handler import LoggingHandler

        provider = (
            _otel_logs.bridge_provider(logger_provider, _StructBatchLogRecordProcessor)
            if root_bridge else logger_provider
        )
        handler = LoggingHandler(logger_provider=provider, log_code_attributes=True)
    except ImportError:
        handler = _otel_logs.sdk_logging_handler(logger_provider)
    # Also registered with logging.shutdown(); older releases flush synchronously
    # with a 30 s default.
    handler.flush = lambda: None  # type: ignore[method-assign]
    return _GuardedLogBridge(handler) if root_bridge else _GuardedLogHandler(handler)


def _bridge_logging(logger_provider: LoggerProvider) -> logging.Handler:
    bridge = _logging_handler(logger_provider, root_bridge=True)
    logging.getLogger().addHandler(bridge)
    return bridge
