"""``struct_sdk._logging``: an error in the app's own logging ends in the message it hit, and logging
that works gives the app what it would without Struct's guard."""

import ast
import inspect
import logging
import os
import subprocess
import sys
import uuid
from pathlib import Path
from typing import Any, Callable, Iterator

import pytest

import struct_sdk
from struct_sdk import core
from struct_sdk._logging import _part_of_logging, _StructExportDiagnostics, own_logger

SRC = Path(struct_sdk.__file__).parent


class _Keeps(logging.Handler):
    """Keeps each message, and the function that logged it as the handler in loguru's guide finds it:
    up the stack until it leaves logging's file."""

    def __init__(self) -> None:
        super().__init__()
        self.got: list[tuple[str, str]] = []

    def emit(self, record: logging.LogRecord) -> None:
        frame: Any = inspect.currentframe().f_back  # type: ignore[union-attr]
        while frame.f_code.co_filename == logging.__file__:
            frame = frame.f_back
        self.got.append((record.getMessage(), frame.f_code.co_name))


@pytest.fixture(autouse=True)
def _the_apps_logging() -> Iterator[None]:
    logger_class, factory = logging.getLoggerClass(), logging.getLogRecordFactory()
    yield
    logging.setLoggerClass(logger_class)
    logging.setLogRecordFactory(factory)


@pytest.fixture()
def http(monkeypatch: pytest.MonkeyPatch) -> logging.Logger:
    """urllib3's logger, with Struct's filter on it."""
    source = logging.getLogger("urllib3.connectionpool")
    core._filter_exporter_loggers()
    monkeypatch.setattr(source, "filters", [*source.filters])
    monkeypatch.setattr(source, "handlers", [])
    monkeypatch.setattr(source, "propagate", False)
    monkeypatch.setattr(source, "disabled", False)
    return source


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


class _OldSignature(logging.Logger):
    def _log(self, level, msg, args, exc_info=None, extra=None):  # type: ignore[no-untyped-def,override]
        super()._log(level, msg, args, exc_info, extra)


class _NamesItsCaller(logging.Logger):
    def warning(self, msg, *args, **kwargs):  # type: ignore[no-untyped-def,override]
        super().warning(msg, *args, stacklevel=2, **kwargs)


@pytest.mark.parametrize("logger_class", [logging.Logger, _OldSignature, _NamesItsCaller])
def test_a_message_of_structs_reaches_the_apps_logger_as_it_was_logged(
    logger_class: type[logging.Logger], caplog: pytest.LogCaptureFixture
) -> None:
    logging.setLoggerClass(logger_class)
    name = f"struct_sdk.{uuid.uuid4()}"
    own_logger(name).warning("a %s", "message")

    [record] = caplog.records
    assert (record.name, record.getMessage()) == (name, "a message")
    assert type(logging.getLogger(name)) is logger_class
    if logger_class is not _OldSignature:  # That one names itself.
        assert record.funcName == "test_a_message_of_structs_reaches_the_apps_logger_as_it_was_logged"


def test_a_function_whose_code_cannot_be_replaced_stays_as_it_is() -> None:
    """Nuitka compiles an app into a program of its own and allows no such change. Nor does a built-in function."""
    assert _part_of_logging(len) is len


@pytest.mark.parametrize("name", ["struct_sdk_app", "opentelemetry_app", "urllib3_app"])
def test_an_apps_logger_with_a_similar_name_is_left_alone(name: str, failing_log_handler: Callable[..., None]) -> None:
    source, handler = logging.getLogger(name), _Keeps()
    source.addHandler(handler)
    failing_log_handler(name)
    core._filter_exporter_loggers()

    assert (type(source), source.filters) == (logging.getLoggerClass(), [])
    with pytest.raises(RuntimeError, match="the app's log handler failed"):
        source.warning("a message")
    assert len(handler.got) == 1


@pytest.mark.parametrize("nested", ["handled", "ignored"])
def test_the_app_gets_a_record_of_urllib3s_as_without_struct(
    http: logging.Logger, monkeypatch: pytest.MonkeyPatch, nested: str
) -> None:
    """Python 3.13.4 and 3.13.5 ignore a record handled while another is being handled."""
    handle, seen, handler = logging.Logger.handle, [], _Keeps()

    def not_nested(self: logging.Logger, record: logging.LogRecord) -> None:
        if inspect.currentframe().f_back.f_code.co_name != "filter":  # type: ignore[union-attr]
            handle(self, record)

    if nested == "ignored":
        monkeypatch.setattr(logging.Logger, "handle", not_nested)
    http.filters.insert(0, lambda record: seen.append("a filter before Struct's") or True)
    http.addFilter(lambda record: seen.append("a filter after it") or True)
    if sys.version_info >= (3, 12):  # From there on a filter can replace the record.
        http.addFilter(lambda record: logging.makeLogRecord({**record.__dict__, "msg": "a request, redacted"}))
    http.addHandler(handler)
    http.setLevel(logging.DEBUG)

    http.debug("a request")
    without, seen[:] = [*seen], []
    with core._struct_export_scope():
        http.debug("a request")

    assert seen == without == ["a filter before Struct's", "a filter after it"]
    assert len(handler.got) == 2 and handler.got[0] == handler.got[1]
    assert [isinstance(each, _StructExportDiagnostics) for each in http.filters[:3]] == [True, False, False]


