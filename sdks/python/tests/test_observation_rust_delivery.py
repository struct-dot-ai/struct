"""Rust delivery of compact Observation batches, end to end.

A real SDK captures compact events; one Rust sender thread takes them from the compact ring, and
another takes health records from the health lane, and both send over HTTP to a scripted local
receiver. These are the transport's retry, timeout and
shutdown rules, run against the Rust loop, plus what is new
with it: proxy and trust settings resolved by ``requests`` and re-resolved per poll. The retry
rules' arithmetic is also unit-tested in Rust (``delivery/retry.rs``, ``delivery/tests.rs``).
"""

import gzip
import hashlib
import http.client
import os
import queue
import shutil
import socket
import ssl
import sys
import subprocess
import threading
import time
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler
from urllib.parse import urlsplit

import pytest
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
    ExportLogsPartialSuccess,
    ExportLogsServiceRequest,
    ExportLogsServiceResponse,
)

from struct_sdk._observations.native_events import NativeLimits
from struct_sdk._observations.self_metrics import _export_counts

from .test_observation_compact_events import (  # noqa: F401 - fixtures
    INGEST_KEY,
    _LoopbackHTTPServer,
    app,
    decoder,
    drain,
    flat,
    health_outcomes,
    one_int,
    outcomes as native_outcomes,
    start,
)

BATCHES = "/v1/observations/batches"
FAST = dict(schedule_delay_seconds=0.005, initial_backoff_seconds=0.02, retry_budget_seconds=5.0,
            attempt_timeout_seconds=2.0)


