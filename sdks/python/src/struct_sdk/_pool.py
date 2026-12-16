"""Connection-pool metrics from SQLAlchemy's own pool events, named by the OpenTelemetry
database client semantic conventions.

Struct adds its listeners to SQLAlchemy's ``Pool`` class once, when ``init()``
first finds SQLAlchemy imported: ``checkout``, ``checkin``, ``close`` and
``detach``. Class-level listeners reach every pool, those created before
``init()`` and those an engine recreates after ``dispose()``, and nothing is
added to a pool's own listeners while the app uses it: SQLAlchemy dispatches an
event by iterating those listeners, so adding one mid-dispatch would break the
app's call. No statement is hooked and nothing is patched.

Each event moves one connection of its pool between idle and used, as
OpenTelemetry's contrib instrumentation counts them, so every pool class is
counted, and a closed, invalidated or detached connection is never counted.
Connections are told apart by their DBAPI connection, not by the connection
record SQLAlchemy reuses: SQLAlchemy can hand a detached connection's record,
with a new connection, to another checkout before it reports the detach. A
connection is counted from its first successful checkout, so one an app's
``connect`` listener rejects never is, and a connection opened before ``init()``
is counted from its first checkout or checkin after it.

Every checkout after ``init()`` is timed, up to its checkin or detach. Its time
is recorded at the next checkout or collection, never by the checkin, close or
detach that ends it: SQLAlchemy can run those from a garbage-collection
finalizer at any allocation, including one inside OpenTelemetry while this
thread holds a lock that recording takes. ``StaticPool`` lends one connection
to overlapping checkouts and reports one return for them: that first return
counts the connection idle while another borrower may still hold it, and one
time is recorded, from the latest checkout.

* ``db.client.connection.count``, with ``db.client.connection.state`` ``used`` or ``idle``;
* ``db.client.connection.max`` (pool size plus overflow) and
  ``db.client.connection.idle.max`` (pool size), for queue pools with those limits;
* ``db.client.connection.use_time``: how long each checkout held its connection.
  Its count is the number of recorded checkouts.

Pools are named by their engine: one class-level ``Engine`` ``engine_connect``
listener records ``host[:port]/database`` from the engine's URL, or the database
name or path, or the driver name, when it has no host; never its credentials.
An ``execution_options()`` engine counts as the engine it wraps, so a pool stays
reported after a temporary wrapper goes. Pools with the same name are added
together, and a group's limit is left out when one of its pools has none (an
overflow of -1, a pool size of 0, or a pool that is not a queue pool). A pool is
reported while it is still the pool of an engine that has opened a
``Connection`` from it: one used only through ``raw_connection()`` is counted
but not reported until then, and its checkouts returned before then are not
timed.

The module lock is reentrant: SQLAlchemy can check in an abandoned connection
from a garbage-collection finalizer while the same thread holds it. A forked
child gets a fresh one: one another thread held at fork time would otherwise
hang the child's next connection.
"""

from __future__ import annotations

import collections
import os
import threading
import time
import weakref
from typing import Any, Callable, Optional

from opentelemetry.metrics import CallbackOptions, Meter, Observation

from struct_sdk.core import _contain_logged

POOL_NAME = "db.client.connection.pool.name"
STATE = "db.client.connection.state"
_IDLE, _USED = "idle", "used"
# In a connection record's ``info``, from the close of an invalidated checked-out
# connection to the checkin that follows it: when that checkout started. SQLAlchemy
# clears ``info`` when it reconnects the record instead (a checkout retry), so a
# retried checkout is timed once.
_INVALIDATED_CHECKOUT_AT = "struct_sdk.invalidated_checkout_at"
# Completed checkouts' times, until the next checkout or collection records them. Each
# checkout records them all, so this bound is only a backstop.
_MAX_PENDING = 10_000


