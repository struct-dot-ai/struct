"""Keeps an error in the app's own logging out of Struct's work.

The app's log handlers and filters run inside every message Struct logs, and inside those that
OpenTelemetry and urllib3 log while Struct works. Struct logs through ``own_logger``, and
``contain`` puts a filter on a logger of the other two.

Nothing of Struct's, OpenTelemetry's or urllib3's is imported here: OpenTelemetry already logs while
it is being imported.
"""

from __future__ import annotations

import contextlib
import contextvars
import logging
from collections.abc import Generator
from typing import Any, Optional, cast

# None outside Struct's own work: its import, start, exports, collections, polls and shutdown.
# Inside it, whether OpenTelemetry's records about it move to DEBUG under struct_sdk (True) or stay
# in the app's logs (False).
in_struct_export: contextvars.ContextVar[Optional[bool]] = contextvars.ContextVar(
    "struct_sdk_in_struct_export", default=None
)

# Not empty while OpenTelemetry detects a resource for Struct. It does that on threads of its own,
# which don't get the context variable.
_detecting: set[object] = set()
_DETECTION_LOGGER = "opentelemetry.sdk.resources"

# Where OpenTelemetry's batch processors report a full queue, by release.
_BATCH_PROCESSOR_LOGGERS = (
    "opentelemetry.sdk._shared_internal",
    "opentelemetry.sdk.trace.export",
    "opentelemetry.sdk._logs._internal.export",
    "opentelemetry.sdk.logs._internal.export",
)
# Where the metrics SDK reports a collection: a callback that raised, a reader
# shut down twice or never registered.
_METRICS_SDK_LOGGERS = "opentelemetry.sdk.metrics"


def _part_of_logging(function: Any) -> Any:
    """Give ``function``'s frame the file name of Python's logging, in tracebacks too. The frame sits
    between the code that logged and the app's handlers. Python finds that code by skipping logging's
    own frames, and so do handlers that look for it themselves, such as the one in loguru's guide."""
    with contextlib.suppress(Exception):  # Nuitka, for one, lets nobody replace a function's code.
        function.__code__ = function.__code__.replace(co_filename=logging.addLevelName.__code__.co_filename)
    return function


def _contained(method: str) -> Any:
    @_part_of_logging
    def log(self: _OwnLogger, *args: Any, **kwargs: Any) -> None:
        try:
            getattr(self._logger, method)(*args, **kwargs)
        except Exception:  # A report would go to the same handlers.
            pass

    return log


class _OwnLogger:
    """Stands in for one of Struct's loggers, which stays as the app set it up. Logging through it
    raises no ordinary exception, whatever part of the app's logging fails."""

    def __init__(self, name: str) -> None:
        self._logger = logging.getLogger(name)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._logger, name)

    debug, info, warning, error, exception, critical, log = map(
        _contained, ("debug", "info", "warning", "error", "exception", "critical", "log")
    )


def own_logger(name: str) -> logging.Logger:
    """The logger every module of Struct's logs through."""
    return cast(logging.Logger, _OwnLogger(name))


_logger = own_logger("struct_sdk")


class _StructExportDiagnostics(logging.Filter):
    """The first filter on one of OpenTelemetry's or urllib3's loggers. Outside Struct's work every
    record passes. Inside it, this filter runs what comes next itself, the app's filters and
    handlers, so that an error in one ends here and not in the work that logged.

    Struct's exporters log retries at WARNING and dropped batches at ERROR into the host's logs, and
    OpenTelemetry's metrics SDK logs an ERROR for a host callback that raises while Struct's reader
    collects. Those faults are already handled, so records from Struct's own export and collection
    activity move to DEBUG under struct_sdk; records from the host's own exporters and readers pass
    through."""

    def __init__(self, source: logging.Logger) -> None:
        super().__init__()
        self._source = source  # A record's name can be another: the app's record factory sets it.
        self._moved_as: Optional[str] = None
        if source.name.startswith(_METRICS_SDK_LOGGERS):
            self._moved_as = "OpenTelemetry metrics"
        elif source.name.startswith("opentelemetry.exporter") or source.name in _BATCH_PROCESSOR_LOGGERS:
            self._moved_as = "OTLP exporter"
        self._detects = source.name == _DETECTION_LOGGER
        self._reported = False

    @_part_of_logging
    def filter(self, record: logging.LogRecord) -> bool:
        moves = in_struct_export.get()
        if moves is None and not (self._detects and _detecting):
            return True
        token = in_struct_export.set(None)  # The app's handlers aren't Struct's work.
        try:
            others = logging.Filterer()
            others.filters = self._source.filters[self._source.filters.index(self) + 1 :]
            kept = others.filter(record)
            if isinstance(kept, logging.LogRecord):  # From Python 3.12 a filter can replace it.
                record = kept
            if kept and moves and self._moved_as:
                self._move(record)
            elif kept:
                # Not Logger.handle: Python 3.13.4 and 3.13.5 ignore a call inside another one.
                self._source.callHandlers(record)
        except Exception:
            self._report()
        finally:
            in_struct_export.reset(token)
        return False

    def _move(self, record: logging.LogRecord) -> None:
        _logger.debug("%s: %s", self._moved_as, record.getMessage())

    def _report(self) -> None:
        first, self._reported = not self._reported, True
        _logger.debug("Struct SDK suppressed a logging error on %s", self._source.name, exc_info=first)


def contain(source: logging.Logger) -> None:
    """Put the filter on ``source``, before any of the app's."""
    if not any(isinstance(each, _StructExportDiagnostics) for each in source.filters):
        source.filters.insert(0, _StructExportDiagnostics(source))


@contextlib.contextmanager
def detecting_resource() -> Generator[None]:
    """Around what has OpenTelemetry detect a resource for Struct."""
    one = object()
    _detecting.add(one)
    try:
        yield
    finally:
        _detecting.discard(one)


@contextlib.contextmanager
def importing() -> Generator[None]:
    """Around what Struct imports. OpenTelemetry reads some of its settings while it is being
    imported, and reports wrong ones on loggers it has only just made."""
    for name in ("opentelemetry.context", "opentelemetry.propagate", _DETECTION_LOGGER):
        contain(logging.getLogger(name))
    token = in_struct_export.set(False)
    try:
        with detecting_resource():
            yield
    finally:
        in_struct_export.reset(token)