class Scripted:
    """A receiver that answers batch requests from a script, then 200 for the rest.

    Each script entry is ``(status, headers)``, ``"close"`` (read the request, close the
    connection unanswered), ``("hang", seconds)``, or a callable returning one of those when the
    request arrives. ``answer``, when set, sees each batch's body first; anything but ``None``
    is its answer, and the script is left untouched.
    """

    def __init__(self, script=(), *, tls=None):
        self.script = queue.SimpleQueue()
        for entry in script:
            self.script.put(entry)
        self.answer = None
        self.seen = []  # (time, path, headers, body sha256, client port)
        self.lock = threading.Lock()
        # Set at close: a hanging handler ends, and every accepted connection is shut down.
        self.stopping = threading.Event()
        self.connections = []
        self.handlers = []
        receiver = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def setup(self):
                super().setup()
                with receiver.lock:
                    receiver.connections.append(self.connection)
                    receiver.handlers.append(threading.current_thread())

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                with receiver.lock:
                    receiver.seen.append((time.monotonic(), self.path, dict(self.headers.items()),
                                          hashlib.sha256(body).hexdigest(), self.client_address[1]))
                answer = receiver.answer if self.path == BATCHES else None
                entry = answer(body) if answer is not None else None
                if entry is None:
                    entry = (200, ()) if self.path != BATCHES else receiver.next()
                if callable(entry):
                    entry = entry()
                if entry == "close":
                    self.close_connection = True
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                if isinstance(entry, tuple) and entry[0] == "hang":
                    receiver.stopping.wait(entry[1])
                    return
                status, headers, *body = entry
                reply = body[0] if body else b""
                self.send_response(status)
                for name, value in headers:
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

        self.http = _LoopbackHTTPServer(("127.0.0.1", 0), Handler)
        # Daemons, so none holds the interpreter's exit; `close` joins each one itself, since the
        # server does not join daemon handler threads.
        self.http.daemon_threads = True
        scheme = "http"
        if tls is not None:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(*tls)
            self.http.socket = context.wrap_socket(self.http.socket, server_side=True)
            scheme = "https"
        self.endpoint = f"{scheme}://localhost:{self.http.server_address[1]}"
        threading.Thread(target=self.http.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()

    def next(self):
        try:
            return self.script.get_nowait()
        except queue.Empty:
            return (200, ())

    def batches(self):
        with self.lock:
            return [entry for entry in self.seen if entry[1] == BATCHES]

    def close(self):
        """Stops serving, ends hanging handlers, shuts every connection down and joins every
        handler thread."""
        self.stopping.set()
        self.http.shutdown()
        with self.lock:
            connections = list(self.connections)
        for connection in connections:
            try:
                connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        self.http.server_close()
        with self.lock:
            handlers = list(self.handlers)
        for handler in handlers:
            handler.join(10)


@pytest.fixture
def deliver(start):
    """A real SDK whose compact batches Rust sends to a scripted receiver."""
    decoder()
    made = []

    def begin(script=(), *, tls=None, **limits):
        receiver = Scripted(script, tls=tls)
        start.collectors.append(receiver)
        made.append(receiver)
        session = start(limits=NativeLimits(**{**FAST, **limits}), endpoint=receiver.endpoint, collect=False)
        assert session.native.delivery_stats() == {}  # The senders start with the compact ring.
        return session, receiver

    yield begin
    for receiver in made:
        # Every batch was sent by Rust, never by Python's workers: each carries Rust's user agent.
        agents = {
            {k.lower(): v for k, v in headers.items()}.get("user-agent") for _, _, headers, _, _ in receiver.batches()
        }
        assert agents <= {"struct-sdk-python-native"}, agents


def outcomes(session):
    return native_outcomes(session.native)


def notes(session):
    """The notes on records that already have an outcome: from the native queue (a string cut,
    trace context unproven or empty) and from Rust delivery (acceptance or rejection unknown)."""
    stats, delivered = session.native.stats(), session.native.delivery_stats()
    found = {note: stats.get(note, 0) for note in ("context_unproven", "context_empty", "truncated")}
    found.update({note: delivered.get(note, 0) for note in ("acceptance_unknown", "rejection_unknown")})
    return {note: count for note, count in found.items() if count}


def exported(session):
    """Records by export outcome, as the standard exporter metric counts them."""
    return _export_counts(session.native.stats(), session.native.delivery_stats())[1]


def capture(session, app, values):
    session.install([one_int(app)])
    for value in values:
        assert app.run(value) == value


def test_one_data_sender_and_one_health_sender_start_with_the_compact_ring_and_deliver(
    deliver, app, monkeypatch
):
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_COMPRESSION", "deflate")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_LOGS_COMPRESSION", "none")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_HEADERS", "Content-Encoding=identity,x-host=example")
    session, receiver = deliver()
    session.install([one_int(app)])
    # The compact binding starts the ring, its data sender and the health lane's sender before any
    # capture: at most two connections.
    before = session.native.delivery_stats()
    assert before["senders"] == 1 and before["batches"] == 0 and before["attempts"] == 0
    assert before["health"]["senders"] == 1
    for value in range(10):
        assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert native["admitted"] == 10
    assert outcomes(session) == {"accepted": 10}
    stats = session.native.delivery_stats()
    assert stats["senders"] == 1 and stats["sender_panics"] == 0
    assert stats["health"]["senders"] == 1 and stats["health"]["sender_panics"] == 0
    assert stats["last_success_ms"] > 0 and stats["last_failure"] is None
    # The configuration poller re-resolves proxy and trust after every poll.
    assert session.owner.client.on_poll == session.owner._native_events.refresh_routing
    (batch,) = receiver.batches() or [None]
    headers = {k.lower(): v for k, v in batch[2].items()}
    # Struct's key, the compact route's content type, gzip; nothing from the host's OTLP settings.
    assert headers["x-struct-ingest-key"] == INGEST_KEY
    assert headers["content-type"] == "application/octet-stream"
    assert headers["content-encoding"] == "gzip"
    assert headers["accept-encoding"] == "identity"
    assert "x-host" not in headers


def test_a_retried_batch_resends_the_same_bytes_until_accepted(deliver, app):
    session, receiver = deliver([(503, ()), (503, ())])
    capture(session, app, [1])
    session.flush()
    session.settled()
    attempts = receiver.batches()
    assert len(attempts) == 3 and len({sha for _, _, _, sha, _ in attempts}) == 1
    assert outcomes(session) == {"accepted": 1}
    assert session.native.delivery_stats()["attempts"] == 3


