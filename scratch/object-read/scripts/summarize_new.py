#!/usr/bin/env python3
"""Tables from results JSON lines: summarize_new.py <raw.jsonl> [...]."""
import json, statistics, sys

GET = 0.004 / 10000
CPU = 0.403 / 3600 / 8
NAMES = {"ch_mt": "MergeTree", "df_10s": "10 s files", "df_hour": "Hour files + index", "df_hour_index_only": "Hour index only (no open hour)", "df_10s_svc": "10 s files, one row group per service"}


def med(v):
    return statistics.median(v) if v else 0


def fmt_b(b):
    for u in ("B", "KB", "MB", "GB"):
        if b < 1024 or u == "GB":
            return f"{b:.0f} {u}" if u == "B" else f"{b:.1f} {u}"
        b /= 1024


def reqs(r):
    return r.get("get", 0) + r.get("head", 0)


def cost(r):
    return reqs(r) * GET + r.get("cpu_s", 0) * CPU


rows = [json.loads(l) for f in sys.argv[1:] for l in open(f)]
by = {}
for r in rows:
    by.setdefault((r["query"], r["engine"]), []).append(r)
order = ["ch_mt", "df_10s", "df_10s_svc", "df_hour", "df_hour_index_only"]
for q in ["q1", "q1rows", "q3", "q5", "q5full", "q2", "q4"]:
    print(f"\n### {q}\n")
    if q == "q4":
        print("| Layout | Run 1 ms | Steady ms | Run 1 requests | Steady requests | Steady bytes | Steady CPU s | Steady $/run | $/day at one run per 10 s | Results agree |")
        print("|---|---|---|---|---|---|---|---|---|---|")
    elif q == "q2":
        print("| Layout | Lookups | Cold ms | Warm ms | Present ms | Absent ms | Cold requests | Warm requests | Warm index requests | Warm bytes | Warm CPU s | Warm $/lookup | Rows found |")
        print("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    else:
        print("| Layout | Cold ms | Warm ms | Cold requests | Warm requests | Cold bytes | Warm bytes | Cold CPU s | Warm CPU s | Warm $/query | Rows |")
        print("|---|---|---|---|---|---|---|---|---|---|---|")
    for e in order:
        rs = sorted(by.get((q, e), []), key=lambda r: r["rep"])
        if not rs:
            continue
        rs = rs[-(18 if q == "q4" else 25 if q == "q2" else 6):]
        n = NAMES[e]
        if q == "q4":
            st = rs[2:]
            print(f"| {n} | {rs[0]['ms']:.0f} | {med([r['ms'] for r in st]):.0f} | {reqs(rs[0])} | {med([reqs(r) for r in st]):.0f} | {fmt_b(med([r.get('bytes', 0) for r in st]))} | "
                  f"{med([r['cpu_s'] for r in st]):.4f} | ${med([cost(r) for r in st]):.8f} | ${med([cost(r) for r in st]) * 8640:.4f} | |")
        elif q == "q2":
            w = rs[1:]
            pres = [r["ms"] for r in w if r.get("present")]
            ab = [r["ms"] for r in w if not r.get("present")]
            idx = med([r.get("extra", {}).get("index_get", 0) for r in w]) if e.startswith("df_hour") else "-"
            print(f"| {n} | {len(rs)} | {rs[0]['ms']:.0f} | {med([r['ms'] for r in w]):.0f} | {med(pres):.0f} | {med(ab):.0f} | {reqs(rs[0])} | {med([reqs(r) for r in w]):.0f} | {idx} | "
                  f"{fmt_b(med([r.get('bytes', 0) for r in w]))} | {med([r['cpu_s'] for r in w]):.3f} | ${med([cost(r) for r in w]):.7f} | {sum(max(r['rows'], 0) for r in rs)} |")
        else:
            w = rs[1:]
            extra = ""
            if e == "ch_mt":
                extra = f" (read {rs[1].get('read_rows', 0):,} rows)"
            print(f"| {n}{extra} | {rs[0]['ms']:.0f} | {med([r['ms'] for r in w]):.0f} | {reqs(rs[0])} | {med([reqs(r) for r in w]):.0f} | {fmt_b(rs[0].get('bytes', 0))} | {fmt_b(med([r.get('bytes', 0) for r in w]))} | "
                  f"{rs[0]['cpu_s']:.3f} | {med([r['cpu_s'] for r in w]):.3f} | ${med([cost(r) for r in w]):.7f} | {rs[0]['rows']} |")
