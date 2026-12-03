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
# `--rm`. That silently emptied the delta history for every bench run: the
# client logged `write_body OK` for all 7 distinct bodies while the host
# directory stayed empty, so delta hit rate was 0% and Rust looked 2.6x
# slower than Go purely because it never compressed the 16.7 KiB body.
#
# Creating the dirs here (host side) makes them part of the mount point, so
# writes inside them do reach the host.
mkdir -p "$OUT"/{cert,spool,history}

if ! $DOCKER image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "building $IMAGE ..."
  $DOCKER build -q -t "$IMAGE" -f "$ROOT/tools/bench/Dockerfile" "$ROOT/tools/bench"
fi

# --rm + no host networking: the container's ports and TIME_WAIT table die with it.
exec $DOCKER run --rm \
  -v "$ROOT:/src" \
  -v "$GO_ROOT:/reply9842" \
  -v "$OUT:/out" \
  -w /src \
  -e CARGO_TARGET_DIR=/tmp/target \
  -e RUSTUP_TOOLCHAIN=1.100.1-aarch64-unknown-linux-gnu \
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
    cargo build --release -q -p r9842-cli -p r9842-testserver
    cp /tmp/target/release/r9842 /tmp/bin/r9842
    cp /tmp/target/release/r9842-testserver /tmp/bin/r9842-testserver

    # Go reference binaries (linux/arm64 build inside the container).
    # 注意 cmd 路径：server 在 ./cmd/server，客户端在 ./cmd/cli
    # （不是 ./cmd/client —— 那个目录不存在，2026-12-03 实测踩到）。
    if [[ -f /reply9842/go.mod ]]; then
      echo "building reply9842 go binaries ..."
      ( cd /reply9842 \
        && go build -o /tmp/bin/reply9842-server ./cmd/server \
        && go build -o /tmp/bin/reply9842 ./cmd/cli )
    fi

    # 只有当 --impl go 时才用 Go 二进制；否则一律用 Rust 的，
    # 避免"跑 rust 场景却拿着 go 的 testserver"这种静默错配。
    #
    # server-kind 也必须跟着 impl 走：run.sh 的默认值是 "go"，它会给服务端
    # 传 Go 专有的 -spool-dir/-uphost 等参数，Rust testserver 不认会直接退出
    # （实测报 "unknown flag -uphost"，然后客户端连不上 → 全部 ConnectionRefused）。
    CLIENT_BIN=/tmp/bin/r9842
    SERVER_BIN=/tmp/bin/r9842-testserver
    SERVER_KIND=testserver
    if [[ $impl == go ]]; then
      CLIENT_BIN=/tmp/bin/reply9842
      SERVER_BIN=/tmp/bin/reply9842-server
      SERVER_KIND=go
    fi

    # 显式传 --server-kind（除非调用方自己指定了）
    KIND_SET=0
    for ((i=0; i<${#ARGS[@]}; i++)); do
      [[ "${ARGS[i]}" == "--server-kind" ]] && KIND_SET=1
      [[ "${ARGS[i]}" == --server-kind=* ]] && KIND_SET=1
    done
    KIND_ARGS=()
    [[ $KIND_SET -eq 0 ]] && KIND_ARGS=(--server-kind "$SERVER_KIND")

    exec tools/bench/run.sh "${ARGS[@]}" "${KIND_ARGS[@]}" \
      --client-bin "$CLIENT_BIN" \
      --server-bin "$SERVER_BIN"
  ' bench "${ARGS[@]}"

echo "done: $OUT"
