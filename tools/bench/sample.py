#!/usr/bin/env python3
"""Sample RSS / CPU / thread count / IO of processes once per second.

Linux: reads /proc/<pid>/io for read_bytes/write_bytes (真实块 IO).
macOS: no /proc; only RSS/CPU/threads are available, IO columns stay empty.
"""

import argparse
import os
import subprocess
import time


def read_io(pid: int) -> tuple[int, int]:
    path = f"/proc/{pid}/io"
    try:
        with open(path, encoding="utf-8") as f:
            vals = {}
            for line in f:
                k, _, v = line.partition(":")
                vals[k.strip()] = int(v.strip())
        return vals.get("read_bytes", 0), vals.get("write_bytes", 0)
    except OSError:
        return -1, -1


def sample(pid: int) -> tuple[int, float, int]:
    """Return (rss_kb, cpu_percent, threads)."""
    if os.path.isdir("/proc"):
        try:
            with open(f"/proc/{pid}/statm", encoding="utf-8") as f:
                rss_pages = int(f.read().split()[1])
            with open(f"/proc/{pid}/stat", encoding="utf-8") as f:
                parts = f.read().split()
            threads = int(parts[19])
            page = os.sysconf("SC_PAGE_SIZE")
            return rss_pages * page // 1024, -1.0, threads
        except (OSError, IndexError, ValueError):
            pass
    # macOS 的 ps 不支持 nlwp（线程数），只返回 rss/pcpu 两列。
    # 按列顺序解析，缺失的线程数记 -1，绝不把整行判成无效。
    out = subprocess.run(
        ["ps", "-o", "rss=,pcpu=", "-p", str(pid)],
        capture_output=True, text=True, check=False,
    )
    parts = out.stdout.split()
    if len(parts) >= 2:
        threads = -1
        try:
            threads = int(subprocess.run(
                ["ps", "-M", "-p", str(pid)], capture_output=True, text=True, check=False
            ).stdout.count("\n") - 1)
        except ValueError:
            threads = -1
        return int(parts[0]), float(parts[1]), threads
    return -1, -1.0, -1


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pids", required=True, help="server_pid:client_pid")
    ap.add_argument("--out", required=True)
    ap.add_argument("--duration", type=int, default=60)
    args = ap.parse_args()

    srv, cli = (int(x) for x in args.pids.split(":"))
    deadline = time.time() + args.duration
    lines = ["t,srv_rss_kb,srv_cpu,cli_rss_kb,cli_cpu,srv_read_bytes,srv_write_bytes,cli_read_bytes,cli_write_bytes"]
    start = time.time()
    while time.time() < deadline:
        srss, scpu, _ = sample(srv)
        crss, ccpu, _ = sample(cli)
        srd, swr = read_io(srv)
        crd, cwr = read_io(cli)
        lines.append(f"{time.time()-start:.1f},{srss},{scpu},{crss},{ccpu},{srd},{swr},{crd},{cwr}")
        time.sleep(1.0)
    with open(args.out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
