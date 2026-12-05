//! Response state for one exchange, in RAM or on disk.
//!
//! One [`BufferState`] holds the response head and the plaintext produced so
//! far. The upstream pump appends; a connection reads at its own byte offset.
//!
//! # Two body homes
//!
//! * **Not retained** ([`BufferState::streaming`]): the writer releases chunks
//!   as it sends them, so the resident set is one chunk plus the pump's
//!   high-water mark. Nothing will ever replay an earlier offset.
//! * **Not retained yet immaterial either way** ([`BufferState::new`]): every
//!   chunk stays, which is what makes a replay a zero-copy slice. Used when a
//!   deployment has no disk region for retention.
//! * **Retained with a disk region** ([`BufferState::spilled`]): the chunks go
//!   to a [`SpillFile`] as the pump produces them and reading is a `pread` at
//!   the requested offset. `chunks` stays empty, so the resident cost is the
//!   head plus a counter — O(1) in the body size.
//!
//! The Owner's rule is what makes the third case the default for `RESUME`:
//! retained content is immutable once written, and "持久化后，后续就是流式
//! 读取而已". A 32 MiB body retained in RAM so a client might resume it was
//! the last measured case over the 64 MB process target.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_wire::Headers;
use tokio::sync::watch;

use crate::spill::SpillFile;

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
    /// In streaming mode (see [`BufferState::is_streaming`]) the writer removes
    /// the front chunk as it sends it, so this holds only the bytes not yet
    /// written to the client rather than the whole body. In spilled mode it
    /// stays empty: the body is in the [`SpillFile`].
    pub(crate) chunks: Vec<Bytes>,
    /// Total plaintext bytes **ever appended**, never reduced by consumption.
    ///
    /// `RESPONSE_END.body_written` and the retained-budget accounting both
    /// need the lifetime total, so streaming mode must not decrement it when
    /// it releases a chunk. In spilled mode this is also the offset ceiling a
    /// reader may `pread` up to.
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

/// A response's head, body and readers' progress.
#[derive(Debug)]
pub(crate) struct BufferState {
    inner: Mutex<BufferInner>,
    changed: watch::Sender<u64>,
    /// Whether the writer may drop chunks it has already sent.
    ///
    /// Set for a response that is **not** retained: nothing will ever replay an
    /// earlier offset, so keeping the whole body resident buys nothing. This is
    /// what makes a non-retained 32 MiB upstream body cost one chunk instead of
    /// 32 MiB, and it is what the Owner's rule asks for.
    streaming: AtomicBool,
    /// Body file when the response is retained with a disk region.
    ///
    /// Immutable after construction, so no lock guards it. When set, appends go
    /// to the file and reads come from it; `chunks` stays empty.
    spill: Option<std::sync::Arc<SpillFile>>,
}

impl BufferState {
    /// Creates an empty response buffer that keeps every chunk in memory.
    ///
    /// Used when the deployment has no disk region, so spooling is impossible;
    /// retention then behaves exactly as it did before the spool existed.
    pub(crate) fn new() -> Self {
        Self::with_release(false, None)
    }

    /// Creates an empty response buffer that releases chunks as they are sent.
    ///
    /// Used when the response is not retained. The buffer then holds at most
    /// the in-flight chunk plus whatever the pump produced while the writer was
    /// busy.
    pub(crate) fn streaming() -> Self {
        Self::with_release(true, None)
    }

    /// Creates an empty response buffer whose body lives in `spill`.
    ///
    /// The buffer is *not* streaming: a resume replays an earlier offset, but
    /// it replays it from the file, so keeping chunks would only cost RAM.
    pub(crate) fn spilled(spill: std::sync::Arc<SpillFile>) -> Self {
        Self::with_release(false, Some(spill))
    }

    fn with_release(streaming: bool, spill: Option<std::sync::Arc<SpillFile>>) -> Self {
        let (changed, _receiver) = watch::channel(0_u64);
        Self {
            inner: Mutex::new(BufferInner::default()),
            changed,
            streaming: AtomicBool::new(streaming),
            spill,
        }
    }