def test_a_health_report_arrives_while_the_data_sender_retries_a_failing_batch(deliver, app):
    """Every batch holding a captured event is answered 503 and retried, so the data sender stays
    busy with it. A health condition reported meanwhile goes out from the health lane on its own
    sender and arrives at once, never behind the capture's retries."""
    session, receiver = deliver(retry_budget_seconds=30.0)
    session.install([one_int(app)])
    health_names = []

    def captures(body):
        otlp, *_ = decoder()(gzip.decompress(body), list(session.known.values()))
        names = [r["name"] for r in flat(ExportLogsServiceRequest.FromString(otlp))]
        health_names.extend(n for n in names if n.startswith("struct.observations.health"))
        return (503, ()) if any(not n.startswith("struct.observations.health") for n in names) else None

    receiver.answer = captures
    assert app.run(1) == 1
    until = time.monotonic() + 10
    while session.native.delivery_stats()["attempts"] < 2:
        assert time.monotonic() < until, "the captured event's batch was not retried"
        time.sleep(0.02)
    # Another captured event waits for a data sender; none would be free for health either.
    assert app.run(2) == 2
    time.sleep(0.2)
    session.owner.health.report("binding:held", code="parameter_not_found", observation_id="held")
    session.owner.tick()
    until = time.monotonic() + 5
    while not health_outcomes(session.native):
        assert time.monotonic() < until, "the health report waited behind the failing capture"
        time.sleep(0.02)
    # Delivered alone, while the captured events still have no outcome.
    assert health_outcomes(session.native) == {"accepted": 1} and health_names
    assert outcomes(session) == {} and session.native.delivery_stats()["attempts"] >= 2
    # Once the receiver accepts, the captured events arrive on later attempts.
    receiver.answer = None
    session.flush(30)
    session.settled()
    assert outcomes(session) == {"accepted": 2}


def test_retry_after_is_waited_out_in_either_form(deliver, app):
    # Whole seconds, as an HTTP date has: made when the second attempt arrives, two seconds on,
    # so at least about one second past it however long startup took.
    def dated():
        return (503, [("Retry-After", formatdate(int(time.time()) + 2, usegmt=True))])

    session, receiver = deliver([(429, [("Retry-After", "1")]), dated])
    capture(session, app, [1])
    session.flush()
    session.settled()
    times = [at for at, *_ in receiver.batches()]
    assert len(times) == 3
    assert times[1] - times[0] >= 0.95
    assert times[2] - times[1] >= 0.9
    assert outcomes(session) == {"accepted": 1}


def test_a_retry_after_past_the_budget_ends_the_batch_at_once(deliver, app):
    session, receiver = deliver([(503, [("Retry-After", "120")])])
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert len(receiver.batches()) == 1
    assert outcomes(session) == {"retry_exhausted": 1}
    assert exported(session).get("503") == 1


def test_the_retry_budget_ends_a_batch_as_retry_exhausted(deliver, app):
    session, receiver = deliver([(503, ())] * 1000, retry_budget_seconds=0.5)
    started = time.monotonic()
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert time.monotonic() - started < 3
    assert len(receiver.batches()) >= 2
    assert outcomes(session) == {"retry_exhausted": 1}


def test_a_permanent_refusal_is_not_retried_and_keeps_an_earlier_attempts_uncertainty(deliver, app):
    session, receiver = deliver([(502, ()), (400, ())])
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert len(receiver.batches()) == 2
    assert outcomes(session) == {"rejected": 1}
    assert notes(session) == {"acceptance_unknown": 1}
    assert session.native.delivery_stats()["last_failure"] == "http_400"


def test_a_partial_success_splits_the_outcome(deliver, app):
    reply = ExportLogsServiceResponse(
        partial_success=ExportLogsPartialSuccess(rejected_log_records=2)
    ).SerializeToString()
    session, receiver = deliver([(200, (), reply)], schedule_delay_seconds=0.3)
    capture(session, app, range(5))
    session.flush()
    session.settled()
    assert outcomes(session) == {"accepted": 3, "rejected": 2}


def test_a_request_with_no_answer_is_retried_after_backoff_never_at_once(deliver, app):
    session, receiver = deliver(["close"], initial_backoff_seconds=0.4)
    capture(session, app, [1])
    session.flush()
    session.settled()
    times = [at for at, *_ in receiver.batches()]
    assert len(times) == 2 and times[1] - times[0] >= 0.19
    assert outcomes(session) == {"accepted": 1}
    # The request was written: it may have been stored, and the outcome says it was accepted.
    assert session.native.delivery_stats()["last_failure"] == "connection_reset"


def test_a_stalled_connection_is_cut_by_the_attempt_timeout_and_retried(deliver, app):
    session, receiver = deliver([("hang", 5)], attempt_timeout_seconds=0.3)
    started = time.monotonic()
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert 0.3 <= time.monotonic() - started < 4
    assert len(receiver.batches()) == 2
    assert outcomes(session) == {"accepted": 1}
    assert notes(session) == {}
    assert session.native.delivery_stats()["last_failure"] == "request_timeout"


