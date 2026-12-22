"""Synthetic local experiment. Needs a disposable, loopback-only ClickHouse."""

import argparse
import collections
import concurrent.futures
import dataclasses
import io
import json
import os
import random
import tempfile
import threading
import time
import uuid
from pathlib import Path

import duckdb
import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import requests

cpu = time.process_time
clock = time.perf_counter
zero = bytes(16)
needle = b"lookup-test-data"
ns = 10**9
group = 32768
pa.set_cpu_count(1)
pa.set_io_thread_count(1)


def emit(**kw):
    print(json.dumps(kw), flush=True)


class Local:
    def __init__(self):
        self.name = "probe_" + uuid.uuid4().hex
        self.local = threading.local()

    def sql(self, text, body=b"", tag=None):
        if not hasattr(self.local, "s"):
            s = self.local.s = requests.Session()
            s.trust_env = False
            s.auth = (os.getenv("CH_USER", "default"), os.getenv("CH_PASSWORD", ""))
        params = {
            "query": text,
            "max_threads": 1,
            "date_time_input_format": "best_effort",
        }
        if tag:
            params["log_comment"] = self.name + tag
        r = self.local.s.post(
            "http://127.0.0.1:8123/",
            params=params,
            data=body,
            timeout=60,
            allow_redirects=False,
        )
        if r.status_code != 200:
            raise ValueError(r.text[:450])
        return r.text

    def create(self):
        self.sql(f"CREATE DATABASE {self.name}")
        ddl = Path(__file__).with_name("ch_ddl.sql").read_text()
        for stmt in ddl.split(";")[1:]:
            if stmt.strip():
                self.sql(stmt.replace("obs.observation_events", self.name + ".events"))

    def insert(self, path):
        self.sql(f"INSERT INTO {self.name}.events FORMAT Parquet", path.read_bytes())

    def stats(self):
        return self.sql(
            f"SELECT count(), sum(rows), sum(bytes_on_disk) FROM system.parts WHERE database='{self.name}' AND table='events' AND active"
        ).strip()

    def measure_index(self):
        self.sql(
            f"CREATE TABLE {self.name}.ix (day Date, id FixedString(16), lo DateTime64(9), hi DateTime64(9), n UInt64) ENGINE=MergeTree ORDER BY (day,id)"
        )
        self.sql(
            f"INSERT INTO {self.name}.ix SELECT toDate(Timestamp), TraceId, min(Timestamp), max(Timestamp), count() FROM {self.name}.events WHERE TraceId != unhex('{zero.hex()}') GROUP BY toDate(Timestamp), TraceId",
            tag="index",
        )
        return self.sql(
            f"SELECT sum(rows), sum(bytes_on_disk) FROM system.parts WHERE database='{self.name}' AND table='ix' AND active"
        ).strip()

    def profile(self):
        return self.sql(
            f"SELECT substring(log_comment,{len(self.name) + 1}), count(), median(ProfileEvents['UserTimeMicroseconds'] + ProfileEvents['SystemTimeMicroseconds']), median(read_rows) FROM system.query_log WHERE type='QueryFinish' AND startsWith(log_comment,'{self.name}') AND event_date >= today()-1 GROUP BY log_comment ORDER BY log_comment"
        ).splitlines()


