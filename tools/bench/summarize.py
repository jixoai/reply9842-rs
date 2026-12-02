#!/usr/bin/env python3
"""Summarize bench outputs into a markdown table.

Inputs: out/load.jsonl, out/sample.csv (either implementation).
"""

import argparse
import json
from statistics import median


def pct(values: list[int], p: float) -> int:
    if not values:
        return -1
    vals = sorted(values)
    idx = min(len(vals) - 1, int(len(vals) * p))
    return vals[idx]


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--impl", required=True)
    args = ap.parse_args()

    recs = []
    with open(f"{args.dir}/load.jsonl", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                recs.append(json.loads(line))

    ok = [r for r in recs if r["status"] == 200 and not r["err"]]
    ttfb = [r["ms_ttfb"] for r in ok if r["ms_ttfb"] >= 0]
    total = [r["ms_total"] for r in ok]
    down = sum(r["down_raw"] for r in recs)
    up = sum(r["up_raw"] for r in recs)

    rows = []
    with open(f"{args.dir}/sample.csv", encoding="utf-8") as f:
        header = next(f).strip().split(",")
        data = [dict(zip(header, ln.strip().split(","))) for ln in f if ln.strip()]

    def peak(col: str) -> int:
        vals = [int(d[col]) for d in data if d.get(col, "-1") not in ("", "-1")]
        return max(vals) if vals else -1

    def avg(col: str) -> float:
        vals = [float(d[col]) for d in data if d.get(col, "-1") not in ("", "-1")]
        return sum(vals) / len(vals) if vals else -1.0

    io_write = [int(d["srv_write_bytes"]) for d in data if d.get("srv_write_bytes", "-1") not in ("", "-1")]
    if len(io_write) >= 2:
        io_total = io_write[-1] - io_write[0]
    else:
        io_total = -1

    print(f"| metric | {args.impl} |")
    print("|---|---|")
    print(f"| requests | {len(recs)} (ok {len(ok)}) |")
    print(f"| TTFB p50 / p90 / p99 (ms) | {pct(ttfb,0.5)} / {pct(ttfb,0.9)} / {pct(ttfb,0.99)} |")
    print(f"| total p50 / p90 / p99 (ms) | {pct(total,0.5)} / {pct(total,0.9)} / {pct(total,0.99)} |")
    print(f"| up_raw / down_raw (MB) | {up/1e6:.1f} / {down/1e6:.1f} |")
    print(f"| server peak RSS (MB) | {peak('srv_rss_kb')/1024:.1f} |")
    print(f"| server avg CPU (%) | {avg('srv_cpu'):.1f} |")
    print(f"| client peak RSS (MB) | {peak('cli_rss_kb')/1024:.1f} |")
    print(f"| client avg CPU (%) | {avg('cli_cpu'):.1f} |")
    if io_total >= 0:
        print(f"| server block write (MB) | {io_total/1e6:.1f} |")
    print(f"| median total (sanity) | {median(total) if total else -1} |")


if __name__ == "__main__":
    main()
