#![cfg(feature = "dcz2")]

//! Cross-implementation conformance: Rust `dcz2` against the Go production codec.
//!
//! # Why this exists
//!
//! The Rust codec is a port of the Go one. Both had passing tests of their own,
//! which only proves each is self-consistent. This suite pushes one shared
//! corpus through both implementations and compares the results, because the
//! failure mode we care about is silent: a payload Rust writes that Go cannot
//! read (or the reverse) is data corruption that only surfaces after a switch.
//!
//! Two halves:
//!
//! 1. **`cargo test` alone, no Go toolchain.** Decodes the committed Go
//!    payloads in `tests/vectors/go/` and checks they yield the expected
//!    plaintext. That is direction 1 — Rust reading bytes that only the Go
//!    encoder produced.
//!
//! 2. **`tools/conformance/run.sh`, needs Go.** Exits 0 only after Go has
//!    decoded every Rust payload (direction 2), re-encoded every committed
//!    fixture byte-for-byte, and reported byte-equality statistics.
//!
//! # The four assertions and their real status
//!
//! | # | assertion | status |
//! |---|---|---|
//! | 1 | Go encode → Rust decode == original body | **enforced here**, on committed Go fixtures |
//! | 2 | Rust encode → Go decode == original body | **enforced by `run.sh`**; Go exits non-zero on mismatch |
//! | 3 | `body == base` yields a near-minimal payload | **enforced here**, with measured bounds |
//! | 4 | `Go encode == Rust encode` byte for byte | **deliberately not asserted** — see below |
//!
//! ## Why assertion 4 is not asserted
//!
//! `docs/wire-v3.md` §7 makes compressed bytes non-normative: two conforming
//! encoders may produce different but equivalent zstd streams, and the spec
//! forbids comparing compressed bytes across implementations or zstd versions.
//! That is the primary reason, and it holds independently of any measurement.
//!
//! The measurement agrees. Across the corpus the two encoders produce
//! byte-identical payloads in **0 of 57** (case, level) pairs. The cause is not
//! a formatting bug: the two sides link *different zstd implementations* — Rust
//! uses the `zstd` crate (libzstd C bindings), Go uses `klauspost/compress`, a
//! pure-Go encoder — and each makes its own legal choices about block splits,
//! match encodings and literal packing. Payload sizes differ by a few bytes
//! either way (e.g. `zero_delta.9`: 61 B vs 64 B; `unrelated_body.9`: 340 B vs
//! 316 B). Different bytes, identical plaintext, which is exactly what the spec
//! permits.
//!
//! Asserting byte equality would therefore be a permanent false alarm, so
//! `run.sh` reports the statistic as evidence instead.
//!
//! # Known, intentional divergence: empty body
//!
//! Go's `EncodeDcz2` on an empty body emits a 9-byte single-segment frame with
//! `Content_Checksum_flag = 0`; Rust emits a 13-byte frame with the flag set.
//! Rust **rejects** Go's form (`Error::BadZstdFrame`, reason "zstd frame has no
//! content checksum", raised by `crates/r9842-codec/src/frame.rs::dcz2_violation`),
//! and Go **accepts** Rust's. This is what `docs/wire-v3.md` §7 requires of v3
//! decoders, so Rust is the conforming side.
//!
//! This divergence is *semantic* (a conformance rule), unlike the byte
//! differences above which are merely *representation*. It is the one case
//! where the two implementations disagree about what a payload means, so it is
//! exempted from direction 1 and pinned separately.
//!
//! Severity: theoretical. Measured production upstream bodies are large
//! (p50 ≈ 816 KB), so an empty dcz2 body is not reachable on the wire today.
//! `empty_body_shapes_are_pinned` pins both shapes so neither side can drift
//! silently.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use r9842_codec::{
    DCZ2_HEADER_LEN, DCZ2_MAGIC, Error, Level, decode_dcz2, encode_dcz2, pick_delta_level,
};

// ----------------------------------------------------------------------------
// Corpus definition: the single source of truth for every vector's bytes.
// ----------------------------------------------------------------------------

