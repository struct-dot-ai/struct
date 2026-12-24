"""Poll the Struct API for Observation configuration, off the host's request path.

One daemon thread makes one request at a time, and a client never has more than that one thread:
``start`` during a request that outlasted ``shutdown`` carries on with the same thread. A failure of
any kind leaves the last verified configuration in force and is logged at DEBUG only. Nothing here
installs what it receives: ``current`` and ``on_received`` are how later stages read it.

The wire contract, which the server route has to match:

- ``GET {api}/api/observations/runtime/config?service=&environment=`` answers a
  descriptor or 304. Either response can advertise support for companion health detail records
  with ``X-Struct-Health-Detail: 1``. The client sends ``Authorization: Bearer <key>``,
  ``If-None-Match`` with the ETag of the verified received configuration, and
  ``X-Struct-Base-Artifact`` with that configuration's
  artifact ID. With neither of those two headers the client is asking for a full package, and that
  answer must be no older than any package already served to this scope: a refused package can only
  be left behind by moving past it, so an older full package would keep the client from recovering.
- ``GET {api}/api/observations/runtime/artifacts/{result.artifactId}?service=&environment=``
  answers the gzip payload as raw bytes. Artifact IDs are up to 64 of ``A-Za-z0-9_-``.
- Both requests carry ``X-Struct-Client``, ``X-Struct-Native`` and ``X-Struct-Capabilities``
  (see ``identity``), which the server's approved-client policy reads. A client the
  policy denies gets a 200 descriptor of kind ``disabled``: the one answer that withdraws the
  verified configuration, so installed capture retires. Its ETag is sent back without a base
  artifact, and polling continues; the next ``full`` descriptor re-enables as from a fresh start.
  Any failure, including a 403 artifact refusal, still leaves the last state in force.
"""

from __future__ import annotations

import json
import logging
import math
import os
import random
import re
import threading
import time
import weakref
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from typing import Any, Callable, Mapping, Optional, cast
from urllib.parse import quote, urlsplit

import requests
import urllib3.response
from opentelemetry import context as otel_context
from opentelemetry.context import (
    _SUPPRESS_HTTP_INSTRUMENTATION_KEY,
    _SUPPRESS_INSTRUMENTATION_KEY,
)
from urllib3.exceptions import HTTPError as Urllib3HTTPError

from struct_sdk import core
from struct_sdk._observations.config import (
    CONFIGURATION_FORBIDDEN,
    CONFIGURATION_UNAVAILABLE,
    ConfigLimits,
    ConfigRejected,
    Descriptor,
    Disabled,
    ReceivedConfig,
    apply_package,
    needs_download,
    parse_config_response,
    suspend_aware_clock,
)
from struct_sdk._observations.identity import client_identity_headers, sdk_version
from struct_sdk._event_loop import _call_if_alive
from struct_sdk._fork_safe_http import DDTRACE_UNTRACED_HEADERS, environment_settings, fork_safe_session

logger = logging.getLogger("struct_sdk")

# Struct's hosted observability API, which serves both runtime routes.
DEFAULT_API_URL = "https://obs-api.struct.ai"
DEFAULT_INGEST_HOST = "ingest.struct.ai"
CONFIG_PATH = "/api/observations/runtime/config"
ARTIFACT_PATH = "/api/observations/runtime/artifacts/"
BASE_ARTIFACT_HEADER = "X-Struct-Base-Artifact"
# Rust delivery's status, on every configuration request: delivery travels on its own stack, so a
# process whose batches cannot reach Struct is still seen.
DELIVERY_HEADER = "X-Struct-Delivery"

POLL_INTERVAL_SECONDS = 2.0
MIN_POLL_INTERVAL_SECONDS = 0.5
MAX_POLL_INTERVAL_SECONDS = 300.0
POLL_INTERVAL_ENV = "STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS"
POLL_JITTER = 0.2
MAX_BACKOFF_SECONDS = 30.0
# A wrong Retry-After must not silence a process for good: a stop still has to reach it.
MAX_RETRY_AFTER_SECONDS = 300.0

_CONNECT_TIMEOUT_SECONDS = 3.0
_READ_TIMEOUT_SECONDS = 5.0
# A socket timeout only limits each read, so a slow download also needs a limit on the whole.
_DOWNLOAD_DEADLINE_SECONDS = 60.0
_MAX_DESCRIPTOR_BYTES = 64 * 1024
_MAX_ERROR_BODY_BYTES = 4 * 1024
_READ_CHUNK_BYTES = 256 * 1024

