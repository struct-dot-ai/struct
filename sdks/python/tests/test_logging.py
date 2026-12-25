"""``struct_sdk._logging``: an error in the app's log handlers ends in the message of Struct's that it hit.
And the filter in ``core`` that leaves out what urllib3 logs about Struct's own requests."""

import ast
import logging
import runpy
import sys
import uuid
from pathlib import Path
from typing import Any, Iterator
from unittest import mock

import pytest
import wrapt

import struct_sdk
from struct_sdk import core
from struct_sdk._logging import own_logger

SRC = Path(struct_sdk.__file__).parent


@pytest.fixture(autouse=True)
def _the_apps_logging() -> Iterator[None]:
    logger_class, factory = logging.getLoggerClass(), logging.getLogRecordFactory()
    yield
    logging.setLoggerClass(logger_class)
    logging.setLogRecordFactory(factory)


def test_structs_modules_log_only_through_own_logger() -> None:
    """So the tests below hold for every message of Struct's."""
    asked = [
        f"{path.relative_to(SRC)}:{node.lineno}"
        for path in sorted(SRC.rglob("*.py"))
        for node in ast.walk(ast.parse(path.read_text()))
        if isinstance(node, ast.Call) and node.args and ast.unparse(node.func).endswith("getLogger")
        and ast.unparse(node.args[0]).strip("'").startswith(("struct_sdk", "__name__"))
    ]
    assert asked == []


@pytest.mark.parametrize("part", ["handler", "filter", "handle", "record factory", "logger class"])
def test_an_error_in_any_part_of_the_apps_logging_ends_in_structs_message(part: str) -> None:
    errors: list[type[BaseException]] = [RuntimeError, KeyboardInterrupt]

    def fails(*args: Any, **kwargs: Any) -> Any:
        raise errors.pop(0)

    if part == "logger class":
        logging.setLoggerClass(type("AppLogger", (logging.Logger,), {"_log": fails}))
    name = f"struct_sdk.{uuid.uuid4()}"
    log, source = own_logger(name), logging.getLogger(name)
    if part == "handler":
        source.addHandler(type("Handler", (logging.Handler,), {"emit": fails})())
    elif part == "filter":
        source.addFilter(fails)
    elif part == "handle":
        source.handle = fails  # type: ignore[method-assign]
    elif part == "record factory":
        logging.setLogRecordFactory(fails)

    log.warning("a message")
    assert errors == [KeyboardInterrupt]
    with pytest.raises(KeyboardInterrupt):  # Only errors are contained: an interrupt is the app's.
        log.warning("a message")


class _AddsAMethod(logging.Logger):
    def success(self, msg: str) -> None:
        self.log(25, msg)


class _OldSignature(logging.Logger):
    def _log(self, level, msg, args, exc_info=None, extra=None):  # type: ignore[no-untyped-def,override]
        super()._log(level, msg, args, exc_info, extra)


@pytest.mark.parametrize("logger_class", [logging.Logger, _AddsAMethod, _OldSignature])
def test_a_message_of_structs_reaches_the_apps_logger(
    logger_class: type[logging.Logger], caplog: pytest.LogCaptureFixture
) -> None:
    logging.setLoggerClass(logger_class)
    name = f"struct_sdk.{uuid.uuid4()}"
    own_logger(name).warning("a %s", "message")

    [record] = caplog.records
    assert (record.name, record.getMessage()) == (name, "a message")
    if logger_class is _OldSignature:  # The app's own method, as without own_logger, except on Python 3.10.
        assert record.funcName == ("_log" if sys.version_info >= (3, 11) else "log")
    else:
        assert (record.pathname, record.funcName) == (__file__, "test_a_message_of_structs_reaches_the_apps_logger")


