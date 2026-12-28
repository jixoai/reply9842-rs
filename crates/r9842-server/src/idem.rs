//! Disk-backed idempotency region.
//!
//! # Why this exists
//!
//! A retained response is what lets a client resume an interrupted stream and
//! what lets a repeated idempotency key replay instead of re-hitting the
//! upstream. Keeping that only in memory means a restart loses every in-flight
//! exchange: on a blue-green handover the new process has no record that the
//! old one was halfway through an upstream call.
//!
//! The Go server solved this with `spool/idem/` (247 MB, 8000 keys, `.dat` plus
//! a `.meta` sidecar re-indexed by `hydrate` at startup). This module is the
//! Rust equivalent, with its **own** on-disk format — deliberately not
//! byte-compatible with Go:
//!
//! * the sidecar fields only cover what this server actually reads back
//! * the body is always plaintext (Go stores a zstd stream when compression is
//!   on; Rust's 512 MiB budget makes that saving unnecessary)
//! * header order and repeats are preserved (a `Vec` of pairs, not a map)
//!
//! Compatibility would only have bought "one spool directory serves both
//! implementations". That is cheaper to get by giving each deployment its own
//! directory: the region is a cache, so discarding it costs one extra upstream
//! call, not data.
//!
//! # Layout
//!
//! ```text
//! <idem_dir>/
//!   <blake3-hex>.body    plaintext response body
//!   <blake3-hex>.meta    JSON metadata (see [`Meta`])
//! ```
//!
//! # Locking
//!
//! One `Mutex` guards the in-memory index only. Every filesystem operation
//! (write, read, unlink) happens **outside** it. This is the invariant that
//! cost the Go server three production incidents: a lock held across `read`,
//! `rename` or `remove_file` serialises every request behind one slow syscall.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use std::sync::atomic::Ordering as AtomicOrdering;
#[cfg(test)]
use std::time::{Duration, Instant};

/// A stand-in for slow IO, in milliseconds, for the lock-discipline test.
///
/// Timing real disk reads cannot separate "lock held across IO" from "the
/// disk was busy": a cached 16 KiB read is far too fast to measure, and a
/// busy volume produces false reds. The first version of the test did exactly
/// that, and a deliberate mutation that moved the read *inside* the lock
/// still passed — so it proved nothing either way. This lets the test inject
/// a delay of a known length where real IO happens; the delay is then either
/// inside the lock or outside it, and the assertion can tell which.
#[cfg(test)]
static IO_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
pub fn set_io_delay(ms: u64) {
    IO_DELAY_MS.store(ms, AtomicOrdering::Relaxed);
}

/// Waits out the injected IO delay, if the test set one. A no-op otherwise.
fn io_delay() {
    #[cfg(test)]
    {
        let ms = IO_DELAY_MS.load(AtomicOrdering::Relaxed);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}

/// Marker file identifying a directory this module owns.
const FORMAT_FILE: &str = "format";
const FORMAT_MARKER: &[u8] = b"r9842-server-idem/1";

/// Extension of the body file.
const BODY_EXT: &str = "body";
/// Extension of the metadata sidecar.
const META_EXT: &str = "meta";
/// Extension of an in-progress spool file, never indexed.
const PART_EXT: &str = "part";

/// Metadata stored beside every body.
///
/// Hand-rolled JSON (see [`Meta::encode`]) instead of a serde dependency: the
/// shape is fixed, six fields, and the project has no serde in its tree yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    /// The idempotency key, hex-encoded (32 bytes → 64 chars).
    pub idem_key: String,
    /// Upstream status.
    pub status: u16,
    /// Response headers, in order, duplicates preserved.
    pub headers: Vec<(String, String)>,
    /// Plaintext body length.
    pub body_len: u64,
    /// Whether the upstream finished the response.
    pub final_: bool,
    /// Creation time, unix seconds; eviction order.
    pub created_at: u64,
}