class _Connection:
    """A connection Struct counts. Its DBAPI connection is held so that its ``id`` is
    never reused while the connection is listed."""

    __slots__ = ("dbapi_connection", "state", "checked_out_at")

    def __init__(self, dbapi_connection: Any) -> None:
        self.dbapi_connection = dbapi_connection
        self.state: Optional[str] = None
        self.checked_out_at: Optional[float] = None


class _PoolState:
    __slots__ = ("idle", "used", "connections")

    def __init__(self) -> None:
        self.idle = 0
        self.used = 0
        self.connections: dict[int, _Connection] = {}


_lock = threading.RLock()
# Per pool, held weakly so a dropped pool goes: its connections, and its name and engines.
_pools: "weakref.WeakKeyDictionary[Any, _PoolState]" = weakref.WeakKeyDictionary()
_named: "weakref.WeakKeyDictionary[Any, tuple[str, weakref.WeakSet[Any]]]" = weakref.WeakKeyDictionary()
_pending: "collections.deque[tuple[float, str]]" = collections.deque(maxlen=_MAX_PENDING)
# The SDK instance's instruments the process-wide listeners report to.
_current: Optional["weakref.ref[PoolMetrics]"] = None
_listening = False


def _reset_lock_after_fork() -> None:
    global _lock
    _lock = threading.RLock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_lock_after_fork)


def _pool_name(url: Any) -> str:
    host = getattr(url, "host", None) or ""
    port = getattr(url, "port", None)
    database = getattr(url, "database", None) or ""
    if host:
        return f"{host}:{port}/{database}" if port else f"{host}/{database}"
    return database or str(getattr(url, "drivername", "") or "default")


def _pool_of(record: Any) -> Any:
    # SQLAlchemy keeps a connection record's pool in a private attribute (1.4 to 2.1).
    return getattr(record, "_ConnectionRecord__pool", None)


def _move(pool: Any, dbapi_connection: Any, state: Optional[str], now: Optional[float] = None) -> Optional[float]:
    """Count ``dbapi_connection`` as ``state`` in ``pool``, or as gone (``None``). A
    checkout passes ``now``, when its timing starts. Returns when the checkout this
    event ends started, if Struct timed it."""
    with _lock:
        counts = _pools.get(pool)
        if counts is None:
            if state is None:
                return None
            counts = _pools[pool] = _PoolState()
        key = id(dbapi_connection)
        connection = counts.connections.get(key)
        if connection is None:
            if state is None:
                return None
            connection = counts.connections[key] = _Connection(dbapi_connection)
        if connection.state == _IDLE:
            counts.idle -= 1
        elif connection.state == _USED:
            counts.used -= 1
        if state == _IDLE:
            counts.idle += 1
        elif state == _USED:
            counts.used += 1
        connection.state = state
        started, connection.checked_out_at = connection.checked_out_at, now
        if state is None:
            del counts.connections[key]
        return started


def _guarded(site: str) -> Callable[[Callable[..., None]], Callable[..., None]]:
    """Run a listener inside the app's database call without ever raising into it."""

    def wrap(listener: Callable[..., None]) -> Callable[..., None]:
        def run(*args: Any) -> None:
            _contain_logged(lambda: listener(*args), site=site)

        run.__name__ = getattr(listener, "__name__")
        return run

    return wrap


def _finish_use(pool: Any, started: Optional[float]) -> None:
    """Keep a completed checkout's time for the next checkout or collection to record.
    This never calls OpenTelemetry: a garbage-collection finalizer can run it while this
    thread holds an OpenTelemetry lock that recording takes."""
    if started is None or _current is None:
        return
    name = _name_of(pool)
    if name is not None:
        _pending.append((time.monotonic() - started, name))


def _record_pending() -> None:
    """Record the kept checkout times. Called by a checkout, which SQLAlchemy never
    runs from a finalizer; by a collection callback, before OpenTelemetry takes any
    lock that recording needs; and by shutdown, before its final collection."""
    if not _pending:
        return
    metrics = _current() if _current is not None else None
    if metrics is None:
        return
    while _pending:
        try:
            seconds, name = _pending.popleft()
        except IndexError:  # another thread recorded the last one
            return
        metrics.record_use(seconds, name)


