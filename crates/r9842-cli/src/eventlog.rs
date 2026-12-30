//! JSONL event output.
//!
//! The sink must never block the request path, so [`EventLogger::emit`] only
//! enqueues into a bounded channel and counts what it had to drop. A dedicated
//! thread owns the writer and serializes each [`Event`] to one JSON object per
//! line.
//!
//! # Redaction
//!
//! Events carry no headers at all, so `Authorization`, cookies and tunnel
//! tokens cannot reach the log. Every field is written through
//! [`json_string`], which escapes control characters instead of emitting raw
//! bytes that would break the line format.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use r9842_client::Event;
use r9842_client::events::{EventSink, Record};
use tokio::sync::mpsc;

/// Events buffered before the sink starts dropping.
const CHANNEL_CAPACITY: usize = 4096;

/// Receives [`Event`]s from the request path and serializes them to JSONL.
pub struct EventLogger {
    sender: mpsc::Sender<Event>,
    dropped: Arc<AtomicU64>,
}

/// The writing side of the logger.
pub struct Writer {
    join: Option<std::thread::JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
}

impl EventLogger {
    /// Creates a logger and its writer.
    ///
    /// `path` of `None` writes to stdout; a file is created (or truncated).
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the log file cannot be created
    /// or the writer thread cannot be started.
    pub fn open(path: Option<&Path>) -> Result<(Arc<Self>, Writer), String> {
        let target: Box<dyn Write + Send> = match path {
            Some(path) => {
                let file = std::fs::File::create(path).map_err(|error| {
                    format!("cannot open event log {}: {error}", path.display())
                })?;
                Box::new(file)
            }
            None => Box::new(std::io::stdout()),
        };
        let (sender, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let join = std::thread::Builder::new()
            .name("r9842-events".to_owned())
            .spawn(move || write_loop(receiver, target))
            .map_err(|error| format!("cannot start the event writer thread: {error}"))?;
        let logger = Arc::new(Self {
            sender,
            dropped: Arc::clone(&dropped),
        });
        Ok((
            logger,
            Writer {
                join: Some(join),
                dropped,
            },
        ))
    }
}

impl EventSink for EventLogger {
    fn emit(&self, event: Event) {
        if self.sender.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Writer {
    /// Waits for the writer thread to flush and returns the dropped count.
    ///
    /// The channel closes once the client has dropped its sink; call this only
    /// after the client shut down. A panicking writer thread is not an error:
    /// the process is already exiting and the log is best effort.
    pub fn finish(mut self) -> u64 {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Drains the channel, writing and flushing one line per event.
fn write_loop(mut receiver: mpsc::Receiver<Event>, target: Box<dyn Write + Send>) {
    let mut out = io::BufWriter::new(target);
    while let Some(event) = receiver.blocking_recv() {
        if let Err(error) = write_event(&mut out, &event).and_then(|()| out.flush()) {
            eprintln!("r9842: event log write failed: {error}");
            return;
        }
    }
    let _ = out.flush();
}

/// Writes one event as a single JSON line.
///
/// Every line carries the same accounting keys (`request_id`, `method`, `path`,
/// `status`, `up_raw`, `up_wire`, `down_raw`, `down_wire`, `ms_total`,
/// `ms_upstream`, `route`, `err`). An event that cannot know a value writes
/// `null` instead of omitting the key, so a consumer can parse every line with
/// one schema and still tell "not yet observed" from zero.
fn write_event(out: &mut impl Write, event: &Event) -> io::Result<()> {
    match event {
        Event::Started {
            request_id,
            method,
            path,
            route,
        } => {
            write!(out, "{{\"event\":\"started\",\"request_id\":{request_id}")?;
            write!(out, ",\"method\":{}", json_string(method))?;
            write!(out, ",\"path\":{}", json_string(path))?;
            write!(out, ",\"route\":{}", json_string(route))?;
            null_fields(out, UNKNOWN_AT_START)?;
        }
        Event::Headed {
            request_id,
            status,
            encoding,
            ms_wire,
        } => {
            write!(out, "{{\"event\":\"headed\",\"request_id\":{request_id}")?;
            write!(out, ",\"status\":{status}")?;
            write!(out, ",\"encoding\":{}", json_string(encoding))?;
            write!(out, ",\"ms_wire\":{ms_wire}")?;
            null_fields(out, UNKNOWN_AT_HEAD)?;
        }
        Event::Bytes {
            request_id,
            down_raw,
            down_wire,
        } => {
            write!(out, "{{\"event\":\"bytes\",\"request_id\":{request_id}")?;
            write!(out, ",\"down_raw\":{down_raw}")?;
            write!(out, ",\"down_wire\":{down_wire}")?;
            null_fields(out, UNKNOWN_AT_CHUNK)?;
        }
        Event::Completed { record } => {
            write!(out, "{{\"event\":\"completed\"")?;
            write_record(out, record)?;
        }
        Event::Failed { record } => {
            write!(out, "{{\"event\":\"failed\"")?;
            write_record(out, record)?;
        }
        Event::Resumed {
            request_id,
            route,
            attempt,
            from,
            event_id,
        } => {
            write!(out, "{{\"event\":\"resumed\",\"request_id\":{request_id}")?;
            write!(out, ",\"route\":{}", json_string(route))?;
            write!(out, ",\"attempt\":{attempt}")?;
            write!(out, ",\"from\":{from}")?;
            write!(out, ",\"event_id\":{}", json_string(event_id))?;
            null_fields(out, UNKNOWN_AT_RESUME)?;
        }
        Event::DeltaMiss {
            request_id,
            attempt,
            will_reissue,
        } => {
            write!(
                out,
                "{{\"event\":\"delta_miss\",\"request_id\":{request_id}"
            )?;
            write!(out, ",\"attempt\":{attempt}")?;
            write!(out, ",\"will_reissue\":{will_reissue}")?;
            null_fields(out, UNKNOWN_AT_DELTA_MISS)?;
        }
        Event::RouteChanged {
            request_id,
            from,
            to,
            reason,
        } => {
            write!(
                out,
                "{{\"event\":\"route_changed\",\"request_id\":{request_id}"
            )?;
            write!(out, ",\"from\":{}", json_string(from))?;
            write!(out, ",\"to\":{}", json_string(to))?;
            write!(out, ",\"reason\":{}", json_string(reason))?;
            null_fields(out, UNKNOWN_AT_ROUTE_CHANGE)?;
        }
    }
    out.write_all(b"}\n")
}

/// Fields still unknown when a request is accepted.
const UNKNOWN_AT_START: &[&str] = &[
    "status",
    "up_raw",
    "up_wire",
    "down_raw",
    "down_wire",
    "ms_total",
    "ms_upstream",
    "err",
    "err_hint",
];

/// Fields still unknown when the response head arrives.
const UNKNOWN_AT_HEAD: &[&str] = &[
    "method",
    "path",
    "up_raw",
    "up_wire",
    "down_raw",
    "down_wire",
    "ms_total",
    "ms_upstream",
    "route",
    "err",
    "err_hint",
];

/// Fields still unknown while the body streams (or after a route switch).
const UNKNOWN_AT_CHUNK: &[&str] = &[
    "method",
    "path",
    "status",
    "up_raw",
    "up_wire",
    "ms_total",
    "ms_upstream",
    "route",
    "err",
    "err_hint",
];

/// Fields still unknown at a resume/miss bookkeeping event.
const UNKNOWN_AT_RESUME: &[&str] = &[
    "method",
    "path",
    "status",
    "up_raw",
    "up_wire",
    "down_raw",
    "down_wire",
    "ms_total",
    "ms_upstream",
    "err",
    "err_hint",
];

/// Fields still unknown at a `DELTA_MISS` event (it names no route).
const UNKNOWN_AT_DELTA_MISS: &[&str] = &[
    "method",
    "path",
    "status",
    "up_raw",
    "up_wire",
    "down_raw",
    "down_wire",
    "ms_total",
    "ms_upstream",
    "route",
    "err",
    "err_hint",
];

/// Fields still unknown when only the route identity changes.
const UNKNOWN_AT_ROUTE_CHANGE: &[&str] = &[
    "method",
    "path",
    "status",
    "up_raw",
    "up_wire",
    "down_raw",
    "down_wire",
    "ms_total",
    "ms_upstream",
    "route",
    "err",
    "err_hint",
];

/// Writes `"name":null` for each absent accounting key.
fn null_fields(out: &mut impl Write, names: &[&str]) -> io::Result<()> {
    for name in names {
        write!(out, ",\"{name}\":null")?;
    }
    Ok(())
}

/// Appends the fields of a per-request record.
fn write_record(out: &mut impl Write, record: &Record) -> io::Result<()> {
    write!(out, ",\"request_id\":{}", record.request_id)?;
    write!(out, ",\"time_ms\":{}", record.time_ms)?;
    write!(out, ",\"method\":{}", json_string(&record.method))?;
    write!(out, ",\"path\":{}", json_string(&record.path))?;
    write!(out, ",\"status\":{}", record.status)?;
    write!(
        out,
        ",\"request_encoding\":{}",
        json_string(record.request_encoding)
    )?;
    write!(
        out,
        ",\"response_encoding\":{}",
        json_string(record.response_encoding)
    )?;
    write!(out, ",\"up_raw\":{}", record.up_raw)?;
    write!(out, ",\"delta_reused_bytes\":{}", record.delta_reused_bytes)?;
    write!(out, ",\"up_wire\":{}", record.up_wire)?;
    write!(out, ",\"down_raw\":{}", record.down_raw)?;
    write!(out, ",\"down_wire\":{}", record.down_wire)?;
    write!(out, ",\"ms_total\":{}", record.ms_total)?;
    write!(out, ",\"ms_encode\":{}", record.ms_encode)?;
    write!(out, ",\"ms_wire\":{}", record.ms_wire)?;
    write!(out, ",\"ms_decode\":{}", record.ms_decode)?;
    write!(out, ",\"ms_upstream\":{}", record.ms_upstream)?;
    write!(out, ",\"route\":{}", json_string(&record.route))?;
    write!(out, ",\"transport\":{}", json_string(record.transport))?;
    write!(out, ",\"err\":{}", json_string(&record.err))?;
    write!(out, ",\"err_hint\":{}", json_string(&record.err_hint))
}

/// Quotes `value` as a JSON string.
///
/// Control characters use their short escapes where JSON defines them and
/// `\u00XX` otherwise; non-ASCII text is written as-is.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(event: Event) -> String {
        let mut buffer = Vec::new();
        write_event(&mut buffer, &event).expect("event renders");
        String::from_utf8(buffer).expect("utf-8 output")
    }

    fn record() -> Record {
        Record {
            request_id: 7,
            time_ms: 1,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            status: 200,
            request_encoding: "identity",
            response_encoding: "identity",
            up_raw: 2,
            delta_reused_bytes: 0,
            up_wire: 22,
            down_raw: 5,
            down_wire: 23,
            ms_total: 12,
            ms_encode: 0,
            ms_connect: 0,
            ms_send: 1,
            ms_head_wait: 4,
            ms_download: 6,
            ms_wire: 11,
            ms_decode: 0,
            ms_upstream: 10,
            route: "default".to_owned(),
            transport: "tcp",
            err: String::new(),
            err_hint: String::new(),
        }
    }

    #[test]
    fn completed_records_carry_the_required_fields() {
        let line = render(Event::Completed { record: record() });
        for field in [
            "\"event\":\"completed\"",
            "\"request_id\":7",
            "\"method\":\"POST\"",
            "\"path\":\"/v1/messages\"",
            "\"status\":200",
            "\"up_raw\":2",
            "\"up_wire\":22",
            "\"down_raw\":5",
            "\"down_wire\":23",
            "\"ms_total\":12",
            "\"ms_upstream\":10",
            "\"route\":\"default\"",
            "\"err\":\"\"",
        ] {
            assert!(line.contains(field), "missing {field} in {line}");
        }
        assert!(line.ends_with("}\n"));
    }

    #[test]
    fn every_line_carries_the_required_schema() {
        // The spec's key set, independent of which event is being written.
        let required = [
            "request_id",
            "method",
            "path",
            "status",
            "up_raw",
            "up_wire",
            "down_raw",
            "down_wire",
            "ms_total",
            "ms_upstream",
            "route",
            "err",
            // The long explanation a failure can carry (a proxy path's
            // multi-cause hint). A consumer that reads only `err` gets the
            // observation; the diagnostics that need the rest read this.
            "err_hint",
        ];
        let mut lines = Vec::new();
        let mut record = record();
        for event in [
            Event::Started {
                request_id: 1,
                method: "GET".to_owned(),
                path: "/".to_owned(),
                route: "default".to_owned(),
            },
            Event::Headed {
                request_id: 1,
                status: 204,
                encoding: "identity",
                ms_wire: 3,
            },
            Event::Bytes {
                request_id: 1,
                down_raw: 4,
                down_wire: 5,
            },
            Event::Resumed {
                request_id: 1,
                route: "default".to_owned(),
                attempt: 1,
                from: 6,
                event_id: "e-1".to_owned(),
            },
            Event::DeltaMiss {
                request_id: 1,
                attempt: 1,
                will_reissue: true,
            },
            Event::RouteChanged {
                request_id: 1,
                from: "a".to_owned(),
                to: "b".to_owned(),
                reason: "down-weighted".to_owned(),
            },
        ] {
            lines.push(render(event));
        }
        record.err = "boom".to_owned();
        lines.push(render(Event::Failed { record }));
        for line in &lines {
            for key in required {
                assert!(
                    line.contains(&format!("\"{key}\":")),
                    "missing key {key} in {line}"
                );
            }
            assert_eq!(line.lines().count(), 1, "one line per event: {line}");
        }
    }

    #[test]
    fn strings_are_escaped() {
        let value = "a\"b\\c\nd\u{1}";
        assert_eq!(json_string(value), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }

    /// A `SessionError::ProxyTunnel`'s `Display` is `message\nhint`, so a
    /// record's `err` (or `err_hint`) can carry a newline. A raw newline in
    /// the JSON string would split one event across two lines and break every
    /// line-oriented consumer of `events.jsonl` (#23).
    ///
    /// `json_string` escapes it as `\n`, and the whole event stays **one**
    /// line — no line before the terminator — with the two paragraphs still
    /// recoverable by a JSON parse.
    #[test]
    fn a_two_paragraph_proxy_failure_keeps_one_jsonl_line() {
        let mut record = record();
        record.err = "proxy CONNECT to 198.51.100.10:28443 succeeded, but no TLS handshake \
                      followed (TLS handshake timed out after 5s)"
            .to_owned();
        record.err_hint = "CONNECT 200 only says the proxy accepted the request; it does not \
                           prove the flow reached the target.\r\nCheck in this order: …\n"
            .to_owned();
        let line = render(Event::Failed { record });
        // Exactly one newline: the one `write_event` ends the line with.
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(line.contains("\\n"), "the newline is escaped: {line:?}");
        assert!(line.contains("\\r\\n"), "so is a CRLF: {line:?}");
        assert!(
            !line.trim_end_matches('\n').contains('\n'),
            "no raw newline before the terminator: {line:?}"
        );
        assert!(line.contains("\"err_hint\":\""), "{line:?}");
    }

    #[test]
    fn every_event_variant_renders_one_line() {
        let events = [
            Event::Started {
                request_id: 1,
                method: "GET".to_owned(),
                path: "/".to_owned(),
                route: "default".to_owned(),
            },
            Event::Headed {
                request_id: 1,
                status: 204,
                encoding: "identity",
                ms_wire: 3,
            },
            Event::Bytes {
                request_id: 1,
                down_raw: 4,
                down_wire: 5,
            },
            Event::Failed {
                record: Record {
                    err: "boom".to_owned(),
                    ..record()
                },
            },
            Event::Resumed {
                request_id: 1,
                route: "default".to_owned(),
                attempt: 1,
                from: 6,
                event_id: "e-1".to_owned(),
            },
            Event::DeltaMiss {
                request_id: 1,
                attempt: 1,
                will_reissue: true,
            },
            Event::RouteChanged {
                request_id: 1,
                from: "a".to_owned(),
                to: "b".to_owned(),
                reason: "down-weighted".to_owned(),
            },
        ];
        for event in events {
            let line = render(event);
            assert_eq!(line.lines().count(), 1, "one line: {line}");
            assert!(line.ends_with("}\n"));
        }
    }

    #[test]
    fn sink_drops_instead_of_blocking() {
        let (sender, mut receiver) = mpsc::channel(1);
        let logger = EventLogger {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        let event = || Event::Started {
            request_id: 1,
            method: "GET".to_owned(),
            path: "/".to_owned(),
            route: "default".to_owned(),
        };
        logger.emit(event());
        logger.emit(event());
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
        assert_eq!(logger.dropped.load(Ordering::Relaxed), 1);
    }
}
