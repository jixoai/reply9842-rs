#!/usr/bin/env bash
# dcz2 cross-implementation conformance gate.
#
# Runs the Rust assertions and, when Go is available, the Go assertions.
# Exits 0 only when every enforced assertion passes.
#
# Usage:
#   tools/conformance/run.sh              # Rust assertions + Go assertions
#   tools/conformance/run.sh --rust-only  # Rust assertions only (no Go needed)
#   tools/conformance/run.sh --generate   # (re)write crates/r9842-codec/tests/vectors/go/
#
# Requires: cargo. Go 1.21+ is required except with --rust-only.
# The Go side needs a local checkout of the production codec: set GO_REPO or
# accept the default below.
set -euo pipefail

# Resolve the repo root from this script's location so the gate works from
# anywhere; the Rust tests must run from the workspace root.
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
vectors="$repo/crates/r9842-codec/tests/vectors"

# Local checkout of the production Go codec (read-only reference).
GO_REPO="${GO_REPO:-/Users/kzf/dev/GitHub/reply9842}"

mode="verify"
case "${1:-}" in
  --rust-only) mode="rust-only" ;;
  --generate)  mode="generate" ;;
  "")          ;;
  *) echo "unknown argument: $1 (want --generate, --rust-only, or nothing)" >&2; exit 2 ;;
esac

echo "==> repo:    $repo"
echo "==> mode:    $mode"
[[ "$mode" == "rust-only" ]] || echo "==> go repo: $GO_REPO"
echo

# Scratch space for the emitted corpus and the Go build. Never inside the repo:
# what lands here is throwaway and must not appear in git status.
scratch="$(mktemp -d "${TMPDIR:-/tmp}/dcz2-conformance.XXXXXX")"
cleanup() { rm -rf "$scratch"; }
trap cleanup EXIT

echo "==> [1/3] emitting corpus (rust -> files)"
# The Rust test writes the corpus and its own encodings into CONFORMANCE_EMIT_DIR.
# Running it also proves the Rust vectors are self-consistent.
CONFORMANCE_EMIT_DIR="$scratch/corpus" \
  cargo test -p r9842-codec --test conformance emit_corpus_for_go -- --exact --nocapture

echo
echo "==> [2/3] running Rust assertions"
cargo test -p r9842-codec --test conformance -- --nocapture

if [[ "$mode" == "rust-only" ]]; then
  echo
  echo "==> [3/3] skipping the Go side (--rust-only)"
  echo "Rust assertions passed. Direction 2 (Go decodes Rust output) NOT checked."
  exit 0
fi

if ! command -v go >/dev/null 2>&1; then
  echo "ERROR: go not on PATH, so direction 2 (Go decodes Rust output) cannot be checked." >&2
  echo "Install Go, or pass --rust-only to consciously skip the cross check." >&2
  exit 1
fi

if [[ ! -d "$GO_REPO/internal/codec" ]]; then
  echo "ERROR: no Go codec checkout at $GO_REPO" >&2
  echo "Set GO_REPO=/path/to/reply9842 and retry." >&2
  exit 1
fi

echo
echo "==> [3/3] running Go verifier ($mode)"

# Build the tool from a scratch copy so neither go.mod nor go.sum in the repo is
# touched when GO_REPO differs from the committed default. go mod edit needs a
# module root, which is why this copies rather than using -modfile.
mkdir -p "$scratch/tool"
cp "$here/main.go" "$here/go.mod" "$here/go.sum" "$scratch/tool/"
(
  cd "$scratch/tool"
  # GOWORK=off: this is a nested module inside a Rust repo and a stray go.work
  # above it must not capture the build.
  GOWORK=off go mod edit -replace="github.com/jixoai/reply9842=$GO_REPO"
  GOWORK=off go build -o "$scratch/conformance" .
)
"$scratch/conformance" -mode "$mode" -vectors "$vectors" -corpus "$scratch/corpus"

echo
echo "==> conformance gate PASSED"
