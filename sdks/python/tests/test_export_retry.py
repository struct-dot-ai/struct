"""An export attempt that gets no answer is retried inside the export's 10 s budget.

A local endpoint plays each request's part from a script, like an ingest replica behind the ingress:
``hang`` reads the request and never answers (a replica that froze, which the ingress waits 240 s
for), ``ok`` answers 200, ``ok:2.5`` answers after 2.5 s, and ``503:1`` answers 503 with
``Retry-After: 1``. The exporters are the ones ``struct.init()`` builds, on the real OTLP export
path, with the production timings: at most 3 s per attempt inside the 10 s budget.
"""

from __future__ import annotations

import logging
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Iterator, Optional

import pytest
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.trace import TracerProvider

from struct_sdk import core

pytestmark = pytest.mark.usefixtures("real_otlp_export")

_HEADERS = {"x-struct-ingest-key": "pk-test"}


class _ScriptedIngest:
    """Answers request N with ``actions[N]``, and every later request with ``then``.

    With ``listening=False`` nothing listens on the port, so connections are refused, until
    ``listen()``."""

    def __init__(self, *actions: str, then: str = "hang", listening: bool = True) -> None:
        self._actions = list(actions)
        self._then = then
        self._lock = threading.Lock()
        self._released = threading.Event()
        self.arrivals: list[float] = []
        self.answered: list[int] = []
        self._server: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self._port = 0
        if listening:
            self.listen()
        else:
            with socket.socket() as probe:  # A free port, left closed until listen().
                probe.bind(("127.0.0.1", 0))
                self._port = probe.getsockname()[1]
        self.endpoint = f"http://127.0.0.1:{self._port}"

    def _next(self) -> str:
        with self._lock:
            self.arrivals.append(time.monotonic())
            return self._actions.pop(0) if self._actions else self._then

    def listen(self) -> None:
        ingest = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:  # noqa: N802 - the name http.server looks up
                self.rfile.read(int(self.headers.get("Content-Length", 0)))
                action = ingest._next()
                if action == "hang":
                    ingest._released.wait()
                    return
                kind, _, arg = action.partition(":")
                if kind == "ok":
                    time.sleep(float(arg or 0))
                    status = 200
                else:
                    status = int(kind)
                with ingest._lock:  # Before the answer, so the exporter can't return first.
                    ingest.answered.append(status)
                self.send_response(status)
                if status == 503 and arg:
                    self.send_header("Retry-After", arg)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *_: Any) -> None:
                pass

        self._server = ThreadingHTTPServer(("127.0.0.1", self._port), Handler)
        self._server.daemon_threads = True
        self._port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._released.set()
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()


@pytest.fixture
def scripted() -> Iterator[Callable[..., _ScriptedIngest]]:
    started: list[_ScriptedIngest] = []

    def start(*actions: str, **kwargs: Any) -> _ScriptedIngest:
        started.append(_ScriptedIngest(*actions, **kwargs))
        return started[-1]

    yield start
    for ingest in started:
        ingest.close()


def _export(signal: str, endpoint: str) -> tuple[bool, float]:
    """One export of one item through the exporter struct.init() builds for the signal:
    whether it succeeded, and how long export() took."""
    if signal == "traces":
        processor: Any = core._span_processor(endpoint, _HEADERS)
        exporter = processor.span_exporter
        span = TracerProvider().get_tracer("checkout").start_span("charge")
        span.end()
        items: Any = [span]
    elif signal == "logs":
        processor = core._log_processor(endpoint, _HEADERS)
        exporter = processor._batch_processor._exporter
        memory = InMemoryLogRecordExporter()
        provider = LoggerProvider()
        provider.add_log_record_processor(SimpleLogRecordProcessor(memory))
        provider.get_logger("checkout").emit(body="card declined")
        items = list(memory.get_finished_logs())
    else:
        processor = core._metric_reader(endpoint, _HEADERS)
        processor._abandoned = True  # No provider owns it: its own collection has nothing to send.
        exporter = processor._exporter
        memory_reader = InMemoryMetricReader()
        MeterProvider(metric_readers=[memory_reader]).get_meter("checkout").create_counter("orders").add(1)
        items = memory_reader.get_metrics_data()
    try:
        started = time.monotonic()
        result = exporter.export(items)
        took = time.monotonic() - started
    finally:
        processor.shutdown()
    return result.name == "SUCCESS", took


def _gaps(arrivals: list[float]) -> list[float]:
    return [round(later - earlier, 2) for earlier, later in zip(arrivals, arrivals[1:])]


@pytest.mark.parametrize("signal", ["traces", "logs", "metrics"])
def test_an_attempt_that_gets_no_answer_is_retried_and_the_batch_delivered(
    signal: str, scripted: Callable[..., _ScriptedIngest]
) -> None:
    ingest = scripted("hang", "ok")

    delivered, took = _export(signal, ingest.endpoint)

    assert delivered
    assert ingest.answered == [200]
    # The first attempt gives up after 3 s and the exporter sends again at once.
    assert 2.9 <= _gaps(ingest.arrivals)[0] <= 3.5, ingest.arrivals
    assert took < 4.5


def test_an_export_that_never_gets_an_answer_tries_three_times_and_ends_within_10_s(
    scripted: Callable[..., _ScriptedIngest], caplog: pytest.LogCaptureFixture
) -> None:
    ingest = scripted(then="hang")
    caplog.set_level(logging.WARNING)

    delivered, took = _export("traces", ingest.endpoint)

    assert not delivered
    # 0 s, 3 s (sent again at once), about 7 s (after a 0.8 to 1.2 s backoff), each waiting 3 s.
    # A last request may start in the final 0.2 s.
    gaps = _gaps(ingest.arrivals)
    assert len(ingest.arrivals) in (3, 4), gaps
    assert 2.9 <= gaps[0] <= 3.5 and 3.7 <= gaps[1] <= 4.5, gaps
    assert took <= 10.3, took
    assert [r for r in caplog.records if not r.name.startswith("struct_sdk")] == []


