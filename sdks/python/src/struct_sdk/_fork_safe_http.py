"""HTTP sessions for the SDK's own requests, which a forked child can keep using and exit with.

Background threads send through these sessions, and each request holds its connection pool's locks
for a moment. When the host forks during that moment, the child's copies of those locks stay held
for good, since the thread that held them doesn't exist there. urllib3 takes them again to close a
pool, when the pool is collected and at exit, so the child would hang on its way out. The child
would also inherit the parent's open connections, and its next request could write to a socket
the parent is still using.

So after a fork, the child gives each session a fresh cookie jar and its pools fresh locks, then
discards the pools, closing the idle connections in them. Only the child's copies of those sockets
close; that sends nothing, so the parent's connections carry on. A connection a thread was using at
the fork isn't in a pool, so the child leaves it open and never uses it. The session itself stays
usable, and the child's next request opens a connection of its own.

Every request Struct sends gets its proxy and trust from one function, `environment_settings`: the
Observations poller, Rust delivery's routing set and, through these sessions, the span, log and
metric exporters. It resolves them as ``requests`` does from the environment, and keeps out what a
caller or the session carries: OpenTelemetry's exporters hand theirs the host's
``OTEL_EXPORTER_OTLP_*CERTIFICATE`` and client certificate, which configure the host's own backend.

On macOS, ``requests`` also reads the system proxy settings for every request, through Apple's
SystemConfiguration framework, which a process forked without exec can't use safely: the call can
hang or the process be killed. So a forked child there never makes it: it gives each request what
the process resolved for that URL before the fork, or failing that the environment's proxy
variables alone.

``requests`` also imports ``netrc`` when it looks up authentication from the environment (sessions
with ``trust_env=False`` skip that). A first import on a background thread holds that module's
import lock while it runs, and a child forked meanwhile keeps the lock held for good: every later
``requests`` call there that needs ``netrc``, the host's own included, would hang. So it is
imported here, before any of the SDK's threads sends.
"""

from __future__ import annotations

import netrc  # noqa: F401
import os
import sys
import threading
import urllib.request
import weakref
from typing import Any, Callable, cast
from urllib.parse import urlsplit

import requests
import requests.cookies
import requests.utils
from requests.sessions import merge_setting

from struct_sdk._logging import own_logger

logger = own_logger("struct_sdk")

# Sessions belong to requests, not to us, so they're tracked here rather than marked.
_sessions: weakref.WeakSet[requests.Session] = weakref.WeakSet()

# The proxies `requests` resolved for each origin (scheme, host, port) the SDK sends to, as of its
# last request before any fork: what a forked child on macOS reuses. Proxies depend only on the
# origin, so artifact downloads under one host share an entry; bounded all the same, oldest
# entry evicted first, and an evicted origin falls back to the proxy variables alone.
_resolved_proxies: dict[tuple[str, str, int | None], dict[str, str]] = {}
_MAX_RESOLVED = 64


def _origin(url: str) -> tuple[str, str, int | None]:
    parsed = urlsplit(url)
    return parsed.scheme, (parsed.hostname or ""), parsed.port


# Set in a child after a fork: this process may not use the system proxy settings on macOS.
_forked = False


def _environment_proxies(url: str) -> dict[str, str]:
    """The proxy variables alone, as ``requests`` reads them, without the system settings.

    ``requests`` reads ``NO_PROXY`` twice, with different precedence: its own check takes
    ``no_proxy`` unless that is empty, then ``NO_PROXY``; urllib's environment fallback takes
    ``no_proxy`` whenever it is set, so an empty one turns the fallback off."""
    proxies = urllib.request.getproxies_environment()
    environment_no_proxy = proxies.pop("no", None)
    no_proxy = os.environ.get("no_proxy") or os.environ.get("NO_PROXY")
    return {} if _bypassed(url, no_proxy, environment_no_proxy or "") else proxies


# urllib's environment-only matching, which reads no system setting. Typeshed leaves it out.
_proxy_bypass_environment: Callable[[str, dict[str, str]], bool] = cast(
    Any, urllib.request
).proxy_bypass_environment


def _bypassed(
    url: str, no_proxy: str | None, environment_no_proxy: str | None = None
) -> bool:
    """Whether ``NO_PROXY`` exempts ``url``, as ``requests`` decides without the system settings
    (``should_bypass_proxies``). First its own matching: an IPv4 host against address and CIDR
    entries only; any other host by plain suffix, with or without its port. Then the environment
    matching urllib applies once proxy variables are set: ``*`` as the whole value bypasses every
    host; otherwise a name matches itself and its subdomains, case-insensitively, a leading dot
    optional.
    ``environment_no_proxy`` is the value that fallback reads (urllib's ``no`` entry); left out,
    it reads ``no_proxy`` too, as when ``requests`` is handed one."""
    parsed = urlsplit(url)
    host = parsed.hostname
    if host is None:
        return True
    if environment_no_proxy is None:
        environment_no_proxy = no_proxy
    if no_proxy and _requests_bypass(parsed, host, no_proxy):
        return True
    if not environment_no_proxy:
        return False
    return bool(_proxy_bypass_environment(host, {"no": environment_no_proxy}))


