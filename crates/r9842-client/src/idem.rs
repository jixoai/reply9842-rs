//! Idempotency key derivation (`docs/wire-v3.md` §6).
//!
//! The key is BLAKE3-256 over a length-prefixed tuple
//!
//! ```text
//! caller_id || method || path || selected_headers || body_plaintext
//! ```
//!
//! `caller_id` is a short hash of the caller credential, never the credential
//! itself. `selected_headers` are the headers that can change model output.
//! Same content yields the same key; different content, query, credential or
//! header yields a different one. An all-zero key is rejected before it can
//! reach the wire.

use r9842_wire::Headers;

use crate::ClientError;

/// Header names that participate in the request identity.
pub const SELECTED_HEADERS: [&str; 5] = [
    "content-type",
    "anthropic-version",
    "anthropic-beta",
    "openai-beta",
    "accept",
];

/// Short, stable caller identifier derived from the credential.
///
/// Uses the `Authorization` header first, then `X-Api-Key`; strips a `Bearer`
/// prefix and surrounding whitespace. An absent or empty credential yields
/// `"anon"`. The raw token is never part of the key material.
#[must_use]
pub fn caller_id(headers: &Headers) -> String {
    let credential = headers
        .get("Authorization")
        .or_else(|| headers.get("X-Api-Key"))
        .unwrap_or("");
    let credential = credential.strip_prefix("Bearer ").unwrap_or(credential);
    let credential = credential.trim();
    if credential.is_empty() {
        return "anon".to_owned();
    }
    let digest = blake3::hash(credential.as_bytes());
    let bytes = digest.as_bytes();
    let mut out = String::with_capacity(16);
    for byte in &bytes[..8] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The inputs of one idempotency key.
#[derive(Debug, Clone, Copy)]
pub struct IdemMaterial<'a> {
    /// Short credential hash or `"anon"`.
    pub caller_id: &'a str,
    /// HTTP method.
    pub method: &'a str,
    /// Origin-form path including the query string.
    pub path: &'a str,
    /// Headers that can change model output, in canonical (sorted) order.
    pub selected_headers: &'a [(String, String)],
    /// Plaintext request body.
    pub body: &'a [u8],
}

/// Extracts the selected headers from a header list, sorted by name then value.
///
/// Sorting makes the key independent of downstream header order, matching the
/// Go reference (`idem.Key`, which sorts `name\0value` pairs).
#[must_use]
pub fn selected_headers(headers: &Headers) -> Vec<(String, String)> {
    let mut selected = Vec::new();
    for name in SELECTED_HEADERS {
        for value in headers.get_all(name) {
            selected.push((name.to_owned(), value.to_owned()));
        }
    }
    selected.sort();
    selected
}

/// Derives the 32-byte idempotency key.
///
/// # Errors
///
/// Returns [`ClientError::ZeroIdemKey`] if the digest is all zero (v3 forbids
/// that value on the wire). This is unreachable in practice but keeps the
/// invariant explicit instead of silently emitting an invalid frame.
pub fn derive(material: &IdemMaterial<'_>) -> Result<[u8; 32], ClientError> {
    let mut hasher = blake3::Hasher::new();
    write_str(&mut hasher, material.caller_id);
    write_str(&mut hasher, material.method);
    write_str(&mut hasher, material.path);
    for (name, value) in material.selected_headers {
        write_str(&mut hasher, name);
        write_str(&mut hasher, value);
    }
    let body_len = u64::try_from(material.body.len()).map_err(|_| ClientError::Config {
        message: "request body length exceeds u64".to_owned(),
    })?;
    hasher.update(&body_len.to_be_bytes());
    hasher.update(material.body);
    let key = *hasher.finalize().as_bytes();
    ensure_nonzero(key)
}

/// Rejects the all-zero key that v3 treats as a protocol violation.
///
/// # Errors
///
/// Returns [`ClientError::ZeroIdemKey`] when `key` is all zero.
pub fn ensure_nonzero(key: [u8; 32]) -> Result<[u8; 32], ClientError> {
    if key == [0u8; 32] {
        return Err(ClientError::ZeroIdemKey);
    }
    Ok(key)
}

fn write_str(hasher: &mut blake3::Hasher, value: &str) {
    let len = u32::try_from(value.len()).unwrap_or(u32::MAX);
    hasher.update(&len.to_be_bytes());
    hasher.update(value.as_bytes());
}

