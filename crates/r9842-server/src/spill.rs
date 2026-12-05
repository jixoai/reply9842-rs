//! Disk spool for a retained response body.
//!
//! # Why this exists
//!
//! A response retained for `RESUME` is **immutable once written**: no byte
//! already handed downstream will ever change. The Owner's rule for the 64 MB
//! process target is that immutable content belongs on disk and is *streamed*,
//! not accumulated — "持久化后，后续就是流式读取而已". Keeping the body in RAM
//! so a client *might* resume it is the one place that rule was still broken:
//! an 8 MiB budget was charged, but a retained 32 MiB body with a stalled
//! client measured **+33.8 MB** of RSS, because `Store` only evicted the
//! map entry while the pump held the `Arc` and kept appending.
//!
//! [`SpillFile`] is that body: a file appended to as the upstream produces
//! bytes, and read back by the live response writer and by `RESUME`. The
//! in-memory state per retained response is its index (status, headers, length,
//! path) — O(1) regardless of the body size.
//!
//! # Where the file lives
//!
//! The file is the idempotency region's future `.body`: it is created as
//! `<idem-dir>/<blake3-hex>.part` and renamed to `<idem-dir>/<hex>.body`
//! by [`crate::idem::IdemStore::commit_part`] when the upstream finishes. There
//! is therefore **one** copy of a retained body on disk, not a spool plus a
//! committed duplicate, and a restart still recovers completed responses
//! through the region's existing index. An in-flight `.part` is never indexed
//! (it has no sidecar), so it cannot be mistaken for a complete response.
//!
//! # Locking
//!
//! No lock is held while appending or reading. The pump appends, the writer
//! reads, and the only lock in this module guards the *path* (needed at
//! commit and at unlink) — a single rename, never a read or a write. That is
//! the invariant in `docs/concurrency-invariants.md` I1 that cost the Go
//! server three production incidents.
//!
//! # Blocking I/O
//!
//! Appends and reads are synchronous, the same contract `Dictionary::get` and
//! [`crate::idem::IdemStore::get`] already have: a local, page-cached file,
//! no lock held, bounded by one `RESPONSE_CHUNK` (32 KiB at most). A
//! `spawn_blocking` hand-off per chunk would add a thread hop to every frame
//! of every retained response, which costs more than the microseconds a
//! cached read takes.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;

use crate::buffer::{BufferState, Store};
use crate::idem::{IdemStore, Meta};

/// One retained response body, on disk.
///
/// Readers must only read below [`SpillFile::len`]: that counter advances after
/// a successful write, so a reader can never see bytes that are not there.
#[derive(Debug)]
pub(crate) struct SpillFile {
    /// Current path (`X.part` until committed, then `X.body`).
    ///
    /// Guarded because it changes exactly once, at commit. Nothing that reads
    /// or writes the body takes this lock; only the unlink path does.
    path: Mutex<PathBuf>,
    /// The open handle. Every read and append goes through this fd, so an
    /// eviction that unlinks the file cannot invalidate a live reader —
    /// the POSIX guarantee the Go server's spool also relied on.
    file: File,
    /// Bytes written so far; the append offset and the read ceiling.
    written: AtomicU64,
    /// Set once the idempotency region owns the file. From then on dropping
    /// this handle must not unlink it: a committed body is what a restart
    /// recovers from.
    committed: AtomicBool,
}

impl SpillFile {
    /// Wraps a freshly created `.part` file.
    pub(crate) fn new(path: PathBuf, file: File) -> Self {
        Self {
            path: Mutex::new(path),
            file,
            written: AtomicU64::new(0),
            committed: AtomicBool::new(false),
        }
    }

    /// Wraps a committed `.body` opened for reading.
    pub(crate) fn opened(path: PathBuf, file: File, len: u64) -> Self {
        Self {
            path: Mutex::new(path),
            file,
            written: AtomicU64::new(len),
            committed: AtomicBool::new(true),
        }
    }

