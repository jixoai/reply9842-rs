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
mkdir -p "$OUT"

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
  "$IMAGE" \
  bash -euo pipefail -c '
    set -euo pipefail
    mkdir -p /tmp/bin
    ARGS=("$@")

    impl=rust
    for ((i=0; i<${#ARGS[@]}; i++)); do
      [[ "${ARGS[i]}" == "--impl" ]] && impl="${ARGS[i+1]}"
    done

    # Rust binaries (release: the benchmark measures steady-state, and a debug
      # build would spend its time in bounds checks rather than in the tunnel).
    echo "building r9842 rust binaries ..."
    cargo build --release -q -p r9842-cli -p r9842-testserver
    cp /tmp/target/release/r9842 /tmp/bin/r9842
    cp /tmp/target/release/r9842-testserver /tmp/bin/r9842-testserver

    # Go reference binaries (linux/arm64 build inside the container).
    if [[ -f /reply9842/go.mod ]]; then
      echo "building reply9842 go binaries ..."
      ( cd /reply9842 \
        && go build -o /tmp/bin/reply9842-server ./cmd/server \
        && go build -o /tmp/bin/reply9842 ./cmd/client )
    fi

    exec tools/bench/run.sh "${ARGS[@]}" \
      --client-bin /tmp/bin/r9842 \
      --server-bin /tmp/bin/r9842-testserver
  ' bench "${ARGS[@]}"

echo "done: $OUT"
