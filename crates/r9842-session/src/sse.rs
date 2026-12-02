//! SSE `id:` field tracking.
//!
//! Response plaintext is scanned line by line for `id:` fields. Per
//! `docs/wire-v3.md` §9 the client resumes at the plaintext byte offset and may
//! refine it with the last SSE event id, so the last value wins: a multi-line
//! event that repeats `id` keeps the final one, and a later event replaces it.
//!
//! The value is everything after `id:` up to the line end, with one optional
//! leading SP stripped and a trailing CR removed. Lines are split on `\n`;
//! scanning state survives chunk boundaries. Lines longer than
//! [`MAX_TRACKED_LINE`] bytes are ignored (they cannot be a meaningful event
//! id), which bounds memory on pathological input.

/// Longest line whose `id:` field is still tracked.
const MAX_TRACKED_LINE: usize = 4096;

/// Incremental `id:` scanner.
#[derive(Debug, Default)]
pub(crate) struct SseIdScanner {
    partial: Vec<u8>,
    overflow: bool,
    last: String,
}

impl SseIdScanner {
    /// Feeds plaintext bytes to the scanner.
    pub(crate) fn scan(&mut self, data: &[u8]) {
        let mut rest = data;
        while !rest.is_empty() {
            match rest.iter().position(|&byte| byte == b'\n') {
                Some(index) => {
                    let segment = &rest[..index];
                    if self.partial.is_empty() && !self.overflow {
                        self.observe_line(segment);
                    } else {
                        self.append(segment);
                        if self.overflow {
                            self.partial.clear();
                        } else {
                            let line = std::mem::take(&mut self.partial);
                            self.observe_line(&line);
                        }
                        self.overflow = false;
                    }
                    rest = &rest[index + 1..];
                }
                None => {
                    self.append(rest);
                    rest = &[];
                }
            }
        }
    }

    /// Last `id:` value observed, empty when none.
    pub(crate) fn last(&self) -> &str {
        &self.last
    }

    /// Treats the buffered partial line as terminated (stream ended).
    ///
    /// An SSE event may be cut by the end of the body, so a trailing
    /// `id: value` without a final newline still counts as the last field.
    pub(crate) fn finish(&mut self) {
        if !self.partial.is_empty() && !self.overflow {
            let line = std::mem::take(&mut self.partial);
            self.observe_line(&line);
        }
        self.partial.clear();
        self.overflow = false;
    }

    fn append(&mut self, segment: &[u8]) {
        if self.overflow {
            return;
        }
        if self.partial.len() + segment.len() > MAX_TRACKED_LINE {
            self.overflow = true;
            self.partial.clear();
            return;
        }
        self.partial.extend_from_slice(segment);
    }

    fn observe_line(&mut self, line: &[u8]) {
        let line = match line.strip_suffix(b"\r") {
            Some(line) => line,
            None => line,
        };
        let Some(value) = line.strip_prefix(b"id:") else {
            return;
        };
        let value = match value.strip_prefix(b" ") {
            Some(value) => value,
            None => value,
        };
        self.last = String::from_utf8_lossy(value).into_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_id_wins_across_events() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"id: 1\ndata: a\n\nid: 2\ndata: b\n\n");
        assert_eq!(scanner.last(), "2");
    }

    #[test]
    fn multi_line_event_keeps_final_id() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"id: 7\ndata: x\nid: 8\nevent: message\n\n");
        assert_eq!(scanner.last(), "8");
    }

    #[test]
    fn id_split_across_chunks() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"da");
        scanner.scan(b"ta: x\nid: 12");
        scanner.scan(b"34\n");
        assert_eq!(scanner.last(), "1234");
    }

    #[test]
    fn non_leading_and_prefixed_fields_are_ignored() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"data: id: 1\nuserid: 2\n id: 3\n");
        assert_eq!(scanner.last(), "");
    }

    #[test]
    fn crlf_and_empty_value() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"id: 5\r\n\r\n");
        assert_eq!(scanner.last(), "5");
        scanner.scan(b"id:\n");
        assert_eq!(scanner.last(), "");
    }

    #[test]
    fn trailing_id_without_newline_counts() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"data: last\nid: 55");
        assert_eq!(scanner.last(), "");
        scanner.finish();
        assert_eq!(scanner.last(), "55");
    }

    #[test]
    fn overlong_line_is_ignored() {
        let mut scanner = SseIdScanner::default();
        scanner.scan(b"data: ");
        scanner.scan(&vec![b'x'; MAX_TRACKED_LINE + 1]);
        // End the overlong line first; the next line is scanned normally.
        scanner.scan(b"\nid: 9\n");
        assert_eq!(scanner.last(), "9");
    }
}
