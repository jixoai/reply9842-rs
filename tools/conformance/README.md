# dcz2 cross-implementation conformance

Proves the Rust `dcz2` codec is wire-compatible with the Go production codec in
both directions, using one shared corpus of byte vectors.

The Rust codec is a port of the Go one. Each implementation had passing tests of
its own, which only proves each is self-consistent. This suite is the part that
compares them: it would catch a Rust payload that Go cannot decode (or the
reverse), which is the silent data-corruption failure mode a Go→Rust migration
has to rule out before switching.

## Scope and shelf life

This suite answers one question — **can Rust read the bytes Go already wrote,
and vice versa** — and that question only matters while Go's data still exists:
the dictionaries and idempotency regions a deployment carries over at cutover.

Its authority is therefore **the migration window, not the wire spec**. Once the
Go server is retired this stops being a gate on Rust and becomes at most a
regression corpus against Rust's own history. Two consequences, stated plainly
so it does not harden into a permanent constraint it was never meant to be:

- **It must not block a Rust protocol change.** If Rust deliberately tightens
  something (a window bound, a frame shape) and the shared corpus disagrees, the
  spec in `docs/wire-v3.md` wins and the corpus is regenerated from the new Rust
  encoder. Never bend Rust to keep a Go-era vector green.
- **When Go retires, retire this.** Freeze the vectors into Rust's own fixtures
  and delete the Go half, so `run.sh` stops needing a Go checkout and a second
  toolchain. Leaving it in place after cutover turns a one-time migration proof
  into a permanent cross-language dependency.

Nothing here makes Go authoritative over the wire format. `docs/wire-v3.md` is
the specification; the Go codec is one implementation of it that happens to
predate the Rust one.

## Run it

```sh
tools/conformance/run.sh
```

Needs `cargo`. The Go half also needs Go 1.21+ and a local checkout of the
production codec.

`run.sh` finds the checkout itself: `GO_REPO` if set, otherwise it probes
`../reply9842`, `../../reply9842`, `~/dev/GitHub/reply9842` and
`~/GitHub/reply9842` (relative to this repo, then to `$HOME`). A candidate only
counts if its `go.mod` declares `module github.com/jixoai/reply9842` **and** it
has an `internal/codec` directory, so a look-alike clone is rejected instead of
producing a confusing build error.

Point it at a specific clone when the probe misses, or when the checkout lives
somewhere else:

```sh
GO_REPO=/path/to/reply9842 tools/conformance/run.sh
```

### Multiple checkouts on one machine

When more than one valid checkout exists, `run.sh` uses the first candidate and
prints the rest:

```
==> go repo: /Volumes/bnqkl - Data/dev/GitHub/reply9842
    (also present, not used: /Users/kzf/dev/GitHub/reply9842)
```

This is not a warning and not a failure — several clones are a normal working
state, and `run.sh` exits 0 exactly as it would with one. The line exists
because a second checkout is a silent-staleness risk: if someone updates only the
unused one, the gate keeps testing the old tree and reports a credible PASS
against it. Naming both paths makes that visible on every run.

Symlinks are resolved before comparison, so one tree reachable through two paths
is not reported as two checkouts. The machine where this suite was written had
exactly that shape: `/Users/kzf/dev/GitHub/reply9842` was a symlink to
`/Volumes/bnqkl - Data/dev/GitHub/reply9842`, same inode, one checkout — and the
prompt stays silent, as it should. The notice only appears for genuinely distinct
trees.

### Exit codes

| code | meaning |
|---|---|
| 0 | every enforced assertion passed |
| 1 | a conformance assertion failed — a real regression |
| 2 | a prerequisite is missing (no Go toolchain, no Go checkout) |

The split matters: a missing prerequisite must not read as "the code is broken".
Exit 2 also prints the list of locations it tried and how to fix it.

Optional modes:

```sh
tools/conformance/run.sh --rust-only   # no Go needed; skips direction 2
tools/conformance/run.sh --generate    # regenerate the committed Go fixtures
```

`--generate` is only needed when the corpus changes: the Go encoder's output is
checked in under `crates/r9842-codec/tests/vectors/go/`, so plain `cargo test`
is a real cross-implementation gate without a Go toolchain.

Running the Rust half directly also works:

```sh
cargo test -p r9842-codec --test conformance
```

## What is asserted

| # | Assertion | Enforced where | Notes |
|---|---|---|---|
| 1 | Go encode → Rust decode == original body | **`cargo test`** | 57 committed Go payloads (15 cases × levels). `empty_body` is exempt, see below. |
| 2 | Rust encode → Go decode == original body | **`run.sh`** | Go exits non-zero on mismatch. |
| 3 | `body == base` yields a near-minimal payload | **`cargo test`** | Measured bounds: ≤96 B on the small base, ≤256 B for a 1 MiB base. |
| 4 | `Go encode == Rust encode` byte for byte | **not asserted** | See below. Reported as a statistic instead. |

### Why assertion 4 is not asserted

`docs/wire-v3.md` §7 makes compressed bytes non-normative: two conforming
encoders may emit different but equivalent zstd streams, and comparing
compressed bytes across implementations (or zstd versions) is explicitly
forbidden. Byte equality is therefore not part of the contract, and asserting it
would be a false alarm that fails forever.

