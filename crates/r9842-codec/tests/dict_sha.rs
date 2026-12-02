#![cfg(feature = "dcz2")]

//! dcz2 dictionary hash (SHA-256) tests.

use r9842_codec::DictSha;

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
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
fn sha256_empty_known_vector() {
    // NIST SHA-256 test vector for the empty message.
    assert_eq!(
        hex(DictSha::hash(b"").as_bytes()),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn display_and_debug_use_short_hex() {
    let sha = DictSha::from_array([0x01; 32]);
    assert_eq!(sha.to_string(), "0101010101010101");
    assert_eq!(format!("{sha:?}"), "DictSha(0101010101010101)");
}

#[test]
fn zero_detection() {
    assert!(DictSha::ZERO.is_zero());
    assert!(DictSha::default().is_zero());
    let mut last_nonzero = [0u8; 32];
    last_nonzero[31] = 1;
    assert!(!DictSha::from_array(last_nonzero).is_zero());
}

#[test]
fn array_conversions() {
    let bytes = [7u8; 32];
    let sha = DictSha::from_array(bytes);
    assert_eq!(sha.as_array(), &bytes);
    assert_eq!(sha.as_bytes(), &bytes);
    assert_eq!(AsRef::<[u8]>::as_ref(&sha), &bytes);
    assert_eq!(<[u8; 32]>::from(sha), bytes);
}