def test_the_connection_is_reused_across_a_retryable_answer(deliver, app):
    session, receiver = deliver([(503, ())])
    capture(session, app, [1])
    session.flush()
    ports = {port for *_, port in receiver.batches()}
    # Both attempts belong to the same batch and sender, which reuses its connection.
    assert len(ports) == 1 and len(receiver.batches()) == 2


def test_shutdown_abandons_a_batch_waiting_out_a_long_backoff_without_sitting_through_it(deliver, app):
    session, receiver = deliver([(503, [("Retry-After", "30")])], retry_budget_seconds=60)
    capture(session, app, [1])
    deadline = time.monotonic() + 10
    while not receiver.batches():
        assert time.monotonic() < deadline
        time.sleep(0.01)
    started = time.monotonic()
    drain(session.native, 1.0)
    assert time.monotonic() - started < 0.5
    assert outcomes(session) == {"shutdown_abandoned": 1}


def test_the_shutdown_wait_for_a_hung_receiver_lets_other_threads_run(deliver, app):
    """The batch on the wire at the deadline is given up and may have arrived; the wait for it
    releases the interpreter lock, so a Python thread keeps running throughout."""
    session, receiver = deliver([("hang", 5)], attempt_timeout_seconds=10.0)
    capture(session, app, [1])
    deadline = time.monotonic() + 10
    while not receiver.batches():
        assert time.monotonic() < deadline
        time.sleep(0.01)
    ticks = [0]
    stop = threading.Event()

    def tick():
        while not stop.is_set():
            ticks[0] += 1
            time.sleep(0.001)

    ticker = threading.Thread(target=tick)
    ticker.start()
    started = time.monotonic()
    drain(session.native, 0.5)
    took = time.monotonic() - started
    stop.set()
    ticker.join()
    assert 0.4 <= took < 2.0, took
    assert ticks[0] >= 50  # About 1 ms each: the thread ran through the wait; none if it could not.
    assert outcomes(session) == {"shutdown_abandoned": 1}
    assert notes(session) == {"acceptance_unknown": 1}


def test_what_is_queued_is_sent_within_the_shutdown_deadline(deliver, app):
    session, receiver = deliver(schedule_delay_seconds=30.0)
    capture(session, app, range(50))
    started = time.monotonic()
    drain(session.native, 5.0)
    assert time.monotonic() - started < 3
    assert outcomes(session) == {"accepted": 50}


def _proxy():
    """A forward proxy that tunnels CONNECT requests, as corporate proxies do for HTTPS, and
    remembers each tunnel's target and Proxy-Authorization. It also forwards a plain HTTP POST
    (an absolute URL, as `requests` sends through an HTTP proxy), remembering each one's URL and
    Proxy-Authorization in `server.forwarded`."""
    seen = []
    forwarded = []

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            forwarded.append((self.path, self.headers.get("Proxy-Authorization")))
            target = urlsplit(self.path)
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            skip = {"proxy-authorization", "proxy-connection", "connection", "host"}
            upstream = http.client.HTTPConnection(
                "127.0.0.1" if target.hostname == "localhost" else target.hostname, target.port, timeout=10
            )
            try:
                upstream.request(
                    "POST",
                    target.path + (f"?{target.query}" if target.query else ""),
                    body=body,
                    headers={k: v for k, v in self.headers.items() if k.lower() not in skip},
                )
                answer = upstream.getresponse()
                reply = answer.read()
            finally:
                upstream.close()
            self.send_response(answer.status)
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

        def do_CONNECT(self):
            seen.append((self.path, self.headers.get("Proxy-Authorization")))
            host, port = self.path.rsplit(":", 1)
            upstream = socket.create_connection(("127.0.0.1" if host == "localhost" else host, int(port)))
            self.send_response(200)
            self.end_headers()
            self.wfile.flush()

            def pipe(source, target):
                try:
                    while chunk := source.recv(65536):
                        target.sendall(chunk)
                except OSError:
                    pass
                finally:
                    try:
                        target.shutdown(socket.SHUT_WR)
                    except OSError:
                        pass

            back = threading.Thread(target=pipe, args=(upstream, self.connection), daemon=True)
            back.start()
            pipe(self.connection, upstream)
            back.join(5)
            upstream.close()
            self.close_connection = True

    server = _LoopbackHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    server.forwarded = forwarded
    threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()
    return server, seen