/// Every level the `Level` enum exposes. Crossed with a few bodies so a
/// level-specific regression cannot hide.
const ALL_LEVELS: &[Level] = &[
    Level::Fast,
    Level::Default,
    Level::Delta,
    Level::Better,
    Level::Balanced,
    Level::Best,
];

/// The levels the generated large vectors run at: the production
/// `pick_delta_level` choice plus the two extremes.
const LARGE_LEVELS: &[Level] = &[Level::Fast, Level::Better, Level::Best];

/// What produced a case input, which decides where it is emitted from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Committed as `tests/vectors/<name>.bin`.
    Committed(&'static str),
    /// Deterministic `gen_*` function; never committed.
    Generated,
}

/// One `(base, body)` input exercised at one or more levels.
struct Case {
    name: &'static str,
    base: Vec<u8>,
    body: Vec<u8>,
    levels: &'static [Level],
    base_origin: Origin,
    body_origin: Origin,
}

/// The fixed 708-byte ASCII base, also committed as `vectors/text_base.bin`.
///
/// Length is asserted in `corpus_files_are_committed_and_current` so an
/// accidental edit to this literal fails loudly instead of silently replacing
/// every Go fixture's expected plaintext.
fn text_base() -> Vec<u8> {
    concat!(
        "reply9842 conformance corpus base document. ",
        "The quick brown fox jumps over the lazy dog. ",
        "Pack my box with five dozen liquor jugs. ",
        "Sphinx of black quartz, judge my vow. ",
        "How vexingly quick daft zebras jump. ",
        "0123456789 abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ. ",
        "This paragraph exists so the dictionary is long enough to contain repeated ",
        "sentences that a delta encoder can copy wholesale instead of re-emitting as ",
        "literals. Assistant responses in this protocol are long, highly repetitive ",
        "JSON documents, so a realistic base body is also long and highly repetitive. ",
        "User turns are short; assistant turns are long. The delta is usually a short ",
        "user message appended to a long prior assistant message. ",
    )
    .as_bytes()
    .to_vec()
}

/// Deterministic 1 MiB base. Generated, not committed: a 1 MiB binary blob in
/// git would dwarf the rest of the corpus for no added coverage.
fn gen_large_base() -> Vec<u8> {
    (0..1 << 20)
        .map(|i| ((i as u64 * 31 + 7) % 251) as u8)
        .collect()
}

/// The large base with ~143 scattered bit flips plus a unique tail: a realistic
/// production delta at the p50 upstream size.
fn gen_large_body() -> Vec<u8> {
    let mut body = gen_large_base();
    for i in (1000..2000).step_by(7) {
        body[i] ^= 0x5a;
    }
    body.extend_from_slice(b"\nunique body tail that is not in the base dictionary");
    body
}

/// Long runs of a few bytes: the dictionary cannot help, so this exercises the
/// encoder's literal path instead of its match path.
fn gen_runs_body() -> Vec<u8> {
    (0..65536).map(|i| b'A' + ((i / 1024) % 4) as u8).collect()
}

/// A body statistically unrelated to the base: the dictionary buys nothing.
fn gen_unrelated_body() -> Vec<u8> {
    (0..49152)
        .map(|i| ((i as u64 * 131 + 11) % 251) as u8)
        .collect()
}

/// A body of exactly `len` bytes, for the `MIN_DICT_BODY` threshold cases.
fn gen_threshold(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u64 * 17 + 3) % 251) as u8)
        .collect()
}

/// UTF-8 multi-byte base: Chinese plus emoji, three repeated paragraphs.
fn utf8_base() -> Vec<u8> {
    concat!(
        "中文基线文档：回复九八四二 协议一致性测试语料。",
        "快速棕色狐狸跳过懒狗。把五个酒壶装进我的盒子。",
        "黑石英的斯芬克斯，评判我的誓言。0123456789 abcdefg。",
        "表情符号用于捕捉按字节与按字符的混淆：😀🚀🔥🎯🧪🌏🀄️🧿。",
        "重复段落：这段中文与表情符号混合的文本会作为字典被增量编码引用。",
    )
    .repeat(3)
    .into_bytes()
}

