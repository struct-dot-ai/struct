#!/usr/bin/env python3
"""Read probe harness: runs Q1..Q5 on one engine configuration and appends one JSON line per run.

Usage: probe.py <engine> <query> [--container events|eventsbloom] [--out results/raw.jsonl]
engines: ch_mt, ch_az, ch_az_ranged, duck, duck_ranged, df_listing, df_catalog, df_catalog_cache
queries: q1, q1rows, q2, q3, q4, q5

Env (never printed): AZ_CONN (ClickHouse + DuckDB), AZ_EMULATOR=1 + AZURITE_BLOB_STORAGE_URL or
AZ_ACCOUNT + AZ_SAS/AZ_KEY (DataFusion), PROXY_URL (counting proxy, optional), CH_URL
(default http://localhost:8123), T_END (unix seconds, the probe's "now"), PREFIX (default obs),
CPUS (default 0-5), NO_DROP_CACHES=1 to skip OS cache drop (it needs sudo).
"""
import argparse, json, os, statistics, subprocess, sys, tempfile, time, urllib.request, uuid
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
WORK = os.path.dirname(HERE)
SPAN = 10 * 10**9
CH_URL = os.environ.get("CH_URL", "http://localhost:8123")
PROXY = os.environ.get("PROXY_URL")
PREFIX = os.environ.get("PREFIX", "obs").strip("/")
CPUS = os.environ.get("CPUS", "0-5")
NCPU = len(range(int(CPUS.split("-")[0]), int(CPUS.split("-")[-1]) + 1))
DF_BIN = os.environ.get("DF_BIN", os.path.join(WORK, "dfprobe/target/release/dfprobe"))

STRUCT = ("ServiceName String, EncodingId UInt64, BindingId UInt64, ResourceId UInt64, "
          "Timestamp DateTime64(9, 'UTC'), TraceId FixedString(16), SpanId FixedString(8), TraceFlags UInt8, "
          "EnclosingSpanId FixedString(8), BatchSeed FixedString(16), Position UInt16, StatePack UInt32, "
          + ", ".join(f"Int{i} Int64" for i in range(1, 9)) + ", "
          + ", ".join(f"Float{i} Float64" for i in range(1, 9)) + ", Bools UInt8, "
          + ", ".join(f"Str{i} String" for i in range(1, 9)))
CH_RANGED = "remote_filesystem_read_prefetch=0, input_format_parquet_enable_row_group_prefetch=0, remote_read_min_bytes_for_seek=8192"
DUCK_RANGED = "disable_parquet_prefetching=true;enable_external_file_cache=false"


def ch(sql, qid=None, settings=None):
    url = CH_URL + "/?" + ("query_id=" + qid if qid else "")
    if settings:
        sql = sql + " SETTINGS " + settings
    return urllib.request.urlopen(url, sql.encode(), timeout=3600).read().decode("utf-8", "replace")


def proxy(path):
    if not PROXY:
        return None
    return json.loads(urllib.request.urlopen(PROXY + path).read() or b"null") if path == "/__counters" else urllib.request.urlopen(PROXY + path).read()


def drop_caches(engine):
    if os.environ.get("NO_DROP_CACHES") != "1":
        subprocess.run("sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null", shell=True)
    if engine.startswith("ch"):
        for c in ["MARK CACHE", "UNCOMPRESSED CACHE", "PARQUET METADATA CACHE", "SCHEMA CACHE", "QUERY CACHE",
                  "INDEX MARK CACHE", "INDEX UNCOMPRESSED CACHE", "PRIMARY INDEX CACHE", "SKIPPING INDEX CACHE",
                  "PAGE CACHE", "FILESYSTEM CACHE", "MMAP CACHE", "QUERY CONDITION CACHE", "ICEBERG METADATA CACHE"]:
            try:
                ch("SYSTEM DROP " + c)
            except Exception:
                pass


def iso(ns):
    return datetime.fromtimestamp(ns / 1e9, tz=timezone.utc)


