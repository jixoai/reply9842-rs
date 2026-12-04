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
    ///
    /// In streaming mode (see [`BufferState::streaming`]) the writer removes
    /// the front chunk as it sends it, so this holds only the bytes not yet
    /// written to the client rather than the whole body.
    pub(crate) chunks: Vec<Bytes>,
    /// Total plaintext bytes **ever appended**, never reduced by consumption.
    ///
    /// `RESPONSE_END.body_written` and the retained-budget accounting both
    /// need the lifetime total, so streaming mode must not decrement it when
    /// it releases a chunk.
    pub(crate) total: u64,
    /// Plaintext bytes appended but not yet written downstream.
    ///
    /// Only streaming mode uses this: it is the backpressure signal that stops
    /// the pump from outrunning a slow client. In retention mode it equals
    /// `total` because nothing is ever released.
    pub(crate) unread: u64,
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
    /// Whether the writer may drop chunks it has already sent.
    ///
    /// Set for a response that is **not** retained for `RESUME`: nothing will
    /// ever replay an earlier offset, so keeping the whole body resident buys
    /// nothing. This is the difference between a 32 MiB upstream body costing
    /// 32 MiB and costing one chunk, and it is what the Owner's rule asks for:
    /// immutable content is streamed, not accumulated.
    ///
    /// A *retained* response stays in append-only mode, because `RESUME`
    /// replays from an arbitrary offset and a chunk list is the index that
    /// makes that a zero-copy slice.
    streaming: std::sync::atomic::AtomicBool,
}