def test_a_503_waits_its_retry_after_and_a_later_attempt_with_no_answer_is_retried_too(
    scripted: Callable[..., _ScriptedIngest],
) -> None:
    ingest = scripted("503:1", "hang", "ok")

    delivered, took = _export("traces", ingest.endpoint)

    assert delivered
    assert ingest.answered == [503, 200]
    gaps = _gaps(ingest.arrivals)
    assert 1.0 <= gaps[0] <= 1.5 and 2.9 <= gaps[1] <= 3.5, gaps
    assert took < 5.5


@pytest.mark.parametrize("logger_name", ["struct_sdk", None], ids=["struct-at-debug", "everything-at-debug"])
@pytest.mark.parametrize("signal", ["traces", "logs", "metrics"])
def test_a_log_handler_that_raises_neither_fails_the_request_nor_stops_the_retry(
    signal: str, logger_name: Optional[str], scripted: Callable[..., _ScriptedIngest],
    failing_log_handler: Callable[..., None],
) -> None:
    """urllib3 logs each request and OpenTelemetry each retry, so the app's handlers run in the
    middle of both."""
    ingest = scripted("503:0", "ok")
    failing_log_handler(logger_name)

    delivered, _ = _export(signal, ingest.endpoint)

    assert delivered
    assert ingest.answered == [503, 200]


def test_urllib3s_records_about_an_export_stay_the_apps(
    scripted: Callable[..., _ScriptedIngest], caplog: pytest.LogCaptureFixture,
    failing_log_handler: Callable[..., None],
) -> None:
    """The app's handlers and filters see them as without Struct, a filter added after the first
    export too. Outside Struct's exports a handler that raises still raises."""
    http = logging.getLogger("urllib3.connectionpool")
    caplog.set_level(logging.DEBUG)

    def answers() -> list[str]:
        return [r.getMessage() for r in caplog.records if r.name == http.name and "POST" in r.getMessage()]

    assert _export("traces", scripted("ok").endpoint)[0]
    assert len(answers()) == 1

    def drop(record: logging.LogRecord) -> bool:
        return "POST" not in record.getMessage()

    http.addFilter(drop)
    try:
        assert _export("traces", scripted("ok").endpoint)[0]
    finally:
        http.removeFilter(drop)
    assert len(answers()) == 1

    failing_log_handler(None)
    with pytest.raises(RuntimeError, match="the app's log handler failed"):
        http.debug("a request of the app's own")


def test_a_log_handler_that_raises_is_contained_when_the_app_has_its_own_handle_on_urllib3s_logger(
    scripted: Callable[..., _ScriptedIngest], failing_log_handler: Callable[..., None],
    own_log_handle: Callable[..., list[str]],
) -> None:
    """Also when the app puts it there after an export and adds no logger. It gets every record once."""
    http = logging.getLogger("urllib3.connectionpool")
    assert _export("traces", scripted("ok").endpoint)[0]
    seen = own_log_handle(http)
    failing_log_handler(None)
    ingest = scripted("503:0", "ok")

    assert _export("traces", ingest.endpoint)[0]
    assert ingest.answered == [503, 200]
    assert sum("POST" in message for message in seen) == 2
    with pytest.raises(RuntimeError, match="the app's log handler failed"):
        http.debug("a request of the app's own")


@pytest.mark.parametrize("added", ["before-struct-looks", "after-struct-looks"])
def test_a_filter_on_urllib3s_logger_that_raises_neither_fails_the_request_nor_stops_the_retry(
    scripted: Callable[..., _ScriptedIngest], monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
    added: str,
) -> None:
    http = logging.getLogger("urllib3.connectionpool")
    caplog.set_level(logging.DEBUG)

    def needs_a_request(record: logging.LogRecord) -> bool:
        raise RuntimeError("outside a request")

    if added == "before-struct-looks":
        monkeypatch.setattr(http, "filters", [needs_a_request])
        monkeypatch.setattr(core, "_exporter_loggers_seen", 0)
    else:
        core._filter_exporter_loggers()
        monkeypatch.setattr(http, "filters", [*http.filters, needs_a_request])
    ingest = scripted("503:0", "ok")

    assert _export("traces", ingest.endpoint)[0]
    assert ingest.answered == [503, 200]


def test_an_answer_that_takes_2_5_s_is_waited_for_not_retried(
    scripted: Callable[..., _ScriptedIngest],
) -> None:
    ingest = scripted("hang", "ok:2.5")

    delivered, took = _export("traces", ingest.endpoint)

    assert delivered
    assert ingest.answered == [200]
    assert len(ingest.arrivals) == 2
    assert 5.4 <= took < 6.5, took


def test_a_refused_connection_is_retried_inside_the_same_budget(
    scripted: Callable[..., _ScriptedIngest],
) -> None:
    ingest = scripted("hang", "ok", listening=False)
    threading.Timer(0.5, ingest.listen).start()

    delivered, took = _export("traces", ingest.endpoint)

    # Refused, and refused again at once; after a 0.8 to 1.2 s backoff the port listens, but that
    # attempt gets no answer, and the next one, 3 s later, is answered.
    assert delivered
    assert ingest.answered == [200]
    assert len(ingest.arrivals) == 2
    assert 2.9 <= _gaps(ingest.arrivals)[0] <= 3.5, ingest.arrivals
    assert 3.7 <= took < 5.5, took
