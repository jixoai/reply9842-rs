//! Origin-form request-target handling.
//!
//! `docs/wire-v3.md` §4.3 requires `path` to be origin-form: it starts with
//! `/` and contains no SP, HTAB, CR, LF, other C0 control, DEL or `#`.
//! Absolute-form, authority-form and `*` are invalid and must be rejected
//! before any tunnel work.
//!
//! Local HTTP/1.1 clients normally send origin-form; a client configured to
//! talk to us as an HTTP proxy sends absolute-form, which is exactly the
//! smuggling vector v3 wants closed.

use std::fmt;

/// A raw request target exactly as the client sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target(String);

impl Target {
    /// Wraps an unchecked target string.
    ///
    /// Callers should treat this as untrusted input; origin-form and wire
    /// syntax are checked by [`Target::is_origin_form`] and
    /// [`crate::normalize::Normalizer::normalize`].
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        Self(raw.to_owned())
    }

    /// The target as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the target is origin-form (`/path[?query]`).
    ///
    /// Rejects absolute-form (`http://host/path`), authority-form
    /// (`host:port`), asterisk-form (`*`) and any target with control
    /// characters or a fragment.
    #[must_use]
    pub fn is_origin_form(&self) -> bool {
        let bytes = self.0.as_bytes();
        let Some(&first) = bytes.first() else {
            return false;
        };
        if first != b'/' {
            return false;
        }
        bytes
            .iter()
            .all(|&byte| byte > 0x20 && byte != 0x7f && byte != b'#')
    }

    /// Whether the path matches `prefix` on a segment boundary.
    ///
    /// `/v1/messages` matches `/v1/messages` and `/v1/messages/foo`, but not
    /// `/v1/messagesX`; a trailing `*` in `prefix` is accepted as an explicit
    /// wildcard.
    #[must_use]
    pub fn path_starts_with(&self, prefix: &str) -> bool {
        let path = self
            .0
            .split_once('?')
            .map(|(path, _)| path)
            .unwrap_or(&self.0);
        if let Some(prefix) = prefix.strip_suffix('*') {
            return path.starts_with(prefix);
        }
        if !path.starts_with(prefix) {
            return false;
        }
        match path.as_bytes().get(prefix.len()) {
            None | Some(b'/') => true,
            Some(b'?') => true,
            Some(_) => false,
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_origin_form_with_query() {
        for target in ["/", "/v1/messages", "/v1/messages?beta=true", "/a%20b"] {
            assert!(Target::parse(target).is_origin_form(), "{target}");
        }
    }

    #[test]
    fn rejects_non_origin_forms() {
        for target in [
            "",
            "http://example.com/x",
            "https://example.com",
            "example.com:443",
            "*",
            "/a b",
            "/a#frag",
            "/a\r\nX: y",
            "/a\tb",
        ] {
            assert!(!Target::parse(target).is_origin_form(), "{target:?}");
        }
    }

    #[test]
    fn path_prefix_ignores_query() {
        let target = Target::parse("/v1/messages?stream=true");
        assert!(target.path_starts_with("/v1/messages"));
        assert!(!Target::parse("/v1/messagesX").path_starts_with("/v1/messages"));
    }
}