/// The UTF-8 base with one ideograph changed and an emoji tail appended, so a
/// byte-vs-char index confusion corrupts the result instead of round-tripping.
fn utf8_body() -> Vec<u8> {
    let base = String::from_utf8(utf8_base()).expect("utf8 base is valid UTF-8");
    let mut out = base
        .replace("快速棕色狐狸跳过懒狗", "快速棕色狐狸跃过懒狗")
        .into_bytes();
    out.extend_from_slice("尾部新增：一致性的最后一段。🚀".as_bytes());
    out
}

/// The full corpus. Mirrors `tests/vectors/MANIFEST.txt`.
fn corpus() -> Vec<Case> {
    let base = text_base();

    // Shares the whole base except the final 64 bytes.
    let mut prefix_body = base[..base.len() - 64].to_vec();
    prefix_body.extend_from_slice(
        b"THE FINAL SENTENCE IS REPLACED, so the delta copies the whole prefix and \
          emits only its own tail instead of the base's last paragraph.",
    );

    // Shares everything from byte 200 on; differs at the head.
    let mut suffix_body =
        b"UNIQUE HEADER: a short user turn that does not appear in the base at all. \
          Everything after byte 200 is copied from the base dictionary verbatim. "
            .to_vec();
    suffix_body.extend_from_slice(&base[200..]);

    // The realistic production shape: a long prior message plus one user turn.
    let mut append_body = base.clone();
    append_body.extend_from_slice(
        b"\n{\"role\":\"user\",\"content\":\"continue with one more paragraph please\"}\n",
    );

    let committed = |name| Origin::Committed(name);

    vec![
        Case {
            name: "empty_base_empty_body",
            base: Vec::new(),
            body: Vec::new(),
            levels: ALL_LEVELS,
            base_origin: committed("empty.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "empty_base_nonempty_body",
            base: Vec::new(),
            body: base.clone(),
            levels: ALL_LEVELS,
            base_origin: committed("empty.bin"),
            body_origin: committed("text_base.bin"),
        },
        Case {
            name: "empty_body",
            base: base.clone(),
            body: Vec::new(),
            levels: ALL_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "zero_delta",
            base: base.clone(),
            body: base.clone(),
            levels: ALL_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: committed("text_base.bin"),
        },
        Case {
            name: "prefix_diverges",
            base: base.clone(),
            body: prefix_body,
            levels: ALL_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: committed("text_body_prefix.bin"),
        },
        Case {
            name: "suffix_diverges",
            base: base.clone(),
            body: suffix_body,
            levels: ALL_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: committed("text_body_suffix.bin"),
        },
        Case {
            name: "append_turn",
            base: base.clone(),
            body: append_body,
            levels: ALL_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: committed("text_body_append.bin"),
        },
        Case {
            name: "utf8_delta",
            base: utf8_base(),
            body: utf8_body(),
            levels: ALL_LEVELS,
            base_origin: committed("utf8_base.bin"),
            body_origin: committed("utf8_body.bin"),
        },
        Case {
            name: "unrelated_body",
            base: base.clone(),
            body: gen_unrelated_body(),
            levels: LARGE_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "repetitive_runs",
            base: base.clone(),
            body: gen_runs_body(),
            levels: LARGE_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "threshold_below",
            base: base.clone(),
            body: gen_threshold(3950),
            levels: LARGE_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "threshold_at",
            base: base.clone(),
            body: gen_threshold(4096),
            levels: LARGE_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "threshold_above",
            base: base.clone(),
            body: gen_threshold(4200),
            levels: LARGE_LEVELS,
            base_origin: committed("text_base.bin"),
            body_origin: Origin::Generated,
        },
        Case {
            name: "large_1mib",
            body: gen_large_body(),
            base: gen_large_base(),
            levels: LARGE_LEVELS,
            base_origin: Origin::Generated,
            body_origin: Origin::Generated,
        },
        Case {
            name: "large_1mib_zero_delta",
            base: gen_large_base(),
            body: gen_large_base(),
            levels: LARGE_LEVELS,
            base_origin: Origin::Generated,
            body_origin: Origin::Generated,
        },
    ]
}

// ----------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------

fn vectors_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors")
}

