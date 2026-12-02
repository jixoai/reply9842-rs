//! Names owned by the history store.
//!
//! Two shapes exist besides the format marker:
//!
//! - `<64 lowercase hex>.bin`: a complete, content-addressed body;
//! - `<64 lowercase hex>.<pid>.<nanos>.tmp`: a body being written.
//!
//! Everything else is foreign and is never deleted or modified. The shapes
//! follow the Go `internal/blobfile` reference; the temp-name rule is stricter
//! so a foreign `<digest>.bin.tmp` survives cleanup.

use std::sync::atomic::{AtomicU64, Ordering};

use r9842_codec::BaseId;

/// Name of the format marker file inside the history directory.
pub(crate) const FORMAT_FILE: &str = "format";

/// Exact content of the format marker.
pub(crate) const FORMAT_MARKER: &[u8] = b"r9842-history/1";

const DIGEST_HEX_LEN: usize = 64;
const BODY_SUFFIX: &str = ".bin";
const TEMP_SUFFIX: &str = ".tmp";
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Returns `<64-hex>.bin` for a body id.
pub(crate) fn body_name(id: &BaseId) -> String {
    let mut name = String::with_capacity(DIGEST_HEX_LEN + BODY_SUFFIX.len());
    push_hex(&mut name, id.as_bytes());
    name.push_str(BODY_SUFFIX);
    name
}

/// Returns `<64-hex>.<pid>.<nanos>.tmp`, the unique in-progress body name.
pub(crate) fn temp_name(id: &BaseId, pid: u32, nanos: u64) -> String {
    let mut hex = String::with_capacity(DIGEST_HEX_LEN);
    push_hex(&mut hex, id.as_bytes());
    format!("{hex}.{pid}.{nanos}{TEMP_SUFFIX}")
}

/// Returns a strictly increasing, unique nanosecond stamp for this process.
///
/// The wall clock alone is not enough: two writers can observe the same
/// nanosecond (coarse clocks, coarse timers, a burst of writes), which would
/// make them share one temp path and truncate each other's file. Every call
/// returns a value greater than any previous one, so `<pid>.<nanos>` is unique
/// across threads of one process and across processes (different pid).
pub(crate) fn unique_tick(observed_nanos: u64) -> u64 {
    static LAST_TICK: AtomicU64 = AtomicU64::new(0);
    let mut current = LAST_TICK.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1).max(observed_nanos);
        match LAST_TICK.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

/// Parses a completed body name, returning its id.
///
/// Requires exactly 64 lowercase hex digits: uppercase names, short names and
/// any other extension are foreign files.
pub(crate) fn parse_body_name(name: &str) -> Option<BaseId> {
    let stem = name.strip_suffix(BODY_SUFFIX)?;
    decode_hex64(stem)
}

/// Returns `true` for an in-progress body name.
///
/// Accepted shapes are `<64-hex>.tmp` and `<64-hex>.<pid>.<nanos>.tmp` where
/// both suffix fields are non-empty decimal integers. Stricter than the Go
/// reference (which accepts any suffix before `.tmp`): a foreign file that
/// happens to be named `<digest>.bin.tmp` must survive cleanup.
pub(crate) fn is_temp_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(TEMP_SUFFIX) else {
        return false;
    };
    match stem.split_once('.') {
        None => decode_hex64(stem).is_some(),
        Some((digest, suffix)) => decode_hex64(digest).is_some() && is_unique_suffix(suffix),
    }
}

fn is_unique_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split('.');
    let (Some(pid), Some(nanos), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    is_decimal(pid) && is_decimal(nanos)
}

fn is_decimal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Returns `true` for any file name this crate created.
pub(crate) fn is_own_name(name: &str) -> bool {
    name == FORMAT_FILE || parse_body_name(name).is_some() || is_temp_name(name)
}

fn push_hex(out: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
}