impl Meta {
    /// Serialises to the sidecar JSON.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::with_capacity(160);
        out.push('{');
        out.push_str("\"idem_key\":");
        push_json_string(&mut out, &self.idem_key);
        out.push_str(&format!(",\"status\":{}", self.status));
        out.push_str(",\"headers\":[");
        for (index, (name, value)) in self.headers.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push('[');
            push_json_string(&mut out, name);
            out.push(',');
            push_json_string(&mut out, value);
            out.push(']');
        }
        out.push(']');
        out.push_str(&format!(",\"body_len\":{}", self.body_len));
        out.push_str(&format!(",\"final\":{}", self.final_));
        out.push_str(&format!(",\"created_at\":{}}}", self.created_at));
        out
    }

    /// Parses a sidecar. Returns `None` when the text is not a well-formed
    /// [`Meta`] — a damaged sidecar cannot describe a response, so the caller
    /// deletes the pair rather than guessing.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        let idem_key = extract_string(text, "idem_key")?;
        let status = extract_number(text, "status")? as u16;
        let body_len = extract_number(text, "body_len")?;
        let created_at = extract_number(text, "created_at")?;
        let final_ = extract_bool(text, "final")?;
        let headers = extract_headers(text)?;
        Some(Self {
            idem_key,
            status,
            headers,
            body_len,
            final_,
            created_at,
        })
    }
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Reads `"<key>":"<value>"` and unescapes the value.
fn extract_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = text.find(&needle)? + needle.len();
    let mut out = String::new();
    let mut chars = text[start..].chars();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => {
                let escaped = chars.next()?;
                out.push(match escaped {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    other => other,
                });
            }
            c => out.push(c),
        }
    }
}

