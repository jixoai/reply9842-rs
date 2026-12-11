//! The content-addressed dictionary store.
//!
//! This is what makes `DELTA` work: a client sends `base_id` (BLAKE3 of the
//! plaintext base) plus a dcz2 payload (a zstd stream whose dictionary is that
//! base, with SHA-256(base) in the header). To decode, the server must find the
//! **exact** base body the client used.
//!
//! ## Locking
//!
//! `Mutex<Inner>` guards only the in-memory index (`BaseId -> entry`). Every
//! filesystem operation happens outside it:
//!
//! * `insert`: build the index entry, release, write, then record the outcome
//! * `get`: snapshot the path under the lock, read the file outside it
//! * `evict`: pop victims under the lock, unlink them outside it
//!
//! This is the same invariant the Go server had to learn three times the hard
//! way (`docs/concurrency-invariants.md` I1). A `Mutex` held across `read` or
//! `remove_file` on a directory with thousands of entries blocks every request
//! behind one slow syscall.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(test)]
use std::time::{Duration, Instant};

use r9842_codec::BaseId;

/// A stand-in for slow IO, in milliseconds, for the lock-discipline test.
///
/// Timing real disk reads cannot separate "lock held across IO" from "the
/// disk was busy": a cached 8 KiB read is too fast to measure, and a busy
/// volume produces false reds. The `idem` sibling test learned this the hard
/// way (a false 62 ms red, then a mutation that still passed). Injecting a
/// delay of known length at the real IO sites makes the two cases
/// distinguishable: the delay is either inside the lock or outside it.
#[cfg(test)]
static IO_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
pub fn set_io_delay(ms: u64) {
    IO_DELAY_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// Waits out the injected IO delay, if the test set one. A no-op otherwise.
fn io_delay() {
    #[cfg(test)]
    {
        let ms = IO_DELAY_MS.load(std::sync::atomic::Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}

/// The format marker written into a fresh dictionary directory.
const FORMAT_MARKER: &[u8] = b"r9842-server-dict/1";
const FORMAT_FILE: &str = "format";

/// Bodies smaller than this are not worth a dictionary entry: they cannot
/// serve as a useful baseline and would only consume budget.
pub const MIN_DICT_BODY: usize = 4096;

/// One indexed dictionary body.
#[derive(Debug)]
struct Entry {
    id: BaseId,
    size: usize,
    path: PathBuf,
}

struct Inner {
    /// Insertion order, oldest first. Eviction pops from the front.
    ///
    /// A `Vec` is fine because the request path only pushes (O(1)) and eviction
    /// only runs when the budget is exceeded, where an occasional
    /// `remove(0)`-style shift is paid by the eviction path, not by a request.
    entries: Vec<Arc<Entry>>,
    /// The same entries, for O(1) `get` and duplicate detection.
    by_id: std::collections::HashMap<BaseId, Arc<Entry>>,
    used_bytes: u64,
}

/// A disk-backed, content-addressed dictionary of request bodies.
///
/// The store is a cache: losing entries only costs a `DELTA_MISS` and a
/// full-body resend, never correctness. It is therefore never fsynced and
/// reports no errors — an insert that cannot be written simply does not
/// retain the body.
pub struct Dictionary {
    dir: PathBuf,
    budget_bytes: u64,
    inner: Mutex<Inner>,
}

impl Dictionary {
    /// Opens (or creates) the dictionary directory `dir` with a byte budget.
    ///
    /// A foreign marker rewrites the directory's own files and leaves foreign
    /// files alone; an existing marker re-indexes the bodies on disk, newest
    /// first, dropping anything past the budget.
    ///
    /// # Errors
    ///
    /// Returns an error when the path is not a directory, cannot be created,
    /// or the format marker cannot be written.
    pub fn open(dir: PathBuf, budget_bytes: u64) -> io::Result<Self> {
        ensure_directory(&dir)?;
        let marker = dir.join(FORMAT_FILE);
        let marker_ok = fs::read(&marker).is_ok_and(|bytes| bytes.as_slice() == FORMAT_MARKER);
        if !marker_ok {
            wipe_own_files(&dir)?;
            write_private(&marker, FORMAT_MARKER)?;
        }
        let (entries, by_id, used_bytes) = rebuild_index(&dir, budget_bytes)?;
        Ok(Self {
            dir,
            budget_bytes,
            inner: Mutex::new(Inner {
                entries,
                by_id,
                used_bytes,
            }),
        })
    }

    /// Returns the plaintext body for `id`, or `None` when it is not retained.
    ///
    /// The file is read **outside** the lock. A body that vanished or changed
    /// length is treated as a miss and dropped from the index, because a
    /// truncated base cannot decode a delta correctly.
    #[must_use]
    pub fn get(&self, id: &BaseId) -> Option<Vec<u8>> {
        if id.is_zero() {
            return None;
        }
        let entry = {
            let guard = self.inner();
            Arc::clone(guard.by_id.get(id)?)
        };
        io_delay();
        let Ok(body) = fs::read(&entry.path) else {
            self.forget(id);
            return None;
        };
        if body.len() != entry.size {
            // A body whose on-disk length disagrees with the index would make
            // the decoder reject the SHA-256 anyway; drop it now.
            self.forget(id);
            return None;
        }
        Some(body)
    }

    /// Retains `body` as a future baseline and returns its id.
    ///
    /// Bodies below [`MIN_DICT_BODY`] or above the whole budget are not stored.
    /// A body already present is not written again (content addressing makes
    /// that a no-op).
    pub fn insert(&self, body: &[u8]) -> BaseId {
        let id = BaseId::hash(body);
        if body.len() < MIN_DICT_BODY {
            return id;
        }
        let Ok(size) = u64::try_from(body.len()) else {
            return id;
        };
        if size > self.budget_bytes {
            return id;
        }

        // Duplicate check, then index-before-write so a concurrent `get`
        // already finds the entry (`get` tolerates a missing file).
        let entry = {
            let mut guard = self.inner();
            if guard.by_id.contains_key(&id) {
                return id;
            }
            let entry = Arc::new(Entry {
                id,
                size: body.len(),
                path: self.dir.join(body_name(&id)),
            });
            guard.by_id.insert(id, Arc::clone(&entry));
            guard.entries.push(Arc::clone(&entry));
            guard.used_bytes = guard.used_bytes.saturating_add(size);
            entry
        };

        if write_body(&entry.path, body).is_err() {
            // Roll the index back so a later insert retries instead of
            // pointing at a file that was never written.
            self.forget(&id);
            return id;
        }

        self.evict_to_budget();
        id
    }

    /// Drops `id` from the index and deletes its file, if present.
    ///
    /// The unlink runs outside the lock: `forget` is on the `DELTA_MISS`
    /// path (a request-path call), so holding the mutex across it would be
    /// the exact pattern behind the production lock-avalanches.
    pub fn forget(&self, id: &BaseId) {
        let removed = {
            let mut guard = self.inner();
            let Some(entry) = guard.by_id.remove(id) else {
                return;
            };
            // `entries` is append-only except for eviction, so the position
            // must be searched rather than assumed.
            if let Some(pos) = guard
                .entries
                .iter()
                .position(|candidate| candidate.id == *id)
            {
                guard.entries.remove(pos);
            }
            guard.used_bytes = guard.used_bytes.saturating_sub(entry.size as u64);
            entry
        };
        io_delay();
        let _ = fs::remove_file(&removed.path);
    }

    /// Number of retained bodies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner().by_id.len()
    }

    /// Returns `true` when nothing is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total plaintext bytes retained.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.inner().used_bytes
    }

    /// FIFO eviction until the store fits the budget again.
    ///
    /// Victims are popped and unlinked **outside** the lock. A single pass is
    /// enough: `used_bytes` only grows from `insert`, which calls this
    /// afterwards, so the loop cannot livelock.
    fn evict_to_budget(&self) {
        if self.bytes() <= self.budget_bytes {
            return;
        }
        let victims = {
            let mut guard = self.inner();
            let mut victims = Vec::new();
            while guard.used_bytes > self.budget_bytes {
                let Some(victim) = guard.entries.first().cloned() else {
                    break;
                };
                // `first()` plus `remove(0)` shifts the whole vector, so this
                // is the one place an O(n) is acceptable: it runs only while
                // the store is over budget, not per request.
                guard.entries.remove(0);
                guard.by_id.remove(&victim.id);
                guard.used_bytes = guard.used_bytes.saturating_sub(victim.size as u64);
                victims.push(victim);
            }
            victims
        };
        for victim in victims {
            let _ = fs::remove_file(&victim.path);
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long acquiring the index lock takes, reading nothing.
    ///
    /// `get()` is the wrong thing to time: it takes the lock, drops it, then
    /// does a `fs::read` outside the lock. Its elapsed time therefore includes
    /// a disk read, so one slow read on a busy volume looks exactly like a
    /// lock held across IO. `idem.rs` had this same test with this same
    /// defect; it produced a false 62 ms red once and was fixed. This accessor
    /// takes and releases the lock and nothing else, so the assertion
    /// measures what it claims to.
    #[cfg(test)]
    pub fn lock_wait(&self) -> Duration {
        let start = Instant::now();
        drop(self.inner());
        start.elapsed()
    }
}

impl std::fmt::Debug for Dictionary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner();
        f.debug_struct("Dictionary")
            .field("dir", &self.dir)
            .field("budget_bytes", &self.budget_bytes)
            .field("len", &inner.by_id.len())
            .field("bytes", &inner.used_bytes)
            .finish()
    }
}

fn body_name(id: &BaseId) -> String {
    format!("{}.bin", hex(id.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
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

/// Deletes every file this crate owns (body files and the marker).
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
        if name == FORMAT_FILE || (name.ends_with(".bin") && name.len() == 68) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Re-indexes bodies on disk, newest first, up to the budget.
/// The index shape produced by a startup rebuild.
type RebuiltIndex = (
    Vec<Arc<Entry>>,
    std::collections::HashMap<BaseId, Arc<Entry>>,
    u64,
);

fn rebuild_index(dir: &Path, budget_bytes: u64) -> io::Result<RebuiltIndex> {
    let mut bodies = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(id) = parse_body_name(name) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        bodies.push((id, name.to_owned(), metadata.len(), metadata.modified()));
    }
    // Newest first; ties fall back to the name so a rebuild is deterministic.
    // `modified()` is `Result`, so map to `Option` (an unreadable mtime sorts
    // last) instead of moving the `Result` out of the tuple.
    bodies.sort_by(|a, b| {
        b.3.as_ref()
            .ok()
            .cmp(&a.3.as_ref().ok())
            .reverse()
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut entries = Vec::new();
    let mut by_id = std::collections::HashMap::new();
    let mut used_bytes = 0u64;
    let mut admit = true;
    for (id, name, size, _) in bodies {
        let path = dir.join(&name);
        if !admit || size < MIN_DICT_BODY as u64 || size > budget_bytes.saturating_sub(used_bytes) {
            let _ = fs::remove_file(&path);
            if size >= MIN_DICT_BODY as u64 {
                admit = false;
            }
            continue;
        }
        // The index entry stores `id`, `size` and `path` only; `get` reads the
        // body off disk per request and checks that length before decoding.
        // Reading every body here to learn a length `metadata` already returned
        // made startup open the whole dictionary: with a 45 MB corpus that is
        // 45 MB of transient RSS, and with the previous 256 MB default it would
        // have been 256 MB against a 64 MB process target.
        //
        // A body is therefore admitted on its recorded length. A file that
        // shrinks to something below `MIN_DICT_BODY` in place — only possible
        // through external tampering, since inserts go through a temp file and
        // rename — is dropped on the next `get`, which compares the length it
        // read against `entry.size` and forgets the entry on a mismatch.
        // A body longer than `usize` cannot be read into memory on this
        // target, so it could never serve as a delta base. Skipping it keeps
        // `Entry::size` honest instead of truncating a length comparison that
        // `get` relies on.
        let Ok(size) = usize::try_from(size) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        let entry = Arc::new(Entry { id, size, path });
        used_bytes = used_bytes.saturating_add(entry.size as u64);
        by_id.insert(id, Arc::clone(&entry));
        entries.push(entry);
    }
    Ok((entries, by_id, used_bytes))
}

fn parse_body_name(name: &str) -> Option<BaseId> {
    let stem = name.strip_suffix(".bin")?;
    if stem.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, chunk) in stem.as_bytes().chunks(2).enumerate() {
        if index >= 32 {
            return None;
        }
        let hi = hex_digit(chunk[0])?;
        let lo = hex_digit(*chunk.get(1)?)?;
        bytes[index] = (hi << 4) | lo;
    }
    Some(BaseId::from_array(bytes))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn write_body(path: &Path, body: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("bin.tmp");
    if let Err(error) = write_private(&temp, body) {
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