@_guarded("pool.checkout")
def _on_checkout(dbapi_connection: Any, record: Any, proxy: Any) -> None:
    pool = _pool_of(record)
    if pool is not None and dbapi_connection is not None:
        _move(pool, dbapi_connection, _USED, time.monotonic())
    _record_pending()


@_guarded("pool.checkin")
def _on_checkin(dbapi_connection: Any, record: Any) -> None:
    pool = _pool_of(record)
    if pool is None:
        return
    if dbapi_connection is None:
        # SQLAlchemy checks in an invalidated connection as None: its close already
        # uncounted it, and kept its checkout's start.
        _finish_use(pool, record.info.pop(_INVALIDATED_CHECKOUT_AT, None))
        return
    _finish_use(pool, _move(pool, dbapi_connection, _IDLE))


@_guarded("pool.close")
def _on_close(dbapi_connection: Any, record: Any) -> None:
    pool = _pool_of(record)
    if pool is None or dbapi_connection is None:
        return
    started = _move(pool, dbapi_connection, None)
    if started is not None:
        # An invalidated checked-out connection: its checkout ends at the checkin that
        # follows, which reports no connection.
        record.info[_INVALIDATED_CHECKOUT_AT] = started


@_guarded("pool.detach")
def _on_detach(dbapi_connection: Any, record: Any) -> None:
    # The pool no longer owns this connection, and no checkin follows. Its record may
    # already be serving another checkout, with a new connection.
    pool = _pool_of(record)
    if pool is None or dbapi_connection is None:
        return
    _finish_use(pool, _move(pool, dbapi_connection, None))


def _owner(engine: Any) -> Any:
    """The engine an ``execution_options()`` engine wraps (SQLAlchemy keeps it as
    ``_proxied``, 1.4 to 2.1), so a temporary wrapper never becomes the pool's owner."""
    while (proxied := getattr(engine, "_proxied", None)) is not None:
        engine = proxied
    return engine


@_guarded("pool.engine_connect")
def _on_engine_connect(conn: Any, *args: Any) -> None:
    engine = _owner(conn.engine)
    pool = engine.pool
    with _lock:
        known = _named.get(pool)
        if known is None:
            known = _named[pool] = (_pool_name(engine.url), weakref.WeakSet())
        if engine not in known[1]:
            known[1].add(engine)


def _name_of(pool: Any) -> Optional[str]:
    if pool is None:
        return None
    with _lock:
        known = _named.get(pool)
    return None if known is None else known[0]


_LISTENERS = (
    ("checkout", _on_checkout),
    ("checkin", _on_checkin),
    ("close", _on_close),
    ("detach", _on_detach),
)


def _install(module: Any = None) -> None:
    """Add the process-wide listeners once; later ``init()`` calls reuse them."""
    global _listening
    with _lock:
        if _listening:
            return
        _listening = True
    added: list[tuple[Any, str, Callable[..., None]]] = []
    try:
        from sqlalchemy import event
        from sqlalchemy.engine import Engine
        from sqlalchemy.pool import Pool

        for name, listener in _LISTENERS:
            event.listen(Pool, name, listener)
            added.append((Pool, name, listener))
        event.listen(Engine, "engine_connect", _on_engine_connect)
    except Exception:
        for target, name, listener in added:
            try:
                event.remove(target, name, listener)
            except Exception:
                pass
        with _lock:
            _listening = False


def _reported() -> dict[str, list[tuple[Any, int, int]]]:
    """Each name's pools, with their used and idle counts: only pools that are still the
    pool of an engine that connected through them (not one dropped at ``dispose()``)."""
    with _lock:
        rows = []
        for pool, (name, owners) in _named.items():
            counts = _pools.get(pool)
            rows.append((pool, name, list(owners), counts.used if counts else 0, counts.idle if counts else 0))
    groups: dict[str, list[tuple[Any, int, int]]] = {}
    for pool, name, engines, used, idle in rows:
        if any(getattr(engine, "pool", None) is pool for engine in engines):
            groups.setdefault(name, []).append((pool, max(used, 0), max(idle, 0)))
    return groups