_INGEST_KEY_PREFIX = "pk-"
_SIGNED_INGEST_KEY_PREFIX = "pk-v2."
_USER_AGENT = f"struct-sdk-python/{sdk_version()}"
# What can be sent back as If-None-Match. http.client accepts a folded header that requests then
# refuses to send, which would fail every later poll before it reached the server.
_SENDABLE_ETAG = re.compile(r"[\x21-\x7e]{1,256}")
_TRANSPORT_ERRORS = (requests.RequestException, Urllib3HTTPError, OSError)


def resolve_api_url(api_url: Optional[str], ingest_endpoint: Optional[str], environ: Mapping[str, str]) -> Optional[str]:
    """The API to poll: explicit, then ``STRUCT_API_URL``, then the default for Struct's own ingest.

    A custom ingest endpoint with no API URL gets None: its API can be anywhere, and the key must
    not be sent to a guessed host.
    """
    explicit = api_url or environ.get("STRUCT_API_URL")
    if explicit:
        return explicit.rstrip("/")
    try:
        host = urlsplit(ingest_endpoint or "").hostname
    except ValueError:
        return None
    return DEFAULT_API_URL if host == DEFAULT_INGEST_HOST else None


def resolve_poll_interval_seconds(
    interval_seconds: Optional[float],
    environ: Mapping[str, str],
) -> float:
    """The Observation config poll interval: explicit arg, then
    ``STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS``, else ``POLL_INTERVAL_SECONDS`` (2.0 s).

    Invalid or non-positive values fall back to the default; finite positive values
    are clamped to ``[MIN_POLL_INTERVAL_SECONDS, MAX_POLL_INTERVAL_SECONDS]``.
    """
    raw: Any = interval_seconds
    source = "observations_poll_interval_seconds"
    if raw is None:
        env_value = environ.get(POLL_INTERVAL_ENV, "").strip()
        if not env_value:
            return POLL_INTERVAL_SECONDS
        raw = env_value
        source = POLL_INTERVAL_ENV
    if isinstance(raw, bool):
        logger.debug("Struct SDK ignoring invalid %s=%r; using %.1fs", source, raw, POLL_INTERVAL_SECONDS)
        return POLL_INTERVAL_SECONDS
    try:
        seconds = float(raw)
    except (OverflowError, TypeError, ValueError):
        logger.debug("Struct SDK ignoring invalid %s=%r; using %.1fs", source, raw, POLL_INTERVAL_SECONDS)
        return POLL_INTERVAL_SECONDS
    if not math.isfinite(seconds) or seconds <= 0:
        logger.debug("Struct SDK ignoring invalid %s=%r; using %.1fs", source, raw, POLL_INTERVAL_SECONDS)
        return POLL_INTERVAL_SECONDS
    return min(MAX_POLL_INTERVAL_SECONDS, max(MIN_POLL_INTERVAL_SECONDS, seconds))


def can_read_configuration(key: str) -> bool:
    """Whether Struct can ever give this key Observation configuration.

    A signed ingest key (``pk-v2.``), the SDK's one key, sends telemetry and reads configuration;
    so may an API key (``sk-``) with ``observations:read``. An ingest key made before signing
    (``pk-`` without ``pk-v2.``) only sends telemetry, so the SDK never polls with one. Struct
    decides the rest on each request: a key that may not read this service gets a 403.
    """
    return not key.startswith(_INGEST_KEY_PREFIX) or key.startswith(_SIGNED_INGEST_KEY_PREFIX)


def scope_from_resource(attributes: Mapping[str, Any]) -> tuple[Optional[str], Optional[str]]:
    """The scope key: ``service.name``, and the environment from either of its two attribute names."""
    service = attributes.get("service.name")
    environment = attributes.get("deployment.environment.name") or attributes.get("deployment.environment")
    return (
        service if isinstance(service, str) and service else None,
        environment if isinstance(environment, str) and environment else None,
    )