def hours(a, b):
    """(dt, hour) pairs whose hour directory can hold rows in [a, b)."""
    out, t = [], (a - SPAN) // (3600 * 10**9) * 3600 * 10**9
    while t < b:
        d = iso(t)
        out.append((d.strftime("%Y-%m-%d"), d.strftime("%H")))
        t += 3600 * 10**9
    return out


def source(engine, container, window):
    """FROM clause and extra predicate for one engine and time window (None = whole dataset)."""
    if engine == "ch_mt":
        return "obs.observation_events", ""
    if engine.startswith("ch_az"):
        if window:
            hs = hours(*window)
            dts = sorted({d for d, _ in hs})
            if len(hs) == 1:
                glob = f"{PREFIX}/dt={hs[0][0]}/hour={hs[0][1]}/*.parquet"
            elif len(dts) == 1:
                glob = f"{PREFIX}/dt={dts[0]}/hour={{{','.join(h for _, h in hs)}}}/*.parquet"
            else:
                glob = f"{PREFIX}/{{{','.join(f'dt={d}/hour={h}' for d, h in hs)}}}/*.parquet"
            extra = f" AND _file >= '{window[0] - SPAN:020d}' AND _file < '{window[1]:020d}'"
        else:
            glob, extra = f"{PREFIX}/dt=*/hour=*/*.parquet", ""
        return f"azureBlobStorage('{os.environ['AZ_CONN']}', '{container}', '{glob}', 'Parquet', 'auto', '{STRUCT.replace("'", "\\'")}')", extra
    if engine.startswith("duck"):
        if window:
            paths = ", ".join(f"'az://{container}/{PREFIX}/dt={d}/hour={h}/*.parquet'" for d, h in hours(*window))
        else:
            paths = f"'az://{container}/{PREFIX}/*/*/*.parquet'"
        return f"read_parquet([{paths}], hive_partitioning=true)", ""
    if engine == "df_listing":
        if window:
            by = {}
            for d, h in hours(*window):
                by.setdefault(d, []).append(h)
            ors = " OR ".join(f"(dt = '{d}' AND hour IN ({', '.join(repr(h) for h in hs)}))" for d, hs in by.items())
            return "events", f" AND ({ors})"
        return "events", ""
    if engine.startswith("df_catalog"):
        return "events", ""
    raise SystemExit("engine?")


def q(engine, name, container, window, trace=None):
    src, extra = source(engine, container, window)
    dq = (lambda c: f'"{c}"') if engine.startswith(("duck", "df")) else (lambda c: c)
    T, S, I1, I2, S2, S3, TR = map(dq, ["Timestamp", "ServiceName", "Int1", "Int2", "Str2", "Str3", "TraceId"])
    if window:
        a, b = window
        if engine.startswith("ch"):
            tw = f"{T} >= fromUnixTimestamp64Nano(toInt64({a}), 'UTC') AND {T} < fromUnixTimestamp64Nano(toInt64({b}), 'UTC')"
        elif engine.startswith("duck"):
            tw = f"{T} >= TIMESTAMPTZ '{iso(a):%Y-%m-%d %H:%M:%S}+00' AND {T} < TIMESTAMPTZ '{iso(b):%Y-%m-%d %H:%M:%S}+00'"
        else:
            tw = f"{T} >= arrow_cast({a}, 'Timestamp(ns, \"UTC\")') AND {T} < arrow_cast({b}, 'Timestamp(ns, \"UTC\")')"
    else:
        tw = "1 = 1"
    where = f"WHERE {tw}{extra}"
    cnt = "count()" if engine.startswith("ch") else "count(*)"
    if name == "q1":
        return f"SELECT {cnt} AS c, max({T}) AS latest FROM {src} {where}"
    if name == "q1rows":
        return f"SELECT * FROM {src} {where} ORDER BY {T} DESC LIMIT 100"
    if name == "q2":
        lit = {"ch": f"unhex('{trace}')", "du": f"from_hex('{trace}')", "df": f"arrow_cast(X'{trace}', 'FixedSizeBinary(16)')"}[engine[:2]]
        return f"SELECT * FROM {src} {where} AND {TR} = {lit} ORDER BY {T}"
    if name == "q3":
        return f"SELECT {cnt} AS c FROM {src} {where} AND {S} = 'svc-3' AND {S2} = 'card' AND {S3} = 'eu' AND {I1} > 40000"
    if name == "q4":
        big = f"countIf({I1} > 90000)" if engine.startswith("ch") else f"count(*) FILTER (WHERE {I1} > 90000)"
        return f"SELECT {S}, {cnt} AS c, {big} AS big FROM {src} {where} GROUP BY {S} ORDER BY {S}"
    if name in ("q5", "q5full"):
        if engine.startswith("ch"):
            m, p = f"toStartOfMinute({T})", f"quantileExactInclusive(0.95)({I2})"
        elif engine.startswith("duck"):
            m, p = f"date_trunc('minute', {T})", f"quantile_cont({I2}, 0.95)"
        else:
            m, p = f"date_trunc('minute', {T})", f"percentile_cont(0.95) WITHIN GROUP (ORDER BY {I2})"
        return (f"SELECT {m} AS m, {S}, {S2}, {cnt} AS c, avg({I2}) AS a, {p} AS p95 FROM {src} {where} "
                f"GROUP BY m, {S}, {S2} ORDER BY m, {S}, {S2}")
    raise SystemExit("query?")