def test_the_proxy_comes_from_the_environment_as_requests_reads_it_and_follows_it(deliver, app, monkeypatch):
    for name in ("HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"):
        monkeypatch.delenv(name, raising=False)
    server, seen = _proxy()
    try:
        monkeypatch.setenv("HTTP_PROXY", "http://user:secret@127.0.0.1:%d" % server.server_address[1])
        session, receiver = deliver()
        capture(session, app, [1])
        session.flush()
        session.settled()
        # The data sender probes the route while the health sender can deliver a batch.
        # Wait for both before counting tunnels or a late probe using the original
        # route could be mistaken for a batch ignoring the next routing update.
        assert delivery_header(session).get("probe") == "ok"
        # Through a tunnel the proxy opened, with its Basic credentials.
        assert seen and seen[0][0].startswith("localhost:") and seen[0][1].startswith("Basic ")
        assert len(receiver.batches()) == 1
        tunnels = len(seen)
        # NO_PROXY set after init is followed from the next poll on: no new tunnel.
        monkeypatch.setenv("NO_PROXY", "localhost")
        session.owner._native_events.refresh_routing()
        assert app.run(2) == 2
        session.flush()
        session.settled()
        assert len(receiver.batches()) == 2 and len(seen) == tunnels
        assert outcomes(session) == {"accepted": 2}
    finally:
        server.shutdown()
        server.server_close()


def test_a_proxy_rust_cannot_use_as_requests_does_turns_events_off_and_says_why(deliver, app, monkeypatch, caplog):
    for name in ("HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"):
        monkeypatch.delenv(name, raising=False)
    server, seen = _proxy()
    try:
        # `requests` sends "páss" as Latin-1, Rust's client as UTF-8: a proxy that accepts one
        # refuses the other. So no event is captured, and nothing else sends one.
        monkeypatch.setenv("HTTP_PROXY", "http://user:p%%C3%%A1ss@127.0.0.1:%d" % server.server_address[1])
        session, receiver = deliver()
        capture(session, app, [1, 2, 3])
        session.owner.tick()
        session.flush()
        assert session.native.stats()["admitted"] == 0
        # Rust opened no tunnel, and no event batch reached the receiver.
        assert receiver.batches() == [] and seen == []
        # One condition says why, and one warning, however many polls see the same proxy.
        assert session.owner._native_events.compact_off_code() == "proxy_unsupported"
        assert session.owner.health._entries["process:events_delivery"].condition.code == "proxy_unsupported"
        for _ in range(3):
            session.owner._native_events.refresh_routing()
        warned = [r for r in caplog.records if "Observation events are off" in r.getMessage()]
        assert len(warned) == 1 and warned[0].levelname == "WARNING" and warned[0].name == "struct_sdk"
    finally:
        server.shutdown()
        server.server_close()


