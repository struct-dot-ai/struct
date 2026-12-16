"""The SDK's own HTTP sessions after the host forks: the child exits normally and uses its own sockets."""

from __future__ import annotations

import http.server
import os
import subprocess
import sys
import threading
from typing import Any, Iterator

import pytest
import requests
import requests.utils

from struct_sdk import _fork_safe_http
from struct_sdk.core import (
    _StructLogExporter,
    _StructMetricExporter,
    _StructSpanExporter,
)

pytestmark = pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")


@pytest.fixture
def server() -> Iterator[tuple[str, list[int]]]:
    """A keep-alive HTTP server, and the client port of each request it answers."""
    ports: list[int] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def _answer(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            if length:
                self.rfile.read(length)
            ports.append(self.client_address[1])
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        do_GET = _answer  # noqa: N815 - the name http.server looks up
        do_POST = _answer  # noqa: N815

        def log_message(self, *_: Any) -> None:
            pass

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    httpd.daemon_threads = True
    thread = threading.Thread(
        target=httpd.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
    )
    thread.start()
    yield f"http://127.0.0.1:{httpd.server_address[1]}/", ports
    httpd.shutdown()
    httpd.server_close()
    thread.join(5)


# Waits for the forked child: its exit code, or 7 if it hung.
_WAIT_FOR_CHILD = """
deadline = time.monotonic() + 10
while time.monotonic() < deadline:
    finished, status = os.waitpid(pid, os.WNOHANG)
    if finished:
        code = os.waitstatus_to_exitcode(status)
        break
    time.sleep(0.02)
else:
    os.kill(pid, 9)
    code = 7
"""


def _run(code: str) -> subprocess.CompletedProcess[str]:
    # On macOS, requests reads system proxy settings through a framework that crashes after fork.
    env = {**os.environ, "NO_PROXY": "*"}
    return subprocess.run(
        [sys.executable, "-W", "ignore::DeprecationWarning", "-c", code],
        timeout=30,
        capture_output=True,
        text=True,
        env=env,
    )


def test_a_child_forked_while_a_thread_holds_the_pool_locks_exits_normally(
    server: tuple[str, list[int]],
) -> None:
    url, _ = server
    code = f"""
import os, sys, threading, time
from struct_sdk._fork_safe_http import fork_safe_session
session = fork_safe_session()
session.get({url!r}).close()
pools = session.get_adapter({url!r}).poolmanager.pools
connections = pools[next(iter(pools.keys()))].pool
held, done = threading.Event(), threading.Event()

def hold():
    # Where an export thread is for a moment in every request: inside the pool's locks.
    with pools.lock, connections.mutex:
        held.set()
        done.wait()

threading.Thread(target=hold, daemon=True).start()
held.wait()
pid = os.fork()
if pid == 0:
    sys.exit(0)  # A normal exit, which runs urllib3's cleanup of every pool.
done.set()
{_WAIT_FOR_CHILD}
sys.exit(code)
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr
    assert done.stderr == ""


def test_a_child_sends_on_its_own_connection_and_the_parent_keeps_its_own(
    server: tuple[str, list[int]],
) -> None:
    url, ports = server
    code = f"""
import os, sys, time
from struct_sdk._fork_safe_http import fork_safe_session
session = fork_safe_session()
session.get({url!r}).close()
pid = os.fork()
if pid == 0:
    sys.exit(0 if session.get({url!r}).status_code == 200 else 4)
{_WAIT_FOR_CHILD}
if code:
    sys.exit(code)
sys.exit(0 if session.get({url!r}).status_code == 200 else 5)
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr
    parent_first, child, parent_again = ports
    assert child != parent_first  # The child opened its own connection.
    assert parent_again == parent_first  # The parent's connection survived the child.


def test_a_child_forked_while_a_thread_holds_the_cookie_lock_still_sends(
    server: tuple[str, list[int]],
) -> None:
    # Every response passes through the session's cookie jar, under its lock.
    url, _ = server
    code = f"""
import os, sys, threading, time
from struct_sdk._fork_safe_http import fork_safe_session
session = fork_safe_session()
session.get({url!r}).close()
held, done = threading.Event(), threading.Event()

def hold():
    with session.cookies._cookies_lock:
        held.set()
        done.wait()

threading.Thread(target=hold, daemon=True).start()
held.wait()
pid = os.fork()
if pid == 0:
    sys.exit(0 if session.get({url!r}).status_code == 200 else 4)
done.set()
{_WAIT_FOR_CHILD}
sys.exit(code)
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr
    assert done.stderr == ""


def test_a_child_forked_during_a_first_send_can_still_send(
    server: tuple[str, list[int]],
) -> None:
    # requests imports netrc when checking environment authentication; trust_env=False skips it.
    # A child forked during the first import on a background thread inherits the held lock.
    url, _ = server
    code = f"""
import importlib.machinery, os, sys, threading, time
importing, done = threading.Event(), threading.Event()

class SlowNetrcImport:
    # Slow while netrc's own code runs, as a background thread's first import is at a fork.
    def find_spec(self, name, path=None, target=None):
        if name != "netrc" or threading.current_thread() is threading.main_thread():
            return None
        spec = importlib.machinery.PathFinder.find_spec(name, path)
        loader = spec.loader

        class Slow:
            def create_module(self, spec):
                return loader.create_module(spec)

            def exec_module(self, module):
                importing.set()
                done.wait()
                loader.exec_module(module)

        spec.loader = Slow()
        return spec

sys.meta_path.insert(0, SlowNetrcImport())
import requests
from struct_sdk._fork_safe_http import fork_safe_session
session = fork_safe_session()
sending = threading.Thread(target=lambda: session.get({url!r}).close(), daemon=True)
sending.start()
while sending.is_alive() and not importing.is_set():
    time.sleep(0.01)
pid = os.fork()
if pid == 0:
    host = requests.get({url!r}, timeout=5).status_code
    struct = session.get({url!r}, timeout=5).status_code
    os._exit(0 if host == struct == 200 else 4)
done.set()
{_WAIT_FOR_CHILD}
sys.exit(code)
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr


def test_a_real_span_exporter_sends_from_a_forked_child_on_its_own_connection(
    server: tuple[str, list[int]],
) -> None:
    url, ports = server
    code = f"""
import os, sys, time
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from struct_sdk.core import _StructSpanExporter
provider = TracerProvider()
provider.add_span_processor(SimpleSpanProcessor(_StructSpanExporter(endpoint={url!r})))
tracer = provider.get_tracer("fork-test")
tracer.start_span("parent").end()
pid = os.fork()
if pid == 0:
    tracer.start_span("child").end()
    sys.exit(0)
{_WAIT_FOR_CHILD}
if code:
    sys.exit(code)
tracer.start_span("parent-again").end()
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr
    parent_first, child, parent_again = ports
    assert child != parent_first
    assert parent_again == parent_first


def test_a_metric_reader_forked_mid_export_can_export_again_in_the_child() -> None:
    # OpenTelemetry holds the reader's export lock for the whole POST, and restarts only its thread
    # in a forked child.
    code = f"""
import os, sys, threading, time
from struct_sdk.core import _StructMetricExporter, _StructMetricReader
reader = _StructMetricReader(
    _StructMetricExporter(endpoint="http://127.0.0.1:9/v1/metrics"),
    isolate_collection=True,
    export_interval_millis=60_000,
)
held, done = threading.Event(), threading.Event()

def hold():
    with reader._export_lock:
        held.set()
        done.wait()

threading.Thread(target=hold, daemon=True).start()
held.wait()
pid = os.fork()
if pid == 0:
    os._exit(0 if reader._export_lock.acquire(timeout=2) else 4)
done.set()
{_WAIT_FOR_CHILD}
sys.exit(code)
"""
    done = _run(code)
    assert done.returncode == 0, done.stderr


@pytest.mark.parametrize(
    "exporter_class", [_StructSpanExporter, _StructLogExporter, _StructMetricExporter]
)
def test_struct_exporters_send_through_fork_safe_sessions(exporter_class: Any) -> None:
    before = set(_fork_safe_http._sessions)  # noqa: SLF001
    exporter = exporter_class(endpoint="http://127.0.0.1:9/v1/x")
    assert len(set(_fork_safe_http._sessions) - before) == 1  # noqa: SLF001
    exporter.shutdown()


def _forked_on_macos(monkeypatch):
    """This process as a forked child on macOS, where the system proxy settings must not be read:
    the lookups that read them raise if called."""
    import urllib.request

    monkeypatch.setattr(_fork_safe_http, "_forked", True)
    monkeypatch.setattr(sys, "platform", "darwin")

    def system_settings(*_args, **_kwargs):
        raise AssertionError("a forked child on macOS read the system proxy settings")

    monkeypatch.setattr(urllib.request, "getproxies", system_settings)
    monkeypatch.setattr(urllib.request, "proxy_bypass", system_settings)
    monkeypatch.setattr(requests.utils, "getproxies", system_settings, raising=False)
    monkeypatch.setattr(requests.utils, "proxy_bypass", system_settings, raising=False)
    return _fork_safe_http


def test_a_forked_child_on_macos_reuses_what_the_parent_resolved(monkeypatch):
    session = requests.Session()
    url = "https://ingest.example/v1/logs"
    monkeypatch.setattr(
        _fork_safe_http,
        "_resolved_proxies",
        {_fork_safe_http._origin(url): {"https": "http://corp:3128"}},
    )
    module = _forked_on_macos(monkeypatch)
    settings = module.environment_settings(session, url, True)
    assert settings["proxies"] == {"https": "http://corp:3128"}
    assert settings["stream"] is True and settings["verify"] is True


@pytest.mark.parametrize(
    ("variables", "expected"),
    [
        ({}, {}),
        ({"HTTPS_PROXY": "http://env:8080"}, {"https": "http://env:8080"}),
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "ingest.example"}, {}),
        # As urllib's environment matching: a leading dot, any case, the domain itself.
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": ".ingest.example"}, {}),
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": ".INGEST.EXAMPLE"}, {}),
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "example"}, {}),
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "other.example"}, {"https": "http://env:8080"}),
        # requests' own check falls back to NO_PROXY when no_proxy is empty; urllib's doesn't.
        ({"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "ingest.example", "no_proxy": ""}, {}),
        (
            {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "*", "no_proxy": ""},
            {"https": "http://env:8080"},
        ),
        ({"REQUESTS_CA_BUNDLE": "/etc/bundle.pem"}, {}),
    ],
)
def test_a_forked_child_on_macos_with_nothing_resolved_reads_the_environment_alone(
    monkeypatch, variables, expected
):
    for name in (
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
        "ALL_PROXY",
        "all_proxy",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
    ):
        monkeypatch.delenv(name, raising=False)
    for name, value in variables.items():
        monkeypatch.setenv(name, value)
    monkeypatch.setattr(_fork_safe_http, "_resolved_proxies", {})
    module = _forked_on_macos(monkeypatch)
    settings = module.environment_settings(
        requests.Session(), "https://ingest.example/v1/logs", None
    )
    assert settings["proxies"] == expected
    assert settings["verify"] == variables.get("REQUESTS_CA_BUNDLE", True)


def test_before_any_fork_settings_are_requests_own_and_remembered(monkeypatch):
    monkeypatch.setattr(_fork_safe_http, "_resolved_proxies", {})
    monkeypatch.setattr(_fork_safe_http, "_forked", False)
    session = requests.Session()
    url = "https://ingest.example/v1/traces"
    settings = _fork_safe_http.environment_settings(session, url, True)
    assert settings == session.merge_environment_settings(url, {}, True, None, None)
    assert (
        _fork_safe_http._resolved_proxies[_fork_safe_http._origin(url)]
        == settings["proxies"]
    )


def test_resolved_proxies_are_kept_per_origin_and_bounded(monkeypatch):
    monkeypatch.setattr(_fork_safe_http, "_resolved_proxies", {})
    monkeypatch.setattr(_fork_safe_http, "_forked", False)
    session = requests.Session()
    # Artifact downloads under one host are one origin: one entry, however many URLs.
    for index in range(1000):
        _fork_safe_http.environment_settings(
            session, f"https://api.example/artifacts/{index}", True
        )
    # Filtered by host: an exporter or poller thread a previous test left running records its own
    # origin in the same cache.
    assert [o for o in _fork_safe_http._resolved_proxies if o[1] == "api.example"] == [
        ("https", "api.example", None)
    ]
    # Many origins: the oldest go first, and the count stays at the bound.
    for index in range(200):
        _fork_safe_http.environment_settings(
            session, f"https://host{index}.example/v1/logs", True
        )
    assert len(_fork_safe_http._resolved_proxies) == _fork_safe_http._MAX_RESOLVED
    assert ("https", "host199.example", None) in _fork_safe_http._resolved_proxies
    assert ("https", "api.example", None) not in _fork_safe_http._resolved_proxies


@pytest.mark.skipif(sys.platform == "darwin", reason="requests reads the system settings on macOS")
@pytest.mark.parametrize(
    ("url", "no_proxy"),
    [
        ("https://ingest.example/v1/logs", "ingest.example"),
        ("https://ingest.example/v1/logs", ".ingest.example"),
        ("https://ingest.example/v1/logs", ".INGEST.EXAMPLE"),
        ("https://api.ingest.example/v1/logs", "ingest.example"),
        ("https://ingest.example/v1/logs", "example"),
        ("https://ingest.example/v1/logs", "other.example"),
        ("https://ingest.example:8443/v1/logs", "ingest.example:8443"),
        ("https://ingest.example/v1/logs", "*"),
        ("https://10.1.2.3/v1/logs", "10.0.0.0/8"),
        ("https://10.1.2.3/v1/logs", "192.168.0.0/16"),
        ("https://10.1.2.3/v1/logs", "10.1.2.3"),
        ("https://ingest.example/v1/logs", "a.example, ingest.example"),
        ("https://10.1.2.3/v1/logs", "0.1.2.3"),
        ("https://10.1.2.3/v1/logs", "2.3"),
        ("https://ingest.example/v1/logs", "other.example,*"),
        ("https://ingest.example:8443/v1/logs", "ingest.example:9000"),
    ],
)
def test_the_environment_bypass_matches_requests_where_it_reads_only_the_environment(
    monkeypatch, url, no_proxy
):
    for name in ("NO_PROXY", "no_proxy"):
        monkeypatch.delenv(name, raising=False)
    expected = requests.utils.should_bypass_proxies(url, no_proxy=no_proxy)
    assert _fork_safe_http._bypassed(url, no_proxy) == expected


@pytest.mark.skipif(sys.platform == "darwin", reason="requests reads the system settings on macOS")
@pytest.mark.parametrize(
    "variables",
    [
        {"HTTPS_PROXY": "http://env:8080"},
        {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "ingest.example"},
        {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "ingest.example", "no_proxy": ""},
        {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "*", "no_proxy": ""},
        {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "other.example", "no_proxy": "ingest.example"},
        {"HTTPS_PROXY": "http://env:8080", "NO_PROXY": "ingest.example", "no_proxy": "other.example"},
        {"https_proxy": "http://env:8080", "no_proxy": ".example"},
    ],
)
def test_the_environment_proxies_match_requests_for_each_pair_of_variables(monkeypatch, variables):
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy",
                 "ALL_PROXY", "all_proxy", "REQUEST_METHOD"):
        monkeypatch.delenv(name, raising=False)
    for name, value in variables.items():
        monkeypatch.setenv(name, value)
    url = "https://ingest.example/v1/logs"
    expected = requests.utils.get_environ_proxies(url)
    expected.pop("no", None)
    assert _fork_safe_http._environment_proxies(url) == expected