def jobs(engine, name, container):
    now = int(os.environ["T_END"]) * 10**9
    out = []
    if name in ("q1", "q1rows"):
        for r in range(6):
            out.append(dict(name=name, rep=r, window=[now - 60 * 10**9, now]))
    elif name == "q3":
        h = now // (3600 * 10**9) * 3600 * 10**9
        for r in range(6):
            out.append(dict(name=name, rep=r, window=[h - 3600 * 10**9, h]))
    elif name == "q5":
        for r in range(6):
            out.append(dict(name=name, rep=r, window=[now - 3600 * 10**9, now]))
    elif name == "q5full":
        h = now // (3600 * 10**9) * 3600 * 10**9
        for r in range(6):
            out.append(dict(name=name, rep=r, window=[h - 3600 * 10**9, h]))
    elif name == "q4":
        for r in range(18):
            n = now - 170 * 10**9 + r * 10 * 10**9
            out.append(dict(name=name, rep=r, window=[n - 300 * 10**9, n], sleep_ms=0 if r == 0 else 10000))
    elif name == "q2":
        ids = json.load(open(os.environ.get("TRACEIDS", os.path.join(HERE, "traceids.json"))))
        limit = int(os.environ.get("Q2_LOOKUPS", "25"))
        pick = ids if limit >= len(ids) else ids[: limit - 2] + ids[-2:]
        for r, t in enumerate(pick):
            out.append(dict(name=name, rep=r, window=None, trace=t["trace"], present=t["present"]))
    for j in out:
        j["sql"] = q(engine, name, container, j["window"], j.get("trace"))
    return out


def redact(s):
    c = os.environ.get("AZ_CONN")
    return s.replace(c, "<AZ_CONN>") if c else s


