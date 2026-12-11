#!/usr/bin/env bash
# bench harness: fake upstream + load generator + sampling.
#
# 用法：
#   tools/bench/run.sh --impl go --scenario w4 --duration 60 --out /tmp/bench-go-w4
#
# 依赖：bash, python3, curl, lsof, ps。Linux 下额外用 /proc/<pid>/io 采 IO。
# 设计约束（见 docs/benchmark-plan.md）：假上游按固定速率吐 SSE，避免模型排队
# 混进隧道指标；所有端口用 127.0.0.1 临时端口；结束时必须回收全部进程。

set -euo pipefail

IMPL="go"
SERVER_KIND="go"
TS_FEATURES="delta,resume,downlink"
SCENARIO="w4"
DURATION=60
OUT=""
CLIENT_BIN=""
SERVER_BIN=""
UPSTREAM_RATE=3000
REQ_BODY_MB=1
BODY_MB_EXPLICIT=0
RATE_EXPLICIT=0
DOWN_EXPLICIT=0
DOWN_KB=64
CONC=10
CONC_EXPLICIT=0
# Feature switches are two-state since #18 (`auto` is rejected by the CLI).
# The defaults preserve the pre-collapse effective behaviour: delta auto was
# off, resume auto was on, downlink auto was off.
BENCH_DELTA=off
BENCH_RESUME=on
BENCH_DOWNLINK=off
# Retention storage for the Rust server. `off` keeps the memory fallback that
# every earlier cell measured (retention clamped to MEMORY_RETENTION_BYTES =
# 8 MiB, body in RAM). `on` passes `-idem-dir` so the server spools retained
# bodies to disk and reads them back with `pread`, which is the production
# configuration. Default `off` on purpose: it keeps the new cells comparable
# with the 2026-12-05 matrix, and the disk path is opted into explicitly.
BENCH_IDEM_DIR=off

while [[ $# -gt 0 ]]; do
  case "$1" in
    --impl) IMPL="$2"; shift 2;;
    --server-kind) SERVER_KIND="$2"; shift 2;;
    --ts-features) TS_FEATURES="$2"; shift 2;;
    --scenario) SCENARIO="$2"; shift 2;;
    --duration) DURATION="$2"; shift 2;;
    --out) OUT="$2"; shift 2;;
    --client-bin) CLIENT_BIN="$2"; shift 2;;
    --server-bin) SERVER_BIN="$2"; shift 2;;
    --rate) UPSTREAM_RATE="$2"; RATE_EXPLICIT=1; shift 2;;
    --body-mb) REQ_BODY_MB="$2"; BODY_MB_EXPLICIT=1; shift 2;;
    --down-kb) DOWN_KB="$2"; DOWN_EXPLICIT=1; shift 2;;
    # --conc overrides the scenario default (see CONC_EXPLICIT below).
    --conc) CONC="$2"; CONC_EXPLICIT=1; shift 2;;
    --delta) BENCH_DELTA="$2"; shift 2;;
    --resume) BENCH_RESUME="$2"; shift 2;;
    --downlink) BENCH_DOWNLINK="$2"; shift 2;;
    --idem-dir) BENCH_IDEM_DIR="$2"; shift 2;;
    *) echo "unknown flag: $1" >&2; exit 2;;
  esac
done

# `--idem-dir` is the *Rust* server's disk idempotency region flag
# (`crates/r9842-server/src/cli.rs:146`), not `-spool-dir` — that one is the
# Go server's. An unrecognised value would silently fall through to the
# memory path and produce a cell labelled "disk" that measured RAM.
case "$BENCH_IDEM_DIR" in
  on|off) ;;
  *) echo "--idem-dir must be on|off (got '$BENCH_IDEM_DIR')" >&2; exit 2;;
esac
if [[ "$BENCH_IDEM_DIR" == "on" && "$SERVER_KIND" != "rust-server" ]]; then
  echo "warning: --idem-dir on is only wired for --server-kind rust-server;" \
       "server kind $SERVER_KIND ignores it" >&2
fi

case "$SCENARIO" in
  w1) DEF_RATE=0;      DEF_BODY=0.016; DEF_DOWN=4;   DEF_CONC=1;;
  w2) DEF_RATE=3000;   DEF_BODY=1;     DEF_DOWN=64;  DEF_CONC=1;;
  w3) DEF_RATE=300;    DEF_BODY=1;     DEF_DOWN=32;  DEF_CONC=1;;
  w4) DEF_RATE=3000;   DEF_BODY=1;     DEF_DOWN=64;  DEF_CONC=10;;
  w5) DEF_RATE=300;    DEF_BODY=1;     DEF_DOWN=32;  DEF_CONC=50;;
  w6) DEF_RATE=3000;   DEF_BODY=1;     DEF_DOWN=64;  DEF_CONC=1;;
  w7) DEF_RATE=300;    DEF_BODY=1;     DEF_DOWN=128; DEF_CONC=10;;
esac

