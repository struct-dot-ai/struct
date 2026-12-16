"""Rust delivery's proxy and trust settings, resolved by Python the way `requests` resolves them."""

from __future__ import annotations

import os
import time

import certifi
import pytest

from struct_sdk._observations.routing import RoutingResolver

URL = "https://ingest.example.com/v1/observations/batches"
VARIABLES = (
    "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy",
    "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "SSL_CERT_FILE",
)


@pytest.fixture(autouse=True)
def clean(monkeypatch):
    for name in VARIABLES:
        monkeypatch.delenv(name, raising=False)
    # Keeps macOS's and Windows' system proxy settings out of the cases below: only the
    # environment, as on Linux.
    import requests.utils
    import urllib.request

    monkeypatch.setattr(requests.utils, "getproxies", urllib.request.getproxies_environment)
    monkeypatch.setattr(requests.utils, "proxy_bypass", urllib.request.proxy_bypass_environment)


@pytest.mark.parametrize("name", ["HTTPS_PROXY", "https_proxy", "ALL_PROXY"])
def test_the_proxy_comes_from_each_variable_requests_reads(monkeypatch, name):
    monkeypatch.setenv(name, "http://user:secret@proxy.local:3128")
    assert RoutingResolver(URL).resolve().proxy == "http://user:secret@proxy.local:3128"


def test_rust_uses_only_proxies_it_reaches_as_requests_does(monkeypatch):
    assert RoutingResolver(URL).resolve().rust_can_use_proxy
    monkeypatch.setenv("HTTPS_PROXY", "http://user:secret@proxy.local:3128")
    assert RoutingResolver(URL).resolve().rust_can_use_proxy
    # `requests` sends "páss" as Latin-1; Rust's client would send UTF-8.
    monkeypatch.setenv("HTTPS_PROXY", "http://user:p%C3%A1ss@proxy.local:3128")
    assert not RoutingResolver(URL).resolve().rust_can_use_proxy
    monkeypatch.setenv("HTTPS_PROXY", "http://%C3%BCser:secret@proxy.local:3128")
    assert not RoutingResolver(URL).resolve().rust_can_use_proxy
    # A user with no password: `requests` sends no credentials, Rust would send the name.
    monkeypatch.setenv("HTTPS_PROXY", "http://user@proxy.local:3128")
    assert not RoutingResolver(URL).resolve().rust_can_use_proxy
    monkeypatch.setenv("HTTPS_PROXY", "http://user:@proxy.local:3128")
    assert RoutingResolver(URL).resolve().rust_can_use_proxy
    # An empty user name: `requests` sends nothing, Rust would send ":pass".
    monkeypatch.setenv("HTTPS_PROXY", "http://:pass@proxy.local:3128")
    assert not RoutingResolver(URL).resolve().rust_can_use_proxy
    # A proxy with no scheme is HTTP, as `requests` reads it, credentials included.
    monkeypatch.setenv("HTTPS_PROXY", "//user:p%C3%A1ss@proxy.local:3128")
    routing = RoutingResolver(URL).resolve()
    assert routing.proxy == "http://user:p%C3%A1ss@proxy.local:3128" and not routing.rust_can_use_proxy
    # A SOCKS proxy is left to `requests`, with or without credentials.
    for socks in ("socks5://proxy.local:1080", "socks5h://user:pass@proxy.local:1080", "socks4://alice@proxy.local:1080"):
        monkeypatch.setenv("HTTPS_PROXY", socks)
        assert not RoutingResolver(URL).resolve().rust_can_use_proxy, socks
    # Credentials that are not UTF-8.
    monkeypatch.setenv("HTTPS_PROXY", "http://%E9:%E9@proxy.local:3128")
    assert not RoutingResolver(URL).resolve().rust_can_use_proxy


def test_no_proxy_applies_and_an_http_proxy_is_not_used_for_https(monkeypatch):
    monkeypatch.setenv("HTTP_PROXY", "http://plain.local:3128")
    assert RoutingResolver(URL).resolve().proxy is None
    monkeypatch.setenv("HTTPS_PROXY", "http://proxy.local:3128")
    monkeypatch.setenv("NO_PROXY", "ingest.example.com")
    assert RoutingResolver(URL).resolve().proxy is None


def test_trust_comes_from_requests_ca_bundle_then_curl_ca_bundle_then_certifi(monkeypatch, tmp_path):
    first, second = tmp_path / "a.pem", tmp_path / "b.pem"
    first.write_text("a")
    second.write_text("b")
    assert RoutingResolver(URL).resolve().ca_files[0] == certifi.where()
    monkeypatch.setenv("CURL_CA_BUNDLE", str(second))
    assert RoutingResolver(URL).resolve().ca_files[0] == str(second)
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", str(first))
    assert RoutingResolver(URL).resolve().ca_files[0] == str(first)


def test_a_ca_directory_is_passed_as_a_directory(monkeypatch, tmp_path):
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", str(tmp_path))
    routing = RoutingResolver(URL).resolve()
    assert routing.ca_dirs[0] == str(tmp_path)
    assert str(tmp_path) not in routing.ca_files


def test_ssl_cert_file_stays_ignored(monkeypatch, tmp_path):
    pem = tmp_path / "ignored.pem"
    pem.write_text("x")
    monkeypatch.setenv("SSL_CERT_FILE", str(pem))
    routing = RoutingResolver(URL).resolve()
    assert str(pem) not in routing.ca_files


def test_a_ca_file_replaced_in_place_is_a_new_routing_set(monkeypatch, tmp_path):
    pem = tmp_path / "bundle.pem"
    pem.write_text("one")
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", str(pem))
    resolver = RoutingResolver(URL)
    before = resolver.resolve()
    assert resolver.resolve() == before
    pem.write_text("rotated bundle")
    os.utime(pem, ns=(time.time_ns(), time.time_ns() + 1_000_000))
    after = resolver.resolve()
    assert after != before and after.ca_files == before.ca_files
