"""Proxy and trust settings for Rust delivery, resolved the way ``requests`` resolves them.

Rust delivery reads no proxy or trust variable. Python resolves, for Struct's batch URL, the
proxy (``HTTPS_PROXY``, ``https_proxy``, ``ALL_PROXY``, with ``NO_PROXY`` applied and Basic
credentials kept in the URL) and the CA file or directory (``REQUESTS_CA_BUNDLE``,
``CURL_CA_BUNDLE``, else ``certifi``'s bundle) with ``requests``' own function, and adds the
operating system's store as OpenSSL was built to find it (``ssl.get_default_verify_paths``'s
compiled-in paths: ``SSL_CERT_FILE`` stays ignored, as it is today). The configuration poller
and Struct's span, log and metric exporters resolve with the same function
(``environment_settings``), so every path picks the same proxy and CA bundle for a URL; only
Rust delivery adds the operating system's store. The poller
resolves again on every poll and hands Rust a new routing set only when something changed, so a
process that sets its environment after ``init()`` is followed within a poll. The exception is a
forked child on macOS: there a URL whose proxies the parent resolved before the fork
keeps them, so a proxy variable changed in the child doesn't change that URL's route. A CA file replaced
or rewritten in place (a rotated bundle, a mount that arrives late) counts as a change too: each
set carries the size and modification time of every trust path. For a CA directory that is the
directory itself, so a file added or removed there is a change and one rewritten in place is not.
"""

from __future__ import annotations

import os
import ssl
from dataclasses import dataclass
from typing import Any, Optional
from urllib.parse import urlsplit

import requests
import requests.utils

from struct_sdk._fork_safe_http import environment_settings


@dataclass(frozen=True)
class Routing:
    proxy: Optional[str]
    ca_files: tuple[str, ...]
    ca_dirs: tuple[str, ...]
    https: bool
    # Each trust path's (size, modification time), compared only: Rust reads the files again.
    stamp: tuple[tuple[int, int], ...] = ()

    @property
    def rust_can_use_proxy(self) -> bool:
        """Whether Rust can reach Struct through this proxy as ``requests`` does.

        - A SOCKS proxy is left to ``requests``: ``ureq`` opens it with its own transport, which
          gives each partial write its whole timeout again, so a slow peer could hold a sender
          past its attempt.
        - An HTTP proxy's Basic credentials go as Latin-1 from ``requests`` and UTF-8 from Rust,
          so they must be ASCII; and ``requests`` sends none for a missing or empty user name or a
          user name with no password, where Rust would send what is there.
        """
        if not self.proxy:
            return True
        parts = urlsplit(self.proxy)
        if parts.scheme not in ("http", "https"):
            return False
        user, password = requests.utils.get_auth_from_url(self.proxy)
        if not user:
            # No credentials from `requests`: Rust must send none either, so no user name at
            # all, not even an empty one.
            return parts.username is None
        return (user + password).isascii()


def _stamp(paths: tuple[str, ...]) -> tuple[tuple[int, int], ...]:
    found = []
    for path in paths:
        try:
            status = os.stat(path)
            found.append((status.st_size, status.st_mtime_ns))
        except OSError:
            found.append((-1, -1))
    return tuple(found)


def _system_store() -> tuple[tuple[str, ...], tuple[str, ...]]:
    """The OS store OpenSSL was built to read: its compiled-in file and directory, when present."""
    paths = ssl.get_default_verify_paths()
    files = tuple(p for p in (paths.openssl_cafile,) if p and os.path.isfile(p))
    dirs = tuple(p for p in (paths.openssl_capath,) if p and os.path.isdir(p))
    return files, dirs


class RoutingResolver:
    """Resolves one URL's routing set. Holds a ``requests`` session only for its settings logic:
    it never sends anything, so it holds no connection."""

    def __init__(self, url: str) -> None:
        self._url = url
        self._https = urlsplit(url).scheme == "https"
        self._session = requests.Session()

    def resolve(self) -> Routing:
        settings: dict[str, Any] = environment_settings(self._session, self._url, None)
        proxy = requests.utils.select_proxy(self._url, settings.get("proxies") or {})
        if proxy:
            # As `requests` does before using it: `//proxy:3128` and `10.0.0.1:3128` become HTTP.
            proxy = requests.utils.prepend_scheme_if_needed(proxy, "http")
        verify = settings.get("verify")
        if isinstance(verify, str):
            bundle = verify
        else:
            bundle = requests.utils.DEFAULT_CA_BUNDLE_PATH
        # Read again every time: an OS store mounted after start is picked up at the next poll.
        ca_files, ca_dirs = _system_store()
        if os.path.isdir(bundle):
            ca_dirs = (bundle, *ca_dirs)
        else:
            ca_files = (bundle, *ca_files)
        return Routing(proxy or None, ca_files, ca_dirs, self._https, _stamp((*ca_files, *ca_dirs)))
