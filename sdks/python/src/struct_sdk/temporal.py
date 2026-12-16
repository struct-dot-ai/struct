"""Temporal SDK telemetry routed to Struct (install ``struct-sdk[temporal]``).

Usage::

    from temporalio.client import Client
    from temporalio.runtime import Runtime
    from struct_sdk import struct, temporal

    struct.init(ingest_key="pk-...", service_name="billing-worker")
    runtime = Runtime(telemetry=temporal.telemetry_config())
    client = await Client.connect(
        "temporal:7233",
        runtime=runtime,
        interceptors=[temporal.tracing_interceptor()],
    )

Core metrics (task slots, schedule-to-start latency, poll results, sticky
cache, ...) go to Struct's ingest; workflow and activity spans use the provider
Struct's GenAI spans use. Core's own
log lines (WARN and above from Temporal's crates, ERROR from others) go to the
Python logger ``temporalio.core`` instead of the console, so they follow the
app's logging setup: its levels, handlers and propagation. They reach Struct
through whatever log bridge is connected to it: Struct's on the root logger where
Struct owns logs, the host's where the host owns them.
"""

from __future__ import annotations

import logging
from datetime import timedelta
from typing import TYPE_CHECKING, Mapping, Optional

from opentelemetry import trace

if TYPE_CHECKING:
    from temporalio.contrib.opentelemetry import TracingInterceptor
    from temporalio.runtime import LoggingConfig, TelemetryConfig

    from struct_sdk.core import StructSDK


# Core writes every failed metric export to the console: at WARN under the
# first target, or at ERROR under the second in older releases. An unreachable
# Struct ingest is already handled; other Core logs keep Temporal's defaults.
_CORE_METRIC_EXPORT_LOG_TARGETS = (
    "temporalio_common::telemetry::otel::metric_export",
    "temporal_sdk_core::telemetry::otel",
)


CORE_LOGGER = "temporalio.core"


class _CoreLogFields(logging.Filter):
    """Forwarded Core records carry Core's own log object as ``temporal_log``.
    A handler that exports record attributes, OpenTelemetry's for one, cannot
    encode it and warns on every record. Its target and fields are already
    in the message, so the object is dropped."""

    def filter(self, record: logging.LogRecord) -> bool:
        record.__dict__.pop("temporal_log", None)
        return True


_CORE_LOG_FIELDS = _CoreLogFields()


def _core_logger(logger: Optional[logging.Logger]) -> logging.Logger:
    core_logger = logger if logger is not None else logging.getLogger(CORE_LOGGER)
    if _CORE_LOG_FIELDS not in core_logger.filters:
        core_logger.addFilter(_CORE_LOG_FIELDS)
    return core_logger


def logging_config(
    *, forward_core_logs: bool = True, core_logger: Optional[logging.Logger] = None
) -> "LoggingConfig":
    """Core's logging for a ``TelemetryConfig`` you build yourself.

    Temporal's default levels (WARN from Temporal's crates, ERROR from others),
    with failed metric exports off. By default the other lines go to
    ``core_logger`` (the Python logger ``temporalio.core``) instead of Core's
    console, under that logger's own name, with the target at the start of the
    message and without Core's ``temporal_log`` object; ``forward_core_logs=False``
    keeps the console. ``telemetry_config()`` uses this.
    """
    from temporalio.runtime import LogForwardingConfig, LoggingConfig

    default_filter = LoggingConfig.default.filter
    log_filter = ",".join(
        [
            default_filter if isinstance(default_filter, str) else default_filter.formatted(),
            *(f"{target}=off" for target in _CORE_METRIC_EXPORT_LOG_TARGETS),
        ]
    )
    # The record keeps its logger's name (the target is in the message):
    # handlers and logging's own fallback look a record's logger up by name.
    forwarding = (
        LogForwardingConfig(logger=_core_logger(core_logger), append_target_to_name=False)
        if forward_core_logs
        else None
    )
    return LoggingConfig(filter=log_filter, forwarding=forwarding)


def _resolve(sdk: Optional["StructSDK"]) -> "StructSDK":
    if sdk is not None:
        return sdk
    from struct_sdk import struct

    return struct


def telemetry_config(
    *,
    global_tags: Optional[Mapping[str, str]] = None,
    metric_periodicity: timedelta = timedelta(seconds=60),
    forward_core_logs: bool = True,
    core_logger: Optional[logging.Logger] = None,
    sdk: Optional["StructSDK"] = None,
) -> "TelemetryConfig":
    """Temporal Core telemetry that exports metrics to Struct.

    Pass to ``temporalio.runtime.Runtime(telemetry=...)`` before creating
    clients. ``global_tags`` become resource attributes on every series (use
    them for replica identity). Core's logging keeps Temporal's default levels
    (WARN from Temporal's crates, ERROR from others), except that failed metric
    exports stay off. By default Core's other lines go to ``core_logger`` (the
    Python logger ``temporalio.core``; the message starts with ``[sdk_core::<target>]``)
    instead of the console; ``forward_core_logs=False`` keeps them on the console.
    Before ``struct.init()`` succeeds, metrics stay off.
    """
    from temporalio.runtime import (
        OpenTelemetryConfig,
        OpenTelemetryMetricTemporality,
        TelemetryConfig,
    )

    sdk = _resolve(sdk)
    if not sdk._initialized or sdk._tracer_provider is None:
        return TelemetryConfig()
    instance_id = str(sdk._tracer_provider.resource.attributes.get("service.instance.id", ""))
    # A caller's environment under either key fills the other, and an empty one counts as missing,
    # as in OTEL_RESOURCE_ATTRIBUTES at init(): a default beside it would become the value conditions read.
    environment_keys = ("deployment.environment.name", "deployment.environment")
    tags = {key: value for key, value in (global_tags or {}).items() if value or key not in environment_keys}
    environment = tags.get(environment_keys[0]) or tags.get(environment_keys[1]) or sdk._environment
    return TelemetryConfig(
        logging=logging_config(forward_core_logs=forward_core_logs, core_logger=core_logger),
        metrics=OpenTelemetryConfig(
            url=f"{sdk._endpoint.rstrip('/')}/v1/metrics",
            headers={"x-struct-ingest-key": sdk._ingest_key},
            http=True,
            metric_periodicity=metric_periodicity,
            metric_temporality=OpenTelemetryMetricTemporality.DELTA,
            durations_as_seconds=True,
        ),
        global_tags={
            "service.name": sdk._service_name,
            "deployment.environment": environment,
            "deployment.environment.name": environment,
            "service.instance.id": instance_id,
            **tags,
        },
        attach_service_name=False,
    )


def tracing_interceptor(
    *,
    always_create_workflow_spans: bool = False,
    sdk: Optional["StructSDK"] = None,
) -> "TracingInterceptor":
    """Temporal client/worker interceptor that traces workflows and activities
    on the provider Struct's GenAI spans use. Before ``struct.init()`` succeeds it
    traces nothing."""
    from temporalio.contrib.opentelemetry import TracingInterceptor

    sdk = _resolve(sdk)
    tracer = sdk.get_tracer("temporalio") if sdk._initialized else trace.NoOpTracer()
    return TracingInterceptor(
        tracer, always_create_workflow_spans=always_create_workflow_spans
    )