/// The committed Go payload for `case` at `level`.
fn go_fixture(case: &str, level: Level) -> PathBuf {
    vectors_dir().join(format!("go/{case}.{}.dcz2", level.zstd()))
}

/// Reads a committed Go fixture, failing with regeneration instructions.
fn read_go_fixture(case: &str, level: Level) -> Vec<u8> {
    let path = go_fixture(case, level);
    fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "missing Go fixture {path:?}: {err}\n\
             Regenerate with: tools/conformance/run.sh --generate"
        )
    })
}

// ----------------------------------------------------------------------------
// Assertion 1: Rust decodes the committed Go payloads.
// ----------------------------------------------------------------------------

/// Direction 1 on every case and level: a payload produced by the Go reference
/// encoder decodes to exactly the original body.
///
/// The fixtures under `tests/vectors/go/` are written by
/// `tools/conformance` in `generate` mode, which calls `codec.EncodeDcz2`
/// directly. A missing fixture is a hard failure, never a skip: a skipped
/// fixture would turn the whole suite into a no-op.
#[test]
fn go_payloads_decode_in_rust() {
    let mut checked = 0usize;
    let mut skipped = 0usize;

    for case in corpus() {
        if case.base.is_empty() {
            // Not encodable; the rejection is asserted separately.
            continue;
        }
        if case.name == "empty_body" {
            // Known, intentional divergence pinned by
            // `empty_body_shapes_are_pinned`: Go's empty-body frame carries no
            // content checksum, and v3 requires Rust to reject it. Counting it
            // as a direction-1 failure would keep the gate permanently red for a
            // rule the Rust side is correct about.
            skipped += 1;
            continue;
        }

        for &level in case.levels {
            let payload = read_go_fixture(case.name, level);
            assert_eq!(
                &payload[..8],
                &DCZ2_MAGIC,
                "{} level {}: bad dcz2 magic in Go fixture",
                case.name,
                level.zstd()
            );

            let got = decode_dcz2(&payload, &case.base).unwrap_or_else(|err| {
                panic!(
                    "DIRECTION 1 FAILED: {} level {}: Rust cannot decode Go output: {err:?}",
                    case.name,
                    level.zstd()
                )
            });
            assert_eq!(
                got,
                case.body,
                "DIRECTION 1 FAILED: {} level {}: Rust decoded {} bytes, want {}",
                case.name,
                level.zstd(),
                got.len(),
                case.body.len()
            );
            checked += 1;
        }
    }

    // A silently empty corpus must not pass.
    assert!(
        checked >= 50,
        "expected at least 50 decodable (case, level) pairs, checked {checked}"
    );
    // Exactly one case is exempt, and it is the documented divergence.
    assert_eq!(skipped, 1, "only empty_body may be exempt from direction 1");
}

// ----------------------------------------------------------------------------
// Assertion 3: zero delta is near-minimal.
// ----------------------------------------------------------------------------

/// Zero delta must be tiny: header plus a frame whose body is pure dictionary
/// copies.
///
/// The bound is measured, not guessed. Across this corpus the largest observed
/// zero-delta payload is 62 bytes (40-byte header + a 22-byte frame at level 19
/// on the 708-byte base). 96 bytes leaves room for a different match encoding
/// while still failing if the encoder stops using the dictionary — that payload
/// would be hundreds of bytes of literals.
#[test]
fn zero_delta_is_near_minimal() {
    const SMALL_BOUND: usize = 96;

    let case = corpus()
        .into_iter()
        .find(|case| case.name == "zero_delta")
        .expect("zero_delta case");

    for &level in case.levels {
        let payload = encode_dcz2(&case.body, &case.base, level).expect("encode");
        assert!(
            payload.len() <= SMALL_BOUND,
            "zero_delta level {}: {} bytes, bound is {}",
            level.zstd(),
            payload.len(),
            SMALL_BOUND
        );
        // Small must not mean broken.
        assert_eq!(
            decode_dcz2(&payload, &case.base).expect("decode"),
            case.body,
            "zero_delta level {}: must round-trip",
            level.zstd()
        );
    }
}

