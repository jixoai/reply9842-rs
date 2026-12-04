//! In-memory response retention used by `RESUME`.
//!
//! One [`BufferState`] holds the response head and the plaintext chunks
//! produced so far. The upstream pump appends; a connection reads at its own
//! byte offset. Chunks are immutable once appended, so replay from any offset
//! is a zero-copy slice.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_wire::Headers;
use tokio::sync::watch;

/// A failure recorded by the upstream pump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PumpError {
    /// Numeric wire error code to report to the client.
    pub(crate) code: u16,
    /// Diagnostic text, already safe to encode as `str16`.
    pub(crate) message: String,
}

/// Mutable response state shared by the pump and every reader.
#[derive(Debug, Default)]
pub(crate) struct BufferInner {
    /// Upstream status, once the response head has been received.
    pub(crate) status: Option<u16>,
    /// Upstream response headers, hop-by-hop already stripped.
    pub(crate) headers: Headers,
    /// Plaintext chunks in append order; slices are zero-copy replays.
    pub(crate) chunks: Vec<Bytes>,
    /// Total plaintext bytes stored.
    pub(crate) total: u64,
    /// The upstream ended (with or without an error).
    pub(crate) done: bool,
    /// The client cancelled the request; the entry is not resumable.
    pub(crate) canceled: bool,
    /// The first upstream failure, reported once as an `ERROR`.
    pub(crate) error: Option<PumpError>,
}

/// A retained response.
#[derive(Debug)]
pub(crate) struct BufferState {
    inner: Mutex<BufferInner>,
    changed: watch::Sender<u64>,
}

impl BufferState {
    /// Creates an empty response buffer.
    pub(crate) fn new() -> Self {
        let (changed, _receiver) = watch::channel(0_u64);
        Self {
            inner: Mutex::new(BufferInner::default()),
            changed,
        }
    }

    /// Locks the mutable state.
    ///
    /// A poisoned mutex is recovered: state is only ever mutated under this
    /// lock and never left half-written, so the contents stay consistent.
    pub(crate) fn lock(&self) -> MutexGuard<'_, BufferInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Records the upstream status and filtered headers.
    pub(crate) fn set_head(&self, status: u16, headers: Headers) {
        {
            let mut inner = self.lock();
            inner.status = Some(status);
            inner.headers = headers;
        }
        self.notify();
    }

    /// Subscribes to change notifications.
    ///
    /// The receiver remembers the version it last saw, so a change that lands
    /// between a caller's snapshot and its `changed().await` is still
    /// observed.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Appends one plaintext chunk.
    pub(crate) fn push(&self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        {
            let mut inner = self.lock();
            inner.total = inner.total.saturating_add(data.len() as u64);
            inner.chunks.push(data);
        }
        self.notify();
    }

    /// Marks the upstream response complete.
    pub(crate) fn finish(&self) {
        {
            let mut inner = self.lock();
            inner.done = true;
        }
        self.notify();
    }

    /// Records a failure and marks the response complete.
    pub(crate) fn fail(&self, code: u16, message: impl Into<String>) {
        {
            let mut inner = self.lock();
            inner.done = true;
            if inner.error.is_none() {
                inner.error = Some(PumpError {
                    code,
                    message: message.into(),
                });
            }
        }
        self.notify();
    }

    /// Marks the response cancelled by the client.
    pub(crate) fn cancel(&self) {
        {
            let mut inner = self.lock();
            inner.canceled = true;
        }
        self.notify();
    }

    fn notify(&self) {
        // `send_modify` always notifies, even when the value is unchanged.
        self.changed.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }
}

/// A buffer retained in the replay store with its expiry deadline.
#[derive(Debug)]
pub(crate) struct Retained {
    /// Buffered response.
    pub(crate) buffer: std::sync::Arc<BufferState>,
    deadline: Mutex<Instant>,
}

impl Retained {
    /// Creates an entry that expires after `ttl`.
    pub(crate) fn new(buffer: std::sync::Arc<BufferState>, ttl: Duration) -> Self {
        Self {
            buffer,
            deadline: Mutex::new(Instant::now() + ttl),
        }
    }

    /// Pushes the deadline to `now + ttl`.
    pub(crate) fn extend(&self, ttl: Duration) {
        let mut deadline = match self.deadline.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *deadline = Instant::now() + ttl;
    }

    /// Whether the entry has expired at `now`.
    pub(crate) fn is_expired(&self, now: Instant) -> bool {
        let deadline = match self.deadline.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        };
        now >= deadline
    }
}

/// Key-addressed store of retained responses.
#[derive(Debug, Default)]
pub(crate) struct Store {
    entries: Mutex<HashMap<[u8; 32], std::sync::Arc<Retained>>>,
}