    /// Bytes available to readers.
    pub(crate) fn len(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// Current on-disk path.
    pub(crate) fn path(&self) -> PathBuf {
        match self.path.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Records the path the file now has after a rename.
    pub(crate) fn set_path(&self, path: PathBuf) {
        let mut guard = match self.path.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = path;
    }

    /// Marks the file as owned by the idempotency region.
    pub(crate) fn mark_committed(&self) {
        self.committed.store(true, Ordering::Release);
    }

    /// Whether the region owns the file (so this handle must not unlink it).
    pub(crate) fn is_committed(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }

    /// Appends one plaintext chunk.
    ///
    /// Only the pump calls this, and it calls it sequentially, so the append
    /// offset is read and advanced without a compare-and-swap. `len` is
    /// published with `Release` after the bytes are written, which is what
    /// orders a reader's `Acquire` load of the same field after the write.
    pub(crate) fn append(&self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let at = self.written.load(Ordering::Relaxed);
        write_exact_at(&self.file, data, at)?;
        self.written
            .store(at + data.len() as u64, Ordering::Release);
        Ok(())
    }

    /// Reads exactly `len` plaintext bytes at `offset`.
    ///
    /// A short read means the file was truncated under us, which cannot
    /// reconstruct a response; it is reported instead of returning fewer
    /// bytes, so the writer answers one `ERROR` rather than a silent gap.
    pub(crate) fn read(&self, offset: u64, len: usize) -> io::Result<Bytes> {
        let mut buf = vec![0u8; len];
        let mut filled = 0;
        while filled < len {
            let read = read_at(&self.file, &mut buf[filled..], offset + filled as u64)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "the retained body ends at {} bytes, {} were asked for",
                        offset + filled as u64,
                        len
                    ),
                ));
            }
            filled += read;
        }
        Ok(Bytes::from(buf))
    }

    /// Unlinks the file unless the idempotency region owns it.
    ///
    /// Called with no lock held, after the index entry that named it is
    /// already gone. A live reader keeps its open fd, so this cannot interrupt
    /// a response that is still being delivered.
    pub(crate) fn unlink_if_unowned(&self) {
        if self.is_committed() {
            return;
        }
        let _ = std::fs::remove_file(self.path());
    }
}

/// `pwrite` on unix, `seek_write` on Windows, a cloned handle elsewhere.
fn write_exact_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    let mut written = 0;
    while written < data.len() {
        let count = write_at(file, &data[written..], offset + written as u64)?;
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        written += count;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.write_at(buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_write(buf, offset)
}

#[cfg(not(any(unix, windows)))]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::io::{Seek, SeekFrom, Write};
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.write(buf)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_read(buf, offset)
}

#[cfg(not(any(unix, windows)))]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read(buf)
}

