#!/usr/bin/env bash
# dcz2 cross-implementation conformance gate.
#
# Runs the Rust assertions and, when Go is available, the Go assertions.
#
# Usage:
#   tools/conformance/run.sh              # Rust assertions + Go assertions
#   tools/conformance/run.sh --rust-only  # Rust assertions only (no Go needed)
#   tools/conformance/run.sh --generate   # (re)write crates/r9842-codec/tests/vectors/go/
#
# Requires: cargo. Go 1.21+ is required except with --rust-only.
#
# The Go side needs a local checkout of the production codec. Without GO_REPO a
# few conventional locations are probed (see resolve_go_repo below); set
# GO_REPO=/path/to/reply9842 to point at a specific clone.
#
# Exit codes:
#   0  every enforced assertion passed
#   1  a conformance assertion failed (a real regression)
#   2  a prerequisite is missing (no Go toolchain, no Go checkout) — NOT a
#      conformance failure, and deliberately a different code so CI can tell
#      "the code is broken" from "this machine is not set up"
set -euo pipefail

# Resolve the repo root from this script's location so the gate works from
# anywhere; the Rust tests must run from the workspace root.
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
vectors="$repo/crates/r9842-codec/tests/vectors"

# Reads the module path from <dir>/go.mod without needing the Go toolchain, so
# a checkout can be validated even when `go` is absent.
module_name() {
  awk '$1 == "module" { print $2; exit }' "$1/go.mod" 2>/dev/null
}

# A reply9842 Go checkout: the module path must match exactly. Checking the
# module name (not just that a directory exists) is what stops a stray clone of
# an unrelated repo from producing a confusing build error.
is_go_checkout() {
  local dir="$1"
  [[ -d "$dir" ]] || return 1
  [[ -f "$dir/go.mod" ]] || return 1
  [[ "$(module_name "$dir")" == "github.com/jixoai/reply9842" ]] || return 1
  [[ -d "$dir/internal/codec" ]] || return 1
}

# Resolves the Go checkout and sets two globals for the caller:
#
#   RESOLVED_GO_REPO   the checkout that will be used (absolute, symlinks resolved)
#   OTHER_GO_REPOS     other valid checkouts found but not used, one per line
#
# An explicit GO_REPO is validated on its own: if the user named a path we do not
# silently fall back, because "I pointed it here and it was ignored" is its own
# kind of confusing.
#
# Several checkouts existing at once is not an error — on the machine where this
# was written the two obvious paths turned out to be one tree behind a symlink,
# but distinct clones are a normal state too. It IS a risk: if someone updates
# only the unused one, the gate keeps testing the old code and reports a
# credible PASS against it. So every run names the checkout it used and lists
# the ones it did not, which makes that situation visible instead of invisible.
# Making it a hard error was rejected: it would turn a normal working tree red
# for no actionable reason.
resolve_go_repo() {
  local candidates=()
  if [[ -n "${GO_REPO:-}" ]]; then
    candidates=("$GO_REPO")
  else
    candidates=(
      "$repo/../reply9842"
      "$repo/../../reply9842"
      "${HOME:-/nonexistent}/dev/GitHub/reply9842"
      "${HOME:-/nonexistent}/GitHub/reply9842"
    )
  fi

  RESOLVED_GO_REPO=""
  OTHER_GO_REPOS=""

  local candidate resolved seen
  seen=""
  for candidate in "${candidates[@]}"; do
    if ! is_go_checkout "$candidate"; then
      continue
    fi
    # Normalise so the report and the replace directive show a real path.
    resolved="$(cd "$candidate" && pwd -P)"

    # The same checkout can be reachable through several candidates (for
    # example ../reply9842 and the $HOME path when they are the same tree).
    # Compare resolved paths so an alias is not reported as a second clone.
    case "$seen" in
      *"|$resolved|"*) continue ;;
    esac
    seen="$seen|$resolved|"

    if [[ -z "$RESOLVED_GO_REPO" ]]; then
      RESOLVED_GO_REPO="$resolved"
    else
      OTHER_GO_REPOS="${OTHER_GO_REPOS}${resolved}"$'\n'
    fi
  done

  if [[ -n "$RESOLVED_GO_REPO" ]]; then
    return 0
  fi

  {
    echo "ERROR: cannot locate the Go checkout."
    if [[ -n "${GO_REPO:-}" ]]; then
      echo "  GO_REPO is set to: ${GO_REPO}"
      echo "  but that is not a reply9842 checkout (need go.mod with"
      echo "  'module github.com/jixoai/reply9842' and an internal/codec directory)."
    fi
    echo "  looked in:"
    for candidate in "${candidates[@]}"; do
      echo "    $candidate"
    done
    echo
    echo "Set GO_REPO=/path/to/reply9842, or pass --rust-only to run the"
    echo "Rust-side assertions and skip the cross check."
    echo
    echo "This is a missing prerequisite, not a conformance failure."
  } >&2
  return 1
}