/// Whether the request body looks like a streaming JSON request.
///
/// A light heuristic (no JSON parser), same intent as `idem.StreamRequested`
/// in the Go reference: used only to set `STREAM_EXPECTED`, never for
/// correctness.
#[must_use]
pub fn stream_requested(body: &[u8]) -> bool {
    let haystack = match std::str::from_utf8(body) {
        Ok(text) => text,
        Err(_) => return false,
    };
    [
        "\"stream\":true",
        "\"stream\": true",
        "\"stream\" : true",
        "\"stream\" :true",
    ]
    .iter()
    .any(|pattern| haystack.contains(pattern))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut headers = Headers::new();
        for (name, value) in pairs {
            headers.push(*name, *value);
        }
        headers
    }

    fn material<'a>(
        caller: &'a str,
        method: &'a str,
        path: &'a str,
        selected: &'a [(String, String)],
        body: &'a [u8],
    ) -> IdemMaterial<'a> {
        IdemMaterial {
            caller_id: caller,
            method,
            path,
            selected_headers: selected,
            body,
        }
    }

    #[test]
    fn same_request_same_key() {
        let selected = selected_headers(&headers(&[("Content-Type", "application/json")]));
        let a = derive(&material(
            "anon",
            "POST",
            "/v1/messages?beta=1",
            &selected,
            b"{}",
        ))
        .unwrap();
        let b = derive(&material(
            "anon",
            "POST",
            "/v1/messages?beta=1",
            &selected,
            b"{}",
        ))
        .unwrap();
        assert_eq!(a, b);
        assert_ne!(a, [0u8; 32]);
    }

    #[test]
    fn different_material_different_key() {
        let selected = selected_headers(&headers(&[("Content-Type", "application/json")]));
        let base = derive(&material("anon", "POST", "/v1/messages", &selected, b"{}")).unwrap();

        let other_body = derive(&material(
            "anon",
            "POST",
            "/v1/messages",
            &selected,
            b"{\"a\":1}",
        ))
        .unwrap();
        assert_ne!(base, other_body);

        let other_query = derive(&material(
            "anon",
            "POST",
            "/v1/messages?stream=true",
            &selected,
            b"{}",
        ))
        .unwrap();
        assert_ne!(base, other_query);

        let other_caller = derive(&material(
            "deadbeef",
            "POST",
            "/v1/messages",
            &selected,
            b"{}",
        ))
        .unwrap();
        assert_ne!(base, other_caller);

        let other_method =
            derive(&material("anon", "PUT", "/v1/messages", &selected, b"{}")).unwrap();
        assert_ne!(base, other_method);
    }

    #[test]
    fn selected_header_change_changes_key() {
        let a = selected_headers(&headers(&[("anthropic-beta", "one")]));
        let b = selected_headers(&headers(&[("anthropic-beta", "two")]));
        assert_ne!(
            derive(&material("anon", "POST", "/x", &a, b"b")).unwrap(),
            derive(&material("anon", "POST", "/x", &b, b"b")).unwrap()
        );
    }

    #[test]
    fn caller_id_ignores_bearer_and_trims() {
        let with_bearer = caller_id(&headers(&[("Authorization", "Bearer sk-test")]));
        let raw = caller_id(&headers(&[("Authorization", "sk-test")]));
        assert_eq!(with_bearer, raw);
        assert_eq!(caller_id(&headers(&[])), "anon");
        assert_eq!(
            caller_id(&headers(&[("Authorization", "Bearer   ")])),
            "anon"
        );
        assert_eq!(
            caller_id(&headers(&[("X-Api-Key", "sk-test")])),
            with_bearer
        );
        assert_eq!(with_bearer.len(), 16);
        assert!(!with_bearer.contains("sk-test"));
    }

    #[test]
    fn zero_key_is_rejected() {
        assert!(matches!(
            ensure_nonzero([0u8; 32]),
            Err(ClientError::ZeroIdemKey)
        ));
        assert!(ensure_nonzero([1u8; 32]).is_ok());
    }

    #[test]
    fn stream_detection() {
        assert!(stream_requested(b"{\"model\":\"x\",\"stream\":true}"));
        assert!(stream_requested(b"{\"stream\": true }"));
        assert!(!stream_requested(b"{\"model\":\"x\"}"));
    }

    #[test]
    fn duplicate_selected_headers_keep_order_in_key() {
        let one = selected_headers(&headers(&[
            ("anthropic-beta", "a"),
            ("anthropic-beta", "b"),
        ]));
        assert_eq!(
            one,
            vec![
                ("anthropic-beta".to_owned(), "a".to_owned()),
                ("anthropic-beta".to_owned(), "b".to_owned())
            ]
        );
    }
}