@pytest.fixture
def certificate(tmp_path):
    """A CA and a certificate it signed for localhost, made with the openssl command. Returns the
    server's (certificate, key) and the CA's file."""
    openssl = shutil.which("openssl")
    if openssl is None:
        pytest.skip("needs the openssl command")

    def run(*arguments):
        subprocess.run([openssl, *arguments], check=True, capture_output=True, cwd=tmp_path)

    run("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem",
        "-days", "2", "-subj", "/CN=Struct test CA")
    run("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "key.pem", "-out", "server.csr", "-subj", "/CN=localhost")
    (tmp_path / "ext.cnf").write_text("subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n")
    run("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
        "-out", "cert.pem", "-days", "2", "-extfile", "ext.cnf")
    return (str(tmp_path / "cert.pem"), str(tmp_path / "key.pem")), str(tmp_path / "ca.pem")


def test_trust_comes_from_the_ca_bundle_requests_would_use(deliver, app, monkeypatch, certificate):
    monkeypatch.delenv("CURL_CA_BUNDLE", raising=False)
    server, ca = certificate
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", ca)
    for name in ("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"):
        monkeypatch.delenv(name, raising=False)
    session, receiver = deliver(tls=server)
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert outcomes(session) == {"accepted": 1}


def test_an_untrusted_certificate_is_a_named_failure_and_nothing_is_sent(deliver, app, monkeypatch, certificate):
    for name in ("REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"):
        monkeypatch.delenv(name, raising=False)
    session, receiver = deliver(tls=certificate[0], retry_budget_seconds=0.3)
    capture(session, app, [1])
    session.flush()
    session.settled()
    assert outcomes(session) == {"retry_exhausted": 1}
    assert notes(session) == {}  # Refused in the handshake: certainly not delivered.
    stats = session.native.delivery_stats()
    assert stats["last_failure"] == "tls_untrusted"
    assert exported(session).get("requests.exceptions.SSLError") == 1
    # The configuration request, on Python's own stack, says why: the probe failed the same way.
    status = delivery_header(session)
    assert status["failure"] == "tls_untrusted" and status["probe"] == "tls_untrusted"
    assert "ok_age" not in status


def delivery_header(session):
    """The configuration request's ``X-Struct-Delivery`` header, as key/value pairs, once the
    start probe (which runs beside the first batch) has its answer."""
    deadline = time.monotonic() + 5
    while True:
        value = session.owner.client.delivery_status()
        pairs = dict(part.split("=", 1) for part in value.split("; "))
        if "probe" in pairs or time.monotonic() > deadline:
            return pairs
        time.sleep(0.01)


def test_the_configuration_request_carries_delivery_status(deliver, app, monkeypatch):
    session, receiver = deliver([(503, ())])
    capture(session, app, [1])
    session.flush()
    session.settled()
    session.owner.tick()  # The controller's next once-a-second pass, with native events active.
    status = delivery_header(session)
    assert status["v"] == "1" and status["probe"] == "ok"
    assert status["failure"] == "http_503"
    assert 0 <= float(status["ok_age"]) < 10 and 0 <= float(status["failure_age"]) < 10
    assert status["latest"] == "ok"  # The 503 came first, then the batch was accepted.
    assert 0 <= float(status["tick_age"]) < 5  # Seconds since that pass.
    assert "refused" not in status
    # The poller sends it and is told when the server answered.
    owner = session.owner._native_events
    assert session.owner.client.delivery_status == owner.delivery_header
    assert session.owner.client.delivery_answered == owner.delivery_answered


def test_refusals_are_sent_until_a_request_carrying_them_is_answered(deliver, app, monkeypatch):
    session, receiver = deliver()
    capture(session, app, [1])
    owner = session.owner._native_events
    native = owner.native

    class Counting:
        def __init__(self, counts):
            self.counts = counts

        def delivery_status(self):
            return {**native.delivery_status(), "refused": dict(self.counts)}

    monkeypatch.setattr(owner, "native", Counting({"queue_full": 5}))
    assert "refused=queue_full:5" in owner.delivery_header()
    assert "refused=queue_full:5" in owner.delivery_header()  # Not answered yet: sent again.
    owner.delivery_answered()
    assert "refused" not in owner.delivery_header()
    monkeypatch.setattr(owner, "native", Counting({"queue_full": 7, "record_too_large": 1}))
    assert "refused=queue_full:2,record_too_large:1" in owner.delivery_header()
    # A status past the server's 512-character bound is left out, never sent cut.
    monkeypatch.setattr(owner, "native", Counting({f"reason_{index:02}_{'x' * 20}": 10**12 for index in range(20)}))
    assert owner.delivery_header() is None


def test_a_shared_environment_write_during_delivery_is_safe(deliver, app, monkeypatch):
    """Rust never reads the environment while Python writes it: routing sets are built holding the GIL."""
    session, receiver = deliver()
    session.install([one_int(app)])
    stop = threading.Event()

    def churn():
        n = 0
        while not stop.is_set():
            os.environ["STRUCT_TEST_CHURN"] = str(n)
            n += 1

    writer = threading.Thread(target=churn)
    writer.start()
    try:
        for value in range(200):
            assert app.run(value) == value
            if value % 20 == 0:
                # A changed setting, so each refresh builds a new routing set.
                monkeypatch.setenv("NO_PROXY", f"example-{value}.invalid")
                session.owner._native_events.refresh_routing()
        session.flush()
    finally:
        stop.set()
        writer.join()
        os.environ.pop("STRUCT_TEST_CHURN", None)
    session.settled()
    assert outcomes(session) == {"accepted": 200}