/// Reads `"<key>":<number>`.
fn extract_number(text: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = text.find(&needle)? + needle.len();
    let digits: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Reads `"<key>":true|false`.
fn extract_bool(text: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\":");
    let start = text.find(&needle)? + needle.len();
    if text[start..].starts_with("true") {
        Some(true)
    } else if text[start..].starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Reads `"headers":[[a,b],[c,d]]`.
fn extract_headers(text: &str) -> Option<Vec<(String, String)>> {
    let needle = "\"headers\":[";
    let start = text.find(needle)? + needle.len();
    let mut pairs = Vec::new();
    let mut rest = &text[start..];
    loop {
        if rest.starts_with(']') {
            return Some(pairs);
        }
        if !rest.starts_with('[') {
            return None;
        }
        rest = &rest[1..];
        let name = read_json_string(rest)?;
        rest = &rest[name.1..];
        if !rest.starts_with(',') {
            return None;
        }
        rest = &rest[1..];
        let value = read_json_string(rest)?;
        rest = &rest[value.1..];
        if !rest.starts_with(']') {
            return None;
        }
        rest = &rest[1..];
        pairs.push((name.0, value.0));
        if rest.starts_with(',') {
            rest = &rest[1..];
        }
    }
}

/// Reads one JSON string, returning the decoded text and consumed bytes.
///
/// Escapes are decoded here rather than kept literal: a header value may
/// contain a quote or a newline, and leaving the backslash in place would make
/// `\"` terminate the string early and corrupt every following header.
fn read_json_string(text: &str) -> Option<(String, usize)> {
    if !text.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut consumed = 1;
    let mut chars = text[1..].chars();
    loop {
        let ch = chars.next()?;
        consumed += ch.len_utf8();
        match ch {
            '"' => return Some((out, consumed)),
            '\\' => {
                let escaped = chars.next()?;
                consumed += escaped.len_utf8();
                out.push(match escaped {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        consumed += hex.len();
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    other => other,
                });
            }
            c => out.push(c),
        }
    }
}

/// One indexed entry.
///
/// The key lives only in the map (`Inner::entries`) and in `meta.idem_key`;
/// a separate copy on the entry was never read. Two homes for the same value
/// invite them drifting apart.
#[derive(Debug)]
struct Entry {
    meta: Meta,
    body_path: PathBuf,
    meta_path: PathBuf,
}

struct Inner {
    entries: HashMap<[u8; 32], Arc<Entry>>,
    used_bytes: u64,
}

/// Disk-backed idempotency region with an in-memory index.
pub struct IdemStore {
    dir: PathBuf,
    budget_bytes: u64,
    inner: Mutex<Inner>,
    /// Distinguishes concurrently spooled bodies that share an idempotency key.
    part_generation: std::sync::atomic::AtomicU64,
}

impl IdemStore {
    /// Opens (or creates) `dir` and re-indexes the bodies already on disk.
    ///
    /// Damaged pairs (missing or unparsable `.meta`, or a body length that
    /// disagrees with the sidecar) are deleted: a record without usable
    /// metadata cannot reconstruct a response and would otherwise occupy the
    /// budget forever.
    ///
    /// # Errors
    ///
    /// Returns an IO error when the directory cannot be created, read, or the
    /// format marker cannot be written.
    pub fn open(dir: PathBuf, budget_bytes: u64) -> io::Result<Self> {
        ensure_directory(&dir)?;
        let marker = dir.join(FORMAT_FILE);
        let marker_ok = fs::read(&marker).is_ok_and(|bytes| bytes.as_slice() == FORMAT_MARKER);
        if !marker_ok {
            wipe_own_files(&dir)?;
            write_private(&marker, FORMAT_MARKER)?;
        }
        // A `.part` is a body some *previous* process was still writing. It
        // cannot be resumed (no sidecar) and it is charged to nobody, so it is
        // reclaimed here rather than left to occupy disk until the TTL of a
        // process that no longer exists. This is housekeeping before the
        // listener is open, so it is bounded by what the directory holds.
        remove_parts(&dir)?;
        let (entries, used_bytes) = rebuild_index(&dir, budget_bytes)?;
        Ok(Self {
            dir,
            budget_bytes,
            inner: Mutex::new(Inner {
                entries,
                used_bytes,
            }),
            part_generation: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Number of retained entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner().entries.len()
    }

    /// Returns `true` when nothing is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes accounted by the index.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.inner().used_bytes
    }

    /// Stores `body` under `meta.idem_key`.
    ///
    /// The index is updated before the disk write so a concurrent read sees the
    /// entry; a failed write rolls the entry back. Eviction happens afterwards,
    /// with the unlinks outside the lock.
    pub fn put(&self, meta: Meta, body: &[u8]) -> io::Result<()> {
        let chunks = [bytes::Bytes::copy_from_slice(body)];
        self.put_chunks(meta, &chunks)
    }

    /// Stores a body held as a list of immutable chunks, without joining them.
    ///
    /// The body is written chunk by chunk into the temporary file, so the
    /// caller's `Bytes` handles are shared rather than copied into one
    /// contiguous `Vec`. For a `RESUME` retention of an 8 MiB response this
    /// removes a second 8 MiB allocation on the pump task at exactly the moment
    /// the response ended — the peak the maintainer's "immutable content belongs on
    /// disk, streamed" rule is about.
    ///
    /// Concatenating first would also be correct; streaming is chosen because
    /// the chunks already exist and only their bytes are needed on disk.
    pub fn put_chunks(&self, meta: Meta, chunks: &[bytes::Bytes]) -> io::Result<()> {
        let Some(idem_key) = parse_key_hex(&meta.idem_key) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "idem_key must be 64 hex characters",
            ));
        };
        let entry = Arc::new(Entry {
            body_path: self.dir.join(format!("{}.{BODY_EXT}", meta.idem_key)),
            meta_path: self.dir.join(format!("{}.{META_EXT}", meta.idem_key)),
            meta,
        });

        // Accounting: replacing an existing key releases its bytes.
        let previous = {
            let mut guard = self.inner();
            let previous = guard.entries.insert(idem_key, Arc::clone(&entry));
            if let Some(old) = previous.as_ref() {
                guard.used_bytes = guard.used_bytes.saturating_sub(old.meta.body_len);
            }
            guard.used_bytes = guard.used_bytes.saturating_add(entry.meta.body_len);
            previous
        };
        if let Some(old) = previous {
            // The old body is being replaced by a new one under the same name;
            // nothing to unlink, the rename below overwrites it.
            let _ = old;
        }

        io_delay();
        if let Err(error) = write_chunks_atomic(&entry.body_path, chunks)
            .and_then(|()| write_atomic(&entry.meta_path, entry.meta.encode().as_bytes()))
        {
            // Roll back so a later `put` retries instead of pointing at files
            // that were never written.
            let mut guard = self.inner();
            if let Some(removed) = guard.entries.remove(&idem_key) {
                guard.used_bytes = guard.used_bytes.saturating_sub(removed.meta.body_len);
            }
            return Err(error);
        }

        self.evict_to_budget();
        Ok(())
    }

    /// Reads the body for `idem_key`, if retained.
    ///
    /// The read happens outside the lock. A body whose length disagrees with
    /// the sidecar is dropped and reported as missing: a truncated body cannot
    /// replay a response.
    #[must_use]
    pub fn get(&self, idem_key: &[u8; 32]) -> Option<(Meta, Vec<u8>)> {
        let entry = {
            let guard = self.inner();
            Arc::clone(guard.entries.get(idem_key)?)
        };
        io_delay();
        let Ok(body) = fs::read(&entry.body_path) else {
            self.remove(idem_key);
            return None;
        };
        if body.len() as u64 != entry.meta.body_len {
            self.remove(idem_key);
            return None;
        }
        Some((entry.meta.clone(), body))
    }

    /// Metadata for `idem_key`, without reading the body.
    #[must_use]
    pub fn meta(&self, idem_key: &[u8; 32]) -> Option<Meta> {
        let guard = self.inner();
        guard.entries.get(idem_key).map(|entry| entry.meta.clone())
    }

    /// Drops an entry: index first (under the lock), then unlink outside it.
    pub fn remove(&self, idem_key: &[u8; 32]) {
        let removed = {
            let mut guard = self.inner();
            let Some(entry) = guard.entries.remove(idem_key) else {
                return;
            };
            guard.used_bytes = guard.used_bytes.saturating_sub(entry.meta.body_len);
            entry
        };
        let _ = fs::remove_file(&removed.body_path);
        io_delay();
        let _ = fs::remove_file(&removed.meta_path);
    }

    /// Evicts the oldest entries until the budget holds.
    ///
    /// Victims are collected under the lock and unlinked outside it.
    fn evict_to_budget(&self) {
        if self.budget_bytes == 0 || self.bytes() <= self.budget_bytes {
            return;
        }
        let victims = {
            let mut guard = self.inner();
            let mut victims = Vec::new();
            while guard.used_bytes > self.budget_bytes {
                let Some((key, entry)) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.meta.created_at)
                    .map(|(key, entry)| (*key, Arc::clone(entry)))
                else {
                    break;
                };
                guard.entries.remove(&key);
                guard.used_bytes = guard.used_bytes.saturating_sub(entry.meta.body_len);
                victims.push(entry);
            }
            victims
        };
        for victim in victims {
            io_delay();
            let _ = fs::remove_file(&victim.body_path);
            let _ = fs::remove_file(&victim.meta_path);
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long acquiring the index lock takes, reading nothing.
    ///
    /// `get()` cannot measure lock contention: it takes the lock, releases
    /// it, then does a `fs::read` outside the lock. Its elapsed time includes
    /// that read, so one slow read on a busy or network-mounted disk looks
    /// exactly like a lock held across IO — which is how this bound produced
    /// a false 62 ms red once. This accessor takes and releases the lock and
    /// does nothing else, so the assertion measures what it claims to.
    #[cfg(test)]
    pub fn lock_wait(&self) -> Duration {
        let start = Instant::now();
        drop(self.inner());
        start.elapsed()
    }

    /// Path of `idem_key`'s body, for tests and diagnostics.
    #[must_use]
    pub fn body_path(&self, idem_key: &[u8; 32]) -> PathBuf {
        self.dir.join(format!("{}.{BODY_EXT}", hex(idem_key)))
    }

    /// Creates the in-progress file a spooled response is written into.
    ///
    /// The name carries a *generation* (`<hex>.<n>.part`) rather than being
    /// derived from the key alone. Two requests can share one idempotency key —
    /// a retry of an interrupted request is exactly that — and each writes its
    /// own body while it streams. A key-only name would make the second request
    /// truncate the first request's live file, which is a response delivered
    /// from bytes that were never this request's.
    ///
    /// The generation is a counter, so the name is unique among live spools and
    /// still recognisable as garbage after a crash (the startup scan removes
    /// every `*.part`, since only a process that owns the file can complete it).
    ///
    /// # Errors
    ///
    /// Returns the IO error when the file cannot be created. The caller
    /// degrades to memory retention rather than failing the request.
    pub(crate) fn create_part(&self, idem_key: &[u8; 32]) -> io::Result<crate::spill::SpillFile> {
        let generation = self.part_generation.fetch_add(1, Ordering::Relaxed);
        let path = self
            .dir
            .join(format!("{}.{generation}.{PART_EXT}", hex(idem_key)));
        crate::spill::create_part(path)
    }

    /// Commits a spooled body: renames it to `.body` and writes its sidecar.
    ///
    /// This is what makes a `RESUME` survive a restart, and it is also the
    /// only moment a retained body is charged to the region's own budget
    /// (`resume_budget_bytes` bounds in-flight retention; a completed body is
    /// this store's, exactly like an idempotent replay entry).
    ///
    /// Order: index first (under the lock), then rename, then sidecar, then
    /// eviction — every filesystem call outside the lock
    /// (`docs/concurrency-invariants.md` I1). A failed rename rolls the index
    /// entry back so a later attempt is not left pointing at a file that is
    /// not there.
    ///
    /// # Errors
    ///
    /// Returns the IO error when the rename or the sidecar cannot be written.
    /// A caller may ignore it: the response was already delivered, so a failed
    /// commit costs one resume, never correctness.
    pub(crate) fn commit_part(
        &self,
        meta: Meta,
        spill: &crate::spill::SpillFile,
    ) -> io::Result<()> {
        let Some(idem_key) = parse_key_hex(&meta.idem_key) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "idem_key must be 64 hex characters",
            ));
        };
        let body_path = self.body_path(&idem_key);
        let meta_path = self.meta_path(&idem_key);

        let entry = Arc::new(Entry {
            meta: Meta {
                // The account is per key: the committed file is the whole body.
                body_len: spill.len(),
                ..meta
            },
            body_path: body_path.clone(),
            meta_path,
        });

        io_delay();
        let from = spill.path();
        // Rename before the index insert: a body that cannot be renamed has
        // nothing to index, and failing here leaves no entry behind.
        if let Err(error) = fs::rename(&from, &body_path) {
            let _ = fs::remove_file(&from);
            return Err(error);
        }
        spill.set_path(body_path.clone());
        spill.mark_committed();
        if let Err(error) = write_atomic(&entry.meta_path, entry.meta.encode().as_bytes()) {
            let _ = fs::remove_file(&body_path);
            return Err(error);
        }

        let previous = {
            let mut guard = self.inner();
            let previous = guard.entries.insert(idem_key, Arc::clone(&entry));
            if let Some(old) = previous.as_ref() {
                guard.used_bytes = guard.used_bytes.saturating_sub(old.meta.body_len);
            }
            guard.used_bytes = guard.used_bytes.saturating_add(entry.meta.body_len);
            previous
        };
        // The replaced entry's files are gone: the rename above already
        // overwrote the body under the key-only name, and the sidecar has
        // been overwritten in place.
        if let Some(old) = previous {
            let _ = old;
        }

        self.evict_to_budget();
        Ok(())
    }

    /// Opens a committed body for streaming, without reading it.
    ///
    /// This is the difference between a restart costing 16 MiB of RAM and
    /// costing one descriptor: `get` returns the whole body in a `Vec`, which
    /// is right for an idempotent replay that needs the bytes, but wrong for a
    /// `RESUME` that only needs to `pread` them a chunk at a time.
    ///
    /// A body whose length no longer matches the sidecar is dropped and
    /// reported as missing — a truncated body cannot replay a response.
    #[must_use]
    pub(crate) fn open_body(&self, idem_key: &[u8; 32]) -> Option<(Meta, crate::spill::SpillFile)> {
        let entry = {
            let guard = self.inner();
            Arc::clone(guard.entries.get(idem_key)?)
        };
        io_delay();
        match crate::spill::open_body(entry.body_path.clone(), entry.meta.body_len) {
            Ok(spill) => Some((entry.meta.clone(), spill)),
            Err(_) => {
                self.remove(idem_key);
                None
            }
        }
    }

    fn meta_path(&self, idem_key: &[u8; 32]) -> PathBuf {
        self.dir.join(format!("{}.{META_EXT}", hex(idem_key)))
    }
}