def make(start, width, rate, seq, shape="mix", force=False):
    n = rate * width
    rng = np.random.default_rng(seq)
    k = np.arange(n)
    values = rng.bytes(16 * n)
    ids = np.frombuffer(values, dtype="V16")
    if shape == "mix":
        ids = ids[k // 10].copy()
        ids[(k % 10 >= 3) | ((k // 10 % 5 == 0) & (k % 10 != 0))] = zero
    elif shape == "ten":
        ids = ids[k // 10].copy()
    elif shape == "none":
        ids = np.zeros(n, dtype="V16")
    else:
        ids = ids.copy()
    if force:
        ids[0:2] = needle
        ids[-1] = needle
    key = seq * 10**6 + k
    t = pa.table(
        {
            "Timestamp": (start * ns + k * width * ns // n).astype("datetime64[ns]"),
            "ServiceName": pa.array([f"svc-{i}" for i in range(10)]).take(
                rng.integers(0, 10, n)
            ),
            "EncodingId": np.ones(n, dtype=np.uint64),
            "TraceId": pa.Array.from_buffers(
                pa.binary(16), n, [None, pa.py_buffer(ids)]
            ),
            "SpanId": pa.Array.from_buffers(
                pa.binary(8), n, [None, pa.py_buffer(rng.bytes(8 * n))]
            ),
            "BatchSeed": pa.array(
                [rng.bytes(16) for _ in range((n + 511) // 512)], type=pa.binary(16)
            ).take(k // 512),
            "Position": (k % 512).astype(np.uint16),
            "Int1": rng.integers(0, 100000, n),
            "Int2": rng.integers(0, 10000, n),
            "Int3": key,
            "Str2": pa.array(["card", "cash", "transfer"]).take(k % 3),
            "Str3": pa.array(["eu", "us", "ap", "au"]).take(k % 4),
        }
    )
    return t.sort_by([("ServiceName", "ascending"), ("Timestamp", "ascending")])


def write(table, path, rg=group):
    pq.write_table(
        table,
        path,
        compression="zstd",
        compression_level=1,
        row_group_size=rg,
        use_dictionary=["ServiceName", "Str2", "Str3", "EncodingId", "BatchSeed"],
        write_page_index=True,
    )


@dataclasses.dataclass(frozen=True)
class File:
    start: int
    end: int
    path: Path
    index: Path | None = None


def sidecar(t, path, mode="route"):
    ids = t["TraceId"].combine_chunks()
    col = "Row" if mode != "route" else "Group"
    where = np.arange(len(t), dtype=np.uint32)
    if mode == "route":
        where //= group
    ix = pa.table({"TraceId": ids, col: where})
    if mode != "all":
        ix = ix.filter(pc.not_equal(ids, zero))
    ix = ix.sort_by([("TraceId", "ascending"), (col, "ascending")])
    if mode == "route" and len(ix):
        keep = pc.or_(
            pc.not_equal(ix[0][1:], ix[0][:-1]), pc.not_equal(ix[1][1:], ix[1][:-1])
        )
        ix = ix.filter(pa.concat_arrays([pa.array([True]), keep.combine_chunks()]))
    write(ix, path, 16384)
    return len(ix)


def pack(files, out):
    c = cpu()
    w = clock()
    t = pa.concat_tables(
        [pq.ParquetFile(f.path).read(use_threads=False) for f in files]
    )
    c1 = cpu()
    t = t.sort_by(
        [(k, "ascending") for k in ["ServiceName", "EncodingId", "Timestamp"]]
    )
    c2 = cpu()
    write(t, out)
    c3 = cpu()
    idx = out.with_suffix(".index")
    entries = sidecar(t, idx)
    end = cpu()
    emit(
        step="compact",
        sources=len(files),
        rows=len(t),
        entries=entries,
        wall=clock() - w,
        cpu=end - c,
        read=c1 - c,
        sort=c2 - c1,
        encode=c3 - c2,
        index=end - c3,
        data_bytes=out.stat().st_size,
        index_bytes=idx.stat().st_size,
    )
    return File(min(f.start for f in files), max(f.end for f in files), out, idx)


class Catalog:
    def __init__(self, root):
        self.lock = threading.Lock()
        self.files = ()
        self.path = root / "current.json"

    def publish(self, add, remove=()):
        with self.lock:
            if not set(remove).issubset(self.files) or any(
                f in self.files for f in add
            ):
                raise ValueError("stale replacement")
            new = tuple(f for f in self.files if f not in remove) + tuple(add)
            tmp = self.path.with_suffix(".tmp")
            tmp.write_text(
                json.dumps([dataclasses.asdict(f) for f in new], default=str)
            )
            tmp.replace(self.path)
            self.files = new

    def restart(self):
        return tuple(
            File(
                a["start"],
                a["end"],
                Path(a["path"]),
                Path(a["index"]) if a["index"] else None,
            )
            for a in json.loads(self.path.read_text())
        )


def prefix(value):
    return np.frombuffer(value, dtype="<u8", count=1)[0]


def directory(files):
    c = cpu()
    build = 0
    routes = {}
    for f in files:
        ids = (
            pq.ParquetFile(f.path)
            .read(columns=["TraceId"], use_threads=False)["TraceId"]
            .combine_chunks()
        )
        tick = cpu()
        linked = pc.filter(ids, pc.not_equal(ids, zero))
        prefixes = np.frombuffer(
            linked.buffers()[1], dtype="<u8", count=2 * len(linked)
        )[::2]
        routes[f] = np.unique(prefixes)
        build += cpu() - tick
    emit(
        step="directory",
        files=len(files),
        bytes=sum(x.nbytes for x in routes.values()),
        build=build,
        reload=cpu() - c,
    )
    return routes


def find(files, value, start, end, routes=None):
    result = []
    key = prefix(value)
    for f in files:
        if f.index:
            ix = pq.ParquetFile(f.index)
            groups = set()
            for i in range(ix.num_row_groups):
                stats = ix.metadata.row_group(i).column(0).statistics
                if stats and not stats.min <= value <= stats.max:
                    continue
                rows = ix.read_row_group(i, use_threads=False)
                groups.update(
                    rows["Group"].filter(pc.equal(rows["TraceId"], value)).to_pylist()
                )
            if not groups:
                continue
            t = pq.ParquetFile(f.path).read_row_groups(
                sorted(groups),
                columns=["TraceId", "Int3", "Timestamp"],
                use_threads=False,
            )
        else:
            if routes and f in routes:
                values = routes[f]
                pos = values.searchsorted(key)
                if pos == len(values) or values[pos] != key:
                    continue
            t = pq.ParquetFile(f.path).read(
                columns=["TraceId", "Int3", "Timestamp"], use_threads=False
            )
        ts = pc.cast(t["Timestamp"], pa.int64())
        match = pc.and_(
            pc.equal(t["TraceId"], value),
            pc.and_(pc.greater_equal(ts, start * ns), pc.less(ts, end * ns)),
        )
        result.extend(t["Int3"].filter(match).to_pylist())
    return [(k,) for k in sorted(result)]


def query(engine, what, end, files=None, routes=None):
    start = end - {"minute": 60, "monitor": 300}.get(what, 3600)
    ch = files is None
    if ch:
        source = engine.name + ".events"
        ts = "toUnixTimestamp64Nano(Timestamp)"
    else:
        files = [f for f in files if f.start < end and f.end > start]
        source = "read_parquet(" + str([str(f.path) for f in files]) + ")"
        ts = "epoch_ns(Timestamp)"
    stamp = "fromUnixTimestamp64Nano" if ch else "make_timestamp_ns"
    where = (
        f"WHERE Timestamp >= {stamp}({start * ns}) AND Timestamp < {stamp}({end * ns})"
    )
    if what in ("hit", "miss"):
        value = needle if what == "hit" else b"absent-trace-key"
        if not ch:
            return find(files, value, start, end, routes)
        q = f"SELECT Int3 FROM {source} {where} AND TraceId=unhex('{value.hex()}') ORDER BY Int3"
    elif what == "minute":
        q = f"SELECT count(*),max({ts}) FROM {source} {where}"
    elif what == "service":
        q = f"SELECT count(*) FROM {source} {where} AND ServiceName='svc-3' AND Str2='card' AND Str3='eu' AND Int1>40000"
    elif what == "monitor":
        q = f"SELECT ServiceName,count(*),sum(CASE WHEN Int1>90000 THEN 1 ELSE 0 END) FROM {source} {where} GROUP BY ServiceName ORDER BY ServiceName"
    elif what == "rollup":
        minute = f"intDiv({ts},60000000000)" if ch else f"({ts} // 60000000000)"
        p = "quantileExactInclusive(0.95)(Int2)" if ch else "quantile_cont(Int2,0.95)"
        q = f"SELECT {minute} AS m,ServiceName,Str2,count(*),sum(Int2),{p} FROM {source} {where} GROUP BY m,ServiceName,Str2 ORDER BY m,ServiceName,Str2"
    else:
        raise ValueError(what)
    if ch:
        data = engine.sql(
            q
            + " FORMAT JSONCompact SETTINGS output_format_json_quote_64bit_integers=0",
            tag=what,
        )
        return [tuple(row) for row in json.loads(data)["data"]]
    return engine.execute(q).fetchall()


def audit(db, files, expected):
    keys = np.concatenate(
        [
            pq.ParquetFile(f.path).read(columns=["Int3"])["Int3"].to_numpy()
            for f in files
        ]
    )
    assert len(keys) == len(expected) and np.array_equal(
        np.sort(keys), np.sort(expected)
    )
    raw = db.sql(f"SELECT count(),uniqExact(Int3) FROM {db.name}.events")
    assert list(map(int, raw.split())) == [len(expected)] * 2


def sweep(db, duck, layouts, end, repeats, phase, routes=None):
    rng = random.Random(1)
    for name in ("minute", "service", "monitor", "rollup", "hit", "miss"):
        timings = collections.defaultdict(list)
        engines = ["ch", *layouts]
        if routes and name in ("hit", "miss"):
            engines.append("directory")
        expected = None
        for r in range(repeats + 1):
            rng.shuffle(engines)
            for label in engines:
                t = clock()
                c = cpu()
                result = query(
                    db if label == "ch" else duck,
                    name,
                    end,
                    layouts.get("second" if label == "directory" else label),
                    routes if label == "directory" else None,
                )
                wall = clock() - t
                cost = cpu() - c
                if name == "rollup":
                    result = [(*row[:-1], round(row[-1], 6)) for row in result]
                if expected is None:
                    expected = result
                assert result == expected, (label, name, len(result), len(expected))
                if name == "hit":
                    assert len(result) >= 3
                timings[label].append([round(wall * 1000, 3), round(cost * 1000, 3)])
        emit(
            step="read", phase=phase, query=name, samples=timings, answers=len(expected)
        )


def split_seconds(files, root):
    seconds = []
    for f in files:
        table = pq.ParquetFile(f.path).read(use_threads=False)
        ts = pc.cast(table["Timestamp"], pa.int64())
        for a in range(f.start, f.end):
            part = table.filter(
                pc.and_(pc.greater_equal(ts, a * ns), pc.less(ts, (a + 1) * ns))
            )
            out = File(a, a + 1, root / f"second{a}.parquet")
            write(part, out.path)
            seconds.append(out)
    return seconds


def simulate(db, root, rate, repeats):
    end = (int(time.time()) // 3600 - 1) * 3600
    cat = Catalog(root)
    loose = []
    seq = 0
    keys = []
    duck = duckdb.connect(config={"threads": 1, "memory_limit": "600MB"})

    def append(a, width, special=False):
        nonlocal seq
        seq += 1
        f = File(a, a + width, root / f"{seq}.parquet")
        t = make(a, width, rate, seq, force=special)
        write(t, f.path)
        keys.append(t["Int3"].to_numpy())
        db.insert(f.path)
        cat.publish([f])
        loose.append(f)
        return f

    for j in range(-1, 12):
        a = end - 3600 + 300 * j
        piece = [
            append(a + 10 * i, 10, i == 17 and j in (2, 11))
            for i in range(29 if j == 11 else 30)
        ]
        if j != 11:
            cat.publish([pack(piece, root / f"piece{j}.parquet")], piece)
    before = cat.files
    expect = np.concatenate(keys)
    emit(
        step="open",
        stats=db.stats(),
        inputs=len(loose),
        active=len(before),
        loose_bytes=sum(f.path.stat().st_size for f in loose),
    )
    audit(db, before, expect)
    tail = split_seconds(piece, root)
    second = tuple(f for f in before if f not in piece) + tuple(tail)
    audit(db, second, expect)
    routes = directory(tail)
    collision = needle[:8] + b"collides"
    assert prefix(needle) == prefix(collision)
    assert find(tail, collision, end - 300, end, routes) == []
    sweep(
        db,
        duck,
        {"loose": loose, "packed": before, "second": second},
        end - 10,
        repeats,
        "open",
        routes,
    )
    piece.append(append(end - 10, 10, True))
    tail.extend(split_seconds(piece[-1:], root))
    emit(step="tail", files=len(tail), bytes=sum(f.path.stat().st_size for f in tail))
    extra = pack(tail, root / "short.parquet")
    assert find([extra], needle, end - 300, end) == find(piece, needle, end - 300, end)
    snap = cat.files
    with concurrent.futures.ThreadPoolExecutor(1) as pool:
        future = pool.submit(pack, piece, root / "piece11.parquet")
        append(end, 10, True)
        append(end - 750, 1, True)
        old = cat.files
        new = future.result()
        cat.publish([new], piece)
    assert cat.restart() == cat.files
    assert query(duck, "hit", end - 10, before) == query(duck, "hit", end - 10, snap)
    for name in ["minute", "monitor", "hit", "service", "rollup"]:
        left = query(duck, name, end + 10, old)
        right = query(duck, name, end + 10, cat.files)
        if name == "rollup":
            left = [(*row[:-1], round(row[-1], 6)) for row in left]
            right = [(*row[:-1], round(row[-1], 6)) for row in right]
        assert left == right
    try:
        cat.publish([new], piece)
    except ValueError:
        pass
    else:
        raise AssertionError("duplicate merge")
    append(end - 2, 1, True)
    append(end - 3610, 1, True)
    expect = np.concatenate(keys)
    audit(db, cat.restart(), expect)
    assert len(query(duck, "hit", end + 10, cat.files)) == 18
    assert len(query(duck, "hit", end, cat.files)) == 15
    emit(
        step="closed",
        stats=db.stats(),
        inputs=len(loose),
        active=len(cat.files),
        rows=len(expect),
        hit_count=len(query(duck, "hit", end + 10, cat.files)),
        index=db.measure_index(),
    )
    sweep(db, duck, {"packed": cat.restart()}, end + 10, repeats, "closed")
    duck.close()


def variants(root, rate):
    for mode in ("none", "mix", "ten", "unique"):
        t = make(0, 300, rate, 70, mode)
        write(t, root / "v")
        sizes = {}
        for kind in ("all", "linked", "route"):
            c = cpu()
            n = sidecar(t, root / "i", kind)
            sizes[kind] = [n, (root / "i").stat().st_size, cpu() - c]
        emit(
            step="index",
            shape=mode,
            events=len(t),
            data=(root / "v").stat().st_size,
            variants=sizes,
        )


def live(db, root, rate, ticks):
    cat = Catalog(root)
    start = int(time.time()) + 2
    with concurrent.futures.ThreadPoolExecutor(3) as pool:

        def commit_ch(f):
            db.insert(f.path)
            visible = time.time()
            count, lo, hi = map(
                int,
                db.sql(
                    f"SELECT count(),min(Int3),max(Int3) FROM {db.name}.events WHERE Timestamp >= toDateTime({f.start})"
                ).split(),
            )
            assert (count, lo, hi) == (
                rate,
                (f.start - start + 1) * 10**6,
                (f.start - start + 1) * 10**6 + rate - 1,
            )
            return visible, time.time()

        def commit_b(t, f):
            write(t, f.path)
            cat.publish([f])
            visible = time.time()
            data = pq.ParquetFile(cat.restart()[-1].path).read(columns=["Int3"])
            assert data.num_rows == rate and data["Int3"].equals(t["Int3"])
            return visible, time.time()

        duck = duckdb.connect(config={"threads": 1})

        def overlap(a, previous):
            reads = 0
            while True:
                snapshot = cat.restart()
                count, latest = query(duck, "minute", a + 1, snapshot)[0]
                assert count in (previous, previous + rate)
                assert (
                    latest == (a + int(count > previous)) * ns - (ns + rate - 1) // rate
                )
                reads += 1
                if count > previous:
                    return reads, (time.time() - a - 1) * 1000
                assert time.time() - a < 4
                time.sleep(0.005)

        pending = None
        old = ()
        for i in range(ticks):
            a = start + i
            t = make(a, 1, rate, i + 1)
            f = File(a, a + 1, root / f"{i}.parquet")
            body = io.BytesIO()
            pq.write_table(t, body, compression="zstd")
            src = File(a, a + 1, root / "ch-input")
            src.path.write_bytes(body.getvalue())
            if pending:
                cat.publish([pending.result()], old)
                pending = None
            time.sleep(max(0, a + 0.97 - time.time()))
            poll = pool.submit(overlap, a, i * rate) if i else None
            time.sleep(max(0, a + 1 - time.time()))
            lag = time.time() - a - 1
            calls = [(commit_ch, (src,)), (commit_b, (t, f))]
            if i % 2:
                calls.reverse()
            readings = {
                fn.__name__: [round((v - a - 1) * 1000, 3) for v in call.result()]
                for fn, call in [(fn, pool.submit(fn, *args)) for fn, args in calls]
            }
            emit(
                step="live",
                tick=i,
                lag=lag,
                poll=poll.result() if poll else None,
                **readings,
            )
            if (i + 1) % 10 == 0 and i + 1 < ticks:
                old = cat.files[-10:]
                pending = pool.submit(pack, old, root / f"combined{i}.parquet")
        duck.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("test", choices=["simulate", "live", "variants"])
    parser.add_argument("--rate", type=int, default=2000)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--ticks", type=int, default=30)
    args = parser.parse_args()
    assert 0 < args.rate <= 100000 and 0 < args.ticks <= 60
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        if args.test == "variants":
            variants(root, args.rate)
        else:
            db = Local()
            emit(
                step="start",
                version=db.sql("SELECT version()").strip(),
                args=vars(args),
            )
            db.create()
            try:
                if args.test == "simulate":
                    simulate(db, root, args.rate, args.repeats)
                    time.sleep(9)
                    emit(step="profile", counts=db.profile())
                else:
                    live(db, root, args.rate, args.ticks)
            finally:
                db.sql(f"DROP DATABASE {db.name} SYNC")
                emit(
                    step="cleanup",
                    remaining=int(
                        db.sql(
                            f"SELECT count() FROM system.databases WHERE name='{db.name}'"
                        )
                    ),
                )
