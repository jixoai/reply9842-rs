#!/usr/bin/env python3
"""Concurrent load generator for tunnel benchmarks.

Sends deterministic request bodies and records per-request timings as JSONL.
"""

import argparse
import json
import threading
import time
import http.client


def body_for(seq: int, size: int) -> bytes:
    """Deterministic, highly compressible body (delta-friendly)."""
    unit = (b"the quick brown fox jumps over the lazy dog %d\n" % (seq % 7))
    reps = max(1, size // len(unit))
    return (unit * reps)[:size]


def worker(addr: str, path: str, conc: int, idx: int, deadline: float, size: int,
           sink: list, lock: threading.Lock) -> None:
    # Reuse one HTTP/1.1 connection per worker (keep-alive).
    #
    # Without this every request opens a fresh TCP connection: at ~1600 req/s
    # that is 16k sockets in 10 s, which exhausts the local ephemeral ports
    # (macOS range is 49152-65535) and shows up as EADDRNOTAVAIL 502s. That
    # artifact made a fast implementation look broken, so the load generator
    # must keep the connection open like a real SDK does.
    host, port = addr.rsplit("://", 1)[-1].split(":") if "://" in addr else (addr, None)
    if port is None:
        raise SystemExit("--addr must be http://host:port")
    conn = http.client.HTTPConnection(host, int(port), timeout=180)
    seq = 0
    while time.time() < deadline:
        seq += 1
        body = body_for(seq, size)
        t0 = time.time()
        first = None
        nbytes = 0
        status = 0
        err = ""
        try:
            conn.request("POST", path, body=body, headers={
                "Content-Type": "application/json",
                "Accept": "text/event-stream",
                "Host": "api.anthropic.com",  # realistic: SDK's own Host opinion
            })
            resp = conn.getresponse()
            status = resp.status
            first = time.time() - t0
            while True:
                chunk = resp.read(4096)
                if not chunk:
                    break
                nbytes += len(chunk)
            if resp.will_close:
                conn.close()
                conn = http.client.HTTPConnection(host, int(port), timeout=180)
        except Exception as exc:  # noqa: BLE001
            err = f"{type(exc).__name__}: {exc}"[:120]
            try:
                conn.close()
            except Exception:  # noqa: BLE001
                pass
            conn = http.client.HTTPConnection(host, int(port), timeout=180)
        rec = {
            "worker": idx, "seq": seq, "status": status,
            "ms_total": int((time.time() - t0) * 1000),
            "ms_ttfb": int((first * 1000)) if first else -1,
            "down_raw": nbytes, "up_raw": len(body), "err": err,
        }
        with lock:
            sink.append(rec)
    try:
        conn.close()
    except Exception:  # noqa: BLE001
        pass


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--addr", required=True)
    ap.add_argument("--path", default="/v1/messages")
    ap.add_argument("--conc", type=int, default=10)
    ap.add_argument("--duration", type=int, default=60)
    ap.add_argument("--body-mb", type=float, default=1.0)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    size = int(args.body_mb * 1024 * 1024)
    deadline = time.time() + args.duration
    sink: list = []
    lock = threading.Lock()
    threads = [
        threading.Thread(target=worker, args=(args.addr, args.path, args.conc, i, deadline, size, sink, lock))
        for i in range(args.conc)
    ]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    with open(args.out, "w", encoding="utf-8") as f:
        for rec in sink:
            f.write(json.dumps(rec) + "\n")
    ok = sum(1 for r in sink if r["status"] == 200)
    print(f"requests={len(sink)} ok={ok} errors={len(sink)-ok}")


if __name__ == "__main__":
    main()
