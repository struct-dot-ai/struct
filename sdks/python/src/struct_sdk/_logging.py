"""Keeps an error in the app's own logging out of Struct's work.

The app's log handlers and filters run inside every message Struct logs, and inside those that
OpenTelemetry and urllib3 log while Struct works. Struct logs through ``own_logger``, and
``contain`` puts a filter on a logger of the other two. None of the three is imported here:
OpenTelemetry already logs while it is being imported.
"""

from __future__ import annotations

import contextlib
import contextvars
import logging
import sys
from collections.abc import Generator
from typing import Any, Optional, cast

# None outside Struct's own work: its import, start, exports, collections, polls and shutdown. Inside
# it, whether OpenTelemetry's records about it move to DEBUG under struct_sdk or stay in the app's logs.
in_struct_export: contextvars.ContextVar[Optional[bool]] = contextvars.ContextVar(
    "struct_sdk_in_struct_export", default=None
)
_LOGGINGS_FILE = logging.addLevelName.__code__.co_filename


def _part_of_logging(function: Any) -> Any:
    """Give ``function``'s frame the file name of Python's logging, in tracebacks too. The frame sits
    between the code that logged and the app's handlers. Python finds that code by skipping logging's
    own frames, and so do handlers that look for it themselves, such as the one in loguru's guide."""
    with contextlib.suppress(Exception):  # Nuitka, for one, lets nobody replace a function's code.
        function.__code__ = function.__code__.replace(co_filename=_LOGGINGS_FILE)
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
    collects. Those faults are already handled, so records from a logger with ``moved_as`` move to
    DEBUG under struct_sdk; those from the host's own exporters and readers pass through."""

    def __init__(self, source: logging.Logger, moved_as: Optional[str]) -> None:
        super().__init__()
        self.source = source  # A record's name can be another: the app's record factory sets it.
        self._moved_as = moved_as
        self._reported = False

    @_part_of_logging
    def filter(self, record: logging.LogRecord) -> bool:
        moves = in_struct_export.get()
        if moves is None:
            return True
        moved_as = moves and self._moved_as
        asked = sys._getframe(2).f_code  # What called the logger's ``filter``, which called this.
        route = (asked.co_filename, asked.co_name, getattr(self.source.filter, "__func__", None))
        if not moved_as and route != (_LOGGINGS_FILE, "handle", logging.Filterer.filter):
            # A ``filter`` or ``handle`` of the app's own comes before the handlers. It may yet change or reject
            # the record, so none can have it now. A record about Struct's requests goes to none at all.
            return not moves
        token = in_struct_export.set(None)  # The app's handlers aren't Struct's work.
        try:
            others = logging.Filterer()
            others.filters = self.source.filters[self.source.filters.index(self) + 1 :]
            kept = others.filter(record)
            if isinstance(kept, logging.LogRecord):  # From Python 3.12 a filter can replace it.
                record = kept
            if kept and moved_as:
                self._move(record)
            elif kept:
                # Not Logger.handle: Python 3.13.4 and 3.13.5 ignore a call inside another one.
                self.source.callHandlers(record)
        except Exception:
            self._report()
        finally:
            in_struct_export.reset(token)
        return False

    def _move(self, record: logging.LogRecord) -> None:
        _logger.debug("%s: %s", self._moved_as, record.getMessage())

    def _report(self) -> None:
        first, self._reported = not self._reported, True
        _logger.debug("Struct SDK suppressed a logging error on %s", self.source.name, exc_info=first)


_contained_by: dict[int, _StructExportDiagnostics] = {}  # By the logger's id: a filter keeps its logger.


def contain(source: logging.Logger, moved_as: Optional[str] = None) -> None:
    """Put the filter on ``source``, before any of the app's, or back there."""
    own = _contained_by.setdefault(id(source), _StructExportDiagnostics(source, moved_as))
    if own not in source.filters:
        source.filters.insert(0, own)
    elif at := source.filters.index(own):
        # In one step: another thread going through the list then skips no filter of the app's.
        source.filters[: at + 1] = [own, *source.filters[:at]]


def displaced() -> bool:
    """Whether the app has put a filter of its own before one of these, or taken one off."""
    return any([own.source.filters[:1] != [own] for own in list(_contained_by.values())])


@contextlib.contextmanager
def importing() -> Generator[None]:
    """Around what Struct imports. OpenTelemetry reads some of its settings while it is being
    imported, and reports wrong ones on loggers it has only just made."""
    for name in ("opentelemetry.context", "opentelemetry.propagate", "opentelemetry.sdk.resources"):
        contain(logging.getLogger(name))
    token = in_struct_export.set(False)
    try:
        yield
    finally:
        in_struct_export.reset(token)
