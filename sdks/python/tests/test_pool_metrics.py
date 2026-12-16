"""Connection-pool metrics from SQLAlchemy's own pool events, in full-app mode.

Contracts covered here:

* A pool created before ``init()`` is reported from its engine's first
  connection after ``init()``: connections used and idle, the pool's maximum
  (size plus overflow) and idle maximum (size), and how long each checkout held
  its connection, with every checkout after ``init()`` timed, all under the
  pool's name from the engine's URL.
* An async engine's pool is reported the same way.
* Struct's listeners are added once, to SQLAlchemy's ``Pool`` class: finding a
  pool while another thread is inside one of its checkout listeners never breaks
  that checkout, and an engine that disposes and reconnects gains no listener.
* Every pool class is counted from its connection events, and an invalidated
  connection is never idle.
* A group of pools with one unlimited member reports no maximum; its idle
  maximum still adds up, unless a pool size of 0 makes it unlimited too.
* A pool used only through ``raw_connection()`` is reported once its engine
  opens a ``Connection``, its earlier checkouts included. An
  ``execution_options()`` engine, however deeply nested, never becomes a pool's
  owner, and a pool two engines share stays reported while either uses it.
* A connection is counted from its first successful checkout: a checkout retry
  or a rejected ``connect`` leaves nothing behind, and a detached connection's
  checkout is still timed, even when its record serves another checkout first.
* In a fresh process: a connection opened before ``init()`` is counted from its
  first checkout or checkin after it; ``init()`` before SQLAlchemy is imported
  still counts; and a garbage-collection finalizer that checks a connection in
  never deadlocks, whether the counts are being read or OpenTelemetry is
  recording or collecting a checkout's time.
* A checkout's time is recorded by the next checkout or collection, so one
  returned just before ``shutdown()`` still goes out with the final collection.
* A failure recording a checkout never reaches the app's database call and logs
  nothing at WARNING or above.
* ``{"metrics": {"enabled": False}}`` reports no pool metric.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path
from typing import Any

import pytest
from opentelemetry.sdk.metrics.export import MetricExportResult
from sqlalchemy import create_engine, event, exc, text
from sqlalchemy.ext.asyncio import create_async_engine
from sqlalchemy.pool import AsyncAdaptedQueuePool, NullPool, QueuePool, SingletonThreadPool, StaticPool

from struct_sdk import _pool, core
from struct_sdk.core import StructSDK


@pytest.fixture()
def sdk() -> StructSDK:
    return StructSDK()


@pytest.fixture()
def exported(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    """(name, attributes, value or histogram count) for every point Struct's exporters send."""
    points: list[Any] = []

    def export(self: Any, data: Any, *args: Any, **kwargs: Any) -> MetricExportResult:
        for resource_metrics in data.resource_metrics:
            for scope_metrics in resource_metrics.scope_metrics:
                for metric in scope_metrics.metrics:
                    for point in metric.data.data_points:
                        value = getattr(point, "value", None)
                        if value is None:
                            value = getattr(point, "count", None)
                        points.append((metric.name, dict(point.attributes or {}), value))
        return MetricExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPMetricExporter, "export", export)
    return points


def _init(sdk: StructSDK, **kwargs: Any) -> None:
    sdk.init(ingest_key="pk-test", service_name="checkout-api", environment="test",
             endpoint="http://localhost:4318", **kwargs)


def _flush(sdk: StructSDK) -> None:
    state = sdk._full_app
    assert state is not None
    if state.struct_meter_provider is not None:
        state.struct_meter_provider.force_flush()


def _for_pool(points: list[Any], name: str) -> dict[tuple[str, str], Any]:
    return {
        (metric, attributes.get(_pool.STATE, "")): value
        for metric, attributes, value in points
        if attributes.get(_pool.POOL_NAME) == name
    }