impl std::fmt::Debug for IdemStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner();
        f.debug_struct("IdemStore")
            .field("dir", &self.dir)
            .field("budget_bytes", &self.budget_bytes)
            .field("len", &inner.entries.len())
            .field("bytes", &inner.used_bytes)
            .finish()
    }
}

/// Seconds since the epoch, used for `created_at`.
#[must_use]
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_key_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, chunk) in text.as_bytes().chunks(2).enumerate() {
        let hi = hex_digit(chunk[0])?;
        let lo = hex_digit(*chunk.get(1)?)?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn ensure_directory(dir: &Path) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", dir.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)
        }
        Err(error) => Err(error),
    }
}

fn wipe_own_files(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == FORMAT_FILE || is_own_name(name) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn is_own_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    (ext == BODY_EXT || ext == META_EXT) && stem.len() == 64
}

/// Removes in-progress spool files left by a previous process.
///
/// `<hex>.<generation>.part`: the hex prefix is 64 characters, so the shape is
/// distinguishable from a committed `<hex>.body`. A live process never runs
/// this (it is the startup path), so any `.part` it finds belongs to a process
/// that is gone and cannot be resumed — there is no sidecar to describe it.
fn remove_parts(dir: &Path) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if ext != PART_EXT {
            continue;
        }
        let Some((key, _generation)) = stem.rsplit_once('.') else {
            continue;
        };
        if key.len() == 64 {
            let _ = fs::remove_file(item.path());
        }
    }
    Ok(())
}