# Same rule as `--conc`: the scenario supplies a default, an explicit flag
# wins. Before this the scenario branch assigned REQ_BODY_MB *after* parsing,
# so `--scenario w4 --body-mb 0.25` silently ran 1 MiB bodies — which is how a
# memory-scaling probe intended to separate "cost per request" from "cost per
# body byte" measured the wrong thing (2026-12-05).
if [[ "$BODY_MB_EXPLICIT" == "1" ]]; then
  echo "note: --body-mb=$REQ_BODY_MB overrides scenario $SCENARIO default ($DEF_BODY)" >&2
else
  REQ_BODY_MB="$DEF_BODY"
fi
# `--rate` and `--down-kb` had the identical silent-override defect (the
# scenario branch reassigned them after parsing). Track whether they were
# explicit and let the flag win, the same way `--conc`/`--body-mb` do.
if [[ "$RATE_EXPLICIT" == "1" ]]; then
  echo "note: --rate=$UPSTREAM_RATE overrides scenario $SCENARIO default ($DEF_RATE)" >&2
else
  UPSTREAM_RATE="$DEF_RATE"
fi
if [[ "$DOWN_EXPLICIT" == "1" ]]; then
  echo "note: --down-kb=$DOWN_KB overrides scenario $SCENARIO default ($DEF_DOWN)" >&2
else
  DOWN_KB="$DEF_DOWN"
fi
# A scenario name is a shorthand for "these defaults", not a lock: an explicit
# --conc must win. Before this fix the scenario branch assigned CONC directly
# *after* argument parsing, so `--scenario w1 --conc 10` silently ran 1-way
# concurrency — which made a port-exhaustion run look clean (2026-12-03).
if [[ "$CONC_EXPLICIT" == "1" ]]; then
  echo "note: --conc=$CONC overrides scenario $SCENARIO default ($DEF_CONC)" >&2
else
  CONC="$DEF_CONC"
fi

[[ -n "$OUT" ]] || { echo "--out required" >&2; exit 2; }
mkdir -p "$OUT"

# The upstream port file is how run.sh learns the fake upstream's port, so a
# stale copy from a previous run into the same $OUT points the server at a
# dead port: every request 502s with "cannot connect to the upstream" while
# loadgen keeps retrying (30049 requests, 0 ok, measured 2026-12-05). Delete
# it before starting the upstream so the wait below can only succeed on a
# file this run wrote.
rm -f "$OUT/upstream.port"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do
    kill "$p" 2>/dev/null || true
  done
  wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# 1) fake upstream
python3 "$ROOT/tools/bench/fake_upstream.py" \
  --rate "$UPSTREAM_RATE" --down-kb "$DOWN_KB" \
  --port-file "$OUT/upstream.port" > "$OUT/upstream.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 1 200); do [[ -s "$OUT/upstream.port" ]] && break; sleep 0.05; done
UP_PORT=$(cat "$OUT/upstream.port")
# 等端口真的可连（进程 bind 成功 ≠ 已经 accept）
for _ in $(seq 1 200); do nc -z 127.0.0.1 "$UP_PORT" 2>/dev/null && break || sleep 0.05; done
echo "upstream on 127.0.0.1:$UP_PORT"

# 2) relay-server (go only for now; rust later)
if [[ -z "$SERVER_BIN" ]]; then
  SERVER_BIN="$ROOT/../reply9842/reply9842-server"
fi
if [[ ! -x "$SERVER_BIN" ]]; then
  echo "server binary not found: $SERVER_BIN" >&2; exit 2
fi
CERT_DIR="$OUT/cert"; mkdir -p "$CERT_DIR"
if [[ ! -f "$CERT_DIR/cert.pem" ]]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -keyout "$CERT_DIR/key.pem" -out "$CERT_DIR/cert.pem" \
    -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost" >/dev/null 2>&1
fi
SRV_PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')
HEALTH_PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')
SPOOL="$OUT/spool"; mkdir -p "$SPOOL"
DICTS="$OUT/dicts"; mkdir -p "$DICTS"
if [[ "$SERVER_KIND" == "rust-server" ]]; then
  # 生产版 Rust 服务端：有字典，所以 delta 能真正命中。
  # 这是第一个「Rust 客户端 ↔ Rust 服务端」可以跑出真实 delta 数字的组合。
  #
  # `-idem-dir` opts into the disk-backed retention path: a retained response
  # is spooled to `<idem-dir>/<blake3>.part`, committed to `.body` + `.meta`,
  # and read back with `pread`, so the resident cost is the index, not the
  # body. Without it `retention_cap_bytes()` clamps retention to
  # MEMORY_RETENTION_BYTES (8 MiB) *and* keeps the body in RAM — a
  # configuration production never runs. Off by default so the flag's cells
  # stay comparable with the memory-fallback cells of the 2026-12-05 run.
  IDEM_ARGS=()
  if [[ "$BENCH_IDEM_DIR" == "on" ]]; then
    IDEM="$OUT/idem"; mkdir -p "$IDEM"
    IDEM_ARGS=(-idem-dir "$IDEM")
    echo "rust-server: disk retention (-idem-dir $IDEM)"
  else
    echo "rust-server: memory retention (no -idem-dir, clamped to 8 MiB)"
  fi
  "$SERVER_BIN" -listen "127.0.0.1:$SRV_PORT" \
    -upstream "http://127.0.0.1:$UP_PORT" \
    -cert "$CERT_DIR/cert.pem" -key "$CERT_DIR/key.pem" \
    -dict-dir "$DICTS" -dict-mb 256 -max-conns 64 \
    ${IDEM_ARGS[@]+"${IDEM_ARGS[@]}"} \
    > "$OUT/server.log" 2>&1 &
