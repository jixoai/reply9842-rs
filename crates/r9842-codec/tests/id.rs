#![cfg(feature = "identity")]

//! BLAKE3 content identity tests.

use r9842_codec::BaseId;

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
fn blake3_abc_known_vector() {
    // BLAKE3-256 of "abc", from the BLAKE3 specification's test vectors.
    assert_eq!(
        hex(BaseId::hash(b"abc").as_bytes()),
        "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    );
}

#[test]
fn display_and_debug_use_short_hex() {
    let id = BaseId::from_array([0xab; 32]);
    assert_eq!(id.to_string(), "abababababababab");
    assert_eq!(format!("{id:?}"), "BaseId(abababababababab)");
}

#[test]
fn zero_detection() {
    assert!(BaseId::ZERO.is_zero());
    assert!(BaseId::default().is_zero());
    let mut last_nonzero = [0u8; 32];
    last_nonzero[31] = 1;
    assert!(!BaseId::from_array(last_nonzero).is_zero());
}

#[test]
fn array_conversions() {
    let bytes = [7u8; 32];
    let id = BaseId::from(bytes);
    assert_eq!(id.as_array(), &bytes);
    assert_eq!(id.as_bytes(), &bytes);
    assert_eq!(AsRef::<[u8]>::as_ref(&id), &bytes);
    assert_eq!(<[u8; 32]>::from(id), bytes);
}
