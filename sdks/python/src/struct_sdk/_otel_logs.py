"""OpenTelemetry's logs API, SDK and OTLP exporter, from where the installed release keeps them.

OpenTelemetry 1.46.0 moved both out of ``opentelemetry._logs`` and
``opentelemetry.sdk._logs``, which it keeps as deprecated aliases, and removed
``LogExportResult``, ``LogExporter`` and the SDK's ``LoggingHandler``. Older
releases have only the private modules, and only from 1.39 ``LogRecordExportResult``.
Older OTLP exporters keep ``OTLPLogExporter`` in the private ``_log_exporter`` module.
The exporter's request-size check exists only in the private ``_common`` module (1.45 and later),
and releases before 1.46 keep OpenTelemetry's log encoder in the private ``_log_encoder`` module.

This is the only SDK module that imports private OpenTelemetry modules;
``tests/test_private_otel_imports.py`` fails on any other.
"""

import logging
import warnings
from typing import TYPE_CHECKING, Any

from opentelemetry.context import Context
from opentelemetry.sdk.version import __version__ as sdk_version

if TYPE_CHECKING:
    from opentelemetry import _logs as api
    from opentelemetry.exporter.otlp.proto.http._log_exporter import OTLPLogExporter
    from opentelemetry.sdk._logs import LoggerProvider, LogRecordProcessor, ReadableLogRecord
    from opentelemetry.sdk._logs.export import (
        BatchLogRecordProcessor,
        LogRecordExportResult,
    )
else:
    # OpenTelemetry's logs SDK detects a resource while it's imported, and warns about a wrong pair
    # in OTEL_RESOURCE_ATTRIBUTES. An error in the host's log handlers would then fail the host's
    # import of Struct, so that warning waits for init(), which detects the resource again.
    _resources_logger = logging.getLogger("opentelemetry.sdk.resources")
    _was_disabled, _resources_logger.disabled = _resources_logger.disabled, True
    try:
        try:
            from opentelemetry.exporter.otlp.proto.http.log_exporter import OTLPLogExporter
        except ImportError:
            from opentelemetry.exporter.otlp.proto.http._log_exporter import OTLPLogExporter
    finally:
        _resources_logger.disabled = _was_disabled

    try:
        from opentelemetry import logs as api
    except ImportError:
        from opentelemetry import _logs as api

    try:
        from opentelemetry.sdk.logs import LoggerProvider, LogRecordProcessor, ReadableLogRecord
        from opentelemetry.sdk.logs.export import (
            BatchLogRecordProcessor,
            LogRecordExportResult,
        )
    except ImportError:
        from opentelemetry.sdk._logs import LoggerProvider, LogRecordProcessor
        from opentelemetry.sdk._logs.export import BatchLogRecordProcessor

        try:
            from opentelemetry.sdk._logs import ReadableLogRecord
        except ImportError:
            ReadableLogRecord = None

        try:
            from opentelemetry.sdk._logs.export import LogRecordExportResult
        except ImportError:
            from opentelemetry.sdk._logs.export import (
                LogExportResult as LogRecordExportResult,
            )

# What the OTLP HTTP exporter's ``export`` uses after encoding, which Struct's natively encoded
# exports apply as it does: the request-size check and its error, and OpenTelemetry's encoders for
# a batch the native encoder refuses. Exporter releases before 1.45 lack the check, and keep
# OpenTelemetry's own ``export``.
try:
    try:
        from opentelemetry.exporter.otlp.proto.common.log_encoder import encode_logs  # type: ignore[import-not-found]  # ty: ignore[import-not-found]
    except ImportError:
        from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs
    from opentelemetry.exporter.otlp.proto.common.trace_encoder import encode_spans
    from opentelemetry.exporter.otlp.proto.http._common import (
        RequestPayloadTooLargeError,
    )
    from opentelemetry.exporter.otlp.proto.http._common import (
        _is_request_too_large as is_request_too_large,
    )
except ImportError:
    encode_logs = encode_spans = is_request_too_large = None  # type: ignore[assignment]
    RequestPayloadTooLargeError = ValueError  # type: ignore[assignment,misc]

LogRecord = api.LogRecord
SeverityNumber = api.SeverityNumber


class _BridgeLogger:
    """Only contrib's handler hands us a fresh, private API record. A single
    Struct processor can take ownership of it without a writable record and
    a second, shallow copy. Leave limits and non-scalar conversion to OTel."""

    def __init__(self, logger: Any, processor: Any) -> None:
        self._logger = logger
        self._processor = processor

    def emit(self, record: Any) -> None:
        logger = self._logger
        if not logger._logger_config.is_enabled:
            return
        limits = logger._log_record_limits
        attributes = record.attributes
        if (
            logger._multi_log_record_processor._log_record_processors != (self._processor,)
            or record.exception is not None
            or type(attributes) is not dict
            or limits.max_log_record_attribute_length is not None
            or (limits.max_log_record_attributes is not None and len(attributes) > limits.max_log_record_attributes)
        ):
            return logger.emit(record)
        for key, value in attributes.items():
            if type(key) is not str or not key or type(value) not in (str, int, float, bool):
                return logger.emit(record)
        logger._logger_metrics.emit_log()
        record.context = Context()
        self._processor.enqueue_translated(
            ReadableLogRecord(record, logger.resource, logger.instrumentation_scope, limits)
        )


class _BridgeProvider:
    """A one-entry cache local to the root handler, never the global provider."""

    def __init__(self, provider: LoggerProvider, processor: Any) -> None:
        self._provider = provider
        self._processor = processor
        self._last: tuple[str, _BridgeLogger] | None = None

    def get_logger(self, name: str, *args: Any, **kwargs: Any) -> Any:
        last = self._last
        if last is not None and last[0] == name:
            return last[1]
        original: Any = self._provider.get_logger(name, *args, **kwargs)
        if not all(hasattr(original, field) for field in (
            "_logger_config", "_log_record_limits", "_logger_metrics", "_multi_log_record_processor",
        )):
            return original
        logger = _BridgeLogger(original, self._processor)
        self._last = (name, logger)
        return logger


def bridge_provider(provider: Any, processor_type: type) -> Any:
    """Use the private batch layout only on the SDK series verified against it."""
    if (
        sdk_version.startswith(("1.45.", "1.46."))
        and ReadableLogRecord is not None
        and type(provider) is LoggerProvider
        and not getattr(provider, "_disabled", True)
    ):
        group = getattr(provider, "_multi_log_record_processor", None)
        processors = getattr(group, "_log_record_processors", ())
        if len(processors) == 1 and type(processors[0]) is processor_type and hasattr(processors[0], "_batch_processor"):
            return _BridgeProvider(provider, processors[0])
    return provider


def sdk_logging_handler(logger_provider: LoggerProvider) -> logging.Handler:
    """The SDK's own logging handler, for instrumentation-logging releases without one.

    OpenTelemetry 1.46.0 removed it, so it is imported only when called.
    """
    from opentelemetry.sdk._logs import LoggingHandler

    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)
        return LoggingHandler(logger_provider=logger_provider)


__all__ = [
    "BatchLogRecordProcessor",
    "LogRecord",
    "LogRecordExportResult",
    "LogRecordProcessor",
    "LoggerProvider",
    "OTLPLogExporter",
    "SeverityNumber",
    "api",
    "bridge_provider",
    "sdk_logging_handler",
]
