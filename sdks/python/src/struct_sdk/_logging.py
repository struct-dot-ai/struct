"""Struct's own log messages. The app's log handlers and filters run inside each of them, on the
thread that logs it: ``own_logger`` keeps an error there out of Struct's work."""

from __future__ import annotations

import logging
from types import FunctionType, MethodType
from typing import Any, cast


def _takes_stacklevel(logger: Any, name: str) -> bool:
    """Whether the call reaches only Python's own methods. One of the app's may not take it, or pass its own."""
    pythons, method = getattr(logging.Logger, name, None), getattr(logger, name, None)
    if type(pythons) is not FunctionType or pythons.__globals__ is not vars(logging):
        return False  # The app replaced it on Python's class.
    if type(method) is not MethodType or method.__func__ is not pythons:
        return False  # The app replaced it for this logger, or the logger itself.
    return name == "_log" or _takes_stacklevel(method.__self__, "error" if name == "exception" else "_log")


def _contained(method: str) -> Any:
    def log(self: _OwnLogger, *args: Any, **kwargs: Any) -> None:
        try:
            if _takes_stacklevel(self._logger, method):  # So that the record names the code that logged.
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