@dataclass(frozen=True)
class ConfigClientStatus:
    """What the client knows right now. ``reason`` is a health reason, ``code`` the detailed cause."""

    running: bool = False
    reason: Optional[str] = None
    code: Optional[str] = None
    consecutive_failures: int = 0
    received_revision: Optional[int] = None
    head_revision: Optional[int] = None
    # Advances only when a poll succeeds, including 304. Preserved across start/shutdown;
    # reset after fork with the rest of this process's evidence.
    successful_poll_sequence: int = 0
    # The server's reason code while this client is disabled by policy; None otherwise.
    disabled: Optional[str] = None
    supports_health_detail: bool = False


@dataclass(frozen=True)
class _Refusal:
    code: str
    reason: str


def _package_identity(descriptor: Descriptor) -> Any:
    """What a refusal depends on: everything in the descriptor except when it was sent."""
    return (
        descriptor.scope,
        descriptor.kind,
        descriptor.base,
        descriptor.result,
        descriptor.decoded_bytes,
        descriptor.payload_sha256,
    )


class _RequestFailed(Exception):
    def __init__(self, reason: str, code: str, retry_after: Optional[float] = None) -> None:
        super().__init__(code)
        self.reason = reason
        self.code = code
        self.retry_after = retry_after


def _retry_after(value: Optional[str]) -> Optional[float]:
    """Parse ``Retry-After``, in either of its forms. Anything unreadable counts as absent."""
    if not value:
        return None
    try:
        # Clamped at both ends before float(), which overflows on a long enough run of digits.
        seconds = float(min(max(0, int(value)), int(MAX_RETRY_AFTER_SECONDS)))
    except ValueError:
        try:
            when = parsedate_to_datetime(value)
        except (TypeError, ValueError):
            return None
        if when.tzinfo is None:
            when = when.replace(tzinfo=timezone.utc)
        seconds = (when - datetime.now(timezone.utc)).total_seconds()
    return min(max(0.0, seconds), MAX_RETRY_AFTER_SECONDS)


def _read_at_most(response: requests.Response, limit: int, started: float) -> bytes:
    """Read up to ``limit + 1`` raw bytes, so a caller can tell the body ran over.

    ``started`` is when the request began (``time.monotonic``), so waiting for headers counts too.
    The deadline is checked between reads, so one read can outlast it: a server that endlessly drips
    headers or chunk framing can hold this thread. It holds only this thread, the last verified
    configuration stays in force, and the same server could withhold updates by answering 304.
    """
    body = bytearray()
    # read1 returns after one receive, so the deadline below also catches a slow drip of bytes. Plain
    # read waits for the whole chunk, and each byte restarts the socket timeout. urllib3 older than
    # 2.1 has no read1: there, only the socket timeout applies.
    # Streaming requests responses carry a urllib3 HTTPResponse here.
    raw = cast("urllib3.response.HTTPResponse", response.raw)
    read = getattr(raw, "read1", raw.read)
    while len(body) <= limit:
        chunk = read(min(_READ_CHUNK_BYTES, limit + 1 - len(body)), decode_content=False)
        if time.monotonic() - started > _DOWNLOAD_DEADLINE_SECONDS:
            raise _RequestFailed(CONFIGURATION_UNAVAILABLE, "download_too_slow")
        if not chunk:
            break
        body += chunk
    return bytes(body)


def _failure_from(response: requests.Response) -> _RequestFailed:
    code = f"http_{response.status_code}"
    try:
        # The status and Retry-After have already arrived, however long that took. The body only adds
        # detail, so it gets its own time limit, and a slow one must not cost us what we already know.
        detail = json.loads(_read_at_most(response, _MAX_ERROR_BODY_BYTES, time.monotonic())).get("detail")
        if isinstance(detail, dict) and isinstance(detail.get("code"), str):
            code = detail["code"]
    except (ValueError, AttributeError, RecursionError, _RequestFailed, *_TRANSPORT_ERRORS):
        pass
    # 401 and 403 are about the key or its grant; everything else says nothing about permission.
    reason = CONFIGURATION_FORBIDDEN if response.status_code in (401, 403) else CONFIGURATION_UNAVAILABLE
    return _RequestFailed(reason, code, _retry_after(response.headers.get("Retry-After")))