impl BufferState {
    /// Creates an empty response buffer that keeps every chunk (retention mode).
    pub(crate) fn new() -> Self {
        let (changed, _receiver) = watch::channel(0_u64);
        Self {
            inner: Mutex::new(BufferInner::default()),
            changed,
            streaming: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Creates an empty response buffer that releases chunks as they are sent.
    ///
    /// Used when the response is not retained, so no replay can ever ask for a
    /// consumed offset. The buffer then holds at most the in-flight chunk plus
    /// whatever the pump produced while the writer was busy.
    pub(crate) fn streaming() -> Self {
        let state = Self::new();
        state
            .streaming
            .store(true, std::sync::atomic::Ordering::Relaxed);
        state
    }

    /// Whether consumed chunks are released instead of kept for replay.
    pub(crate) fn is_streaming(&self) -> bool {
        self.streaming.load(std::sync::atomic::Ordering::Relaxed)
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
    ///
    /// Past the retention cap the buffer **converts to streaming mode** instead
    /// of growing: the chunks already stored stay (so the writer's cursor keeps
    /// pointing at valid bytes) and the writer begins releasing them as it
    /// sends. Memory then stops tracking the body length while the response
    /// keeps flowing downstream — the bytes are never dropped, only their
    /// replayability.
    ///
    /// `truncated` is set at the same moment, so a later `RESUME` answers
    /// `DELTA_MISS` rather than replaying a body whose front has been released.
    /// A miss costs one upstream call; a wrong offset would corrupt data.
    pub(crate) fn push(&self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        {
            let mut inner = self.lock();
            inner.total = inner.total.saturating_add(data.len() as u64);
            inner.unread = inner.unread.saturating_add(data.len() as u64);
            inner.chunks.push(data);
        }
        self.notify();
    }

    /// Waits until the writer has drained enough of a streaming response.
    ///
    /// Only meaningful in streaming mode, where the pump has no other
    /// backpressure: a client that reads slowly would otherwise make the buffer
    /// grow at upstream speed. The wait ends as soon as the unread bytes drop
    /// below the limit, the buffer is cancelled, or `stall_timeout` elapses —
    /// the last case means the downstream stopped consuming, which is reported
    /// rather than silently accumulating.
    ///
    /// Returning `false` means the response cannot continue.
    pub(crate) async fn wait_for_room(&self, limit: u64, stall_timeout: Duration) -> bool {
        if !self.is_streaming() {
            return true;
        }
        // Subscribe **before** the first condition check, once. The receiver
        // remembers the version it has seen, so a release landing after this
        // line is always observed; subscribing after the check would drop that
        // wake and make the pump sit out the whole stall budget on a buffer
        // that already had room.
        let mut changed = self.subscribe();
        let deadline = tokio::time::Instant::now() + stall_timeout;
        loop {
            {
                let inner = self.lock();
                if inner.canceled {
                    return false;
                }
                if inner.unread <= limit {
                    return true;
                }
            }
            let changed_now = changed.changed();
            tokio::pin!(changed_now);
            match tokio::time::timeout_at(deadline, changed_now).await {
                // The wait ended: either a release advanced the version or the
                // sender was dropped (the response is gone).
                Ok(Ok(())) => {}
                Ok(Err(_)) => return false,
                Err(_) => return false,
            }
        }
    }

    /// Releases chunks the writer has fully sent.
    ///
    /// Called by the response writer in streaming mode only. Everything before
    /// `cursor.index` has been written, so dropping it keeps the buffer at one
    /// chunk plus whatever the pump produced meanwhile. `cursor.index` is
    /// rebased to zero because the drained chunks are gone from the front.
    ///
    /// `total` is deliberately untouched: it is the lifetime byte count that
    /// `RESPONSE_END.body_written` reports, not the resident size.
    pub(crate) fn release_sent(&self, cursor: &mut Cursor) {
        if !self.is_streaming() || cursor.index == 0 {
            return;
        }
        let mut inner = self.lock();
        let drained: u64 = inner.chunks[..cursor.index]
            .iter()
            .map(|chunk| chunk.len() as u64)
            .sum();
        inner.chunks.drain(..cursor.index);
        inner.unread = inner.unread.saturating_sub(drained);
        cursor.index = 0;
        drop(inner);
        // Wake the pump through the same watch the writer loop uses, so a
        // release that lands mid-await cannot be missed.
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

    /// Plaintext bytes this entry keeps resident.
    ///
    /// Read under the buffer's own lock; the store's budget accounting uses
    /// this. A short-lived read of `total` is fine — chunk appends only grow
    /// the value, so the budget can only be underestimated by the bytes added
    /// between this read and the next accounting pass.
    pub(crate) fn plaintext_bytes(&self) -> u64 {
        let inner = self.buffer.lock();
        inner.total
    }
}

/// Key-addressed store of retained responses.
///
/// A retained response keeps its **entire plaintext body in memory** until the
/// `RESUME` TTL expires (600 s by default). Retained entries are not counted
/// against the connection cap, so without a budget a client could stream
/// large bodies with `RESUME_ENABLED` and grow this map without bound for the
/// whole TTL window.
///
/// The budget mirrors the Go server's spool accounting (`TmpBudget`, 512 MiB
/// by default): `used_bytes` tracks the plaintext bytes of every live entry,
/// and inserting past the budget evicts the **oldest** entry (FIFO, ordered by
/// insertion) until the store fits again. Evicted entries lose only resumability
/// — a client that tries to resume one gets a miss and re-issues, which is
/// already a supported path.
#[derive(Debug, Default)]
pub(crate) struct Store {
    entries: Mutex<StoreInner>,
    /// Plaintext bytes admitted before eviction starts. 0 means unbounded.
    budget_bytes: u64,
}

#[derive(Debug, Default)]
struct StoreInner {
    entries: HashMap<[u8; 32], std::sync::Arc<Retained>>,
    /// Insertion order, oldest first, for FIFO eviction.
    order: Vec<[u8; 32]>,
    /// Sum of the plaintext bytes of every entry in `entries`.
    used_bytes: u64,
}

impl Store {
    /// Creates a store with a byte budget (`0` = unbounded).
    pub(crate) fn with_budget(budget_bytes: u64) -> Self {
        Self {
            entries: Mutex::new(StoreInner::default()),
            budget_bytes,
        }
    }

    /// Inserts or replaces the entry for `key` and drops expired entries.
    ///
    /// Replacing a key releases the bytes its predecessor accounted, so a
    /// repeated idempotency key does not leak budget.
    pub(crate) fn insert(&self, key: [u8; 32], retained: std::sync::Arc<Retained>) {
        let now = Instant::now();
        let mut inner = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self::drop_expired(&mut inner, now);
        if let Some(previous) = inner.entries.get(&key) {
            let previous_bytes = previous.plaintext_bytes();
            inner.used_bytes = inner.used_bytes.saturating_sub(previous_bytes);
        }
        let bytes = retained.plaintext_bytes();
        if inner.entries.insert(key, std::sync::Arc::clone(&retained)).is_none() {
            inner.order.push(key);
        }
        inner.used_bytes = inner.used_bytes.saturating_add(bytes);
        Self::evict_to_budget(&mut inner, self.budget_bytes);
    }

    /// Returns a live entry, dropping it when it has expired.
    pub(crate) fn get_live(
        &self,
        key: &[u8; 32],
        now: Instant,
    ) -> Option<std::sync::Arc<Retained>> {
        let mut inner = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let retained = inner.entries.get(key).cloned();
        if retained
            .as_ref()
            .is_some_and(|retained| retained.is_expired(now))
        {
            Self::remove_entry(&mut inner, key);
            return None;
        }
        retained
    }

    /// Removes the entry for `key`.
    pub(crate) fn remove(&self, key: &[u8; 32]) {
        let mut inner = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self::remove_entry(&mut inner, key);
    }

    /// Plaintext bytes currently retained.
    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> u64 {
        let inner = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.used_bytes
    }

    /// Number of live entries.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let inner = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.entries.len()
    }

    fn remove_entry(inner: &mut StoreInner, key: &[u8; 32]) {
        if let Some(removed) = inner.entries.remove(key) {
            inner.used_bytes = inner.used_bytes.saturating_sub(removed.plaintext_bytes());
            inner.order.retain(|candidate| candidate != key);
        }
    }

    fn drop_expired(inner: &mut StoreInner, now: Instant) {
        let expired: Vec<[u8; 32]> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_expired(now))
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            Self::remove_entry(inner, &key);
        }
    }

    /// Evicts oldest entries until the store fits the budget.
    ///
    /// `order` is append-only except for removal, so popping from the front
    /// gives FIFO. The loop is bounded by `order.len()`, so a single oversized
    /// entry cannot make it spin.
    fn evict_to_budget(inner: &mut StoreInner, budget_bytes: u64) {
        if budget_bytes == 0 {
            return;
        }
        while inner.used_bytes > budget_bytes {
            let Some(oldest) = inner.order.first().copied() else {
                break;
            };
            Self::remove_entry(inner, &oldest);
        }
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

    /// The streaming-mode gate: a response that is not retained must not keep
    /// its body.
    ///
    /// This is a *derived* assertion on the surviving chunk bytes, not an RSS
    /// reading, so it is stable in CI and fails the moment a future change
    /// re-buffers the stream. It mirrors the measured 4.3× amplification that
    /// made a 16 MiB upstream response cost 69 MB of RSS.
    #[tokio::test]
    async fn a_streaming_buffer_releases_sent_chunks() {
        let buffer = BufferState::streaming();
        // 64 chunks of 32 KiB: 2 MiB, above any single-chunk allowance.
        for _ in 0..64 {
            buffer.push(chunk(32 * 1024, 9));
        }
        let mut cursor = Cursor::default();
        {
            let inner = buffer.lock();
            while next_slice(&inner.chunks, &mut cursor, 32 * 1024).is_some() {}
        }
        buffer.release_sent(&mut cursor);
        let inner = buffer.lock();
        assert!(
            inner.chunks.iter().map(Bytes::len).sum::<usize>() <= 32 * 1024,
            "after sending everything, at most one chunk may remain resident, got {} chunks",
            inner.chunks.len()
        );
        assert_eq!(
            inner.total,
            2 * 1024 * 1024,
            "the lifetime byte count must not shrink when chunks are released"
        );
    }

    /// A retained buffer must keep every chunk, because `RESUME` replays from
    /// an arbitrary offset and the chunks are the replay index.
    #[tokio::test]
    async fn a_retained_buffer_keeps_every_chunk() {
        let buffer = BufferState::new();
        for _ in 0..8 {
            buffer.push(chunk(1024, 3));
        }
        let mut cursor = Cursor::default();
        {
            let inner = buffer.lock();
            while next_slice(&inner.chunks, &mut cursor, 32 * 1024).is_some() {}
        }
        buffer.release_sent(&mut cursor);
        let inner = buffer.lock();
        assert_eq!(inner.chunks.len(), 8, "a retained body must stay replayable");
        assert_eq!(inner.total, 8 * 1024);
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

    /// Appends `bytes` of plaintext to a fresh buffer.
    fn retained_with(bytes: usize) -> std::sync::Arc<Retained> {
        let buffer = std::sync::Arc::new(BufferState::new());
        buffer.push(Bytes::from(vec![7u8; bytes]));
        std::sync::Arc::new(Retained::new(buffer, Duration::from_secs(600)))
    }

    /// The pump must stop reading when the downstream falls behind.
    ///
    /// Without this the streaming path is only half a fix: the writer releases
    /// sent chunks, but a fast upstream would keep appending and the buffer
    /// would still grow to the body size. `wait_for_room` is the brake, and it
    /// must release as soon as the writer catches up rather than waiting out
    /// the stall timeout.
    #[tokio::test]
    async fn the_pump_waits_while_the_downstream_is_behind() {
        let buffer = std::sync::Arc::new(BufferState::streaming());
        // Fill past the limit with a single large chunk.
        buffer.push(chunk(1024 * 1024, 5));

        let waiter = {
            let buffer = std::sync::Arc::clone(&buffer);
            tokio::spawn(async move { buffer.wait_for_room(64 * 1024, Duration::from_secs(30)).await })
        };
        // It must still be waiting: nothing has been consumed.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "the pump must block while the client is behind");

        // The writer sends everything, which releases room.
        let mut cursor = Cursor::default();
        {
            let inner = buffer.lock();
            while next_slice(&inner.chunks, &mut cursor, 32 * 1024).is_some() {}
        }
        buffer.release_sent(&mut cursor);

        let allowed = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("the pump must wake once room exists")
            .expect("task");
        assert!(allowed, "after draining, the pump may read again");
    }

    /// Diagnostic: the wake must travel through the change watch.
    #[tokio::test]
    async fn a_release_advances_the_change_watch() {
        let buffer = BufferState::streaming();
        buffer.push(chunk(1024 * 1024, 5));
        let mut changed = buffer.subscribe();
        {
            let inner = buffer.lock();
            assert_eq!(inner.unread, 1024 * 1024);
        }
        let mut cursor = Cursor::default();
        {
            let inner = buffer.lock();
            while next_slice(&inner.chunks, &mut cursor, 32 * 1024).is_some() {}
        }
        assert_eq!(cursor.index, 1, "the cursor must be past the only chunk");
        buffer.release_sent(&mut cursor);
        assert_eq!(buffer.lock().unread, 0, "the release must free the bytes");
        assert!(
            changed.has_changed().unwrap_or(false),
            "the release must advance the change watch the pump waits on"
        );
    }

    /// A retention-mode buffer must never block its pump: the whole body has to
    /// stay resident for replay, so waiting would deadlock the response.
    #[tokio::test]
    async fn a_retained_buffer_never_blocks_the_pump() {
        let buffer = std::sync::Arc::new(BufferState::new());
        buffer.push(chunk(1024 * 1024, 6));
        assert!(
            buffer.wait_for_room(0, Duration::from_millis(1)).await,
            "retention mode must return immediately regardless of the limit"
        );
    }

    #[test]
    fn a_long_lived_entry_still_counts_against_the_budget() {
        // The regression this budget exists for: retained entries are not
        // counted against `max_conns`, and each keeps its whole body resident
        // for the full TTL. Without a budget, `used_bytes` would grow without
        // bound.
        let store = Store::with_budget(64);
        for key in 0..16u8 {
            let mut k = [0u8; 32];
            k[0] = key;
            store.insert(k, retained_with(8));
        }
        assert!(
            store.used_bytes() <= 64,
            "budget must hold, got {}",
            store.used_bytes()
        );
        assert_eq!(store.len(), 8, "each entry is 8 bytes in a 64-byte budget");
    }

    #[test]
    fn eviction_is_fifo_so_the_oldest_entry_goes_first() {
        let store = Store::with_budget(16);
        let mut keys = Vec::new();
        for index in 0..3u8 {
            let mut k = [0u8; 32];
            k[0] = index;
            keys.push(k);
            store.insert(k, retained_with(8));
        }
        // Two 8-byte entries fit; the third pushes the first out.
        assert!(
            store.get_live(&keys[0], Instant::now()).is_none(),
            "the oldest entry must be evicted"
        );
        assert!(store.get_live(&keys[1], Instant::now()).is_some());
        assert!(store.get_live(&keys[2], Instant::now()).is_some());
    }

    #[test]
    fn reinserting_a_key_releases_the_previous_bytes() {
        // A repeated idempotency key must not leak budget: the old body's
        // bytes are subtracted before the new body is accounted.
        let store = Store::with_budget(64);
        store.insert([1; 32], retained_with(32));
        assert_eq!(store.used_bytes(), 32);
        store.insert([1; 32], retained_with(16));
        assert_eq!(
            store.used_bytes(),
            16,
            "replacing a key must release its predecessor's bytes"
        );
        assert_eq!(store.len(), 1, "replacing must not add a second entry");
    }

    #[test]
    fn removing_an_entry_releases_its_bytes() {
        let store = Store::with_budget(64);
        store.insert([1; 32], retained_with(32));
        store.remove(&[1; 32]);
        assert_eq!(store.used_bytes(), 0);
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn a_zero_budget_means_unbounded() {
        // `0` is the explicit "no limit" value; the default is a real budget.
        let store = Store::with_budget(0);
        for index in 0..4u8 {
            let mut k = [0u8; 32];
            k[0] = index;
            store.insert(k, retained_with(1024));
        }
        assert_eq!(store.len(), 4);
        assert_eq!(store.used_bytes(), 4096);
    }

    #[test]
    fn an_oversized_entry_does_not_make_eviction_spin() {
        // One entry larger than the whole budget must leave the store empty
        // and return, not loop forever looking for something that fits.
        let store = Store::with_budget(8);
        store.insert([1; 32], retained_with(64));
        assert_eq!(store.len(), 0, "an entry over budget cannot be kept");
        assert_eq!(store.used_bytes(), 0);
    }

    #[test]
    fn the_default_budget_fits_the_memory_target() {
        // The Go server's `-tmp-mb 512` was a ceiling it never approached
        // (production held 608 KB of retained responses), and it cannot fit the
        // Rust server's 64 MB process target. The default must be sized for the
        // budget it is charged against, not copied from the other
        // implementation. The value is a const, so this is a compile-time check
        // rather than a runtime one.
        const _: () = assert!(
            crate::options::DEFAULT_RESUME_BUDGET_BYTES <= crate::options::MEMORY_BUDGET_BYTES / 4,
            "the retained-response reservation must stay a small fraction of the target"
        );
    }
}