/// `(index, bytes used)`: what a scan of the region contents yields.
type RebuiltIndex = (HashMap<[u8; 32], Arc<Entry>>, u64);

fn rebuild_index(dir: &Path, budget_bytes: u64) -> io::Result<RebuiltIndex> {
    let mut entries = HashMap::new();
    let mut used_bytes = 0u64;
    let mut candidates = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.ends_with(&format!(".{META_EXT}")) {
            continue;
        }
        let stem = &name[..name.len() - META_EXT.len() - 1];
        let Some(idem_key) = parse_key_hex(stem) else {
            continue;
        };
        let meta_path = item.path();
        let body_path = dir.join(format!("{stem}.{BODY_EXT}"));
        candidates.push((idem_key, meta_path, body_path));
    }

    // Newest first, so the budget admits the entries a client is most likely
    // to resume.
    candidates.sort_by_key(|(_, meta_path, _)| {
        let text = fs::read_to_string(meta_path).unwrap_or_default();
        std::cmp::Reverse(Meta::decode(&text).map_or(0, |meta| meta.created_at))
    });

    let mut admit = true;
    for (idem_key, meta_path, body_path) in candidates {
        let text = match fs::read_to_string(&meta_path) {
            Ok(text) => text,
            Err(_) => {
                let _ = fs::remove_file(&meta_path);
                let _ = fs::remove_file(&body_path);
                continue;
            }
        };
        let Some(meta) = Meta::decode(&text) else {
            let _ = fs::remove_file(&meta_path);
            let _ = fs::remove_file(&body_path);
            continue;
        };
        // The body must exist and match the sidecar's declared length.
        let body_len = match fs::metadata(&body_path) {
            Ok(metadata) if metadata.len() == meta.body_len => meta.body_len,
            _ => {
                let _ = fs::remove_file(&meta_path);
                let _ = fs::remove_file(&body_path);
                continue;
            }
        };
        if !admit || body_len > budget_bytes.saturating_sub(used_bytes) {
            let _ = fs::remove_file(&meta_path);
            let _ = fs::remove_file(&body_path);
            admit = false;
            continue;
        }
        used_bytes = used_bytes.saturating_add(body_len);
        entries.insert(
            idem_key,
            Arc::new(Entry {
                meta,
                body_path,
                meta_path,
            }),
        );
    }
    Ok((entries, used_bytes))
}

/// Writes `bytes` to `path` through a temp file plus rename.
///
/// No fsync: the region is a cache, so losing one entry costs one upstream
/// call. A crash may therefore leave the `.body` without its `.meta`; the
/// startup scan deletes such pairs.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("tmp")
    ));
    if let Err(error) = write_private(&temp, bytes) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// Writes a chunk list to `path` through a temp file plus rename.
///
/// Same durability contract as [`write_atomic`] (no fsync — the region is a
/// cache), but the body is appended chunk by chunk instead of being joined into
/// one buffer first. The chunks are borrowed `Bytes` handles, so this holds no
/// second copy of the body.
fn write_chunks_atomic(path: &Path, chunks: &[bytes::Bytes]) -> io::Result<()> {
    let temp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("tmp")
    ));
    let write = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        for chunk in chunks {
            file.write_all(chunk)?;
        }
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}
