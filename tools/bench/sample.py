#!/usr/bin/env python3
"""Sample RSS / CPU / thread count / IO of processes once per second.

Linux: RSS from `/proc/<pid>/statm`, threads and CPU from `/proc/<pid>/stat`,
real block IO from `/proc/<pid>/io`.

macOS: no /proc, so `ps -o rss=,pcpu=` supplies RSS and a **lifetime-average**
CPU percentage; the IO columns stay empty.

# Why the Linux CPU path exists

The first version read only `statm` (which has no CPU field) and returned a
hardcoded `-1.0` from the `/proc` branch. Every containerised run up to
2026-12-05 therefore recorded `srv_cpu = -1.0`, and `summarize.py` printed
`server avg CPU (%) | -1.0` for all of them. The disk path's per-chunk cost
cannot be attributed against the memory path without a real CPU column, so the
counter is now differenced between samples and reported as an instantaneous
percentage of one core.
"""

import argparse
import os
import subprocess
import time

try:
    CLK_TCK = os.sysconf("SC_CLK_TCK")
except (AttributeError, ValueError, OSError):  # not Linux
    CLK_TCK = 100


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


def read_proc(pid: int) -> tuple[int, int, int]:
    """Linux: (rss_kb, cpu_jiffies, threads).

    `cpu_jiffies` is `utime + stime` of the process itself; its threads are
    already included and reaped children are deliberately excluded (the
    server's blocking pool consists of threads, not child processes).

    `/proc/<pid>/stat` field 2 (`comm`) is parenthesised and may contain
    spaces and even `)`, so the split starts after the **last** `)` in the
    line rather than tokenising the whole line. Field 3 (`state`) is then
    index 0 of the tail, making `utime` (field 14) index 11, `stime` (field 15)
    index 12 and `num_threads` (field 20) index 17.
    """
    with open(f"/proc/{pid}/statm", encoding="utf-8") as f:
        rss_pages = int(f.read().split()[1])
    with open(f"/proc/{pid}/stat", encoding="utf-8") as f:
        line = f.read()
    tail = line[line.rfind(")") + 2:].split()
    utime = int(tail[11])
    stime = int(tail[12])
    threads = int(tail[17])
    page = os.sysconf("SC_PAGE_SIZE")
    return rss_pages * page // 1024, utime + stime, threads


def read_ps(pid: int) -> tuple[int, float, int]:
    """macOS fallback: (rss_kb, lifetime-average pcpu, threads or -1)."""
    out = subprocess.run(
        ["ps", "-o", "rss=,pcpu=", "-p", str(pid)],
        capture_output=True, text=True, check=False,
    )
    parts = out.stdout.split()
    if len(parts) < 2:
        return -1, -1.0, -1
    threads = -1
    try:
        threads = int(subprocess.run(
            ["ps", "-M", "-p", str(pid)], capture_output=True, text=True, check=False
        ).stdout.count("\n") - 1)
    except ValueError:
        threads = -1
    return int(parts[0]), float(parts[1]), threads


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pids", required=True, help="server_pid:client_pid")
    ap.add_argument("--out", required=True)
    ap.add_argument("--duration", type=int, default=60)
    args = ap.parse_args()

    srv, cli = (int(x) for x in args.pids.split(":"))
    linux = os.path.isdir("/proc")
    # (`role`, pid) -> (previous cumulative jiffies, previous monotonic time).
    # Keyed by role as well as pid so a pids value like "1234:1234" samples the
    # same process twice without the two columns consuming each other's
    # baseline.
    prev: dict[tuple[str, int], tuple[int, float]] = {}

    def cpu_percent(role: str, pid: int, jiffies: int, now: float) -> float:
        key = (role, pid)
        before = prev.get(key)
        prev[key] = (jiffies, now)
        if before is None:
            return -1.0  # no interval yet; excluded from averages
        dt = now - before[1]
        if dt <= 0:
            return -1.0
        return (jiffies - before[0]) / CLK_TCK / dt * 100.0

    deadline = time.time() + args.duration
    lines = ["t,srv_rss_kb,srv_cpu,cli_rss_kb,cli_cpu,"
             "srv_read_bytes,srv_write_bytes,cli_read_bytes,cli_write_bytes"]
    start = time.time()
    while time.time() < deadline:
        if linux:
            try:
                srss, sjif, _ = read_proc(srv)
            except (OSError, IndexError, ValueError):
                srss, sjif = -1, -1
            try:
                crss, cjif, _ = read_proc(cli)
            except (OSError, IndexError, ValueError):
                crss, cjif = -1, -1
            now = time.monotonic()
            scpu = cpu_percent("server", srv, sjif, now) if sjif >= 0 else -1.0
            ccpu = cpu_percent("client", cli, cjif, now) if cjif >= 0 else -1.0
        else:
            srss, sjif, _ = read_ps(srv)
            crss, cjif, _ = read_ps(cli)
            scpu, ccpu = sjif, cjif
        srd, swr = read_io(srv)
        crd, cwr = read_io(cli)
        lines.append(
            f"{time.time()-start:.1f},{srss},{scpu:.1f},{crss},{ccpu:.1f},"
            f"{srd},{swr},{crd},{cwr}"
        )
        time.sleep(1.0)
    with open(args.out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
