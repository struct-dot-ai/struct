"""Struct's own log messages. The app's log handlers and filters run inside each of them, on the
thread that logs it: ``own_logger`` keeps an error there out of Struct's work."""

from __future__ import annotations

import logging
from typing import Any, cast


def _is_pythons(logger: Any, method: str) -> bool:
    """The app may have a logger class of its own, or have put its own on this logger or in place of it."""
    return getattr(getattr(logger, method, None), "__func__", None) is getattr(logging.Logger, method)


def _contained(method: str) -> Any:
    def log(self: _OwnLogger, *args: Any, **kwargs: Any) -> None:
        try:
            # The record names the code that logged. A method of the app's may not take this, or pass its own.
            if _is_pythons(self._logger, method) and _is_pythons(self._logger, "_log"):
                kwargs["stacklevel"] = 2
            getattr(self._logger, method)(*args, **kwargs)
        except Exception:  # A report would go to the same handlers.
            pass

    return log


class _OwnLogger:
    """Stands in for one of Struct's loggers, which stays as the app set it up."""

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