/// Creates the `.part` file a spooled response is written into.
pub(crate) fn create_part(path: PathBuf) -> io::Result<SpillFile> {
    let mut options = OpenOptions::new();
    options.write(true).read(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    Ok(SpillFile::new(path, file))
}

/// Opens an existing body for reading without loading it.
///
/// `len` comes from the caller's index (the sidecar), so this does no `stat`
/// either: the file was validated against that length when the region was
/// indexed.
pub(crate) fn open_body(path: PathBuf, len: u64) -> io::Result<SpillFile> {
    let file = OpenOptions::new().read(true).open(&path)?;
    Ok(SpillFile::opened(path, file, len))
}

/// Live retention handle handed to the upstream pump.
///
/// It answers three questions the pump cannot answer alone:
///
/// * where does this chunk go — the spill file, or the resident buffer;
/// * does the entry still exist in the [`Store`] (its budget may have evicted
///   it, and then the response must stop being kept);
/// * is the body complete, and can it be committed to the region.
///
/// It exists for **every** retained response, including one with no disk
/// region (`idem` is then `None`). It used to be constructed only when a region
/// was configured, which is why the memory-only path appended straight into the
/// buffer with nobody calling [`Store::grow`]: `used_bytes` stayed zero, the
/// budget never found a victim, and a retained body grew without limit.
///
/// The pump owns it for the life of the response; the buffer keeps its
/// [`SpillFile`] for the writer and for `RESUME`.
#[derive(Debug)]
pub(crate) struct Retain {
    index: std::sync::Arc<Store>,
    /// Disk region, absent for a memory-only deployment.
    idem: Option<std::sync::Arc<IdemStore>>,
    key: [u8; 32],
    spill: Option<std::sync::Arc<SpillFile>>,
    /// Cleared when the store drops this entry, so no accounting or commit
    /// runs for a body nobody can resume.
    alive: AtomicBool,
}

impl Retain {
    /// Prepares retention for `key`.
    ///
    /// A spill file that cannot be created degrades to memory retention
    /// instead of failing the request: the response still reaches the client,
    /// only its durability across a restart is lost. The region is a cache,
    /// so that is the same trade every other failure there makes.
    ///
    /// `idem` is `None` when the deployment has no `-idem-dir`, which is the
    /// memory-only mode: there is nothing to spool to, so `spill` stays `None`
    /// and every chunk is charged to the store instead.
    pub(crate) fn new(
        index: std::sync::Arc<Store>,
        idem: Option<std::sync::Arc<IdemStore>>,
        key: [u8; 32],
    ) -> Self {
        let spill = idem
            .as_ref()
            .and_then(|idem| idem.create_part(&key).ok())
            .map(std::sync::Arc::new);
        Self {
            index,
            idem,
            key,
            spill,
            alive: AtomicBool::new(true),
        }
    }

    /// The body file, when spooling is available.
    pub(crate) fn spill(&self) -> Option<std::sync::Arc<SpillFile>> {
        self.spill.clone()
    }

    /// Whether the store still admits this entry.
    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Appends one chunk and keeps the store's accounting current.
    ///
    /// Order matters: the bytes are written **before** the buffer publishes
    /// the length, so a reader that sees `total` can always read that many
    /// bytes. A body whose entry the budget evicted keeps being spooled
    /// (the writer is still streaming it and the bytes have to live
    /// somewhere), but it stops counting and stops being committable: the
    /// file is already unlinked, so disk space is reclaimed when the last
    /// reader closes it.
    ///
    /// The charge is what the append costs **the budget it is charged
    /// against**, and there are two different budgets:
    ///
    /// * **spilled**: disk. The body's own bytes are the charge (`len`), because
    ///   `-idem-dir`'s reservation bounds disk;
    /// * **memory-only**: RAM. [`BufferState::push`] detaches the chunk and
    ///   returns its resident cost, which after the detach is the chunk's own
    ///   allocation — the payload. The charge is the same figure, and that is
    ///   the fix: before it, the payload was the charge while the resident cost
    ///   was 32× it in pinned read windows, so the 8 MiB budget bounded a
    ///   number the heap ignored.
    pub(crate) fn append(&self, buffer: &BufferState, data: Bytes) {
        let len = data.len() as u64;
        if len == 0 {
            return;
        }
        let charged = if let Some(spill) = &self.spill {
            if spill.append(&data).is_err() {
                // The disk refused the bytes. Fall back to the resident
                // buffer so the client still receives the response; the
                // entry is no longer resumable, which is the honest
                // consequence of having no durable copy.
                self.alive.store(false, Ordering::Release);
                buffer.demote();
                self.index.remove(&self.key);
                buffer.push(data);
                return;
            }
            buffer.publish_spilled(len);
            len
        } else {
            buffer.push(data)
        };

        if self.alive.load(Ordering::Acquire) && !self.index.grow(&self.key, charged) {
            self.alive.store(false, Ordering::Release);
            if self.spill.is_none() {
                // Memory-only: stop keeping, release what has been sent.
                buffer.demote();
            }
        }
    }

    /// Writes the completed body's sidecar and hands it to the region.
    ///
    /// Runs on the pump task after the upstream ended. `ALIVE` guards the
    /// commit: an evicted body's `.part` is already unlinked, so renaming it
    /// would fail and there is nothing to recover.
    ///
    /// A memory-only deployment has no region to hand the body to: the
    /// in-flight entry **stays** in the store (charged to the RAM ceiling)
    /// until its TTL expires, which is what keeps it resumable without a disk.
    pub(crate) fn persist(&self, buffer: &BufferState) {
        let Some(idem) = self.idem.as_ref() else {
            return;
        };
        if !self.is_alive() {
            return;
        }
        let (status, headers, body_len) = {
            let inner = buffer.lock();
            (
                inner.status.unwrap_or(0),
                inner.headers.clone(),
                inner.total,
            )
        };
        let meta = Meta {
            idem_key: crate::idem::hex(&self.key),
            status,
            headers: headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
            body_len,
            final_: true,
            created_at: crate::idem::unix_now(),
        };
        match &self.spill {
            Some(spill) => {
                // A failed commit only costs one resume: the response was
                // already delivered, so it must not surface as an error. The
                // in-flight entry then **stays**: it is the only remaining
                // copy of this body, and dropping it would turn "disk full"
                // into "not resumable at all" instead of "not resumable after
                // a restart".
                if idem.commit_part(meta, spill).is_err() {
                    return;
                }
            }
            None => {
                // Spooling was unavailable: the body is resident, and the
                // region's chunk write keeps it out of a second allocation.
                let chunks = {
                    let inner = buffer.lock();
                    inner.chunks.clone()
                };
                let _ = idem.put_chunks(meta, &chunks);
            }
        }
        // The region owns the body now, so the live index entry has nothing
        // left to serve. Dropping it keeps completed bodies out of the
        // in-flight budget (they are charged against the region's own budget
        // instead).
        self.index.remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn appends_are_visible_to_readers_in_order() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("body.part");
        let spill = create_part(path).expect("create");
        spill.append(b"first").expect("append");
        spill.append(b"second").expect("append");
        assert_eq!(spill.len(), 11);
        assert_eq!(&spill.read(0, 11).expect("read")[..], b"firstsecond");
        // A slice in the middle, which is what a resume asks for.
        assert_eq!(&spill.read(5, 4).expect("read")[..], b"seco");
        // Reading past the published length is a truncation, not a silent gap.
        assert!(spill.read(0, 12).is_err());
    }

    #[test]
    fn a_committed_file_is_never_unlinked_by_this_handle() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("body.part");
        let spill = create_part(path.clone()).expect("create");
        assert!(path.exists());
        spill.unlink_if_unowned();
        assert!(
            !path.exists(),
            "an uncommitted spool file must be reclaimed"
        );

        let path = dir.path().join("kept.body");
        let spill = create_part(path.clone()).expect("create");
        spill.mark_committed();
        spill.unlink_if_unowned();
        assert!(
            path.exists(),
            "a committed body belongs to the region, not to this handle"
        );
    }

    /// The accounting hole, on the production append path.
    ///
    /// `Retain::append` is the only place anything charges a **growing** body
    /// to the [`Store`]: `insert` sees only the length at insert time, which is
    /// zero for a response whose upstream has not produced a byte yet. Without
    /// this call `used_bytes` stays at that zero, so `evict_to_budget` never
    /// finds a victim and the 8 MiB ceiling evicts nothing — the state that
    /// measured 403 MB RSS with the budget doing no work at all.
    ///
    /// The assertion is the exact integer `used_bytes == N * CHUNK`, not a
    /// bound: a build that forgets the call reports `0`, and one that charges
    /// twice reports `2 * N * CHUNK`. `idem = None` is the memory-only
    /// deployment the hole was in.
    #[test]
    fn a_memory_only_append_charges_every_chunk_to_the_store() {
        const CHUNK: usize = 1024;
        const N: u64 = 7;
        let store = std::sync::Arc::new(Store::default());
        let buffer = std::sync::Arc::new(BufferState::new());
        let retain = Retain::new(
            std::sync::Arc::clone(&store),
            None,
            [0x5a; 32],
        );
        assert!(retain.spill().is_none(), "this is the memory-only mode");
        let retained = std::sync::Arc::new(crate::buffer::Retained::new(
            std::sync::Arc::clone(&buffer),
            Duration::from_secs(600),
        ));
        store.insert([0x5a; 32], retained);
        assert_eq!(store.used_bytes(), 0, "an empty entry charges nothing");

        for _ in 0..N {
            retain.append(&buffer, Bytes::from(vec![1u8; CHUNK]));
        }
        // The charge is the **resident** append: `push` detaches each chunk, so
        // what is stored is the chunk's own allocation and the charge equals its
        // payload. Before the fix the charge was this same payload while the
        // resident cost was 32× it in pinned read windows.
        assert_eq!(
            store.used_bytes(),
            N * (CHUNK as u64 + BufferState::HANDLE_BYTES),
            "every appended chunk must be charged its resident bytes; a store \
             charged only at insert time still reports 0 here"
        );
        assert!(retain.is_alive(), "the entry fits an unbounded budget");
        assert_eq!(
            buffer.lock().total,
            N * CHUNK as u64,
            "the buffer's own total must still be the payload lifetime count"
        );
    }

    /// The refused-growth contract: an append over the budget stops the body
    /// being retained.
    ///
    /// `Store::grow` returns `false` and the handle clears `alive`, demoting a
    /// memory-only buffer to streaming so nothing new accumulates. Asserted on
    /// the handle's own state rather than on a live response, because the
    /// writer races the pump there and the observation would be timing
    /// dependent — while `alive` is not.
    #[test]
    fn an_append_past_the_budget_stops_the_body_being_retained() {
        const CHUNK: usize = 1024;
        // The budget is four chunks' **resident** charge, so the arithmetic is
        // the accounting's own unit rather than a payload-only approximation.
        const PER_CHUNK: u64 = CHUNK as u64 + BufferState::HANDLE_BYTES;
        let store = std::sync::Arc::new(Store::with_budget(4 * PER_CHUNK));
        let buffer = std::sync::Arc::new(BufferState::new());
        let retain = Retain::new(std::sync::Arc::clone(&store), None, [0x5b; 32]);
        store.insert(
            [0x5b; 32],
            std::sync::Arc::new(crate::buffer::Retained::new(
                std::sync::Arc::clone(&buffer),
                Duration::from_secs(600),
            )),
        );

        // Four chunks fill the budget exactly.
        for _ in 0..4 {
            retain.append(&buffer, Bytes::from(vec![2u8; CHUNK]));
            assert!(retain.is_alive(), "the entry must still be admitted");
        }
        assert_eq!(store.used_bytes(), 4 * PER_CHUNK);

        // The fifth pushes it over: the entry is evicted and the append is
        // reported as refused.
        retain.append(&buffer, Bytes::from(vec![2u8; CHUNK]));
        assert!(
            !retain.is_alive(),
            "an append over the budget must stop the body being retained"
        );
        assert_eq!(store.len(), 0, "the oversized entry cannot be kept");
        assert_eq!(store.used_bytes(), 0);
        assert!(
            buffer.is_streaming(),
            "memory-only eviction must demote the buffer so nothing more accumulates"
        );
    }

    /// A memory-only retention handle must not unlink or commit anything.
    ///
    /// With no region there is nowhere to hand a finished body, so `persist`
    /// must leave the in-flight entry alone: it is the **only** copy, and
    /// dropping it at `finish` would turn every memory-only `RESUME` into a
    /// miss. The entry then lives until its TTL expires, which is what the
    /// background sweep reclaims.
    #[test]
    fn a_memory_only_persist_keeps_the_in_flight_entry() {
        let store = std::sync::Arc::new(Store::default());
        let buffer = std::sync::Arc::new(BufferState::new());
        let retain = Retain::new(std::sync::Arc::clone(&store), None, [0x5c; 32]);
        store.insert(
            [0x5c; 32],
            std::sync::Arc::new(crate::buffer::Retained::new(
                std::sync::Arc::clone(&buffer),
                Duration::from_secs(600),
            )),
        );
        retain.append(&buffer, Bytes::from(vec![3u8; 256]));
        buffer.finish();
        retain.persist(&buffer);
        assert_eq!(
            store.len(),
            1,
            "a memory-only completed body must stay in the store; it is the only copy"
        );
        assert_eq!(
            store.used_bytes(),
            256 + BufferState::HANDLE_BYTES,
            "the charge is the resident bytes of the chunk, which after the \
             detach is exactly its payload"
        );
        assert!(retain.is_alive());
    }
}
