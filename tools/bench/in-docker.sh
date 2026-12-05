#!/usr/bin/env bash
# Runs the benchmark inside a throwaway container.
#
# Why: a W4 run (conc=10, no connection reuse) opens ~1.6k sockets/second. On
# macOS the ephemeral range is only 16384 ports and TIME_WAIT holds them for
# 30 s, so the host's *entire* port pool — not just the benchmark's — runs dry
# and every other outbound connection fails. That is how a local run once took
# the owner's AI clients offline. In the container the port table, TIME_WAIT
# entries and fds are per-netns, so nothing escapes. Do not add `--network host`.
#
# Usage:
#   tools/bench/in-docker.sh --impl rust --scenario w4 --duration 30 --conc 10 --out /tmp/bench-rust-w4
#   tools/bench/in-docker.sh --impl go   --scenario w4 --duration 30 --out /tmp/bench-go-w4
#
# Output lands on the host at $OUT. Binaries are built inside the container
# (host darwin binaries cannot run on linux) and kept in /tmp inside it, so the
# mounted repos stay untouched.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
GO_ROOT="${GO_ROOT:-$ROOT/../reply9842}"
IMAGE="reply9842-bench:local"
DOCKER="${DOCKER:-docker}"

ARGS=()
OUT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="$2"; ARGS+=("$1" "$2"); shift 2;;
    *) ARGS+=("$1"); [[ $# -ge 2 && "$2" != --* ]] && { ARGS+=("$2"); shift; }; shift;;
  esac
done
[[ -n "$OUT" ]] || { echo "--out required" >&2; exit 2; }

# Pre-create every subdirectory run.sh will write into, **on the host**.
#
# Why: Kiri/Docker Desktop bind mounts do not propagate subdirectories that
# the container creates itself (measured 2026-12-04):
#
#   echo x > /out/probe.txt          -> visible on the host   ✅
#   mkdir /out/sub; echo x > ...     -> NOT visible on host  ❌
#
# The container writes into its overlay layer and the files vanish with
# `--rm`.  That silently emptied the delta history for every bench run: the
# client logged `write_body OK` for all 7 distinct bodies while the host
# directory stayed empty, so delta hit rate was 0% and Rust looked 2.6x
# slower than Go purely because it never compressed the 16.7 KiB body.
# (Re-measured 2026-12-05 on Docker 27.5.1: a container-created subdirectory
# *did* propagate on this machine. The historical failure was real on the
# Docker Desktop build it was measured with; pre-creating costs nothing, so
# the conservative assumption stays.)
#
# Creating the dirs here (host side) makes them part of the mount point, so
# writes inside them do reach the host.
#
# `dicts` and `idem` are included: run.sh mkdir-p's `dicts` itself, but the
# disk-retention cell (`--idem-dir on`) writes thousands of `.body`/`.meta`
# files into `idem`, and those are the evidence for the spooled-bytes column.
mkdir -p "$OUT"/{cert,spool,history,dicts,idem}

# Optional build-cache mounts, all default-off so the stock invocation keeps
# building into the container's own /tmp (host repos untouched).
#
# Why they exist: a cold release build inside the container is ~6 minutes and
# the Go side additionally needs `go1.27.3` from a proxy (the image ships
# 1.24.13; `go.mod` requires 1.27.3). Measuring is not what a cold download
# should spend its time on. Point these at *repo-external* directories:
#
#   BENCH_TARGET_CACHE=DIR      host dir mounted at /tmp/target (cargo target)
#   BENCH_GOMODCACHE=DIR        host dir mounted at /root/go/pkg/mod
#   BENCH_CARGO_REGISTRY=DIR    host ~/.cargo/registry, mounted read-only
#   BENCH_CARGO_CONFIG=FILE     cargo config.toml (source replacement)
#   BENCH_OFFLINE=1             CARGO_NET_OFFLINE=true + GOPROXY=off
#
# Never point BENCH_TARGET_CACHE at a path inside the repo: it would leave an
# untracked multi-hundred-MB directory in the work tree.
MOUNTS=()
if [[ -n "${BENCH_TARGET_CACHE:-}" ]]; then
  mkdir -p "$BENCH_TARGET_CACHE"; MOUNTS+=(-v "$BENCH_TARGET_CACHE:/tmp/target")
fi
if [[ -n "${BENCH_GOMODCACHE:-}" ]]; then
  mkdir -p "$BENCH_GOMODCACHE"; MOUNTS+=(-v "$BENCH_GOMODCACHE:/root/go/pkg/mod")
fi
if [[ -n "${BENCH_CARGO_REGISTRY:-}" ]]; then
  MOUNTS+=(-v "$BENCH_CARGO_REGISTRY:/usr/local/cargo/registry:ro")
fi
if [[ -n "${BENCH_CARGO_CONFIG:-}" ]]; then
  MOUNTS+=(-v "$BENCH_CARGO_CONFIG:/usr/local/cargo/config.toml:ro")
fi
OFFLINE_ENV=()
if [[ "${BENCH_OFFLINE:-0}" == "1" ]]; then
  OFFLINE_ENV=(-e CARGO_NET_OFFLINE=true -e GOPROXY=off)
fi

# Source tree to build and run from, mounted at /src.
#
# Default is the repo this script lives in. Set BENCH_SRC_PATH to measure an
# **exact historical revision** without mutating the work tree: `run.sh` and
# `in-docker.sh` are resolved relative to the mounted root, and the Rust
# toolchain file comes from there too. Point it at a repo-external snapshot:
#
#   git archive <rev> | tar -x -C "$CACHE/src-<rev>"
#   BENCH_SRC_PATH="$CACHE/src-<rev>" tools/bench/in-docker.sh ...
#
# Why: swapping the work tree's revision per cell would either require
# `git checkout` (forbidden while other agents share the repo) or leave
# benchmark results attributable to whatever the tree happened to contain.
BENCH_SRC="${BENCH_SRC_PATH:-$ROOT}"
if [[ ! -d "$BENCH_SRC" ]]; then
  echo "BENCH_SRC_PATH does not exist: $BENCH_SRC" >&2
  exit 2
fi
if [[ ! -f "$BENCH_SRC/tools/bench/run.sh" ]]; then
  echo "BENCH_SRC_PATH has no tools/bench/run.sh: $BENCH_SRC" >&2
  exit 2
fi

if ! $DOCKER image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "building $IMAGE ..."
  $DOCKER build -q -t "$IMAGE" -f "$ROOT/tools/bench/Dockerfile" "$ROOT/tools/bench"
fi

# --rm + no host networking: the container's ports and TIME_WAIT table die with it.
# The optional cache mounts are appended before the image name; with none set,
# the command is byte-identical to the stock invocation.
exec $DOCKER run --rm \
  -v "$BENCH_SRC:/src" \
  -v "$GO_ROOT:/reply9842" \
  -v "$OUT:/out" \
  -w /src \
  -e CARGO_TARGET_DIR=/tmp/target \
  -e RUSTUP_TOOLCHAIN=1.100.1-aarch64-unknown-linux-gnu \
  ${OFFLINE_ENV[@]+"${OFFLINE_ENV[@]}"} ${MOUNTS[@]+"${MOUNTS[@]}"} \
  "$IMAGE" \
  bash -euo pipefail -c '
    set -euo pipefail
    mkdir -p /tmp/bin
    ARGS=("$@")

    impl=rust
    for ((i=0; i<${#ARGS[@]}; i++)); do
      [[ "${ARGS[i]}" == "--impl" ]] && impl="${ARGS[i+1]}"
    done

    # --out 重写到 /out：宿主传进来的路径在容器里不存在（只挂了 /out）。
    # 不改写的话 run.sh 会把产物写到容器内 /tmp 并随 --rm 一起消失，
    # 宿主拿到一个空目录（2026-12-03 实测：ok=0 errors=95349 但没有任何日志）。
    OUT_HOST=""
    for ((i=0; i<${#ARGS[@]}; i++)); do
      if [[ "${ARGS[i]}" == "--out" ]]; then
        OUT_HOST="${ARGS[i+1]}"
        ARGS[i+1]="/out"
      elif [[ "${ARGS[i]}" == --out=* ]]; then
        OUT_HOST="${ARGS[i]#--out=}"
        ARGS[i]="--out=/out"
      fi
    done
    echo "out: host=$OUT_HOST -> container=/out"

    # Rust binaries (release: the benchmark measures steady-state, and a debug
      # build would spend its time in bounds checks rather than in the tunnel).
    echo "building r9842 rust binaries ..."
    cargo build --release -q -p r9842-cli -p r9842-testserver -p r9842-server
    cp /tmp/target/release/r9842 /tmp/bin/r9842
    cp /tmp/target/release/r9842-testserver /tmp/bin/r9842-testserver
    cp /tmp/target/release/r9842-server /tmp/bin/r9842-server

    # Go reference binaries (linux/arm64 build inside the container).
    # 注意 cmd 路径：server 在 ./cmd/server，客户端在 ./cmd/cli
    # （不是 ./cmd/client —— 那个目录不存在，2026-12-03 实测踩到）。
    if [[ -f /reply9842/go.mod ]]; then
      echo "building reply9842 go binaries ..."
      ( cd /reply9842 \
        && go build -o /tmp/bin/reply9842-server ./cmd/server \
        && go build -o /tmp/bin/reply9842 ./cmd/cli )
    fi

    # 只有当 --impl go 时才用 Go 客户端；否则一律用 Rust 的。
    CLIENT_BIN=/tmp/bin/r9842
    SERVER_BIN=/tmp/bin/r9842-testserver
    SERVER_KIND=testserver
    if [[ $impl == go ]]; then
      CLIENT_BIN=/tmp/bin/reply9842
      SERVER_BIN=/tmp/bin/reply9842-server
      SERVER_KIND=go
    fi

    # 显式传 --server-kind（除非调用方自己指定了）。
    #
    # server_kind 与 impl 是两个独立维度，`--impl rust --server-kind go` 是
    # 最重要的一种组合：Rust 客户端配 Go 服务端。原因是 r9842-testserver
    # **故意没有字典存储**（session.rs:341 注释 "No dictionary store: every
    # delta base is unknown, which is exactly what DELTA_MISS reports"），
    # 所以它必然对每个 delta 上行回 DELTA_MISS，客户端只能全量重发。
    # 之前所有 "Rust 客户端 delta 命中率 0%" 的压测数字都是这个错配造成的
    # 假象，客户端侧的 delta 编码本身是好的。
    #
    # 所以 --server-bin 必须跟随 server_kind，而不是只跟随 impl：原来的写法
    # 会把它写死成 testserver，于是 `--server-kind go` 只改了 run.sh 的参数形状，
    # 实际二进制仍是 testserver，报 "unknown flag -uphost" 后退出，
    # 客户端 ConnectionRefused → 全部请求失败。
    KIND_SET=0
    for ((i=0; i<${#ARGS[@]}; i++)); do
      [[ "${ARGS[i]}" == "--server-kind" ]] && KIND_SET=1
      [[ "${ARGS[i]}" == --server-kind=* ]] && KIND_SET=1
    done
    KIND_ARGS=()
    if [[ $KIND_SET -eq 0 ]]; then
      KIND_ARGS=(--server-kind "$SERVER_KIND")
    else
      # 调用方显式指定了：解析出来，让服务端二进制跟着走。
      for ((i=0; i<${#ARGS[@]}; i++)); do
        case "${ARGS[i]}" in
          --server-kind) SERVER_KIND="${ARGS[i+1]}" ;;
          --server-kind=*) SERVER_KIND="${ARGS[i]#--server-kind=}" ;;
        esac
      done
      case "$SERVER_KIND" in
        go) SERVER_BIN=/tmp/bin/reply9842-server ;;
        rust-server) SERVER_BIN=/tmp/bin/r9842-server ;;
        *) SERVER_BIN=/tmp/bin/r9842-testserver ;;
      esac
    fi

    exec tools/bench/run.sh "${ARGS[@]}" "${KIND_ARGS[@]}" \
      --client-bin "$CLIENT_BIN" \
      --server-bin "$SERVER_BIN"
  ' bench "${ARGS[@]}"

echo "done: $OUT"