fn decode_hex64(text: &str) -> Option<BaseId> {
    if text.len() != DIGEST_HEX_LEN {
        return None;
    }
    let mut digest = [0u8; 32];
    for (slot, pair) in digest.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
        let &[hi, lo] = pair else {
            return None;
        };
        *slot = (hex_nibble(hi)? << 4) | hex_nibble(lo)?;
    }
    Some(BaseId::from_array(digest))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_of_digest(byte: u8) -> BaseId {
        BaseId::from_array([byte; 32])
    }

    #[test]
    fn body_name_is_lowercase_hex_bin() {
        let id = id_of_digest(0xde);
        let name = body_name(&id);
        assert_eq!(name, format!("{}.bin", "de".repeat(32)));
        assert_eq!(parse_body_name(&name), Some(id));
        let mut roundtrip = [0u8; 32];
        roundtrip[0] = 0xde;
        roundtrip[31] = 0xad;
        assert_eq!(
            body_name(&BaseId::from_array(roundtrip)),
            format!("de{}ad.bin", "00".repeat(30))
        );
        assert_eq!(parse_body_name("de00.bin"), None);
    }

    #[test]
    fn parse_body_name_rejects_non_canonical_names() {
        let lower_hex = "a".repeat(64);
        let valid = format!("{lower_hex}.bin");
        assert_eq!(parse_body_name(&valid), Some(id_of_digest(0xaa)));
        assert_eq!(parse_body_name(&format!("{}.bin", "A".repeat(64))), None);
        assert_eq!(parse_body_name(&format!("{}.bin", "a".repeat(63))), None);
        assert_eq!(parse_body_name(&format!("{}.bin", "a".repeat(65))), None);
        assert_eq!(parse_body_name(&format!("{}.bin", "g".repeat(64))), None);
        assert_eq!(parse_body_name(&format!("{lower_hex}.BIN")), None);
        assert_eq!(parse_body_name(&lower_hex), None);
        assert_eq!(parse_body_name("format"), None);
        assert_eq!(parse_body_name("notes.txt"), None);
    }

    #[test]
    fn temp_names_must_use_the_writer_suffix_shape() {
        let hex = "5a".repeat(32);
        assert!(is_temp_name(&format!("{hex}.tmp")));
        assert!(is_temp_name(&format!("{hex}.12.34.tmp")));
        assert!(!is_temp_name(&format!("{hex}.tmp.tmp")));
        assert!(!is_temp_name(&format!("{hex}.12.tmp")));
        assert!(!is_temp_name(&format!("{hex}.12.34.56.tmp")));
        assert!(!is_temp_name(&format!("{hex}..7.tmp")));
        assert!(!is_temp_name(&format!("{hex}.pid.7.tmp")));
        assert!(!is_temp_name(&format!("{hex}.bin.tmp")));
        assert!(!is_temp_name("notes.tmp"));
        assert!(!is_temp_name("notes.txt"));
    }

    #[test]
    fn temp_names_carry_a_unique_suffix() {
        let id = id_of_digest(0x5a);
        let name = temp_name(&id, 42, 123456789);
        assert_eq!(name, format!("{}.42.123456789.tmp", "5a".repeat(32)));
        assert!(is_temp_name(&name));
        assert!(!is_temp_name(&body_name(&id)));
        assert!(is_own_name(&name));
    }

    #[test]
    fn unique_tick_is_strictly_increasing() {
        assert!(unique_tick(0) > 0);
        let first = unique_tick(0);
        let second = unique_tick(0);
        assert!(second > first);
        // An observed clock ahead of the counter is honoured.
        let far_ahead = unique_tick(first + 1_000);
        assert!(far_ahead >= first + 1_000);
        // Monotonicity holds across threads too.
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let mut previous = unique_tick(0);
                    for _ in 0..1_000 {
                        let current = unique_tick(0);
                        assert!(current > previous);
                        previous = current;
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn own_names_cover_format_and_bodies_only() {
        let id = id_of_digest(0x01);
        assert!(is_own_name(FORMAT_FILE));
        assert!(is_own_name(&body_name(&id)));
        assert!(is_own_name(&temp_name(&id, 1, 2)));
        for name in [
            "NOTES.TXT".to_owned(),
            format!("{}.bin.bak", "a".repeat(64)),
            format!("{}.bin.tmp", "a".repeat(64)),
            "format.bak".to_owned(),
            String::new(),
            ".".to_owned(),
        ] {
            assert!(!is_own_name(&name), "{name} must not be treated as owned");
        }
    }
}