def _requests_bypass(parsed: Any, host: str, no_proxy: str) -> bool:
    """``requests``' own ``NO_PROXY`` check, before it consults urllib."""
    entries = [entry for entry in no_proxy.replace(" ", "").split(",") if entry]
    if requests.utils.is_ipv4_address(host):
        for entry in entries:
            if requests.utils.is_valid_cidr(entry):
                if requests.utils.address_in_network(host, entry):
                    return True
            elif host == entry:
                return True
    else:
        with_port = f"{host}:{parsed.port}" if parsed.port else host
        if any(host.endswith(entry) or with_port.endswith(entry) for entry in entries):
            return True
    return False


def environment_settings(
    session: requests.Session, url: str, stream: Any
) -> dict[str, Any]:
    """Proxies and CA bundle from the environment for ``url``, as ``requests`` resolves them for a
    default session (``merge_environment_settings``): ``REQUESTS_CA_BUNDLE``, ``CURL_CA_BUNDLE``,
    else ``certifi``, and no client certificate, whatever ``session.verify`` and ``session.cert``
    hold. A forked child on macOS never reads the system proxy settings: it reuses the proxies
    resolved for ``url`` before the fork, or takes the proxy variables alone."""
    if not (_forked and sys.platform == "darwin"):
        settings = requests.Session.merge_environment_settings(session, url, {}, stream, True, None)
        settings["cert"] = None
        origin = _origin(url)
        _resolved_proxies.pop(origin, None)
        while len(_resolved_proxies) >= _MAX_RESOLVED:
            del _resolved_proxies[next(iter(_resolved_proxies))]
        _resolved_proxies[origin] = dict(settings["proxies"])
        return settings
    known = _resolved_proxies.get(_origin(url))
    proxies = dict(known) if known is not None else _environment_proxies(url)
    verify: Any = (
        os.environ.get("REQUESTS_CA_BUNDLE") or os.environ.get("CURL_CA_BUNDLE") or True
    )
    if not session.trust_env:
        proxies, verify = {}, True
    return {
        "proxies": merge_setting(proxies, session.proxies),
        "stream": merge_setting(stream, session.stream),
        "verify": verify,
        "cert": None,
    }


# From 4.17.0, ddtrace's requests and urllib3 integrations leave a request carrying this header
# untraced and without trace headers: it is how ddtrace marks its own OTLP exports
# (`ddtrace.internal.constants`). Struct's requests carry it for an app that turns ddtrace's urllib3
# integration on, which sees them below `_UntracedSession.send`. ddtrace is never imported.
DDTRACE_UNTRACED_HEADERS = {"dd-otlp-export": "true"}


class _UntracedSession(requests.Session):
    """A session whose ``send`` hands the request straight to its adapter.

    Tracers wrap ``requests.Session.send``, and one that ignores OpenTelemetry's suppression
    (ddtrace, in every release) would record Struct's exports as the app's work and add its trace
    headers to them. Nothing Struct sends needs what ``Session.send`` adds: it asks
    for no redirects and keeps no cookies. ``Session.request`` still resolves the proxies and CA
    bundle before calling this, with `environment_settings`.
    """

    def merge_environment_settings(
        self, url: Any, proxies: Any, stream: Any, verify: Any, cert: Any
    ) -> dict[str, Any]:
        # What the caller passes is OpenTelemetry's: the host's OTLP CA and client certificate.
        return environment_settings(self, url, stream)

    def send(
        self, request: requests.PreparedRequest, **kwargs: Any
    ) -> requests.Response:
        kwargs.pop("allow_redirects", None)
        response = self.get_adapter(request.url or "").send(request, **kwargs)
        if not kwargs.get("stream"):
            response.content  # noqa: B018 - reads the body, as Session.send does, so the connection returns to its pool
        return response


def fork_safe_session() -> requests.Session:
    """A new session that a forked child releases cleanly and that tracers leave alone. Every
    session the SDK owns uses this."""
    session = _UntracedSession()
    session.headers.update(DDTRACE_UNTRACED_HEADERS)
    _sessions.add(session)
    return session


def _release(session: requests.Session) -> None:
    """Give a session fresh locks, then discard its pools and close the idle connections in them."""
    try:
        # Every response passes through the cookie jar under its lock. Struct sends no cookies, so a
        # fresh jar loses nothing.
        session.cookies = requests.cookies.RequestsCookieJar()
        for adapter in session.adapters.values():
            managers = [
                getattr(adapter, "poolmanager", None),
                *getattr(adapter, "proxy_manager", {}).values(),
            ]
            for manager in managers:
                pools = getattr(manager, "pools", None)
                if pools is None:
                    continue
                pools.lock = threading.RLock()
                for key in pools.keys():
                    connections = getattr(pools[key], "pool", None)
                    if connections is not None:
                        connections.mutex = threading.Lock()
                        connections.not_empty = threading.Condition(connections.mutex)
                        connections.not_full = threading.Condition(connections.mutex)
                        connections.all_tasks_done = threading.Condition(
                            connections.mutex
                        )
        session.close()
    except Exception:  # noqa: BLE001 - this runs inside the host's fork
        logger.debug(
            "Struct SDK could not release an HTTP session after fork", exc_info=True
        )


def _release_after_fork() -> None:
    global _forked
    _forked = True
    for session in list(_sessions):
        _release(session)


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_release_after_fork)