# Runs a cargo test command and normalises its exit status.
#
# cargo exits 101 when a test fails, 101 when it fails to build, and 1 for some
# usage errors. The documented contract here is 1 for "a conformance assertion
# failed", so a bare 101 leaking out would contradict the README and make it
# ambiguous whether a caller should page someone. `-e` is suppressed so the code
# can be inspected.
run_cargo_test() {
  local status=0
  cargo "$@" || status=$?
  if [[ $status -ne 0 ]]; then
    {
      echo
      echo "ERROR: a conformance assertion failed (cargo exit $status)."
      echo "This is a real regression: a payload did not round-trip, a committed"
      echo "fixture is stale, or the test did not build. See the output above;"
      echo "if fixtures are stale, regenerate with --generate."
    } >&2
    exit 1
  fi
}

mode="verify"
case "${1:-}" in
  --rust-only) mode="rust-only" ;;
  --generate)  mode="generate" ;;
  "")          ;;
  *) echo "unknown argument: $1 (want --generate, --rust-only, or nothing)" >&2; exit 2 ;;
esac

echo "==> repo: $repo"
echo "==> mode: $mode"

go_repo=""
if [[ "$mode" != "rust-only" ]]; then
  if ! resolve_go_repo; then
    exit 2
  fi
  go_repo="$RESOLVED_GO_REPO"
  echo "==> go repo: $go_repo"
  # Name any other checkout on this machine. Not a warning and not a failure:
  # just the fact that a second clone exists, so an update to the unused one
  # cannot silently leave the gate testing stale code.
  if [[ -n "$OTHER_GO_REPOS" ]]; then
    while IFS= read -r other; do
      [[ -n "$other" ]] && echo "    (also present, not used: $other)"
    done <<< "$OTHER_GO_REPOS"
  fi
fi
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
  run_cargo_test test -p r9842-codec --test conformance emit_corpus_for_go -- --exact --nocapture

echo
echo "==> [2/3] running Rust assertions"
run_cargo_test test -p r9842-codec --test conformance -- --nocapture

if [[ "$mode" == "rust-only" ]]; then
  echo
  echo "==> [3/3] skipping the Go side (--rust-only)"
  echo "Rust assertions passed. Direction 2 (Go decodes Rust output) NOT checked."
  exit 0
fi

if ! command -v go >/dev/null 2>&1; then
  {
    echo "ERROR: go is not on PATH, so direction 2 (Go decodes Rust output)"
    echo "cannot be checked."
    echo
    echo "Install Go, or pass --rust-only to run the Rust-side assertions and"
    echo "skip the cross check."
    echo
    echo "This is a missing prerequisite, not a conformance failure."
  } >&2
  exit 2
fi

echo
echo "==> [3/3] running Go verifier ($mode)"

# Build the tool from a scratch copy so neither go.mod nor go.sum in the repo is
# touched when the checkout differs from the committed default. go mod edit needs
# a module root, which is why this copies rather than using -modfile.
mkdir -p "$scratch/tool"
cp "$here/main.go" "$here/go.mod" "$here/go.sum" "$scratch/tool/"
(
  cd "$scratch/tool"
  # GOWORK=off: this is a nested module inside a Rust repo and a stray go.work
  # above it must not capture the build.
  GOWORK=off go mod edit -replace="github.com/jixoai/reply9842=$go_repo"
  GOWORK=off go build -o "$scratch/conformance" .
)
"$scratch/conformance" -mode "$mode" -vectors "$vectors" -corpus "$scratch/corpus"

echo
echo "==> conformance gate PASSED"