/// Zero delta at production scale: 1 MiB body identical to the base.
///
/// Measured 2026-12-04: the frame is 113–128 bytes, so the payload is
/// 153–168 bytes. 256 bytes holds that with a wide margin and still fails
/// loudly if the encoder stops emitting dictionary copies.
#[test]
fn zero_delta_at_production_size() {
    const LARGE_BOUND: usize = 256;

    let base = gen_large_base();
    for &level in LARGE_LEVELS {
        let payload = encode_dcz2(&base, &base, level).expect("encode");
        assert!(
            payload.len() <= LARGE_BOUND,
            "1 MiB zero delta at level {}: {} bytes, bound is {}",
            level.zstd(),
            payload.len(),
            LARGE_BOUND
        );
        assert_eq!(
            decode_dcz2(&payload, &base).expect("decode"),
            base,
            "1 MiB zero delta at level {} must round-trip",
            level.zstd()
        );
    }
}

// ----------------------------------------------------------------------------
// Baseline: Rust encode → Rust decode.
// ----------------------------------------------------------------------------

/// Rust round-trips its own output for every vector.
///
/// Not one of the four cross-implementation assertions, but the necessary
/// baseline: if this failed, a direction-2 failure would be uninterpretable.
#[test]
fn rust_round_trips_its_own_output() {
    for case in corpus() {
        if case.base.is_empty() {
            continue;
        }
        for &level in case.levels {
            let payload = encode_dcz2(&case.body, &case.base, level).unwrap_or_else(|err| {
                panic!("{} level {}: encode: {err:?}", case.name, level.zstd())
            });
            let got = decode_dcz2(&payload, &case.base).unwrap_or_else(|err| {
                panic!("{} level {}: decode: {err:?}", case.name, level.zstd())
            });
            assert_eq!(
                got,
                case.body,
                "{} level {}: Rust round-trip mismatch",
                case.name,
                level.zstd()
            );
        }
    }
}

// ----------------------------------------------------------------------------
// Corpus coverage invariants.
// ----------------------------------------------------------------------------

/// `MIN_DICT_BODY = 4096` is the *server's* dictionary admission policy
/// (`crates/r9842-server/src/dictionary.rs`), not a codec rule: the codec has no
/// size threshold. Bodies on both sides of it must round-trip, so a delta just
/// under the policy line is not treated differently.
#[test]
fn corpus_covers_min_dict_body_threshold_on_both_sides() {
    const MIN_DICT_BODY: usize = 4096;

    for (name, want) in [
        ("threshold_below", MIN_DICT_BODY - 146),
        ("threshold_at", MIN_DICT_BODY),
        ("threshold_above", MIN_DICT_BODY + 104),
    ] {
        let case = corpus()
            .into_iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| panic!("missing corpus case {name}"));
        assert_eq!(case.body.len(), want, "{name} body length");

        for &level in case.levels {
            let payload = encode_dcz2(&case.body, &case.base, level).expect("encode");
            assert_eq!(
                decode_dcz2(&payload, &case.base).expect("decode"),
                case.body,
                "{name} level {} must round-trip",
                level.zstd()
            );
        }
    }
}

/// The large vector is at least 1 MiB (production p50 upstream is 816 KB) and is
/// exercised at the level production would actually pick.
#[test]
fn corpus_covers_production_scale_body() {
    let case = corpus()
        .into_iter()
        .find(|case| case.name == "large_1mib")
        .expect("large_1mib case");
    assert!(
        case.body.len() >= 1 << 20,
        "large_1mib body is only {} bytes",
        case.body.len()
    );

    let production_level = pick_delta_level(case.body.len());
    assert!(
        case.levels.contains(&production_level),
        "large_1mib must be exercised at the production level {production_level:?}"
    );
}

/// Every `Level` the enum exposes appears in the corpus, so a new level cannot
/// ship without a vector.
#[test]
fn corpus_covers_every_level() {
    let seen: BTreeSet<i32> = corpus()
        .iter()
        .flat_map(|case| case.levels.iter().copied().map(Level::zstd))
        .collect();

    for level in ALL_LEVELS {
        assert!(
            seen.contains(&level.zstd()),
            "corpus does not exercise Level::{level:?} ({})",
            level.zstd()
        );
    }
}

