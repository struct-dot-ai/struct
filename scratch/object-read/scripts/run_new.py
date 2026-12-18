#!/usr/bin/env python3
"""Runs one query on one layout with the object-read binary and appends JSON lines.

Usage: run_new.py <engine> <query> --container C --manifest M [--out results/raw.jsonl]
engines: df_10s (10 s files, DataFusion with the file list, footer cache), df_hour (hour files,
trace index, incremental monitor). ClickHouse MergeTree runs through probe.py (engine ch_mt).
queries: q1, q1rows, q2, q3, q4, q5. Env: T_END (unix s), TRACEIDS (json), CPUS, store env.
"""
import argparse, json, os, subprocess, sys, tempfile
from datetime import datetime, timezone

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import probe  # noqa: E402

BIN = os.environ.get("OBJREAD_BIN", os.path.join(os.path.dirname(os.path.abspath(__file__)), "../target/release/object-read"))
S = 10**9


def jobs(engine, name):
    layout = "10s" if engine == "df_10s" else "hour"
    now = int(os.environ["T_END"]) * S
    out = []
    if name in ("q1", "q1rows"):
        out = [dict(rep=r, window=[now - 60 * S, now]) for r in range(6)]
    elif name == "q3":
        h = now // (3600 * S) * 3600 * S
        out = [dict(rep=r, window=[h - 3600 * S, h], service="svc-3") for r in range(6)]
    elif name == "q5":
        out = [dict(rep=r, window=[now - 3600 * S, now]) for r in range(6)]
    elif name == "q5full":
        h = now // (3600 * S) * 3600 * S
        out = [dict(rep=r, window=[h - 3600 * S, h]) for r in range(6)]
    elif name == "q4":
        for r in range(18):
            n = now - 170 * S + r * 10 * S
            out.append(dict(rep=r, window=[n - 300 * S, n], sleep_ms=0 if r == 0 else 10000))
    elif name == "q2":
        ids = json.load(open(os.environ.get("TRACEIDS", os.path.join(os.path.dirname(os.path.abspath(__file__)), "traceids.json"))))
        out = [dict(rep=r, window=None, trace=t["trace"], present=t["present"]) for r, t in enumerate(ids)]
    for j in out:
        j["name"], j["layout"] = name, layout
        j["sql"] = probe.q("df_catalog", name, "", j["window"], j.get("trace"))
        if name == "q2" and layout == "hour":
            j["kind"] = "trace"
        elif name == "q4" and layout == "hour":
            j["kind"] = "monitor"
        else:
            j["kind"] = "sql"
        if name == "q3" and layout == "10s":
            j.pop("service")
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("engine")
    ap.add_argument("query")
    ap.add_argument("--container", required=True)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--out", default="results/raw.jsonl")
    ap.add_argument("--label", default=None, help="engine name recorded in the results")
    a = ap.parse_args()
    js = jobs(a.engine, a.query)
    probe.drop_caches("df")
    with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as f:
        for j in js:
            f.write(json.dumps(j) + "\n")
        path = f.name
    env = dict(os.environ)
    env.setdefault("DF_PARTITIONS", str(probe.NCPU))
    p = subprocess.run(["taskset", "-c", probe.CPUS, BIN, "query", a.container, a.manifest, path], env=env, capture_output=True, text=True)
    os.unlink(path)
    if p.returncode != 0:
        print(p.stderr[-3000:], file=sys.stderr)
    res = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
    os.makedirs(os.path.dirname(a.out) or ".", exist_ok=True)
    stamp = datetime.now(timezone.utc).isoformat()
    with open(a.out, "a") as f:
        for j, r in zip(js, res):
            r["peak_mem"] = r.pop("peak_rss_kb") * 1024
            rec = dict(engine=a.label or a.engine, query=a.query, container=a.container, rep=j["rep"], window=j["window"],
                       trace=j.get("trace"), present=j.get("present"), sql=j["sql"], at=stamp,
                       **{k: v for k, v in r.items() if k not in ("name", "rep")})
            f.write(json.dumps(rec) + "\n")
    ms = sorted(r["ms"] for r in res[1:]) or [0]
    errs = [r for r in res if r["rows"] < 0]
    print(a.engine, a.query, "runs", len(res), "cold %.0f ms" % (res[0]["ms"] if res else -1), "warm median %.0f ms" % ms[len(ms) // 2],
          "errors", len(errs), errs[0]["preview"][:300] if errs else "")


if __name__ == "__main__":
    main()
