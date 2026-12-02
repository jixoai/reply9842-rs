#![cfg(feature = "dcz2")]

//! Content identity tests.

use r9842_codec::{BaseId, DictSha};

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[test]
fn blake3_empty_known_vector() {
    // BLAKE3-256 of the empty input, from the BLAKE3 specification's test
    // vectors. This is independent of the implementation under test.
    assert_eq!(
        hex(BaseId::hash(b"").as_bytes()),
        "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
    );
}

#[test]
fn sha256_abc_known_vector() {
    // FIPS 180-2 / NIST SHA-256 test vector for "abc".
    assert_eq!(
        hex(DictSha::hash(b"abc").as_bytes()),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn display_and_debug_use_short_hex() {
    let id = BaseId::from_array([0xab; 32]);
    assert_eq!(id.to_string(), "abababababababab");
    assert_eq!(format!("{id:?}"), "BaseId(abababababababab)");

    let sha = DictSha::from_array([0x01; 32]);
    assert_eq!(sha.to_string(), "0101010101010101");
    assert_eq!(format!("{sha:?}"), "DictSha(0101010101010101)");
}

#[test]
fn zero_detection() {
    assert!(BaseId::ZERO.is_zero());
    assert!(BaseId::default().is_zero());
    assert!(!BaseId::from_array([1; 32]).is_zero());

    assert!(DictSha::ZERO.is_zero());
    assert!(DictSha::default().is_zero());
    let mut last_nonzero = [0u8; 32];
    last_nonzero[31] = 1;
    assert!(!DictSha::from_array(last_nonzero).is_zero());
}

#[test]
fn array_conversions() {
    let bytes = [7u8; 32];
    let id = BaseId::from(bytes);
    assert_eq!(id.as_array(), &bytes);
    assert_eq!(id.as_bytes(), &bytes);
    assert_eq!(AsRef::<[u8]>::as_ref(&id), &bytes);
    assert_eq!(<[u8; 32]>::from(id), bytes);

    let sha = DictSha::from_array(bytes);
    assert_eq!(sha.as_array(), &bytes);
    assert_eq!(<[u8; 32]>::from(sha), bytes);
}