/// UTF-8 multi-byte vectors are present and preserve their bytes exactly.
///
/// A byte-vs-char bug shows up as a payload that decodes to a shorter or
/// reordered body; the round-trip catches it. This test additionally pins that
/// the corpus really contains 3-byte CJK and 4-byte emoji characters.
#[test]
fn corpus_covers_utf8_multibyte_text() {
    let case = corpus()
        .into_iter()
        .find(|case| case.name == "utf8_delta")
        .expect("utf8_delta case");

    assert!(
        !case.base.is_ascii(),
        "utf8 base must contain multi-byte characters"
    );
    let text = std::str::from_utf8(&case.body).expect("utf8 body is valid UTF-8");
    assert!(text.contains('😀'), "body must contain a 4-byte emoji");
    assert!(
        text.contains('中'),
        "body must contain a 3-byte CJK character"
    );
    assert!(
        case.body.len() > text.chars().count(),
        "multi-byte body must have more bytes than characters"
    );

    for &level in case.levels {
        let payload = encode_dcz2(&case.body, &case.base, level).expect("encode");
        assert_eq!(
            decode_dcz2(&payload, &case.base).expect("decode"),
            case.body,
            "utf8_delta level {} round-trip",
            level.zstd()
        );
    }
}

/// The committed `.bin` corpus files are byte-identical to the in-memory corpus.
///
/// The files exist so the corpus is inspectable and diffable, and so the Go tool
/// can be run against the committed inputs directly. If someone edits a file but
/// not the generator (or the reverse), this fails instead of silently changing
/// what the suite covers.
#[test]
fn corpus_files_are_committed_and_current() {
    let mut compared = 0usize;

    for case in corpus() {
        for (origin, bytes, role) in [
            (case.base_origin, &case.base, "base"),
            (case.body_origin, &case.body, "body"),
        ] {
            let Origin::Committed(name) = origin else {
                continue;
            };
            let path = vectors_dir().join(name);
            let on_disk = fs::read(&path)
                .unwrap_or_else(|err| panic!("missing committed corpus file {path:?}: {err}"));
            assert_eq!(
                &on_disk, bytes,
                "{role} file {name} for case {} differs from the in-memory corpus",
                case.name
            );
            compared += 1;
        }
    }

    assert!(
        compared >= 8,
        "expected at least 8 committed files, compared {compared}"
    );
}

// ----------------------------------------------------------------------------
// Empty dictionary: a shared contract.
// ----------------------------------------------------------------------------

/// An empty base is not encodable on either side.
///
/// Go: `EncodeDcz2` returns "requires a non-empty dictionary".
/// Rust: `encode_dcz2` returns [`Error::EmptyDictionary`].
///
/// A shared contract rather than a divergence; the Go half is asserted by
/// `tools/conformance`. Pinned here so Rust cannot start accepting it.
#[test]
fn empty_dictionary_is_rejected() {
    assert!(matches!(
        encode_dcz2(b"body", &[], Level::Better),
        Err(Error::EmptyDictionary)
    ));

    let payload = encode_dcz2(b"body", b"base", Level::Better).expect("encode");
    assert!(matches!(
        decode_dcz2(&payload, &[]),
        Err(Error::EmptyDictionary)
    ));
}

// ----------------------------------------------------------------------------
// The documented Go/Rust divergence on empty bodies.
// ----------------------------------------------------------------------------