def test_a_pool_created_before_init_reports_its_connections(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "orders.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool, pool_size=2, max_overflow=3)
    try:
        _init(sdk)
        with engine.connect() as first:  # the engine's first connection finds the pool
            first.execute(text("select 1"))
        held = engine.connect()  # a checkout the pool now times
        held.execute(text("select 1"))
        _flush(sdk)
        while_held = _for_pool(exported, database)
        held.close()
        exported.clear()
        _flush(sdk)
        after = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert while_held[("db.client.connection.count", "used")] == 1
    assert while_held[("db.client.connection.max", "")] == 5
    assert while_held[("db.client.connection.idle.max", "")] == 2
    assert while_held[("db.client.connection.use_time", "")] == 1  # the first checkout is timed too
    assert after[("db.client.connection.count", "used")] == 0
    assert after[("db.client.connection.count", "idle")] == 1
    assert after[("db.client.connection.use_time", "")] == 1  # the held one


def test_an_async_engine_pool_is_reported(sdk: StructSDK, exported: list[Any], tmp_path: Path) -> None:
    database = str(tmp_path / "async-orders.db")
    engine = create_async_engine(
        f"sqlite+aiosqlite:///{database}", poolclass=AsyncAdaptedQueuePool, pool_size=3, max_overflow=1
    )

    async def app() -> None:
        _init(sdk)
        for _ in range(2):
            async with engine.connect() as conn:
                await conn.execute(text("select 1"))
        _flush(sdk)  # while the engine's pool is alive; dispose() replaces it
        await engine.dispose()

    asyncio.run(app())

    points = _for_pool(exported, database)
    assert points[("db.client.connection.max", "")] == 4
    assert points[("db.client.connection.idle.max", "")] == 3
    assert points[("db.client.connection.use_time", "")] >= 1


def test_a_checkout_returned_just_before_shutdown_is_recorded(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "shutdown.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)
    try:
        with engine.connect() as conn:  # its time waits for the next checkout or collection
            conn.execute(text("select 1"))
        sdk.shutdown()  # the final collection
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert points[("db.client.connection.use_time", "")] == 1


@pytest.mark.parametrize("broken_part", ["record_use", "count"])
def test_a_failing_recording_never_reaches_the_apps_database_call(
    sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, caplog: pytest.LogCaptureFixture,
    broken_part: str,
) -> None:
    engine = create_engine(f"sqlite:///{tmp_path / 'broken.db'}", poolclass=QueuePool)
    _init(sdk)

    def broken(*args: Any) -> None:
        raise RuntimeError("metrics broke")

    if broken_part == "record_use":
        monkeypatch.setattr(_pool.PoolMetrics, "record_use", broken)
    else:
        monkeypatch.setattr(_pool, "_move", broken)
    caplog.set_level(logging.DEBUG)
    try:
        for _ in range(2):
            with engine.connect() as conn:
                assert conn.execute(text("select 41 + 1")).scalar() == 42
    finally:
        engine.dispose()

    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]


def test_turning_metrics_off_reports_no_pool_metric(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "off.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    try:
        _init(sdk, instrumentation_options={"metrics": {"enabled": False}})
        with engine.connect() as conn:
            conn.execute(text("select 1"))
        assert sdk._full_app is not None and sdk._full_app.struct_meter_provider is None
    finally:
        engine.dispose()

    assert not any(name.startswith("db.client.connection") for name, _, _ in exported)


def test_finding_a_pool_never_breaks_a_checkout_in_progress(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    engine = create_engine(f"sqlite:///{tmp_path / 'race.db'}", poolclass=QueuePool, pool_size=2)
    entered, release = threading.Event(), threading.Event()

    def app_listener(dbapi_connection: Any, record: Any, proxy: Any) -> None:  # the app's own
        if threading.current_thread().name == "inside-checkout":
            entered.set()
            release.wait(10)

    event.listen(engine.pool, "checkout", app_listener)
    _init(sdk)
    errors: list[BaseException] = []

    def checkout() -> None:
        try:
            with engine.connect() as conn:
                conn.execute(text("select 1"))
        except BaseException as error:  # noqa: BLE001 - the failure under test
            errors.append(error)

    inside = threading.Thread(target=checkout, name="inside-checkout")
    inside.start()
    try:
        assert entered.wait(10)
        with engine.connect() as conn:  # this thread's Connection finds the pool meanwhile
            conn.execute(text("select 1"))
    finally:
        release.set()
        inside.join(10)
        engine.dispose()

    assert errors == []


def test_an_engine_that_disposes_and_reconnects_gains_no_listener(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "recreate.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)
    listeners = []
    try:
        for _ in range(4):
            with engine.connect() as conn:
                conn.execute(text("select 1"))
            listeners.append(len(list(engine.pool.dispatch.checkout)))
            engine.dispose()
        with engine.connect() as conn:
            conn.execute(text("select 1"))
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert len(set(listeners)) == 1
    assert points[("db.client.connection.use_time", "")] == 5  # every checkout, every pool
    assert points[("db.client.connection.count", "idle")] == 1  # only the engine's current pool
    assert points[("db.client.connection.count", "used")] == 0


@pytest.mark.parametrize("pool_class", [StaticPool, NullPool, SingletonThreadPool])
def test_a_pool_without_a_queue_is_counted(
    sdk: StructSDK, exported: list[Any], tmp_path: Path, pool_class: Any
) -> None:
    database = str(tmp_path / f"{pool_class.__name__}.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=pool_class)
    _init(sdk)
    try:
        held = engine.connect()
        held.execute(text("select 1"))
        _flush(sdk)
        while_held = _for_pool(exported, database)
        held.close()
        exported.clear()
        _flush(sdk)
        after = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert while_held[("db.client.connection.count", "used")] == 1
    assert ("db.client.connection.max", "") not in while_held  # only queue pools have limits
    assert after[("db.client.connection.count", "used")] == 0
    assert after[("db.client.connection.count", "idle")] == (0 if pool_class is NullPool else 1)


def test_an_invalidated_connection_is_not_idle(sdk: StructSDK, exported: list[Any], tmp_path: Path) -> None:
    database = str(tmp_path / "invalidated.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)
    try:
        conn = engine.connect()
        conn.execute(text("select 1"))
        conn.invalidate()
        conn.close()
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert points[("db.client.connection.count", "idle")] == 0
    assert points[("db.client.connection.count", "used")] == 0


def test_a_group_with_an_unlimited_pool_reports_no_maximum(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "shared.db")
    unlimited = create_engine(f"sqlite:///{database}", poolclass=QueuePool, pool_size=2, max_overflow=-1)
    bounded = create_engine(f"sqlite:///{database}", poolclass=QueuePool, pool_size=3, max_overflow=4)
    sizeless = create_engine(f"sqlite:///{database}", poolclass=QueuePool, pool_size=0)
    _init(sdk)
    try:
        for engine in (unlimited, bounded):
            with engine.connect() as conn:
                conn.execute(text("select 1"))
        _flush(sdk)
        two = _for_pool(exported, database)
        exported.clear()
        with sizeless.connect() as conn:
            conn.execute(text("select 1"))
        _flush(sdk)
        three = _for_pool(exported, database)
    finally:
        for engine in (unlimited, bounded, sizeless):
            engine.dispose()

    assert ("db.client.connection.max", "") not in two
    assert two[("db.client.connection.idle.max", "")] == 5
    assert ("db.client.connection.max", "") not in three
    assert ("db.client.connection.idle.max", "") not in three  # a pool size of 0 has no limit


def test_a_pool_used_only_through_raw_connection_is_reported_once_its_engine_connects(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "raw.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)
    try:
        raw = engine.raw_connection()  # no Connection yet: counted, not reported
        _flush(sdk)
        before = _for_pool(exported, database)
        exported.clear()
        with engine.connect() as conn:  # the engine's first Connection names its pool
            conn.execute(text("select 1"))
            _flush(sdk)
            named = _for_pool(exported, database)
        raw.close()
    finally:
        engine.dispose()

    assert before == {}
    assert named[("db.client.connection.count", "used")] == 2  # the raw checkout included


@pytest.mark.parametrize("depth", [1, 20])
def test_an_execution_options_engine_never_becomes_the_pools_owner(
    sdk: StructSDK, exported: list[Any], tmp_path: Path, depth: int
) -> None:
    database = str(tmp_path / "options.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)

    def through_temporary_wrappers() -> None:
        wrapper = engine
        for _ in range(depth):  # each wraps the one before
            wrapper = wrapper.execution_options(schema_translate_map={None: None})
        with wrapper.connect() as conn:
            conn.execute(text("select 1"))  # only the outermost wrapper connects

    try:
        through_temporary_wrappers()
        import gc

        gc.collect()  # the wrapper is gone; the engine and its pool are not
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert points[("db.client.connection.count", "idle")] == 1


def test_a_checkout_retry_leaves_no_extra_connection(sdk: StructSDK, exported: list[Any], tmp_path: Path) -> None:
    database = str(tmp_path / "retry.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    rejected = []

    def app_checkout(dbapi_connection: Any, record: Any, proxy: Any) -> None:
        if not rejected:  # SQLAlchemy's supported way to reject a connection: it reconnects
            rejected.append(True)
            raise exc.DisconnectionError("stale connection")

    event.listen(engine.pool, "checkout", app_checkout)
    _init(sdk)
    try:
        with engine.connect() as conn:
            conn.execute(text("select 1"))
            _flush(sdk)
            while_held = _for_pool(exported, database)
        exported.clear()
        _flush(sdk)
        after = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert rejected == [True]
    assert while_held[("db.client.connection.count", "used")] == 1
    assert after[("db.client.connection.count", "used")] == 0
    assert after[("db.client.connection.count", "idle")] == 1


def test_a_rejected_connect_leaves_no_idle_connection(sdk: StructSDK, exported: list[Any], tmp_path: Path) -> None:
    database = str(tmp_path / "rejected.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    failures = []

    def app_connect(dbapi_connection: Any, record: Any) -> None:
        if len(failures) < 2:
            failures.append(True)
            raise RuntimeError("the app rejects this connection")

    event.listen(engine.pool, "connect", app_connect)
    _init(sdk)
    try:
        for _ in range(2):
            with pytest.raises(RuntimeError):
                engine.connect()
        with engine.connect() as conn:
            conn.execute(text("select 1"))
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert points[("db.client.connection.count", "idle")] == 1
    assert points[("db.client.connection.count", "used")] == 0


def test_a_detached_connections_checkout_is_timed(sdk: StructSDK, exported: list[Any], tmp_path: Path) -> None:
    database = str(tmp_path / "detached.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    _init(sdk)
    try:
        conn = engine.connect()
        conn.execute(text("select 1"))
        conn.detach()  # the pool no longer owns it; no checkin follows
        conn.close()
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert points[("db.client.connection.use_time", "")] == 1
    assert points[("db.client.connection.count", "used")] == 0
    assert points[("db.client.connection.count", "idle")] == 0


def test_a_detach_after_its_record_serves_another_checkout_counts_each_connection_once(
    sdk: StructSDK, exported: list[Any], tmp_path: Path
) -> None:
    database = str(tmp_path / "detach-reuse.db")
    engine = create_engine(f"sqlite:///{database}", poolclass=QueuePool, pool_size=1, max_overflow=0)
    pool = engine.pool
    return_record = pool._do_return_conn
    meanwhile: list[bool] = []

    def return_then_serve_another_checkout(record: Any) -> None:
        return_record(record)
        if not meanwhile:  # as another thread can, before SQLAlchemy reports the detach
            meanwhile.append(True)
            with engine.connect() as other:  # the record again, with a new connection
                other.execute(text("select 1"))

    _init(sdk)
    try:
        conn = engine.connect()
        conn.execute(text("select 1"))
        pool._do_return_conn = return_then_serve_another_checkout  # type: ignore[method-assign]
        conn.detach()
        conn.close()
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        engine.dispose()

    assert meanwhile == [True]
    assert points[("db.client.connection.count", "used")] == 0
    assert points[("db.client.connection.count", "idle")] == 1  # the record's new connection
    assert points[("db.client.connection.use_time", "")] == 2  # the detached checkout and the other


@pytest.mark.parametrize("leaving", ["first", "second"])
def test_a_pool_two_engines_share_stays_reported_while_either_uses_it(
    sdk: StructSDK, exported: list[Any], tmp_path: Path, leaving: str
) -> None:
    database = str(tmp_path / "shared-pool.db")
    first = create_engine(f"sqlite:///{database}", poolclass=QueuePool)
    second = create_engine(f"sqlite:///{database}", pool=first.pool)
    _init(sdk)
    try:
        for engine in (first, second):
            with engine.connect() as conn:
                conn.execute(text("select 1"))
        (first if leaving == "first" else second).dispose(close=False)  # it takes a new pool
        _flush(sdk)
        points = _for_pool(exported, database)
    finally:
        first.dispose()
        second.dispose()

    assert points[("db.client.connection.count", "idle")] == 1  # the other engine still uses it
    assert points[("db.client.connection.count", "used")] == 0


# Struct's listeners stay for the life of a process, so these run in a new interpreter.
_FRESH_PRELUDE = """
import json
import sys

from opentelemetry.sdk.metrics.export import MetricExportResult

from struct_sdk import core

POINTS = []


def _export(self, data, *args, **kwargs):
    for resource_metrics in data.resource_metrics:
        for scope_metrics in resource_metrics.scope_metrics:
            for metric in scope_metrics.metrics:
                for point in metric.data.data_points:
                    value = getattr(point, "value", None)
                    if value is None:
                        value = getattr(point, "count", None)
                    POINTS.append((metric.name, dict(point.attributes or {}), value))
    return MetricExportResult.SUCCESS


core.OTLPMetricExporter.export = _export


def init():
    from struct_sdk import struct

    struct.init(ingest_key="pk-test", service_name="pool-fresh", environment="test",
                endpoint="http://127.0.0.1:9", instrumentation_options={"sqlalchemy": {"enabled": False}})
    return struct


def collect(struct, name):
    POINTS.clear()
    struct._full_app.struct_meter_provider.force_flush()
    return {metric + "|" + attributes.get("db.client.connection.state", ""): value
            for metric, attributes, value in POINTS
            if attributes.get("db.client.connection.pool.name") == name}
"""


def _in_a_fresh_process(script: str, tmp_path: Path) -> dict[str, Any]:
    env = {key: value for key, value in os.environ.items() if not key.startswith(("OTEL_", "STRUCT_"))}
    env["DB"] = str(tmp_path / "fresh.db")
    source = _FRESH_PRELUDE + "\nimport os\nDB = os.environ['DB']\n" + textwrap.dedent(script)
    result = subprocess.run([sys.executable, "-c", source], capture_output=True, text=True, timeout=60,
                            cwd=tmp_path, env=env)
    assert result.returncode == 0, result.stderr[-3000:]
    return json.loads(result.stdout.strip().splitlines()[-1])


def test_a_connection_held_before_init_is_counted_from_its_checkin(tmp_path: Path) -> None:
    result = _in_a_fresh_process("""
        from sqlalchemy import create_engine, text
        from sqlalchemy.pool import QueuePool

        engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
        held = engine.connect()  # checked out before init()
        struct = init()
        with engine.connect() as conn:  # a second connection names the pool
            conn.execute(text("select 1"))
            during = collect(struct, DB)
        held.close()  # the first event of the earlier connection after init()
        after = collect(struct, DB)
        print(json.dumps({"during": during, "after": after}))
    """, tmp_path)

    assert result["during"]["db.client.connection.count|used"] == 1  # the earlier one is not counted yet
    assert result["after"]["db.client.connection.count|used"] == 0
    assert result["after"]["db.client.connection.count|idle"] == 2


def test_a_connection_idle_before_init_is_counted_from_its_checkout(tmp_path: Path) -> None:
    result = _in_a_fresh_process("""
        from sqlalchemy import create_engine, text
        from sqlalchemy.pool import QueuePool

        engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
        with engine.connect() as conn:  # an idle connection before init()
            conn.execute(text("select 1"))
        struct = init()
        held = engine.connect()  # its first checkout after init(); this names the pool
        during = collect(struct, DB)
        held.close()
        after = collect(struct, DB)
        print(json.dumps({"during": during, "after": after}))
    """, tmp_path)

    assert result["during"]["db.client.connection.count|used"] == 1
    assert result["during"]["db.client.connection.count|idle"] == 0
    assert result["after"]["db.client.connection.count|used"] == 0
    assert result["after"]["db.client.connection.count|idle"] == 1


def test_init_before_sqlalchemy_is_imported_still_counts(tmp_path: Path) -> None:
    result = _in_a_fresh_process("""
        struct = init()
        imported_at_init = "sqlalchemy" in sys.modules
        from sqlalchemy import create_engine, text  # Struct's post-import hook adds its listeners
        from sqlalchemy.pool import QueuePool

        engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
        with engine.connect() as conn:
            conn.execute(text("select 1"))
        points = collect(struct, DB)
        print(json.dumps({"imported_at_init": imported_at_init, "points": points}))
    """, tmp_path)

    assert result["imported_at_init"] is False
    assert result["points"]["db.client.connection.count|idle"] == 1
    assert result["points"]["db.client.connection.use_time|"] == 1


def test_a_finalizer_checkin_while_the_counts_are_read_never_deadlocks(tmp_path: Path) -> None:
    try:
        result = _in_a_fresh_process("""
            import gc

            from sqlalchemy import create_engine, text
            from sqlalchemy.pool import QueuePool

            struct = init()
            from struct_sdk import _pool

            engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
            with engine.connect() as conn:  # names the pool
                conn.execute(text("select 1"))
            abandoned = engine.connect()
            abandoned.begin()
            abandoned.execute(text("select 1"))
            with _pool._lock:  # a collection reading the counts
                del abandoned
                gc.collect()  # SQLAlchemy's finalizer checks it in, through Struct's listener
            print(json.dumps({"finished": True}))
        """, tmp_path)
    except subprocess.TimeoutExpired:
        pytest.fail("the finalizer's checkin deadlocked on the pool lock")

    assert result == {"finished": True}


def test_a_finalizer_checkin_while_a_checkout_time_is_recorded_never_deadlocks(tmp_path: Path) -> None:
    try:
        result = _in_a_fresh_process("""
            import gc

            from opentelemetry.sdk.metrics._internal import aggregation
            from sqlalchemy import create_engine, text
            from sqlalchemy.pool import QueuePool

            struct = init()
            engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
            with engine.connect() as conn:  # names the pool
                conn.execute(text("select 1"))
            abandoned = engine.connect()
            abandoned.begin()
            abandoned.execute(text("select 1"))
            with engine.connect() as conn:  # a checkout time to record
                conn.execute(text("select 1"))
            record = aggregation._ExplicitBucketHistogramAggregation.aggregate

            def aggregate(self, *args, **kwargs):
                with self._lock:  # an allocation inside OpenTelemetry's histogram lock collects garbage
                    gc.collect()
                return record(self, *args, **kwargs)

            aggregation._ExplicitBucketHistogramAggregation.aggregate = aggregate
            del abandoned  # SQLAlchemy's finalizer checks it in, through Struct's listener
            with engine.connect() as conn:
                conn.execute(text("select 1"))
            points = collect(struct, DB)
            print(json.dumps(points))
        """, tmp_path)
    except subprocess.TimeoutExpired:
        pytest.fail("the finalizer's checkin deadlocked on OpenTelemetry's histogram lock")

    assert result["db.client.connection.use_time|"] == 4  # every checkout, the abandoned one included
    assert result["db.client.connection.count|idle"] == 2
    assert result["db.client.connection.count|used"] == 0


def test_a_finalizer_checkin_while_the_pool_metrics_are_collected_never_deadlocks(tmp_path: Path) -> None:
    try:
        result = _in_a_fresh_process("""
            import gc

            from opentelemetry.sdk.metrics._internal import aggregation
            from sqlalchemy import create_engine, text
            from sqlalchemy.pool import QueuePool

            struct = init()
            engine = create_engine(f"sqlite:///{DB}", poolclass=QueuePool)
            with engine.connect() as conn:  # names the pool
                conn.execute(text("select 1"))
            abandoned = engine.connect()  # also records the first checkout's time
            abandoned.begin()
            abandoned.execute(text("select 1"))
            read = aggregation._ExplicitBucketHistogramAggregation.collect

            def collect_histogram(self, *args, **kwargs):
                with self._lock:  # an allocation inside OpenTelemetry's histogram lock collects garbage
                    gc.collect()
                return read(self, *args, **kwargs)

            aggregation._ExplicitBucketHistogramAggregation.collect = collect_histogram
            del abandoned  # checked in by SQLAlchemy's finalizer during the collection
            during = collect(struct, DB)
            after = collect(struct, DB)
            print(json.dumps({"during": during, "after": after}))
        """, tmp_path)
    except subprocess.TimeoutExpired:
        pytest.fail("the finalizer's checkin deadlocked on OpenTelemetry's histogram lock")

    assert result["after"]["db.client.connection.use_time|"] == 1  # the abandoned checkout, next collection
    assert result["after"]["db.client.connection.count|idle"] == 1
    assert result["after"]["db.client.connection.count|used"] == 0


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_child_forked_mid_collection_still_connects(tmp_path: Path) -> None:
    engine = create_engine(f"sqlite:///{tmp_path / 'fork.db'}", poolclass=QueuePool)
    holding, release = threading.Event(), threading.Event()

    def collection() -> None:  # another thread reads the counts at fork time
        with _pool._lock:
            holding.set()
            release.wait(20)

    reader = threading.Thread(target=collection)
    reader.start()
    try:
        assert holding.wait(10)
        pid = os.fork()
        if pid == 0:  # child: the app's first connection must not wait on the inherited lock
            code = 1
            try:
                with engine.connect() as conn:
                    _pool._on_engine_connect(conn)
                code = 0
            finally:
                os._exit(code)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            finished, status = os.waitpid(pid, os.WNOHANG)
            if finished:
                assert os.waitstatus_to_exitcode(status) == 0
                return
            time.sleep(0.05)
        os.kill(pid, 9)
        os.waitpid(pid, 0)
        raise AssertionError("the forked child hung on the pool registry lock")
    finally:
        release.set()
        reader.join(10)
        engine.dispose()