impl Store {
    /// Inserts or replaces the entry for `key` and drops expired entries.
    pub(crate) fn insert(&self, key: [u8; 32], retained: std::sync::Arc<Retained>) {
        let now = Instant::now();
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        entries.retain(|_, entry| !entry.is_expired(now));
        entries.insert(key, retained);
    }

    /// Returns a live entry, dropping it when it has expired.
    pub(crate) fn get_live(
        &self,
        key: &[u8; 32],
        now: Instant,
    ) -> Option<std::sync::Arc<Retained>> {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let retained = entries.get(key).cloned();
        if retained
            .as_ref()
            .is_some_and(|retained| retained.is_expired(now))
        {
            entries.remove(key);
            return None;
        }
        retained
    }

    /// Removes the entry for `key`.
    pub(crate) fn remove(&self, key: &[u8; 32]) {
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        entries.remove(key);
    }
}

/// Position of the next byte to send inside a buffer's chunk list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    /// Chunk index.
    pub(crate) index: usize,
    /// Bytes already consumed inside that chunk.
    pub(crate) skip: usize,
}

impl Cursor {
    /// Cursor positioned at plaintext byte `offset`.
    ///
    /// `offset` must not exceed the total stored bytes; callers check that
    /// first and answer `DELTA_MISS` otherwise.
    pub(crate) fn from_offset(chunks: &[Bytes], offset: u64) -> Self {
        let mut remaining = offset;
        for (index, chunk) in chunks.iter().enumerate() {
            let len = chunk.len() as u64;
            if remaining < len {
                return Self {
                    index,
                    skip: remaining as usize,
                };
            }
            remaining -= len;
        }
        Self {
            index: chunks.len(),
            skip: 0,
        }
    }
}

/// Takes the next sendable slice, bounded by `max_data` bytes.
///
/// Returns `None` when the cursor is at the end of the stored chunks.
pub(crate) fn next_slice(chunks: &[Bytes], cursor: &mut Cursor, max_data: usize) -> Option<Bytes> {
    let max_data = max_data.max(1);
    while cursor.index < chunks.len() {
        let chunk = &chunks[cursor.index];
        let available = chunk.len().saturating_sub(cursor.skip);
        if available == 0 {
            cursor.index += 1;
            cursor.skip = 0;
            continue;
        }
        let take = available.min(max_data);
        let data = chunk.slice(cursor.skip..cursor.skip + take);
        cursor.skip += take;
        if cursor.skip == chunk.len() {
            cursor.index += 1;
            cursor.skip = 0;
        }
        return Some(data);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    #[test]
    fn cursor_positions_at_byte_offsets() {
        let chunks = vec![chunk(4, 1), chunk(4, 2), chunk(4, 3)];
        assert_eq!(Cursor::from_offset(&chunks, 0), Cursor::default());
        assert_eq!(
            Cursor::from_offset(&chunks, 3),
            Cursor { index: 0, skip: 3 }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 4),
            Cursor { index: 1, skip: 0 }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 8),
            Cursor { index: 2, skip: 0 }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 12),
            Cursor { index: 3, skip: 0 }
        );
    }

    #[test]
    fn next_slice_splits_and_advances() {
        let chunks = vec![chunk(5, 1), chunk(5, 2)];
        let mut cursor = Cursor::default();
        let first = next_slice(&chunks, &mut cursor, 2).expect("first slice");
        assert_eq!(&first[..], &[1, 1]);
        // One chunk's remaining bytes are returned as-is; slices never
        // concatenate chunks, so replays stay zero-copy.
        let second = next_slice(&chunks, &mut cursor, 8).expect("second slice");
        assert_eq!(&second[..], &[1, 1, 1]);
        let third = next_slice(&chunks, &mut cursor, 8).expect("third slice");
        assert_eq!(&third[..], &[2, 2, 2, 2, 2]);
        assert!(next_slice(&chunks, &mut cursor, 8).is_none());
    }

    #[test]
    fn push_updates_total_and_notifies() {
        let buffer = BufferState::new();
        buffer.push(chunk(3, 7));
        assert_eq!(buffer.lock().total, 3);
        buffer.finish();
        assert!(buffer.lock().done);
        buffer.fail(2003, "reset");
        assert_eq!(
            buffer.lock().error.as_ref().map(|error| error.code),
            Some(2003)
        );
    }

    #[test]
    fn store_expires_entries() {
        let buffer = std::sync::Arc::new(BufferState::new());
        let store = Store::default();
        let retained = std::sync::Arc::new(Retained::new(buffer, Duration::from_millis(5)));
        store.insert([1; 32], std::sync::Arc::clone(&retained));
        assert!(store.get_live(&[1; 32], Instant::now()).is_some());
        assert!(store.get_live(&[2; 32], Instant::now()).is_none());
        assert!(
            store
                .get_live(&[1; 32], Instant::now() + Duration::from_millis(10))
                .is_none()
        );
    }
}