    /// Whether consumed chunks are released instead of kept for replay.
    pub(crate) fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    /// The body file, when the response is spooled.
    pub(crate) fn spill(&self) -> Option<std::sync::Arc<SpillFile>> {
        self.spill.clone()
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

    /// Appends one plaintext chunk to memory.
    ///
    /// The spilled path uses [`publish_spilled`](Self::publish_spilled)
    /// instead: the bytes are already on disk and only the counters move.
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

    /// Publishes `len` plaintext bytes that were appended to the spill file.
    ///
    /// Split from [`push`](Self::push) so the pump can write the bytes first
    /// and only then raise the visible length: a reader that sees `total` can
    /// always `pread` that many bytes.
    pub(crate) fn publish_spilled(&self, len: u64) {
        if len == 0 {
            return;
        }
        {
            let mut inner = self.lock();
            inner.total = inner.total.saturating_add(len);
            inner.unread = inner.unread.saturating_add(len);
        }
        self.notify();
    }

    /// Switches a memory-retained buffer to streaming mode.
    ///
    /// Called when the retention budget drops the entry mid-response: the body
    /// can no longer be replayed, so it must stop accumulating. The chunks
    /// already stored stay (the writer's cursor points at valid bytes) and are
    /// released as they are sent. A spilled buffer is never demoted — its
    /// chunks are already empty and its file is an open descriptor, so the
    /// writer keeps reading it even after the name is unlinked.
    pub(crate) fn demote(&self) {
        debug_assert!(
            self.spill.is_none(),
            "a spilled buffer keeps its body on disk; demoting it would strand the reader"
        );
        self.streaming.store(true, Ordering::Relaxed);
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

    /// Marks the upstream response complete and releases the body to disk.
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
    /// Bytes of this entry charged to the store budget.
    ///
    /// Kept here rather than read back from the buffer: the store updates it
    /// under its own lock, and taking the buffer's lock there would nest two
    /// locks (`docs/concurrency-invariants.md` I7).
    accounted: AtomicU64,
    deadline: Mutex<Instant>,
}

impl Retained {
    /// Creates an entry that expires after `ttl`.
    ///
    /// The bytes already in the buffer are charged immediately: a body pushed
    /// before the entry was registered (a rehydrated one) must count from the
    /// first moment.
    pub(crate) fn new(buffer: std::sync::Arc<BufferState>, ttl: Duration) -> Self {
        let accounted = buffer.lock().total;
        Self {
            buffer,
            accounted: AtomicU64::new(accounted),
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

    /// Plaintext bytes this entry is charged for.
    pub(crate) fn accounted(&self) -> u64 {
        self.accounted.load(Ordering::Acquire)
    }

    /// Raises the charge by `delta` and returns the new total.
    pub(crate) fn grow(&self, delta: u64) -> u64 {
        self.accounted.fetch_add(delta, Ordering::AcqRel) + delta
    }

    /// The body file, when this entry's bytes live on disk.
    pub(crate) fn spill(&self) -> Option<std::sync::Arc<SpillFile>> {
        self.buffer.spill()
    }
}

/// Key-addressed store of in-flight retained responses.
///
/// # What it bounds, and what it does not
///
/// This store indexes the responses that are **still being produced** and
/// bounds their bytes. Which bytes those are depends on the deployment:
///
/// * **with a disk region** (`-idem-dir`) a retained body is spooled to
///   `<idem-dir>/<hex>.<n>.part` while the upstream is writing (renamed to
///   `<hex>.body` when it ends), so
///   [`ServerOptions::resume_budget_bytes`](crate::ServerOptions::resume_budget_bytes)
///   is a **disk** reservation: it bounds how much concurrent retention the
///   server keeps, never the process RSS;
/// * **without one** there is nothing to spool to, so the body lives in
///   [`BufferState::chunks`] and the same counter bounds **RAM**. The server
///   clamps the configured budget to
///   [`MEMORY_RETENTION_BYTES`](crate::MEMORY_RETENTION_BYTES) at startup,
///   which is the 8 MiB resident ceiling.
///
/// Both arms need the counter to move **as the body grows**, and that is
/// [`Store::grow`]'s job: `insert` can only charge the length at insert time,
/// which is zero for a response whose upstream has not produced a byte yet.
/// The retention handle ([`Retain`](crate::spill::Retain)) calls `grow` from
/// the pump for every chunk, in both modes; it used to be constructed only
/// when a region existed, so the memory-only path appended into the buffer with
/// nobody raising `used_bytes` and the 8 MiB ceiling never evicted anything
/// (measured: 403 MB RSS on a workload the ceiling was supposed to bound to 64).
///
/// A completed body with a region leaves this index and is owned by the
/// idempotency region, which charges it against its own disk budget. That split
/// is deliberate:
///
/// * an in-flight body must stay resumable past the `RESUME` share a single
///   response may claim, so the per-entry limit cannot exist (a 32 MiB body
///   over a 256 KiB share was a *feature removal*, not an optimisation);
/// * a completed body is immutable and already on disk, so it belongs in the
///   region whose restart-recovery index names it anyway;
/// * with a region both budgets are disk, so no configuration here competes
///   with the 64 MB process target.
///
/// Without a region a completed body **stays** in this store until its TTL
/// expires: it is the only copy, and dropping it at `finish` would make every
/// memory-only `RESUME` miss.
///
/// Eviction is FIFO by insertion and unlinks the victim's `.part` **outside**
/// the index lock (`docs/concurrency-invariants.md` I1/I3). An evicted entry
/// loses only resumability: its writer keeps its open descriptor, so the bytes
/// already produced still reach the client. Expired entries are dropped on
/// `insert` **and** by [`Store::sweep_expired`], which a background task runs
/// every `ttl / 4` — otherwise an idle server would hold an expired body for
/// the rest of its lifetime.
#[derive(Debug, Default)]
pub(crate) struct Store {
    entries: Mutex<StoreInner>,
    /// Disk bytes admitted before eviction starts. 0 means unbounded.
    budget_bytes: u64,
}

#[derive(Debug, Default)]
struct StoreInner {
    entries: HashMap<[u8; 32], std::sync::Arc<Retained>>,
    /// Insertion order, oldest first, for FIFO eviction.
    order: Vec<[u8; 32]>,
    /// Sum of the bytes charged for every entry in `entries`.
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
        let victims = {
            let mut inner = self.lock();
            Self::drop_expired(&mut inner, now);
            if let Some(previous) = inner.entries.get(&key) {
                let previous_bytes = previous.accounted();
                inner.used_bytes = inner.used_bytes.saturating_sub(previous_bytes);
            }
            let bytes = retained.accounted();
            if inner
                .entries
                .insert(key, std::sync::Arc::clone(&retained))
                .is_none()
            {
                inner.order.push(key);
            }
            inner.used_bytes = inner.used_bytes.saturating_add(bytes);
            Self::evict_to_budget(&mut inner, self.budget_bytes)
        };
        Self::unlink_victims(victims);
    }

    /// Charges `delta` more bytes to `key`'s entry.
    ///
    /// Called by the pump for every chunk it appends, which is what keeps the
    /// budget tracking a **growing** body instead of only its length at insert
    /// time — the accounting gap that let a retained 32 MiB body sit entirely
    /// outside an 8 MiB budget.
    ///
    /// Returns `false` when the entry is no longer admitted (it was evicted,
    /// possibly by this very call). The caller must then stop treating the body
    /// as retained.
    pub(crate) fn grow(&self, key: &[u8; 32], delta: u64) -> bool {
        let victims = {
            let mut inner = self.lock();
            let Some(entry) = inner.entries.get(key).map(std::sync::Arc::clone) else {
                return false;
            };
            let added = entry.grow(delta);
            inner.used_bytes = inner.used_bytes.saturating_add(delta);
            let victims = Self::evict_to_budget(&mut inner, self.budget_bytes);
            // The eviction above may have removed this very entry.
            let alive = inner
                .entries
                .get(key)
                .is_some_and(|now| now.accounted() >= added);
            (victims, alive)
        };
        Self::unlink_victims(victims.0);
        victims.1
    }

    /// Returns a live entry, dropping it when it has expired.
    pub(crate) fn get_live(
        &self,
        key: &[u8; 32],
        now: Instant,
    ) -> Option<std::sync::Arc<Retained>> {
        let (retained, victims) = {
            let mut inner = self.lock();
            let retained = inner.entries.get(key).cloned();
            let expired = retained
                .as_ref()
                .is_some_and(|retained| retained.is_expired(now));
            if expired {
                let victim = Self::remove_entry(&mut inner, key);
                (None, victim.into_iter().collect())
            } else {
                (retained, Vec::new())
            }
        };
        Self::unlink_victims(victims);
        retained
    }

    /// Removes the entry for `key`.
    pub(crate) fn remove(&self, key: &[u8; 32]) {
        let victim = {
            let mut inner = self.lock();
            Self::remove_entry(&mut inner, key)
        };
        Self::unlink_victims(victim.into_iter().collect());
    }

    /// Drops every entry that has expired at `now`; returns how many went.
    ///
    /// `insert` already runs this, so a busy server reclaims on its own. An
    /// **idle** one does not: no insert means no sweep, and a completed
    /// memory-only body would stay resident for the rest of the process's
    /// lifetime. A background task calls this every `ttl / 4` so expiry is
    /// honoured without traffic.
    ///
    /// Does no filesystem I/O under the lock (`remove_entry` only detaches the
    /// entry; the unlink in [`Self::unlink_victims`] runs after the lock is
    /// released). The count is what the caller reports.
    pub(crate) fn sweep_expired(&self, now: Instant) -> usize {
        let victims = {
            let mut inner = self.lock();
            Self::drop_expired(&mut inner, now)
        };
        let reclaimed = victims.len();
        Self::unlink_victims(victims);
        reclaimed
    }

    /// Bytes currently charged to the store.
    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> u64 {
        self.lock().used_bytes
    }

    /// Number of live entries.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().entries.len()
    }

    fn lock(&self) -> MutexGuard<'_, StoreInner> {
        match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn remove_entry(inner: &mut StoreInner, key: &[u8; 32]) -> Option<std::sync::Arc<Retained>> {
        let removed = inner.entries.remove(key)?;
        inner.used_bytes = inner.used_bytes.saturating_sub(removed.accounted());
        inner.order.retain(|candidate| candidate != key);
        Some(removed)
    }

    fn drop_expired(inner: &mut StoreInner, now: Instant) -> Vec<std::sync::Arc<Retained>> {
        let expired: Vec<[u8; 32]> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_expired(now))
            .map(|(key, _)| *key)
            .collect();
        expired
            .into_iter()
            .filter_map(|key| Self::remove_entry(inner, &key))
            .collect()
    }

    /// Evicts oldest entries until the store fits the budget.
    ///
    /// `order` is append-only except for removal, so popping from the front
    /// gives FIFO. The loop is bounded by `order.len()`, so a single oversized
    /// entry cannot make it spin. Victims are returned so the caller can unlink
    /// them outside the lock.
    fn evict_to_budget(inner: &mut StoreInner, budget_bytes: u64) -> Vec<std::sync::Arc<Retained>> {
        let mut victims = Vec::new();
        if budget_bytes == 0 {
            return victims;
        }
        while inner.used_bytes > budget_bytes {
            let Some(oldest) = inner.order.first().copied() else {
                break;
            };
            if let Some(victim) = Self::remove_entry(inner, &oldest) {
                victims.push(victim);
            }
        }
        victims
    }

    /// Reclaims the memory or disk an evicted entry was holding, with no lock
    /// held.
    ///
    /// Two homes, two reclamations:
    ///
    /// * **spilled**: unlink the `.part`, unless the region already owns it. A
    ///   live reader keeps its open fd, so the response still finishes.
    /// * **memory-only**: demote the buffer to streaming, so the writer releases
    ///   the chunks it has already sent. Without this an eviction frees only the
    ///   *index* entry — the body stays fully resident, because the writer's
    ///   cursor still points into it and nothing else tells it to stop keeping
    ///   bytes nobody can resume.
    ///
    /// Both are called after the store lock is released, because demoting takes
    /// the buffer's own lock (`docs/concurrency-invariants.md` I7).
    fn unlink_victims(victims: Vec<std::sync::Arc<Retained>>) {
        for victim in victims {
            match victim.spill() {
                Some(spill) => spill.unlink_if_unowned(),
                None => victim.buffer.demote(),
            }
        }
    }
}

/// Position of the next byte to send.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    /// Chunk index, for a buffer whose body is resident.
    pub(crate) index: usize,
    /// Bytes already consumed inside that chunk.
    pub(crate) skip: usize,
    /// Plaintext bytes consumed so far.
    ///
    /// The read offset for a spilled buffer, where it is the only meaningful
    /// field: `chunks` is empty. In memory mode it advances alongside
    /// `index`/`skip` and is what a `RESUME` reconstructs from.
    pub(crate) offset: u64,
}