There is also a measured confirmation: across the corpus, Go and Rust payload
bytes differ on **all 57** vectors. That is expected, not a defect — the two
sides link different zstd implementations (Rust uses the `zstd` crate's libzstd
bindings, Go uses `klauspost/compress`, a pure-Go encoder) and each makes its
own legal choices about block splits, match encodings and literal packing.
Sizes differ by a few bytes either way (`zero_delta.9`: 61 B vs 64 B;
`unrelated_body.9`: 340 B vs 316 B). Different bytes, identical plaintext:
precisely what the spec permits. `run.sh` prints the count and the size deltas
so a future change that makes the two drift further is visible without failing
the gate.

What *is* asserted about the bytes is the part that actually matters:

* every payload decodes to the exact original body, in both directions;
* every committed Go fixture re-encodes byte-identically, which proves the
  fixtures are genuine encoder output rather than edited by hand;
* the frame header invariants v3 requires (`Dict_ID_flag=0`,
  `Content_Checksum_flag=1`) are checked in `crates/r9842-codec/tests/dcz2.rs`.

## Known divergence: empty body

This is the one real format difference, measured 2026-12-04:

| | total | zstd frame | `Frame_Header_Descriptor` |
|---|---|---|---|
| Go, empty body | 49 B | 9 B | `0x20` — Single_Segment=1, **Content_Checksum=0** |
| Rust, empty body | 53 B | 13 B | `0x24` — Single_Segment=1, Content_Checksum=1 |

Go passes `WithEncoderCRC(true)`, but klauspost/compress does not emit a checksum
for empty input, so bit 2 of the descriptor is clear. `docs/wire-v3.md` §7
requires v3 decoders to reject a frame with `Content_Checksum_flag=0`, so:

* **Rust rejects Go's empty-body payload** — `Error::BadZstdFrame`, reason
  `zstd frame has no content checksum`, raised by
  `crates/r9842-codec/src/frame.rs::dcz2_violation`.
* **Go accepts Rust's empty-body payload** (Go does not enforce the checksum
  flag on decode).

Rust is the conforming side. `empty_body_shapes_are_pinned` in
`conformance.rs` pins both shapes so neither can drift silently.

**Severity: theoretical.** Measured production upstream bodies are large
(`up_raw` p50 ≈ 816 KB), so an empty dcz2 body is not reachable on the wire
today. Do not treat this as a live hazard; it is a boundary the v3 spec chose to
close.

## The corpus

Defined once, in `crates/r9842-codec/tests/conformance.rs::corpus()`, and
documented in `crates/r9842-codec/tests/vectors/MANIFEST.txt`.

| Case | Covers |
|---|---|
| `empty_base_empty_body`, `empty_base_nonempty_body` | empty dictionary: both encoders must reject |
| `empty_body` | the divergence above |
| `zero_delta` | body == base, smallest possible output |
| `prefix_diverges` | long shared prefix, replaced tail |
| `suffix_diverges` | long shared suffix, new head |
| `append_turn` | the real production shape: one user turn appended |
| `utf8_delta` | Chinese + emoji, catches byte-vs-char confusion |
| `unrelated_body` | dictionary buys nothing |
| `repetitive_runs` | long runs; literal path |
| `threshold_below` / `threshold_at` / `threshold_above` | 3950 / 4096 / 4200 bytes around `MIN_DICT_BODY` |
| `large_1mib`, `large_1mib_zero_delta` | 1 MiB, above production p50 |

All six `Level` variants are exercised somewhere in the corpus, and
`corpus_covers_every_level` fails if a new variant is added without vectors.

`MIN_DICT_BODY = 4096` is the server's dictionary *admission* policy
(`crates/r9842-server/src/dictionary.rs`), not a codec rule; the cases pin that
bodies on both sides of it still round-trip.

Committing the 1 MiB case would add a megabyte of binary to git for little
benefit, so the large vectors are deterministic functions of a seed instead:
`gen_large_base()` / `gen_large_body()` in the Rust test. The Go side never
re-generates them: the Go tool reads the exact bytes the Rust test emitted, so
the two sides cannot disagree about what the corpus is.

## How the Go side is built

`tools/conformance` is a Go module whose path is
`github.com/jixoai/reply9842/conformance`, with a `replace` to the local
checkout. The module path is not cosmetic:

* Go's `internal/` rule allows any package whose import path is rooted at the
  parent of `internal/` to import it. A module at
  `github.com/jixoai/reply9842/...` can import
  `github.com/jixoai/reply9842/internal/codec`.
* A module at an unrelated path (verified with `example.com/unrelated`) gets
  `use of internal package github.com/jixoai/reply9842/internal/codec not allowed`.

This was verified empirically by building and running the tool, not assumed from
the rule. No `//go:linkname`, no source copying, no vendoring.

The Go repository is never modified. `run.sh` builds from a scratch copy of
`main.go` + `go.mod` + `go.sum`, so even a `GO_REPO` override cannot dirty the
committed module files.

## Files

```text
crates/r9842-codec/tests/conformance.rs        corpus definition + Rust assertions
crates/r9842-codec/tests/vectors/MANIFEST.txt  case table (human-readable)
crates/r9842-codec/tests/vectors/*.bin          committed corpus inputs (3 KB)
crates/r9842-codec/tests/vectors/go/*.dcz2     committed Go encoder output (228 KB)
tools/conformance/main.go                      Go generator/verifier
tools/conformance/go.mod, go.sum               nested module for the tool
tools/conformance/run.sh                       the gate
```
