//! Header-block encoding and decoding.
//!
//! The wire form is a u32 byte length followed by repeated lines
//! `name: value\n`. Order and duplicates are preserved, and name case is kept
//! as-is. Consumers compare names case-insensitively (this module offers
//! [`Headers::get`] / [`Headers::get_all`] for ASCII case-insensitive lookup).
//!
//! Hop-by-hop headers are **not** filtered here. `docs/wire-v3.md` §2 assigns
//! that policy to the proxy/server layer because it depends on the upstream
//! target and on body framing.

use crate::error::{DecodeError, EncodeError, HeaderError, HeaderPart};
use crate::primitives::{Reader, Writer};
use bytes::Bytes;

/// One header field with on-the-wire case preserved.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Header {
    /// Header name, exactly as it appears on the wire.
    pub name: String,
    /// Header value, without the `": "` separator and trailing newline.
    pub value: String,
}

impl Header {
    /// Creates a header from a name and value.
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// An ordered header list that preserves duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers(Vec<Header>);

impl Headers {
    /// Creates an empty header list.
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Creates an empty header list with the given capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Number of header lines.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are no header lines.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates in wire order.
    pub fn iter(&self) -> impl Iterator<Item = &Header> + '_ {
        self.0.iter()
    }

    /// Appends a header line.
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.push(Header::new(name, value));
    }

    /// Appends an existing header line.
    pub fn push_header(&mut self, header: Header) {
        self.0.push(header);
    }

    /// Appends all lines from another list.
    pub fn extend_from(&mut self, other: &Headers) {
        self.0.extend(other.0.iter().cloned());
    }

    /// Returns the first value whose name matches ASCII case-insensitively.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value.as_str())
    }

    /// Iterates over every value whose name matches ASCII case-insensitively.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value.as_str())
    }
}

impl From<Vec<Header>> for Headers {
    fn from(headers: Vec<Header>) -> Self {
        Self(headers)
    }
}