def run_ch(engine, js):
    settings = CH_RANGED if engine == "ch_az_ranged" else None
    res = []
    for j in js:
        if j.get("sleep_ms"):
            time.sleep(j["sleep_ms"] / 1000)
        qid = str(uuid.uuid4())
        if PROXY:
            proxy("/__reset")
        t = time.perf_counter()
        try:
            out = ch(j["sql"] + " FORMAT TSV", qid, settings)
            err = None
        except urllib.error.HTTPError as e:
            out, err = "", e.read().decode()[:400]
        ms = (time.perf_counter() - t) * 1000
        pc = proxy("/__counters") if PROXY else None
        res.append(dict(qid=qid, ms=ms, rows=out.count("\n") if err is None else -1, preview=redact(err or out[:400]), proxy=pc))
    ch("SYSTEM FLUSH LOGS")
    for r in res:
        row = ch(f"SELECT query_duration_ms, read_rows, read_bytes, memory_usage, "
                 f"ProfileEvents['UserTimeMicroseconds'] + ProfileEvents['SystemTimeMicroseconds'], "
                 f"ProfileEvents['AzureGetObject'], ProfileEvents['AzureListObjects'], ProfileEvents['AzureGetProperties'], "
                 f"ProfileEvents['ReadBufferFromAzureBytes'], ProfileEvents['SelectedParts'], ProfileEvents['SelectedMarks'], "
                 f"ProfileEvents['RealTimeMicroseconds'] "
                 f"FROM system.query_log WHERE query_id = '{r['qid']}' AND type = 'QueryFinish' FORMAT JSONCompactEachRow")
        if row.strip():
            v = json.loads(row)
            r.update(server_ms=v[0], read_rows=int(v[1]), read_bytes=int(v[2]), peak_mem=int(v[3]), cpu_s=int(v[4]) / 1e6,
                     ch_az_get=int(v[5]), ch_az_list=int(v[6]), ch_az_props=int(v[7]), ch_az_bytes=int(v[8]),
                     parts=int(v[9]), marks=int(v[10]))
    return res


def run_proc(engine, js, container):
    with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as f:
        for j in js:
            f.write(json.dumps({k: j.get(k) for k in ("name", "rep", "sql", "window", "sleep_ms")}) + "\n")
        path = f.name
    env = dict(os.environ)
    if engine.startswith("duck"):
        env["DUCK_THREADS"] = str(NCPU)
        if engine == "duck_ranged":
            env["DUCK_SETTINGS"] = DUCK_RANGED
        cmd = ["taskset", "-c", CPUS, sys.executable, os.path.join(HERE, "duck_runner.py"), path]
    else:
        env["DF_MODE"] = "catalog" if engine.startswith("df_catalog") else "listing"
        if engine == "df_catalog_cache":
            env.setdefault("DF_META_CACHE_MB", "1024")
        env["DF_PARTITIONS"] = str(NCPU)
        if engine.startswith("df_catalog"):
            env.setdefault("DF_META_HINT", "65536")
        cmd = ["taskset", "-c", CPUS, DF_BIN, container, PREFIX, path]
    p = subprocess.run(cmd, env=env, capture_output=True, text=True)
    os.unlink(path)
    res, meta = [], {}
    for line in p.stdout.splitlines():
        d = json.loads(line)
        if "rep" in d:
            d["peak_mem"] = d.pop("peak_rss_kb") * 1024
            res.append(d)
        else:
            meta.update(d)
    if p.returncode != 0:
        print(p.stderr[-2000:], file=sys.stderr)
    return res, meta


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("engine")
    ap.add_argument("query")
    ap.add_argument("--container", default="events")
    ap.add_argument("--out", default=os.path.join(WORK, "results/raw.jsonl"))
    a = ap.parse_args()
    js = jobs(a.engine, a.query, a.container)
    drop_caches(a.engine)
    meta = {}
    if a.engine.startswith("ch"):
        res = run_ch(a.engine, js)
    else:
        res, meta = run_proc(a.engine, js, a.container)
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    stamp = datetime.now(timezone.utc).isoformat()
    with open(a.out, "a") as f:
        for j, r in zip(js, res):
            rec = dict(engine=a.engine, query=a.query, container=a.container if a.engine != "ch_mt" else "mergetree",
                       rep=j["rep"], window=j["window"], trace=j.get("trace"), present=j.get("present"),
                       sql=redact(j["sql"]), at=stamp, meta=meta, **{k: v for k, v in r.items() if k not in ("name", "rep")})
            f.write(json.dumps(rec) + "\n")
    ms = [r["ms"] for r in res]
    bad = [r for r in res if r.get("rows", 0) < 0]
    print(a.engine, a.query, a.container, "runs", len(res), "cold %.0f ms" % ms[0] if ms else "-",
          "warm median %.0f ms" % statistics.median(ms[1:]) if len(ms) > 1 else "",
          "errors", len(bad), (bad[0]["preview"][:300] if bad else ""))


if __name__ == "__main__":
    main()