elif [[ "$SERVER_KIND" == "testserver" ]]; then
  "$SERVER_BIN" -listen "127.0.0.1:$SRV_PORT" \
    -upstream "http://127.0.0.1:$UP_PORT" \
    -cert "$CERT_DIR/cert.pem" -key "$CERT_DIR/key.pem" \
    -features "$TS_FEATURES" \
    > "$OUT/server.log" 2>&1 &
else
  "$SERVER_BIN" -listen "127.0.0.1:$SRV_PORT" \
    -upstream "http://127.0.0.1:$UP_PORT" -uphost localhost \
    -cert "$CERT_DIR/cert.pem" -key "$CERT_DIR/key.pem" \
    -spool-dir "$SPOOL" -tmp-mb 512 -idem-mb 512 -idem-max 8000 \
    -log "$OUT/server.jsonl" -stats "$OUT/server-stats.json" \
    -health-addr "127.0.0.1:$HEALTH_PORT" \
    > "$OUT/server.log" 2>&1 &
fi
PIDS+=($!)
SRV_PID=$!
for _ in $(seq 1 200); do
  nc -z 127.0.0.1 "$SRV_PORT" 2>/dev/null && break || sleep 0.05
done

# 3) relay-client
if [[ -z "$CLIENT_BIN" ]]; then
  CLIENT_BIN="$ROOT/../reply9842/reply9842"
fi
CLI_PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')
# Go 客户端的子命令是 `serve`；Rust CLI 是单二进制，没有子命令。
if [[ "$IMPL" == "go" ]]; then
  CLIENT_CMD=("$CLIENT_BIN" serve)
else
  CLIENT_CMD=("$CLIENT_BIN")
fi
if [[ "$IMPL" == "go" ]]; then
  "${CLIENT_CMD[@]}" -listen "127.0.0.1:$CLI_PORT" -server "127.0.0.1:$SRV_PORT" \
    -server-name localhost -insecure -transport tcp \
    -history-mb 64 -log "$OUT/client.jsonl" -stats "$OUT/client-stats.json" \
    > "$OUT/client.log" 2>&1 &
else
  "${CLIENT_CMD[@]}" -listen "127.0.0.1:$CLI_PORT" -server "127.0.0.1:$SRV_PORT" \
    -server-name localhost -insecure -transport tcp \
    -history-dir "$OUT/history" -history-mb 64 \
    -delta "$BENCH_DELTA" -resume "$BENCH_RESUME" -downlink "$BENCH_DOWNLINK" \
    -log "$OUT/client.jsonl" \
    > "$OUT/client.log" 2>&1 &
fi
PIDS+=($!)
CLI_PID=$!
for _ in $(seq 1 200); do
  curl -s -o /dev/null "http://127.0.0.1:$CLI_PORT/" && break || sleep 0.05
done

# 4) sampler (rss/cpu/io per second) + load
python3 "$ROOT/tools/bench/sample.py" \
  --pids "$SRV_PID:$CLI_PID" --out "$OUT/sample.csv" --duration "$DURATION" &
PIDS+=($!)

python3 "$ROOT/tools/bench/loadgen.py" \
  --addr "http://127.0.0.1:$CLI_PORT" --conc "$CONC" --duration "$DURATION" \
  --body-mb "$REQ_BODY_MB" --path /v1/messages --out "$OUT/load.jsonl"

# 采样器与 loadgen 同时启动、同时结束；等它写完 sample.csv 再退出。
SAMPLE_PID=$!
wait "$SAMPLE_PID" 2>/dev/null || true

# 客户端在 SIGTERM 后需要时间把 detached 的 history 写入（spawn_blocking）跑完。
# 不等就会丢：Rust CLI 的 `remember()` 是 drop(JoinHandle) 的异步写盘，进程一死
# 这些任务就没了 —— 实测压测结束时 history 目录只有一个 format 文件、没有任何
# body，导致 delta 永远拿不到基线、up_wire 恒等于 up_raw+协议开销。
# 这里显式等 5 秒再让 cleanup 去 kill（Go 侧同样受益：它的 history 也是异步落盘）。
echo "waiting 5s for history flush ..."
sleep 5

# 优雅停客户端：先 SIGTERM 让它有机会收尾，再等 2 秒
if [[ -n "${CLI_PID:-}" ]]; then
  kill -TERM "$CLI_PID" 2>/dev/null || true
  for _ in $(seq 1 20); do
    kill -0 "$CLI_PID" 2>/dev/null || break
    sleep 0.1
  done
fi

echo "done: $OUT"
