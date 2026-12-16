"""One proxy and trust resolution for everything Struct sends.

The configuration poller, Rust delivery's routing set and the span, log and metric exporters
resolve the proxy and the trusted CAs for a URL with the same function
(`_fork_safe_http.environment_settings`). The host's OpenTelemetry TLS variables, which configure
its own OTLP backend, never change what Struct trusts or the client certificate it presents.
"""

from __future__ import annotations

import logging
import os
import sys
import urllib.request
from typing import Any, Callable

import pytest
import requests
import requests.adapters
import requests.utils
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import PeriodicExportingMetricReader
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor

from struct_sdk import _fork_safe_http, core
from struct_sdk._observations.native_events import batch_url
from struct_sdk._observations.routing import RoutingResolver

ENDPOINT = "https://ingest.example.com"
API = "https://api.example.com"
VARIABLES = (
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "SSL_CERT_FILE",
    *(
        f"OTEL_EXPORTER_OTLP_{scope}{kind}"
        for scope in ("", "TRACES_", "LOGS_", "METRICS_")
        for kind in ("CERTIFICATE", "CLIENT_CERTIFICATE", "CLIENT_KEY")
    ),
)


@pytest.fixture(autouse=True)
def clean(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in VARIABLES:
        monkeypatch.delenv(name, raising=False)
    # Only the environment, as on Linux: macOS's and Windows' system proxy settings stay out.
    monkeypatch.setattr(
        requests.utils, "getproxies", urllib.request.getproxies_environment
    )
    monkeypatch.setattr(
        requests.utils, "proxy_bypass", urllib.request.proxy_bypass_environment
    )
    monkeypatch.setattr(_fork_safe_http, "_resolved_proxies", {})
    monkeypatch.setattr(core, "_otlp_certificate_warned_pid", None)


@pytest.fixture()
def sent(
    real_otlp_export: None, monkeypatch: pytest.MonkeyPatch
) -> list[dict[str, Any]]:
    """The settings each request from Struct's exporters reached the adapter with."""
    found: list[dict[str, Any]] = []

    def receive(
        self: Any, request: requests.PreparedRequest, **kwargs: Any
    ) -> requests.Response:
        found.append({"url": request.url, **kwargs})
        response = requests.Response()
        response.status_code = 200
        response._content = b""
        return response

    monkeypatch.setattr(requests.adapters.HTTPAdapter, "send", receive)
    return found


def _export_span() -> None:
    exporter = core._StructSpanExporter(
        endpoint=f"{ENDPOINT}/v1/traces", headers={}, timeout=5
    )
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    provider.get_tracer("app").start_span("charge").end()
    provider.shutdown()


def _export_log() -> None:
    exporter = core._StructLogExporter(
        endpoint=f"{ENDPOINT}/v1/logs", headers={}, timeout=5
    )
    provider = LoggerProvider(shutdown_on_exit=False)
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    provider.get_logger("app").emit(event_name="ordinary", body="hello")
    provider.shutdown()


def _export_metric() -> None:
    exporter = core._StructMetricExporter(
        endpoint=f"{ENDPOINT}/v1/metrics", headers={}, timeout=5
    )
    reader = PeriodicExportingMetricReader(exporter, export_interval_millis=3_600_000)
    provider = MeterProvider(metric_readers=[reader], shutdown_on_exit=False)
    provider.get_meter("app").create_counter("orders").add(1)
    provider.force_flush()
    provider.shutdown()


EXPORTS: dict[str, Callable[[], None]] = {
    "span": _export_span,
    "log": _export_log,
    "metric": _export_metric,
}


def _poller_settings(url: str) -> dict[str, Any]:
    return _fork_safe_http.environment_settings(
        _fork_safe_http.fork_safe_session(), url, True
    )


@pytest.mark.parametrize("signal", EXPORTS)
@pytest.mark.parametrize("bundle", [None, "/corp/ca-bundle.pem"])
def test_exports_ignore_the_hosts_otlp_tls_variables(
    sent: list[dict[str, Any]],
    monkeypatch: pytest.MonkeyPatch,
    signal: str,
    bundle: str | None,
) -> None:
    # The host's settings for its own collector: neither its CA nor its client certificate is
    # Struct's, whichever OpenTelemetry release reads them.
    for scope in ("", "TRACES_", "LOGS_", "METRICS_"):
        monkeypatch.setenv(
            f"OTEL_EXPORTER_OTLP_{scope}CERTIFICATE",
            f"/host/{scope or 'all_'}collector-ca.pem",
        )
        monkeypatch.setenv(
            f"OTEL_EXPORTER_OTLP_{scope}CLIENT_CERTIFICATE", "/host/client.pem"
        )
        monkeypatch.setenv(f"OTEL_EXPORTER_OTLP_{scope}CLIENT_KEY", "/host/client.key")
    if bundle is not None:
        monkeypatch.setenv("REQUESTS_CA_BUNDLE", bundle)
    EXPORTS[signal]()
    assert sent, "nothing was exported"
    for request in sent:
        expected = _poller_settings(request["url"])
        assert request["verify"] == expected["verify"] == (bundle or True)
        assert request["cert"] is None


@pytest.mark.parametrize("signal", EXPORTS)
@pytest.mark.parametrize(
    ("variables", "export_proxy", "poll_proxy"),
    [
        (
            {"HTTPS_PROXY": "http://corp:s3cret@proxy.corp:3128"},
            "http://corp:s3cret@proxy.corp:3128",
            "http://corp:s3cret@proxy.corp:3128",
        ),
        (
            {
                "https_proxy": "https://proxy.corp:3129",
                "REQUESTS_CA_BUNDLE": "/corp/ca.pem",
            },
            "https://proxy.corp:3129",
            "https://proxy.corp:3129",
        ),
        (
            {"ALL_PROXY": "http://proxy.corp:3128"},
            "http://proxy.corp:3128",
            "http://proxy.corp:3128",
        ),
        # Struct's API bypasses the proxy, its ingest doesn't.
        (
            {"HTTPS_PROXY": "http://proxy.corp:3128", "NO_PROXY": "api.example.com"},
            "http://proxy.corp:3128",
            None,
        ),
        (
            {"HTTPS_PROXY": "http://proxy.corp:3128", "NO_PROXY": ".example.com"},
            None,
            None,
        ),
        ({"HTTPS_PROXY": "http://proxy.corp:3128", "no_proxy": "*"}, None, None),
    ],
)
def test_every_path_picks_the_same_proxy_and_trust_for_a_destination(
    sent: list[dict[str, Any]],
    monkeypatch: pytest.MonkeyPatch,
    signal: str,
    variables: dict[str, str],
    export_proxy: str | None,
    poll_proxy: str | None,
) -> None:
    for name, value in variables.items():
        monkeypatch.setenv(name, value)
    EXPORTS[signal]()
    routing = RoutingResolver(batch_url(ENDPOINT)).resolve()
    poll = _poller_settings(f"{API}/api/observations/runtime/config")
    assert routing.proxy == export_proxy
    assert requests.utils.select_proxy(f"{API}/", poll["proxies"]) == poll_proxy
    assert routing.ca_files[0] == variables.get(
        "REQUESTS_CA_BUNDLE", requests.utils.DEFAULT_CA_BUNDLE_PATH
    )
    assert sent, "nothing was exported"
    for request in sent:
        assert (
            requests.utils.select_proxy(request["url"], request["proxies"])
            == routing.proxy
        )
        assert request["verify"] == poll["verify"]


def test_a_forked_child_on_macos_exports_through_the_proxy_resolved_before_the_fork(
    sent: list[dict[str, Any]], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("HTTPS_PROXY", "http://env-only:8080")
    monkeypatch.setattr(
        _fork_safe_http,
        "_resolved_proxies",
        {
            _fork_safe_http._origin(f"{ENDPOINT}/v1/traces"): {
                "https": "http://system:3128"
            }
        },
    )
    monkeypatch.setattr(_fork_safe_http, "_forked", True)
    monkeypatch.setattr(sys, "platform", "darwin")

    def system_settings(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("a forked child on macOS read the system proxy settings")

    for module in (urllib.request, requests.utils):
        monkeypatch.setattr(module, "getproxies", system_settings, raising=False)
        monkeypatch.setattr(module, "proxy_bypass", system_settings, raising=False)
    _export_span()
    (request,) = sent
    assert request["proxies"] == {"https": "http://system:3128"}
    assert request["verify"] is True and request["cert"] is None


def _struct_warnings(caplog: pytest.LogCaptureFixture) -> list[logging.LogRecord]:
    return [
        r
        for r in caplog.records
        if r.name == "struct_sdk" and r.levelno >= logging.WARNING
    ]


@pytest.mark.parametrize(
    "name",
    [
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
    ],
)
def test_an_otel_certificate_without_a_requests_bundle_warns_once_without_its_path(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture, name: str
) -> None:
    monkeypatch.setenv(name, "/secret/team-x/collector-ca.pem")
    caplog.set_level(logging.DEBUG, logger="struct_sdk")
    for _ in range(2):
        for exporter in (
            core._StructSpanExporter(endpoint=f"{ENDPOINT}/v1/traces"),
            core._StructLogExporter(endpoint=f"{ENDPOINT}/v1/logs"),
            core._StructMetricExporter(endpoint=f"{ENDPOINT}/v1/metrics"),
        ):
            exporter.shutdown()
    (warning,) = _struct_warnings(caplog)
    message = warning.getMessage()
    assert name in message and "REQUESTS_CA_BUNDLE" in message
    assert "/secret" not in message and "collector-ca" not in message


@pytest.mark.parametrize(
    "variables",
    [
        {},
        {
            "OTEL_EXPORTER_OTLP_CERTIFICATE": "/host/ca.pem",
            "REQUESTS_CA_BUNDLE": "/corp/ca.pem",
        },
        {
            "OTEL_EXPORTER_OTLP_CERTIFICATE": "/host/ca.pem",
            "CURL_CA_BUNDLE": "/corp/ca.pem",
        },
        {"OTEL_EXPORTER_OTLP_CERTIFICATE": ""},
        {
            "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE": "/host/client.pem",
            "OTEL_EXPORTER_OTLP_CLIENT_KEY": "/host/k",
        },
    ],
)
def test_no_warning_when_struct_already_has_a_ca_bundle_or_no_otel_certificate(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    variables: dict[str, str],
) -> None:
    for name, value in variables.items():
        monkeypatch.setenv(name, value)
    caplog.set_level(logging.DEBUG, logger="struct_sdk")
    core._StructSpanExporter(endpoint=f"{ENDPOINT}/v1/traces").shutdown()
    assert not _struct_warnings(caplog)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_child_forked_after_the_warning_warns_once_itself(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_CERTIFICATE", "/secret/collector-ca.pem")
    core._StructSpanExporter(endpoint=f"{ENDPOINT}/v1/traces").shutdown()
    assert core._otlp_certificate_warned_pid == os.getpid()
    read, write = os.pipe()
    pid = os.fork()
    if pid == 0:
        warned = []
        handler = logging.Handler()
        handler.emit = lambda record: warned.append(record.levelno)  # type: ignore[method-assign]
        logging.getLogger("struct_sdk").addHandler(handler)
        for _ in range(2):
            core._StructSpanExporter(endpoint=f"{ENDPOINT}/v1/traces").shutdown()
        os.write(write, str(warned.count(logging.WARNING)).encode())
        os._exit(0)
    os.close(write)
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0
    assert os.read(read, 16) == b"1"
    os.close(read)