def _limit(pool: Any, include_overflow: bool) -> Optional[int]:
    """A queue pool's limit, or ``None`` when it has none: not a queue pool, a pool
    size of 0 (no limit at all), or for the maximum an overflow of -1."""
    size = getattr(pool, "size", None)
    overflow = getattr(pool, "_max_overflow", None)
    if not callable(size) or not isinstance(overflow, int):
        return None
    pool_size = size()
    if not isinstance(pool_size, int) or pool_size <= 0:
        return None
    if not include_overflow:
        return pool_size
    return None if overflow < 0 else pool_size + overflow


class PoolMetrics:
    """The pool instruments of one SDK instance, on Struct's own meter provider."""

    def __init__(self, meter: Meter) -> None:
        self._use_time = meter.create_histogram(
            "db.client.connection.use_time",
            unit="s",
            description="The time between borrowing a connection and returning it to the pool.",
        )
        meter.create_observable_up_down_counter(
            "db.client.connection.count",
            callbacks=[self._count],
            unit="{connection}",
            description="The number of connections that are currently in the state described by the state attribute.",
        )
        meter.create_observable_up_down_counter(
            "db.client.connection.max",
            callbacks=[self._max],
            unit="{connection}",
            description="The maximum number of open connections allowed.",
        )
        meter.create_observable_up_down_counter(
            "db.client.connection.idle.max",
            callbacks=[self._idle_max],
            unit="{connection}",
            description="The maximum number of idle open connections allowed.",
        )

    @classmethod
    def start(cls, meter: Meter) -> "PoolMetrics":
        global _current
        metrics = cls(meter)
        with _lock:
            _current = weakref.ref(metrics)
        import wrapt

        # Now if SQLAlchemy is already imported, else when the app imports it.
        wrapt.register_post_import_hook(_install, "sqlalchemy")
        return metrics

    def stop(self) -> None:
        global _current
        # Shutdown stops this before its final collection: record the kept times first.
        # Shutdown never runs from a finalizer, so recording is safe here.
        _contain_logged(_record_pending, site="pool.record_pending")
        with _lock:
            if _current is not None and _current() is self:
                _current = None
                _pending.clear()

    def record_use(self, seconds: float, name: str) -> None:
        self._use_time.record(seconds, {POOL_NAME: name})

    def _count(self, options: CallbackOptions) -> list[Observation]:
        # OpenTelemetry runs every callback before it reads the histogram, so the times
        # recorded here go out with this collection.
        _contain_logged(_record_pending, site="pool.record_pending")
        observations: list[Observation] = []
        try:
            for name, members in _reported().items():
                used = sum(member_used for _, member_used, _ in members)
                idle = sum(member_idle for _, _, member_idle in members)
                observations.append(Observation(used, {POOL_NAME: name, STATE: _USED}))
                observations.append(Observation(idle, {POOL_NAME: name, STATE: _IDLE}))
        except Exception:
            return []
        return observations

    def _limits(self, include_overflow: bool) -> list[Observation]:
        observations: list[Observation] = []
        try:
            for name, members in _reported().items():
                limits = [_limit(pool, include_overflow) for pool, _, _ in members]
                if limits and all(limit is not None for limit in limits):
                    observations.append(Observation(sum(limit for limit in limits if limit is not None), {POOL_NAME: name}))
        except Exception:
            return []
        return observations

    def _max(self, options: CallbackOptions) -> list[Observation]:
        return self._limits(include_overflow=True)

    def _idle_max(self, options: CallbackOptions) -> list[Observation]:
        return self._limits(include_overflow=False)