impl std::ops::Index<usize> for Headers {
    type Output = Header;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl FromIterator<Header> for Headers {
    fn from_iter<T: IntoIterator<Item = Header>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for Headers {
    type Item = Header;
    type IntoIter = std::vec::IntoIter<Header>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Headers {
    type Item = &'a Header;
    type IntoIter = std::slice::Iter<'a, Header>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Encodes a full headers primitive: u32 length + `name: value\n` lines.
///
/// # Errors
///
/// Rejects names/values containing CR, LF or NUL, empty names, names containing
/// `:`, and blocks larger than `u32::MAX` bytes.
pub fn encode_headers(headers: &Headers) -> Result<Bytes, EncodeError> {
    let mut writer = Writer::new();
    writer.headers(headers)?;
    Ok(writer.into_bytes())
}

/// Decodes a headers primitive and rejects trailing bytes.
///
/// The input must be exactly one headers primitive.
///
/// # Errors
///
/// Rejects truncation, invalid UTF-8, malformed lines, forbidden CR/LF/NUL and
/// trailing bytes.
pub fn decode_headers(buf: &[u8]) -> Result<Headers, DecodeError> {
    let (headers, remaining) = decode_headers_prefix(buf)?;
    if !remaining.is_empty() {
        return Err(DecodeError::TrailingBytes {
            remaining: remaining.len(),
        });
    }
    Ok(headers)
}

/// Decodes a headers primitive from the start of `buf`.
///
/// Returns the headers and the unconsumed suffix, which is useful when the
/// headers are followed by another field (as in `REQUEST`).
///
/// # Errors
///
/// Same as [`decode_headers`] except that trailing bytes are returned instead
/// of rejected.
pub fn decode_headers_prefix(buf: &[u8]) -> Result<(Headers, &[u8]), DecodeError> {
    let mut reader = Reader::new(buf);
    let headers = reader.headers()?;
    let consumed = reader.position();
    Ok((headers, &buf[consumed..]))
}

/// Validates a header name for encoding.
pub(crate) fn validate_name(name: &str) -> Result<(), HeaderError> {
    if name.is_empty() {
        return Err(HeaderError::EmptyName);
    }
    for byte in name.bytes() {
        match byte {
            b'\r' | b'\n' | 0 => {
                return Err(HeaderError::ForbiddenByte {
                    part: HeaderPart::Name,
                    byte,
                });
            }
            b':' => return Err(HeaderError::ColonInName),
            _ => {}
        }
    }
    Ok(())
}

/// Validates a header value for encoding.
pub(crate) fn validate_value(value: &str) -> Result<(), HeaderError> {
    for byte in value.bytes() {
        if matches!(byte, b'\r' | b'\n' | 0) {
            return Err(HeaderError::ForbiddenByte {
                part: HeaderPart::Value,
                byte,
            });
        }
    }
    Ok(())
}

/// Parses the payload of a headers primitive (without the u32 length).
///
/// Errors carry the zero-based line number. The grammar is strict about the
/// trailing newline and the colon; one optional space after the colon is
/// removed, and all remaining bytes (including additional spaces) are kept.
pub(crate) fn decode_block(block: &[u8]) -> Result<Headers, (usize, HeaderError)> {
    let mut headers = Vec::new();
    let mut rest = block;
    let mut line_number = 0usize;

    while !rest.is_empty() {
        let Some(newline) = rest.iter().position(|&byte| byte == b'\n') else {
            return Err((line_number, HeaderError::MissingNewline));
        };
        let line = &rest[..newline];
        rest = &rest[newline + 1..];

        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            return Err((line_number, HeaderError::MissingColon));
        };
        let name_bytes = &line[..colon];
        let mut value_bytes = &line[colon + 1..];
        if let Some(stripped) = value_bytes.strip_prefix(b" ") {
            value_bytes = stripped;
        }

        let name = std::str::from_utf8(name_bytes).map_err(|_| {
            (
                line_number,
                HeaderError::InvalidUtf8 {
                    part: HeaderPart::Name,
                },
            )
        })?;
        let value = std::str::from_utf8(value_bytes).map_err(|_| {
            (
                line_number,
                HeaderError::InvalidUtf8 {
                    part: HeaderPart::Value,
                },
            )
        })?;

        validate_name(name).map_err(|error| (line_number, error))?;
        validate_value(value).map_err(|error| (line_number, error))?;

        headers.push(Header {
            name: name.to_owned(),
            value: value.to_owned(),
        });
        line_number += 1;
    }

    Ok(Headers(headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Headers {
        Headers::from(vec![
            Header::new("Content-Type", "application/json"),
            Header::new("X-Test", "one"),
            Header::new("x-test", "two"),
        ])
    }

    #[test]
    fn round_trip_preserves_order_duplicates_and_case() {
        let headers = sample();
        let encoded = encode_headers(&headers).unwrap();
        assert_eq!(decode_headers(&encoded).unwrap(), headers);

        let decoded = decode_headers(&encoded).unwrap();
        assert_eq!(decoded.get("content-type"), Some("application/json"));
        assert_eq!(decoded.get("X-TEST"), Some("one"));
        assert_eq!(
            decoded.get_all("x-Test").collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert_eq!(decoded.len(), 3);
    }

    #[test]
    fn exact_layout() {
        let headers = Headers::from(vec![Header::new("a", "b")]);
        assert_eq!(&encode_headers(&headers).unwrap()[..], b"\0\0\0\x05a: b\n");
    }

    #[test]
    fn empty_headers() {
        let encoded = encode_headers(&Headers::new()).unwrap();
        assert_eq!(&encoded[..], b"\0\0\0\0");
        assert!(decode_headers(&encoded).unwrap().is_empty());
    }

    #[test]
    fn empty_value_and_optional_space() {
        let headers = decode_headers(b"\0\0\0\x03a:\n").unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name, "a");
        assert_eq!(headers[0].value, "");

        // One space after ':' is the delimiter; the second space belongs to
        // the value.
        let headers = decode_headers(b"\0\0\0\x06a:  b\n").unwrap();
        assert_eq!(headers[0].value, " b");

        // Leading spaces in a name are preserved verbatim.
        let headers = decode_headers(b"\0\0\0\x0aa:\n  b: c\n").unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].name, "a");
        assert_eq!(headers[1].name, "  b");
        assert_eq!(headers[1].value, "c");
    }

    #[test]
    fn preserves_extra_spaces_in_value() {
        let block = b"\0\0\0\x06a:  b\n";
        let headers = decode_headers(block).unwrap();
        assert_eq!(headers[0].value, " b");
    }

    #[test]
    fn encode_rejects_forbidden_name_bytes() {
        for byte in [b'\r', b'\n', 0] {
            let name = String::from_utf8(vec![b'x', byte, b'y']).unwrap();
            let headers = Headers::from(vec![Header::new(name, "v")]);
            let error = encode_headers(&headers).unwrap_err();
            assert_eq!(
                error,
                EncodeError::Header(HeaderError::ForbiddenByte {
                    part: HeaderPart::Name,
                    byte,
                })
            );
        }
    }

    #[test]
    fn encode_rejects_forbidden_value_bytes() {
        for byte in [b'\r', b'\n', 0] {
            let value = String::from_utf8(vec![b'a', byte, b'b']).unwrap();
            let headers = Headers::from(vec![Header::new("x", value)]);
            let error = encode_headers(&headers).unwrap_err();
            assert_eq!(
                error,
                EncodeError::Header(HeaderError::ForbiddenByte {
                    part: HeaderPart::Value,
                    byte,
                })
            );
        }
    }

    #[test]
    fn encode_rejects_empty_name_and_colon() {
        assert_eq!(
            encode_headers(&Headers::from(vec![Header::new("", "v")])).unwrap_err(),
            EncodeError::Header(HeaderError::EmptyName)
        );
        assert_eq!(
            encode_headers(&Headers::from(vec![Header::new("a:b", "v")])).unwrap_err(),
            EncodeError::Header(HeaderError::ColonInName)
        );
    }

    #[test]
    fn decode_rejects_malformed_lines() {
        assert_eq!(
            decode_headers(b"\0\0\0\x03abc").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::MissingNewline,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x03ab\n").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::MissingColon,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x01\n").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::MissingColon,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x04: v\n").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::EmptyName,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x06a: b\r\n").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::ForbiddenByte {
                    part: HeaderPart::Value,
                    byte: b'\r',
                },
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x06a: b\0\n").unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::ForbiddenByte {
                    part: HeaderPart::Value,
                    byte: 0,
                },
            }
        );
    }

    #[test]
    fn decode_rejects_invalid_utf8() {
        let error = decode_headers(b"\0\0\0\x05a: \xff\n").unwrap_err();
        assert_eq!(
            error,
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::InvalidUtf8 {
                    part: HeaderPart::Value,
                },
            }
        );

        let error = decode_headers(b"\0\0\0\x05\xff: v\n").unwrap_err();
        assert_eq!(
            error,
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::InvalidUtf8 {
                    part: HeaderPart::Name,
                },
            }
        );
    }

    #[test]
    fn decode_rejects_truncation_and_trailing_bytes() {
        assert_eq!(
            decode_headers(b"\0\0").unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 4,
                remaining: 2,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x06a: b\n").unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 6,
                remaining: 5,
            }
        );
        assert_eq!(
            decode_headers(b"\0\0\0\x05a: b\nx").unwrap_err(),
            DecodeError::TrailingBytes { remaining: 1 }
        );
        let (headers, remaining) = decode_headers_prefix(b"\0\0\0\x05a: b\nx").unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(remaining, b"x");
    }

    #[test]
    fn decoder_rejects_forbidden_name_bytes() {
        let error = decode_headers(b"\0\0\0\x05\r: v\n").unwrap_err();
        assert_eq!(
            error,
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::ForbiddenByte {
                    part: HeaderPart::Name,
                    byte: b'\r',
                },
            }
        );
    }
}