class ObservationConfigClient:
    """Keeps the verified configuration for one service and environment up to date.

    ``start`` and ``shutdown`` never raise. ``start`` never waits on the network, and ``shutdown``
    waits no longer than it is told to. A forked child inherits no polling and no configuration: it
    starts like a fresh process when ``start`` is called there.
    """

    def __init__(
        self,
        *,
        api_url: Optional[str],
        api_key: Optional[str],
        service: Optional[str],
        environment: Optional[str],
        on_received: Optional[Callable[[ReceivedConfig], None]] = None,
        on_change: Optional[Callable[[], None]] = None,
        limits: ConfigLimits = ConfigLimits(),
        interval_seconds: float = POLL_INTERVAL_SECONDS,
        clock: Optional[Callable[[], float]] = suspend_aware_clock(),
        rng: Optional[random.Random] = None,
        identity: Optional[Mapping[str, str]] = None,
    ) -> None:
        self._api_url = api_url.rstrip("/") if api_url else None
        self._api_key = api_key
        self._service = service
        self._environment = environment
        self._on_received = on_received
        # Told once a new configuration or a policy withdrawal is committed, so the controller
        # can start a pass now instead of at its next tick.
        self._on_change = on_change
        self._limits = limits
        self._interval_seconds = interval_seconds
        self.clock = clock
        self._rng = rng or random.Random()
        self._identity: Optional[dict[str, str]] = dict(identity) if identity is not None else None
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._session: Optional[requests.Session] = None
        # A session the exiting thread is still closing. Holding it keeps it alive for the fork hook.
        self._closing_session: Optional[requests.Session] = None
        # Bumped by shutdown and fork, so a request already under way can't commit its answer.
        self._generation = 0
        self._current: Optional[ReceivedConfig] = None
        self._disabled: Optional[Disabled] = None
        self._etag: Optional[str] = None
        self._request_full = False
        self._refused: Optional[tuple[Any, _Refusal]] = None
        self._status = ConfigClientStatus()
        # Runs on the polling thread after each poll: Rust delivery's routing re-resolution.
        self.on_poll: Optional[Callable[[], None]] = None
        # The value of ``X-Struct-Delivery`` for each configuration request, or None; and what to
        # call once a request that carried it was answered.
        self.delivery_status: Optional[Callable[[], Optional[str]]] = None
        self.delivery_answered: Optional[Callable[[], None]] = None
        if hasattr(os, "register_at_fork"):
            reset = weakref.WeakMethod(self._reset_after_fork)
            os.register_at_fork(after_in_child=lambda: _call_if_alive(reset))

    def seed(self, config: ReceivedConfig) -> None:
        """A re-armed child's first configuration: what its parent last applied, so the
        controller installs it without waiting for a poll. A poll's answer replaces it."""
        with self._lock:
            if self._current is None:
                self._current = config

    @property
    def current(self) -> Optional[ReceivedConfig]:
        """The last verified configuration. It stays in force through any failure."""
        return self._current

    @property
    def disabled(self) -> Optional[Disabled]:
        """The policy withdrawal in force, if the server disabled this client. ``current`` is then None."""
        return self._disabled

    @property
    def status(self) -> ConfigClientStatus:
        return self._status

    def start(self) -> None:
        """Begin polling in the background, unless this key or setup can never succeed."""
        try:
            self._start()
        except Exception:  # noqa: BLE001 - a host's startup must survive anything in here
            logger.debug("Struct SDK could not start the observation config client", exc_info=True)
            self._status = replace(self._status, reason=CONFIGURATION_UNAVAILABLE, code="start_failed")

    def _start(self) -> None:
        with self._lock:
            if self._thread is not None and self._thread.is_alive():
                # A thread still finishing a request after shutdown picks this new event up next.
                if self._stop.is_set():
                    self._stop = threading.Event()
                    self._status = replace(self._status, running=True, reason=None, code=None)
                return
            if not (self._api_url and self._api_key and self._service and self._environment):
                self._status = replace(self._status, reason=CONFIGURATION_UNAVAILABLE, code="not_configured")
                return
            # An ingest key made before signing can't read configuration anywhere, so polling could
            # only ever be refused. A signed one (pk-v2.) reads it.
            if not can_read_configuration(self._api_key):
                self._status = replace(self._status, reason=CONFIGURATION_FORBIDDEN, code="ingest_only_key")
                return
            self._stop = threading.Event()
            thread = threading.Thread(target=self._run, name="struct-sdk-observation-config", daemon=True)
            thread.start()
            self._thread = thread
            self._status = replace(self._status, running=True, reason=None, code=None)

    def shutdown(self, timeout_seconds: float = 1.0) -> None:
        """Stop polling. Waits briefly for the thread, which also exits by itself if this gives up."""
        try:
            with self._lock:
                self._generation += 1
                self._stop.set()
                thread = self._thread
                self._status = replace(self._status, running=False)
            if thread is not None and thread is not threading.current_thread():
                thread.join(timeout_seconds)
        except Exception:  # noqa: BLE001 - the host's shutdown must survive anything in here
            logger.debug("Struct SDK could not stop the observation config client", exc_info=True)

    def _reset_after_fork(self) -> None:
        started_before_fork = self._thread is not None and not self._stop.is_set()
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread = None
        # fork_safe_session's own fork hook has already released these in this process.
        self._session = None
        self._closing_session = None
        self._rng = random.Random()  # Otherwise every worker polls in step with its siblings.
        self._generation += 1
        self._current = None
        # An authenticated withdrawal survives the fork: a re-arming child reads it, so it never
        # seeds the configuration it revoked before the parent's controller reconciled it.
        self._etag = None
        self._request_full = False
        self._refused = None
        self._status = (
            ConfigClientStatus(reason=CONFIGURATION_UNAVAILABLE, code="started_before_fork")
            if started_before_fork
            else ConfigClientStatus()
        )

    def _run(self) -> None:
        run: Optional[int] = None
        delay = 0.0
        while True:
            with self._lock:
                stop, generation = self._stop, self._generation
                closing: Optional[requests.Session] = None
                if stop.is_set():
                    closing, self._session = self._session, None
                    if closing is None:
                        # Deciding to leave under the lock means a concurrent start sees either a
                        # thread that will notice its new event, or no thread at all.
                        self._thread = None
                        return
                    # Still reachable while it closes, so a fork meanwhile can release the child's copy.
                    self._closing_session = closing
            if closing is not None:
                # This thread stays the client's only one while it closes. A start meanwhile swaps in
                # a new event, which the next pass through the loop picks up.
                try:
                    closing.close()
                except Exception:  # noqa: BLE001 - a socket error here must not end polling
                    logger.debug("Struct SDK could not close the config client's session", exc_info=True)
                finally:
                    with self._lock:
                        self._closing_session = None
                continue
            # A restart starts like a new thread: what the last request said about waiting is over.
            if generation != run:
                run = generation
                delay = self._rng.uniform(0.0, self._interval_seconds)  # Spreads a fleet restarting together.
            if not stop.wait(delay):
                delay = self._poll_guarded(generation)
                self._after_poll()

    def _after_poll(self) -> None:
        hook = self.on_poll
        if hook is None:
            return
        try:
            hook()
        except Exception:  # noqa: BLE001 - polling goes on whatever the hook does
            try:
                logger.debug("Struct SDK observation poll hook failed", exc_info=True)
            except Exception:  # noqa: BLE001 - nor what a host's log handler does
                pass

    def _poll_guarded(self, generation: int) -> float:
        try:
            return self.poll_once(generation)
        except Exception:  # noqa: BLE001 - keep polling, and let a bad state never end the thread
            delay = self._record_failure(generation, _RequestFailed(CONFIGURATION_UNAVAILABLE, "internal_error"))
            try:
                logger.debug("Struct SDK observation config poll failed", exc_info=True)
            except Exception:  # noqa: BLE001 - a host handler that raises must not end polling either
                pass
            return delay

    def poll_once(self, generation: Optional[int] = None) -> float:
        """One poll, with HTTP tracing suppressed. Returns the seconds to wait before the next.

        The polling thread is the only caller while that thread exists.
        """
        generation = self._generation if generation is None else generation
        scope = otel_context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True)
        scope = otel_context.set_value(_SUPPRESS_HTTP_INSTRUMENTATION_KEY, True, scope)
        token = otel_context.attach(scope)
        try:
            # urllib3 logs each request, and a host log handler that raises must not fail it.
            with core._struct_export_scope(host_records=True):
                self._fetch_and_apply(generation)
        except _RequestFailed as failure:
            return self._record_failure(generation, failure)
        except ConfigRejected as rejected:
            # A full snapshot depends on nothing we hold, so it's the way out of a refused package.
            # Unless it's older than what we hold: asking again would then keep us stuck on it.
            self._request_full = rejected.code != "stale_response"
            logger.debug("Struct SDK rejected an observation config package: %s", rejected.code)
            return self._record_failure(generation, _RequestFailed(rejected.reason, rejected.code))
        except _TRANSPORT_ERRORS as error:
            logger.debug("Struct SDK could not reach the config endpoint: %s", type(error).__name__)
            return self._record_failure(generation, _RequestFailed(CONFIGURATION_UNAVAILABLE, "transport_error"))
        finally:
            otel_context.detach(token)
        return self._record_success(generation)

    def _record_success(self, generation: int) -> float:
        with self._lock:
            if generation == self._generation:
                self._status = replace(self._status, reason=None, code=None, consecutive_failures=0,
                                       successful_poll_sequence=self._status.successful_poll_sequence + 1)
        center = self._interval_seconds
        return self._rng.uniform(center * (1 - POLL_JITTER), center * (1 + POLL_JITTER))

    def _record_failure(self, generation: int, failure: _RequestFailed) -> float:
        with self._lock:
            failures = self._status.consecutive_failures + 1
            if generation == self._generation:
                self._status = replace(
                    self._status,
                    reason=failure.reason,
                    code=failure.code,
                    consecutive_failures=failures,
                    supports_health_detail=False,
                )
        max_backoff = max(MAX_BACKOFF_SECONDS, self._interval_seconds)
        ceiling = min(max_backoff, self._interval_seconds * 2 ** min(failures, 16))
        delay = self._rng.uniform(0.0, ceiling)
        return delay if failure.retry_after is None else max(delay, failure.retry_after)

    def _headers(self) -> dict[str, str]:
        if self._identity is None:
            self._identity = client_identity_headers()
        headers = {
            "Authorization": f"Bearer {self._api_key}",
            "Accept-Encoding": "identity",
            "User-Agent": _USER_AGENT,
            **DDTRACE_UNTRACED_HEADERS,
            **self._identity,
        }
        return headers

    def _get(self, url: str, headers: Mapping[str, str]) -> requests.Response:
        """Send one GET through the adapter, skipping ``Session.send``.

        Tracers patch ``Session.send``, and a tracer that ignores OTel's suppression (ddtrace)
        would record a span per poll in the customer's backend. Skipping the session's request
        handling also means no redirects, so the key goes only to the configured API; no netrc
        entry replacing the key; and no cookie jar growing for the life of the process.
        """
        if self._session is None:
            self._session = fork_safe_session()
        prepared = requests.Request(
            "GET",
            url,
            params={"service": self._service, "environment": self._environment},
            headers=headers,
        ).prepare()
        # Proxies and CA bundles from the environment, as any requests user gets.
        settings = environment_settings(self._session, prepared.url or url, True)
        return self._session.get_adapter(prepared.url or url).send(
            prepared, timeout=(_CONNECT_TIMEOUT_SECONDS, _READ_TIMEOUT_SECONDS), **settings
        )

    def _fetch_and_apply(self, generation: int) -> None:
        if generation != self._generation:
            return  # Stopped since this poll began.
        # Taken before the request: the descriptor's serverNow is later, so deadlines err early.
        request_started = self.clock() if self.clock is not None else None
        current = self._current
        headers = self._headers()
        status = self.delivery_status
        if status is not None:
            try:
                value = status()
            except Exception:  # noqa: BLE001 - the request goes without it
                value = None
            if value:
                headers[DELIVERY_HEADER] = value
        sent_etag = False
        if current is not None and not self._request_full:
            headers[BASE_ARTIFACT_HEADER] = current.artifact_id
            if self._etag is not None:
                headers["If-None-Match"] = self._etag
                sent_etag = True
        elif current is None and self._disabled is not None and self._etag is not None:
            # Disabled holds no base; the validator alone keeps the "still disabled" answer cheap.
            headers["If-None-Match"] = self._etag
            sent_etag = True
        started = time.monotonic()
        with self._get(f"{self._api_url}{CONFIG_PATH}", headers) as response:
            if DELIVERY_HEADER in headers and response.status_code in (200, 304):
                answered = self.delivery_answered
                if answered is not None:
                    try:
                        answered()
                    except Exception:  # noqa: BLE001 - the next request carries the same counts
                        pass
            supports_health_detail = response.headers.get("X-Struct-Health-Detail") == "1"
            if response.status_code == 304 and sent_etag:
                _read_at_most(response, 0, started)  # Reaching the end returns the connection for reuse.
                with self._lock:
                    if generation == self._generation:
                        self._status = replace(self._status, supports_health_detail=supports_health_detail)
                return
            if response.status_code != 200:
                raise _failure_from(response)
            etag = response.headers.get("ETag")
            if etag is not None and _SENDABLE_ETAG.fullmatch(etag) is None:
                etag = None
            raw = _read_at_most(response, _MAX_DESCRIPTOR_BYTES, started)
        if len(raw) > _MAX_DESCRIPTOR_BYTES:
            raise ConfigRejected("invalid_descriptor")
        descriptor = parse_config_response(
            raw, service=self._service or "", environment=self._environment or "", limits=self._limits
        )
        if isinstance(descriptor, Disabled):
            if current is not None and descriptor.scope_id != current.scope.scope_id:
                raise ConfigRejected("wrong_scope")
            self._commit_disabled(generation, descriptor, etag, supports_health_detail)
            return
        candidate = current
        if needs_download(current, descriptor):
            # The same bytes would be refused the same way, so don't parse them again every poll.
            identity = _package_identity(descriptor)
            if self._refused is not None and self._refused[0] == identity:
                raise ConfigRejected(self._refused[1].code, self._refused[1].reason)
            if generation != self._generation:
                return  # Stopped since this poll began, so don't fetch a payload nobody will commit.
            compressed = self._download(descriptor)
            try:
                candidate = apply_package(
                    current, descriptor, compressed, request_started=request_started, limits=self._limits
                )
            except ConfigRejected as rejected:
                # A bad hash may be damage in transit, so that one is worth downloading again.
                if rejected.code != "hash_mismatch":
                    self._refused = (identity, _Refusal(rejected.code, rejected.reason))
                raise
        self._commit(generation, candidate, etag, descriptor, supports_health_detail)

    def _download(self, descriptor: Descriptor) -> bytes:
        url = f"{self._api_url}{ARTIFACT_PATH}{quote(descriptor.result.artifact_id, safe='')}"
        started = time.monotonic()
        with self._get(url, self._headers()) as response:
            if response.status_code != 200:
                raise _failure_from(response)
            compressed = _read_at_most(response, descriptor.compressed_bytes, started)
        if len(compressed) != descriptor.compressed_bytes:
            raise ConfigRejected("size_mismatch")
        return compressed

    def _commit_disabled(
        self, generation: int, disabled: Disabled, etag: Optional[str], supports_health_detail: bool = False
    ) -> None:
        # No diagnostic here: a host logging handler that raises must not be able to keep a withdrawn
        # configuration installed. Health reports the withdrawal; the runtime reads ``disabled`` on its tick.
        with self._lock:
            if generation != self._generation:
                return
            previous = self._disabled
            changed = self._current is not None or previous is None or (
                (previous.scope_id, previous.code, previous.message)
                != (disabled.scope_id, disabled.code, disabled.message)
            )
            self._current = None
            self._disabled = disabled
            self._refused = None
            self._etag = etag
            self._request_full = False
            self._status = replace(
                self._status,
                received_revision=None,
                head_revision=None,
                disabled=disabled.code,
                supports_health_detail=supports_health_detail,
            )
        if changed:
            self._changed()

    def _changed(self) -> None:
        if self._on_change is not None:
            try:
                self._on_change()
            except Exception:  # noqa: BLE001 - a later stage's fault must not cost us this state
                logger.debug("Struct SDK observation config change hook failed", exc_info=True)

    def _commit(
        self,
        generation: int,
        candidate: Optional[ReceivedConfig],
        etag: Optional[str],
        descriptor: Descriptor,
        supports_health_detail: bool,
    ) -> None:
        with self._lock:
            if generation != self._generation:
                return
            changed = candidate is not self._current
            if changed:
                self._refused = None  # A refusal can depend on the state it was checked against.
            self._current = candidate
            self._disabled = None
            self._etag = etag
            self._request_full = False
            self._status = replace(
                self._status,
                received_revision=candidate.revision if candidate is not None else None,
                head_revision=descriptor.head_revision,
                disabled=None,
                supports_health_detail=supports_health_detail,
            )
        if changed:
            self._changed()
        if changed and candidate is not None and self._on_received is not None:
            try:
                self._on_received(candidate)
            except Exception:  # noqa: BLE001 - a later stage's fault must not cost us this state
                logger.debug("Struct SDK observation config consumer failed", exc_info=True)