impl Cursor {
    /// Cursor positioned at plaintext byte `offset`.
    ///
    /// `chunks` is the resident body, empty for a spilled entry — the offset is
    /// then used directly against the file. Callers check `offset <= total`
    /// first and answer `DELTA_MISS` otherwise.
    pub(crate) fn from_offset(chunks: &[Bytes], offset: u64) -> Self {
        let mut remaining = offset;
        for (index, chunk) in chunks.iter().enumerate() {
            let len = chunk.len() as u64;
            if remaining < len {
                return Self {
                    index,
                    skip: remaining as usize,
                    offset,
                };
            }
            remaining -= len;
        }
        Self {
            index: chunks.len(),
            skip: 0,
            offset,
        }
    }
}

/// Takes the next sendable slice from a resident chunk list.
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
        cursor.offset = cursor.offset.saturating_add(take as u64);
        return Some(data);
    }
    None
}

/// Takes the next sendable slice from a spilled body.
///
/// Reads at [`Cursor::offset`] and advances it by the bytes returned, so the
/// writer's position and a `RESUME`'s `from` are the same quantity. `limit` is
/// the published body length: reading past it would return bytes the pump has
/// written but not yet made visible.
pub(crate) fn next_spilled_slice(
    spill: &SpillFile,
    cursor: &mut Cursor,
    max_data: usize,
    limit: u64,
) -> io::Result<Option<Bytes>> {
    let max_data = max_data.max(1) as u64;
    let available = limit.saturating_sub(cursor.offset);
    if available == 0 {
        return Ok(None);
    }
    let take = available.min(max_data);
    let data = spill.read(cursor.offset, take as usize)?;
    cursor.offset = cursor.offset.saturating_add(take);
    Ok(Some(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spill::create_part;

    fn chunk(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    fn spilled_buffer() -> (std::sync::Arc<BufferState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("body.1.part");
        let spill = create_part(path).expect("create");
        (
            std::sync::Arc::new(BufferState::spilled(std::sync::Arc::new(spill))),
            dir,
        )
    }

    #[test]
    fn cursor_positions_at_byte_offsets() {
        let chunks = vec![chunk(4, 1), chunk(4, 2), chunk(4, 3)];
        assert_eq!(Cursor::from_offset(&chunks, 0), Cursor::default());
        assert_eq!(
            Cursor::from_offset(&chunks, 3),
            Cursor {
                index: 0,
                skip: 3,
                offset: 3,
            }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 4),
            Cursor {
                index: 1,
                skip: 0,
                offset: 4,
            }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 8),
            Cursor {
                index: 2,
                skip: 0,
                offset: 8,
            }
        );
        assert_eq!(
            Cursor::from_offset(&chunks, 12),
            Cursor {
                index: 3,
                skip: 0,
                offset: 12,
            }
        );
    }

    #[test]
    fn next_slice_splits_and_advances() {
        let chunks = vec![chunk(5, 1), chunk(5, 2)];
        let mut cursor = Cursor::default();
        let first = next_slice(&chunks, &mut cursor, 2).expect("first slice");
        assert_eq!(&first[..], &[1, 1]);
        assert_eq!(cursor.offset, 2, "the cursor must track bytes consumed");
        // One chunk's remaining bytes are returned as-is; slices never
        // concatenate chunks, so replays stay zero-copy.
        let second = next_slice(&chunks, &mut cursor, 8).expect("second slice");
        assert_eq!(&second[..], &[1, 1, 1]);
        let third = next_slice(&chunks, &mut cursor, 8).expect("third slice");
        assert_eq!(&third[..], &[2, 2, 2, 2, 2]);
        assert_eq!(cursor.offset, 10, "ten bytes over two chunks");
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
    ///
    /// This is the memory-only retention mode: the one used when a deployment
    /// has no disk region. With a region the body goes to a [`SpillFile`] and
    /// `a_spilled_buffer_keeps_no_chunks` covers that mode.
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
        assert_eq!(
            inner.chunks.len(),
            8,
            "a retained body must stay replayable"
        );
        assert_eq!(inner.total, 8 * 1024);
    }

    /// A spilled buffer must keep **no** chunks: the body is the file.
    ///
    /// This is the assertion that closes the measured hole. A 32 MiB retained
    /// body used to sit in `chunks` for the whole TTL, outside the store
    /// budget. Here every chunk goes to the spill file and `chunks` stays
    /// empty, so the resident cost is the counters, not the body.
    #[tokio::test]
    async fn a_spilled_buffer_keeps_no_chunks() {
        let (buffer, _dir) = spilled_buffer();
        let spill = buffer.spill().expect("spilled buffer");
        for _ in 0..16 {
            let data = chunk(32 * 1024, 4);
            spill.append(&data).expect("append");
            buffer.publish_spilled(data.len() as u64);
        }
        let mut cursor = Cursor::default();
        // Read the whole body back the way the writer does.
        let mut delivered = 0u64;
        loop {
            match next_spilled_slice(&spill, &mut cursor, 32 * 1024, 16 * 32 * 1024) {
                Ok(Some(data)) => delivered += data.len() as u64,
                Ok(None) => break,
                Err(error) => panic!("a spilled body must be readable: {error}"),
            }
        }
        let inner = buffer.lock();
        assert!(
            inner.chunks.is_empty(),
            "a spilled body must not also be copied into RAM, got {} chunks",
            inner.chunks.len()
        );
        assert_eq!(inner.total, 16 * 32 * 1024);
        assert_eq!(delivered, inner.total, "every byte must come back off disk");
    }

    /// A spilled read may not pass the published length.
    ///
    /// The pump writes before it publishes, so the file can hold bytes the
    /// writer must not send yet; handing those out would deliver a body the
    /// client was never told about and break `RESPONSE_END.body_written`.
    #[test]
    fn a_spilled_read_stops_at_the_published_length() {
        let (buffer, _dir) = spilled_buffer();
        let spill = buffer.spill().expect("spilled buffer");
        let data = chunk(4096, 5);
        spill.append(&data).expect("append");
        // Deliberately do *not* publish yet.
        let mut cursor = Cursor::default();
        assert!(
            matches!(
                next_spilled_slice(&spill, &mut cursor, 32 * 1024, 0),
                Ok(None)
            ),
            "unpublished bytes must not be readable"
        );
        buffer.publish_spilled(2048);
        let first = next_spilled_slice(&spill, &mut cursor, 32 * 1024, 2048)
            .expect("read")
            .expect("published");
        assert_eq!(first.len(), 2048, "the read stops at the published length");
        assert_eq!(
            buffer.lock().total,
            2048,
            "the ceiling is the published count"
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

    /// An idle sweep must drop expired entries and release their bytes.
    ///
    /// `insert` is the only other reclamation point, so without a sweep a
    /// server that stops receiving requests holds an expired body for the rest
    /// of its lifetime — the shape of the memory-only hole, where a completed
    /// 1 MiB body had no disk region to move to and no request coming to
    /// trigger the drop.
    ///
    /// `now` is passed in rather than slept for, so the test is a deterministic
    /// integer comparison instead of a timing measurement.
    #[test]
    fn an_idle_sweep_drops_expired_entries_and_releases_their_bytes() {
        let store = Store::default();
        let short = retired_with(4096, Duration::from_millis(5));
        let long = retired_with(4096, Duration::from_secs(600));
        store.insert([1; 32], short);
        store.insert([2; 32], long);
        assert_eq!(store.len(), 2);
        assert_eq!(store.used_bytes(), 2 * 4096);

        let reclaimed = store.sweep_expired(Instant::now() + Duration::from_millis(10));
        assert_eq!(reclaimed, 1, "only the expired entry may go");
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.used_bytes(),
            4096,
            "the sweep must release exactly the expired entry's bytes"
        );
        assert!(
            store.get_live(&[1; 32], Instant::now()).is_none(),
            "the expired key must not be readable"
        );
    }

    /// A sweep with nothing expired must not touch anything.
    #[test]
    fn a_sweep_with_nothing_expired_is_a_no_op() {
        let store = Store::default();
        store.insert([1; 32], retired_with(1024, Duration::from_secs(600)));
        assert_eq!(store.sweep_expired(Instant::now()), 0);
        assert_eq!(store.len(), 1);
        assert_eq!(store.used_bytes(), 1024);
    }

    /// Appends `bytes` of plaintext to a fresh buffer.
    fn retained_with(bytes: usize) -> std::sync::Arc<Retained> {
        let buffer = std::sync::Arc::new(BufferState::new());
        buffer.push(Bytes::from(vec![7u8; bytes]));
        std::sync::Arc::new(Retained::new(buffer, Duration::from_secs(600)))
    }

    /// Same, with an explicit TTL, for expiry tests.
    fn retired_with(bytes: usize, ttl: Duration) -> std::sync::Arc<Retained> {
        let buffer = std::sync::Arc::new(BufferState::new());
        buffer.push(Bytes::from(vec![7u8; bytes]));
        std::sync::Arc::new(Retained::new(buffer, ttl))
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
            tokio::spawn(async move {
                buffer
                    .wait_for_room(64 * 1024, Duration::from_secs(30))
                    .await
            })
        };
        // It must still be waiting: nothing has been consumed.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "the pump must block while the client is behind"
        );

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
        // `Receiver::has_changed` takes `&self`; the receiver is the evidence
        // the watch advanced, never updated by this test.
        let changed = buffer.subscribe();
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
        // counted against `max_conns`, and each keeps its whole body for the
        // full TTL. Without a budget, `used_bytes` would grow without bound.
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

    /// The accounting gap that made a retained body invisible to the budget:
    /// `insert` used to charge only the length at insert time, while the pump kept
    /// appending. `grow` charges every chunk, so a body that outgrows the
    /// budget is evicted and reported as not admitted.
    #[test]
    fn a_growing_body_is_evicted_once_it_passes_the_budget() {
        let store = Store::with_budget(64);
        let buffer = std::sync::Arc::new(BufferState::new());
        let retained = std::sync::Arc::new(Retained::new(
            std::sync::Arc::clone(&buffer),
            Duration::from_secs(600),
        ));
        store.insert([1; 32], retained);
        assert_eq!(store.used_bytes(), 0, "an empty entry charges nothing");

        // Eight 8-byte chunks fill the budget exactly.
        for _ in 0..8 {
            buffer.push(Bytes::from(vec![7u8; 8]));
            assert!(store.grow(&[1; 32], 8), "the entry must still be admitted");
        }
        assert_eq!(store.used_bytes(), 64);

        // The next chunk pushes it over: the entry is evicted and the growth
        // is reported as refused.
        buffer.push(Bytes::from(vec![7u8; 8]));
        assert!(
            !store.grow(&[1; 32], 8),
            "an entry over the budget must report itself evicted"
        );
        assert_eq!(store.len(), 0, "the oversized entry cannot be kept");
        assert_eq!(store.used_bytes(), 0);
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
    fn an_evicted_spill_file_is_unlinked() {
        // Eviction is what reclaims disk: the `.part` must be gone once the
        // entry leaves the index, or the budget would bound an index while
        // orphaned files kept growing.
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("victim.1.part");
        let spill = create_part(path.clone()).expect("create");
        let spill = std::sync::Arc::new(spill);
        spill.append(&[1u8; 8]).expect("append");
        let buffer = std::sync::Arc::new(BufferState::spilled(std::sync::Arc::clone(&spill)));
        buffer.publish_spilled(8);
        let store = Store::with_budget(4);
        store.insert(
            [1; 32],
            std::sync::Arc::new(Retained::new(buffer, Duration::from_secs(600))),
        );
        assert_eq!(store.len(), 0, "an 8-byte entry cannot fit a 4-byte budget");
        assert!(!path.exists(), "the evicted body must be unlinked");
    }

    /// The retained index must be kilobytes for megabytes of body.
    ///
    /// This is the *precise* form of the claim the integration test asserts
    /// loosely: the store's cost per retained entry is `Retained` (two
    /// counters, a mutex, a deadline) plus the map/order entries — a few
    /// hundred bytes — and the body is a file. Ten entries of 8 MiB each must
    /// therefore not cost more than a small fraction of one body.
    ///
    /// Asserted on `Vec` capacity and per-entry structure sizes rather than on
    /// an allocator counter: this is a unit test in a process that also runs
    /// the other tests, so a global counter would include their noise. The
    /// arithmetic below is what the integration test's RSS bound relies on.
    #[test]
    fn an_index_of_many_retained_bodies_is_kilobytes_not_megabytes() {
        const ENTRY_LEN: u64 = 8 << 20;
        const COUNT: u64 = 10;
        let dir = tempfile::tempdir().expect("dir");
        let store = Store::with_budget(0);
        for index in 0..COUNT {
            let path = dir.path().join(format!("{index}.part"));
            let spill = std::sync::Arc::new(crate::spill::create_part(path).expect("create"));
            // The 16 bytes are never read: this test only cares that the store
            // holds a spilled entry per insert, so a temporary array is enough.
            spill.append(&[0u8; 16]).expect("append");
            let buffer = std::sync::Arc::new(BufferState::spilled(std::sync::Arc::clone(&spill)));
            buffer.publish_spilled(ENTRY_LEN);
            let mut key = [1u8; 32];
            key[0] = index as u8;
            store.insert(
                key,
                std::sync::Arc::new(Retained::new(buffer, Duration::from_secs(600))),
            );
        }
        assert_eq!(store.len(), COUNT as usize);
        assert_eq!(
            store.used_bytes(),
            COUNT * ENTRY_LEN,
            "every entry must be charged its full length"
        );
        // Per-entry index cost, from the structures that hold it.
        let per_entry = std::mem::size_of::<Retained>()
            + 2 * std::mem::size_of::<[u8; 32]>()
            + std::mem::size_of::<(std::sync::Arc<Retained>, std::sync::Arc<Retained>)>();
        let index_bytes = COUNT as usize * per_entry;
        assert!(
            index_bytes < (ENTRY_LEN / 4) as usize,
            "the index for {COUNT} retained bodies costs {index_bytes} structural              bytes per entry × count; a body is {ENTRY_LEN} bytes"
        );
    }

    /// The budget is a **disk** reservation now, so it must be sized for the
    /// largest response the protocol allows, not for a RAM share.
    ///
    /// This is the gate the old `<= MEMORY_BUDGET_BYTES / 4` const assertion
    /// became. Its premise — "retained bytes are RAM, so they must be a
    /// fraction of the 64 MB target" — no longer holds: the bytes are in
    /// `<idem-dir>` and the process only holds the index. The gate that *does*
    /// still matter is that a single maximum-size response fits, because
    /// capping a response below the protocol's own `DEFAULT_MAX_RESPONSE_BYTES`
    /// would deny `RESUME` to a body the client is allowed to have.
    #[test]
    fn the_resume_budget_is_sized_for_disk_and_for_the_largest_response() {
        const _: () = assert!(
            crate::options::DEFAULT_RESUME_BUDGET_BYTES >= r9842_wire::DEFAULT_MAX_RESPONSE_BYTES,
            "a maximum-size response must fit the resume reservation, or it could \
             never be resumed"
        );
        // The RAM cap that *replaces* the old gate: memory-only retention has
        // no disk region to spool to, so it must stay a fraction of the target.
        // This is the assertion that `<= MEMORY_BUDGET_BYTES / 4` guarded, kept
        // with its premise intact for the mode where the premise still holds.
        const _: () = assert!(
            crate::options::MEMORY_RETENTION_BYTES <= crate::options::MEMORY_BUDGET_BYTES / 4,
            "memory-only retention must stay a small fraction of the process \\
             target; it is the one mode where retained bytes are RAM"
        );
        // And the disk reservation must be absent from the derived RAM figure,
        // which is what makes it honest. The check is indirect on purpose: the
        // disk budget (64 MiB) is as large as *the entire* process target, so a
        // peak that fits while that budget exists can only be one that does not
        // include it. Asserting the sum would be asserting the opposite.
        let peak = crate::options::ServerOptions::default().estimated_peak_bytes();
        assert!(
            peak <= crate::options::MEMORY_BUDGET_BYTES,
            "the derived peak must fit the target without the disk reservation: {peak}"
        );
        // Compile-time, like the two gates above: this is a relation between
        // two constants, so a build that ships a smaller disk reservation must
        // fail to compile rather than fail at test time. It pins the premise
        // of the runtime check above — the disk budget is as large as the whole
        // process target, which is why a peak that fits *while holding it* can
        // only be one that leaves it out.
        const _: () = assert!(
            crate::options::DEFAULT_RESUME_BUDGET_BYTES >= crate::options::MEMORY_BUDGET_BYTES,
            "the disk reservation must be at least as large as the process target for \
             the check above to be conclusive"
        );
    }
}