@pytest.mark.parametrize("replaced", ["logging.getLogger", "logging.Logger.warning"])
def test_a_message_of_structs_reaches_an_object_that_is_not_pythons(replaced: str) -> None:
    """An app that replaces ``getLogger`` can hand out its own."""
    with mock.patch(replaced) as mocked:
        own_logger("struct_sdk").warning("a %s", "message")
    warning = mocked.return_value.warning if replaced == "logging.getLogger" else mocked
    warning.assert_called_once_with("a %s", "message")


@pytest.mark.parametrize("with_wrapt", [False, True])
def test_a_message_of_structs_reaches_a_function_the_app_put_on_the_logger(with_wrapt: bool) -> None:
    """It need not take all that Python's own does, and a wrapper of ``wrapt``'s passes for what it wraps."""
    got: list[str] = []

    def warning(msg: str, *args: Any) -> None:
        got.append(msg % args)

    logger: Any = logging.getLogger(f"struct_sdk.{uuid.uuid4()}")
    wrapper = wrapt.FunctionWrapper(logger.warning, lambda _wrapped, _logger, args, kwargs: warning(*args, **kwargs))
    logger.warning = wrapper if with_wrapt else warning
    own_logger(logger.name).warning("a %s", "message")
    assert got == ["a message"]


@pytest.mark.parametrize("when", ["before Struct is imported", "afterwards"])
@pytest.mark.parametrize("method, logged", [("_log", "warning"), ("warning", "warning"), ("error", "exception")])
def test_a_message_of_structs_reaches_a_method_the_app_put_on_pythons_logger_class(
    method: str, logged: str, when: str, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    """It need not take all that Python's own does either."""
    pythons, own = getattr(logging.Logger, method), own_logger

    def from_before_stacklevel(self: logging.Logger, *args: Any, exc_info: Any = None, extra: Any = None) -> None:
        pythons(self, *args, exc_info=exc_info, extra=extra)

    monkeypatch.setattr(logging.Logger, method, from_before_stacklevel)
    if when == "before Struct is imported":
        own = runpy.run_path(str(SRC / "_logging.py"))["own_logger"]
    getattr(own(f"struct_sdk.{uuid.uuid4()}"), logged)("a %s", "message")
    assert [record.getMessage() for record in caplog.records] == ["a message"]


def test_a_handler_that_looks_up_the_caller_itself_finds_own_logger() -> None:
    """The one in loguru's guide does. It has no way to know that ``own_logger`` only passes the message on."""
    found = []

    class Handler(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            frame: Any = sys._getframe(1)
            while frame.f_code.co_filename == logging.__file__:
                frame = frame.f_back
            found.append((Path(frame.f_code.co_filename).name, frame.f_code.co_name, record.funcName))

    name = f"struct_sdk.{uuid.uuid4()}"
    logging.getLogger(name).addHandler(Handler())
    own_logger(name).warning("a message")

    assert found == [("_logging.py", "log", "test_a_handler_that_looks_up_the_caller_itself_finds_own_logger")]


def test_what_urllib3_logs_about_structs_requests_is_left_out(caplog: pytest.LogCaptureFixture) -> None:
    """The app's own requests stay in its logs, those of its metric callbacks too, and so does an error of its handlers."""
    def fails(record: logging.LogRecord) -> bool:
        raise RuntimeError("outside a request")

    http, app = logging.getLogger(f"urllib3.{uuid.uuid4()}"), logging.getLogger("urllib3_app")
    http.addFilter(fails)  # It is there before Struct looks for the logger.
    caplog.set_level(logging.DEBUG)
    with core._struct_export_scope():
        http.warning("a request of Struct's")
        app.debug("a line of the app's")
    assert [r.getMessage() for r in caplog.records] == ["a line of the app's"]

    http.removeFilter(fails)
    for work in "collecting", "collecting for the host", "":
        with core._struct_export_scope(work):
            http.warning("a request of the app's own")
    assert [(r.name, r.levelname) for r in caplog.records[1:]] == [(http.name, "WARNING")] * 3