@pytest.mark.parametrize("keeps", [True, False])
@pytest.mark.parametrize("method", ["filter", "handle"])
def test_a_loggers_own_method_has_the_last_word(method: str, keeps: bool) -> None:
    """It can change or reject a record that the filters accepted. What's logged about Struct's own
    requests reaches no handler there."""

    def decides(self: logging.Logger, record: logging.LogRecord) -> Any:
        accepted = logging.Logger.filter(self, record)
        record.msg = "redacted"
        return accepted and keeps

    own = {"filter": decides, "handle": lambda self, record: decides(self, record) and self.callHandlers(record)}
    logging.setLoggerClass(type("Redacts", (logging.Logger,), {method: own[method]}))
    http, handler = logging.getLogger(f"urllib3.{uuid.uuid4()}"), _Keeps()
    http.addHandler(handler)
    with core._struct_export_scope(host_records=True):
        http.warning("about the app, while Struct works")
    with core._struct_export_scope():
        http.warning("about Struct's own request")
    http.warning("outside Struct's work")

    assert [message for message, _ in handler.got] == ["redacted", "redacted"] * keeps


def test_a_record_the_app_renames_stays_with_urllib3s_logger(http: logging.Logger, monkeypatch: pytest.MonkeyPatch) -> None:
    make, own, others = logging.getLogRecordFactory(), _Keeps(), _Keeps()
    logging.setLogRecordFactory(lambda name, *args, **kwargs: make("http", *args, **kwargs))
    http.addHandler(own)
    monkeypatch.setattr(logging.getLogger("http"), "handlers", [others])
    with core._struct_export_scope():
        http.warning("a request")

    assert (len(own.got), others.got) == (1, [])


def test_a_failing_filter_is_reported_at_debug_with_one_traceback(caplog: pytest.LogCaptureFixture) -> None:
    def fails(record: logging.LogRecord) -> bool:
        raise RuntimeError("outside a request")

    http = logging.getLogger(f"urllib3.{uuid.uuid4()}")
    http.addFilter(fails)  # It is there before Struct looks for the logger.
    caplog.set_level(logging.DEBUG, logger="struct_sdk")
    with core._struct_export_scope():
        http.warning("a request")
        http.warning("another")

    assert [(r.name, r.levelname, bool(r.exc_info)) for r in caplog.records] == [
        ("struct_sdk", "DEBUG", True), ("struct_sdk", "DEBUG", False),
    ]


def _app(code: str, *args: str, **settings: str) -> str:
    """Runs an app in a process of its own, where nothing is imported yet."""
    app = [sys.executable, "-W", "ignore", "-c", code, *args]
    run = subprocess.run(app, env={**os.environ, **settings}, capture_output=True, text=True, timeout=60)
    assert run.returncode == 0, run.stderr
    return run.stdout


def test_opentelemetrys_reports_about_wrong_settings_reach_the_app_as_it_imports_struct() -> None:
    """OpenTelemetry reads these settings while it is being imported, one of them on another thread.
    An app whose handler fails gets the same reports, and Struct."""
    app = """
import logging, sys

class Handler(logging.Handler):
    def emit(self, record):
        print(record.getMessage())
        if sys.argv[1] == "fails":
            raise RuntimeError("the app's log handler failed")

logging.getLogger().addHandler(Handler(level=logging.WARNING))
import struct_sdk
print("imported")
"""
    settings = {"OTEL_PYTHON_CONTEXT": "nowhere", "OTEL_EXPERIMENTAL_RESOURCE_DETECTORS": "nowhere", "OTEL_RESOURCE_ATTRIBUTES": "team"}
    printed = _app(app, "works", **settings)
    assert "Failed to load context: nowhere" in printed
    assert "Failed to load resource detector 'nowhere'" in printed
    assert "Invalid key value resource attribute pair" in printed
    assert printed.endswith("imported\n")
    assert set(printed.splitlines()) <= set(_app(app, "fails", **settings).splitlines())


@pytest.mark.parametrize("start", ["at once", "deferred"])
def test_struct_starts_and_instruments_libraries_although_the_apps_handler_fails_on_every_message(start: str) -> None:
    """In an app with a logger class that can't be extended and its own ``handle`` on Struct's logger,
    which it can only set once Struct is imported. The instrumentors import a module of
    OpenTelemetry's that logs this value of OTEL_PROPAGATORS while it is being imported."""
    app = """
import logging, os, sys

class AppLogger(logging.Logger):
    def __init_subclass__(cls, *, team):
        super().__init_subclass__()

class Fails(logging.Handler):
    def emit(self, record):
        raise RuntimeError("the app's log handler failed")

logging.setLoggerClass(AppLogger)
logging.basicConfig(level=logging.DEBUG, handlers=[Fails()])
from struct_sdk import struct

own, seen = logging.getLogger("struct_sdk"), []
own.handle = lambda record: seen.append(record.getMessage()) or logging.Logger.handle(own, record)
deferred = sys.argv[1] == "deferred"
struct.init("pk", endpoint="http://127.0.0.1:9", content_capture="everything", observations=False, defer_start=deferred)
if deferred:
    struct.start()
from opentelemetry.instrumentation.requests import RequestsInstrumentor

warned = sum("'everything'" in message for message in seen)
print(type(own).__name__, warned, struct._tracer_provider is not None, struct._content_capture.name)
print(RequestsInstrumentor().is_instrumented_by_opentelemetry, flush=True)
os._exit(0)
"""
    assert _app(app, start, OTEL_PROPAGATORS="none") == "AppLogger 1 True NONE\nTrue\n"