/// Pins the one real format divergence between the two implementations.
///
/// Measured 2026-12-04 with the Go reference encoder and this decoder:
///
/// | | total | frame | Frame_Header_Descriptor |
/// |---|---|---|---|
/// | Go empty body | 49 B | 9 B | `0x20` — Single_Segment=1, **Content_Checksum=0** |
/// | Rust empty body | 53 B | 13 B | `0x24` — Single_Segment=1, Content_Checksum=1 |
///
/// Go passes `WithEncoderCRC(true)`, but klauspost/compress does not emit a
/// checksum for empty input, so the descriptor loses bit 2. `docs/wire-v3.md`
/// §7 requires v3 decoders to reject a frame with `Content_Checksum_flag=0`;
/// therefore Rust rejects Go's empty-body payload and Go accepts Rust's. Rust is
/// the conforming side.
///
/// Severity: theoretical. Production upstream bodies are large (p50 ≈ 816 KB),
/// so an empty dcz2 body is not reachable on the wire today. Do not describe
/// this as a live hazard.
///
/// If either side changes shape, this test fails and the table must be
/// re-measured, not silently updated.
#[test]
fn empty_body_shapes_are_pinned() {
    let base = text_base();

    // Go's committed fixture: 9-byte frame, checksum bit clear.
    let go_bytes = read_go_fixture("empty_body", Level::Best);
    let go_frame = &go_bytes[DCZ2_HEADER_LEN..];
    assert_eq!(
        go_frame.len(),
        49 - DCZ2_HEADER_LEN,
        "Go empty-body frame is 9 bytes"
    );
    assert_eq!(
        go_frame[4] & 0b0000_0100,
        0,
        "Go empty-body descriptor must clear Content_Checksum_flag (measured 0x20)"
    );

    // Rust must refuse it, with the specific v3 reason.
    match decode_dcz2(&go_bytes, &base) {
        Err(Error::BadZstdFrame { reason }) => assert_eq!(
            reason, "zstd frame has no content checksum",
            "unexpected rejection reason for the Go empty-body form"
        ),
        Ok(out) => panic!(
            "Rust accepted the Go empty-body payload ({} bytes): the v3 checksum \
             invariant has regressed",
            out.len()
        ),
        Err(other) => panic!("unexpected error decoding the Go empty-body form: {other:?}"),
    }

    // Rust's own empty-body output is conforming and self-consistent.
    let rust_bytes = encode_dcz2(&[], &base, Level::Best).expect("encode empty body");
    let rust_frame = &rust_bytes[DCZ2_HEADER_LEN..];
    assert_eq!(
        rust_frame[4] & 0b0000_0100,
        0b0000_0100,
        "Rust empty-body descriptor must set Content_Checksum_flag"
    );
    assert_eq!(
        decode_dcz2(&rust_bytes, &base).expect("decode"),
        b"",
        "Rust empty-body payload must decode to empty"
    );
}

// ----------------------------------------------------------------------------
// Corpus emission for the Go side.
// ----------------------------------------------------------------------------

/// Writes the corpus as plain files so `tools/conformance` can feed it to Go.
///
/// Reads `CONFORMANCE_EMIT_DIR` from the environment; when unset it returns
/// immediately, so plain `cargo test` never writes outside the build directory.
/// `tools/conformance/run.sh` sets it to a scratch directory and then runs the
/// Go tool against what this wrote.
///
/// Emitted layout:
///
/// ```text
/// manifest.txt                 case|basefile|bodyfile|levels
/// base/<case>.bin              exact base bytes
/// body/<case>.bin              exact body bytes
/// rust/<case>.<level>.dcz2     Rust encoder output (direction 2 input)
/// ```
#[test]
fn emit_corpus_for_go() {
    let Some(dir) = std::env::var_os("CONFORMANCE_EMIT_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    for sub in ["base", "body", "rust"] {
        fs::create_dir_all(dir.join(sub)).expect("create corpus subdir");
    }

    let mut manifest = String::new();
    for case in corpus() {
        let base_name = format!("base/{}.bin", case.name);
        let body_name = format!("body/{}.bin", case.name);
        fs::write(dir.join(&base_name), &case.base).expect("write base");
        fs::write(dir.join(&body_name), &case.body).expect("write body");

        let levels: Vec<String> = case
            .levels
            .iter()
            .map(|level| level.zstd().to_string())
            .collect();
        manifest.push_str(&format!(
            "{}|{}|{}|{}\n",
            case.name,
            base_name,
            body_name,
            levels.join(",")
        ));

        if case.base.is_empty() {
            continue;
        }
        for &level in case.levels {
            let payload = encode_dcz2(&case.body, &case.base, level).expect("encode");
            fs::write(
                dir.join("rust")
                    .join(format!("{}.{}.dcz2", case.name, level.zstd())),
                payload,
            )
            .expect("write rust payload");
        }
    }
    fs::write(dir.join("manifest.txt"), manifest).expect("write manifest");
}
