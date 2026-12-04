//! The disk-backed history store.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use r9842_codec::BaseId;

use crate::error::HistoryError;
use crate::naming::{
    FORMAT_FILE, FORMAT_MARKER, body_name, is_own_name, is_temp_name, parse_body_name, temp_name,
    unique_tick,
};
use crate::sketch::{BLOCK_SIZE, scan_reuse, sketch_for, window_hashes};

/// A baseline chosen for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedBase {
    /// Content id of the baseline; also its on-disk body name.
    pub id: BaseId,
    /// Plaintext baseline loaded from disk.
    pub body: Vec<u8>,
    /// Bytes of the baseline covered by 4 KiB block hits.
    ///
    /// The client uses this for wire-size estimation
    /// (`est ≈ 0.2 × (len(body) − reused)`). Like the reference scanner it can
    /// exceed `body.len()` by less than one block.
    pub reused_bytes: usize,
}

/// An immutable index entry. The sketch is shared through `Arc` snapshots so
/// a pick copies pointers, not fingerprints.
struct Candidate {
    id: BaseId,
    size: usize,
    path: PathBuf,
    sketch: Vec<u64>,
}

struct Inner {
    /// Newest first; FIFO eviction pops from the back.
    items: Vec<Arc<Candidate>>,
    used_bytes: u64,
}

/// Content-addressed history of recently sent bodies.
///
/// Bodies live on disk; memory only holds one 64-bit fingerprint per aligned
/// 4 KiB block. See the [crate documentation](crate) for the directory layout,
/// retention policy and locking behaviour.
pub struct DiskHistory {
    dir: PathBuf,
    budget_bytes: u64,
    inner: Mutex<Inner>,
}

impl DiskHistory {
    /// Opens (or creates) the history directory `dir` with a total byte
    /// budget.
    ///
    /// The directory must contain a `format` file whose content is exactly
    /// `r9842-history/1`. If the file is missing or different, every name this
    /// crate owns is deleted and the marker is rewritten. Foreign files are
    /// never touched.
    ///
    /// Existing bodies are re-indexed by modification time (newest first).
    /// Bodies smaller than 4 KiB, or beyond the byte budget, are deleted.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError`] when the path is not a directory, the
    /// directory cannot be created, read or repaired, or the format marker
    /// cannot be written.
    pub fn open(dir: PathBuf, budget_bytes: u64) -> Result<Self, HistoryError> {
        ensure_directory(&dir)?;
        let marker = dir.join(FORMAT_FILE);
        let marker_ok = match fs::read(&marker) {
            Ok(bytes) => bytes.as_slice() == FORMAT_MARKER,
            Err(_) => false,
        };
        if marker_ok {
            remove_stale_temps(&dir);
        } else {
            wipe_own_files(&dir).map_err(|error| HistoryError::io(&dir, error))?;
            write_private(&marker, FORMAT_MARKER)
                .map_err(|error| HistoryError::io(&marker, error))?;
        }
        let (items, used_bytes) = rebuild_index(&dir, budget_bytes)?;
        Ok(Self {
            dir,
            budget_bytes,
            inner: Mutex::new(Inner { items, used_bytes }),
        })
    }

    /// Remembers a body sent on the wire and returns its content id.
    ///
    /// Bodies smaller than 4 KiB cannot cover one block, so they are not
    /// stored; the id is still returned. A body larger than the whole budget
    /// is not written either. A body whose id is already indexed is not
    /// written again. Retention is FIFO under the byte budget: the oldest
    /// bodies are deleted (index entry and file) until the store fits.
    ///
    /// Disk failures are not reported: the body is simply not retained.
    pub fn remember(&self, body: &[u8]) -> BaseId {
        let id = BaseId::hash(body);
        let Ok(size) = u64::try_from(body.len()) else {
            return id;
        };
        if body.len() < BLOCK_SIZE || size > self.budget_bytes {
            return id;
        }
        {
            let guard = self.inner();
            if guard.items.iter().any(|candidate| candidate.id == id) {
                return id;
            }
        }

        let sketch = sketch_for(body);

        // Index **before** the disk write, and only keep the entry once the
        // write reports success.
        //
        // Why the order matters: `pick` reads the in-memory index. The old
        // order was write-then-index, so with concurrent requests the index
        // always lagged behind the disk write and `pick` returned `None` for
        // every request until the blocking pool caught up — measured on
        // 2026-12-04 as a 0% delta hit rate while Go (synchronous store) hit
        // 99.5%. A `pick` that races the write simply fails `fs::read` and
        // skips that candidate (`continue` below), so a transiently-missing
        // file is already handled.
        let candidate = Arc::new(Candidate {
            id,
            size: body.len(),
            path: self.dir.join(body_name(&id)),
            sketch,
        });
        {
            let mut guard = self.inner();
            // A concurrent remember of the same body may have won the race;
            // both wrote identical bytes to the same content-addressed name.
            if guard.items.iter().any(|existing| existing.id == id) {
                return id;
            }
            guard.items.insert(0, candidate.clone());
            guard.used_bytes = guard.used_bytes.saturating_add(size);
        }

        if write_body(&self.dir, &id, body).is_err() {
            // The write failed: drop the index entry so a later `remember`
            // retries instead of pointing at a file that never existed.
            let mut guard = self.inner();
            if let Some(pos) = guard.items.iter().position(|existing| existing.id == id) {
                let removed = guard.items.remove(pos);
                guard.used_bytes = guard.used_bytes.saturating_sub(removed.size as u64);
            }
            return id;
        }

        // FIFO eviction. The unlink happens **outside** the lock: holding it
        // across `remove_file` is the same pattern that caused three production
        // lock-avalanches in the Go server (docs/concurrency-invariants.md I1 —
        // that spec governs this crate's design too).
        let victims = {
            let mut guard = self.inner();
            let mut victims = Vec::new();
            while guard.used_bytes > self.budget_bytes {
                let Some(victim) = guard.items.pop() else {
                    break;
                };
                guard.used_bytes = guard.used_bytes.saturating_sub(victim.size as u64);
                victims.push(victim);
            }
            victims
        };
        for victim in victims {
            let _ = fs::remove_file(&victim.path);
        }
        id
    }

    /// Picks the newest baseline whose 4 KiB block reuse ratio is at least
    /// 0.5 and whose body can still be loaded with the indexed length.
    ///
    /// The candidate list is snapshotted and scanned without the lock; at most
    /// one body is read from disk, also without the lock. A candidate whose
    /// file vanished, was truncated or was replaced is skipped in favour of
    /// the next older one.
    #[must_use]
    pub fn pick(&self, body: &[u8]) -> Option<PickedBase> {
        if body.len() < BLOCK_SIZE {
            return None;
        }
        let candidates: Vec<Arc<Candidate>> = {
            let guard = self.inner();
            guard.items.clone()
        };
        let windows = window_hashes(body);
        if windows.is_empty() {
            return None;
        }
        for candidate in candidates {
            if candidate.size < BLOCK_SIZE {
                continue;
            }
            let reused = scan_reuse(&windows, &candidate.sketch, candidate.size);
            // ratio >= 0.5, integer form: reused * 2 >= size.
            if reused < candidate.size.div_ceil(2) {
                continue;
            }
            let Ok(loaded) = fs::read(&candidate.path) else {
                continue;
            };
            if loaded.len() != candidate.size {
                continue;
            }
            return Some(PickedBase {
                id: candidate.id,
                body: loaded,
                reused_bytes: reused,
            });
        }
        None
    }

    /// Drops a candidate from the index and deletes its body file.
    ///
    /// Used when a server reports `DELTA_MISS` for this baseline. Returns
    /// `false` when the id was not indexed (or is [`BaseId::ZERO`]).
    pub fn forget(&self, id: &BaseId) -> bool {
        if id.is_zero() {
            return false;
        }
        // The unlink happens **outside** the lock, for the same reason as in
        // `remember`: holding the mutex across `fs::remove_file` is the
        // pattern behind three production lock-avalanches in the Go server
        // (docs/concurrency-invariants.md I1). `forget` runs on every
        // `DELTA_MISS`, so it is a request-path call, not a rare one.
        let removed = {
            let mut guard = self.inner();
            let Some(index) = guard.items.iter().position(|candidate| candidate.id == *id) else {
                return false;
            };
            let candidate = guard.items.remove(index);
            guard.used_bytes = guard.used_bytes.saturating_sub(candidate.size as u64);
            candidate
        };
        let _ = fs::remove_file(&removed.path);
        true
    }

    /// Number of retained bodies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner().items.len()
    }

    /// Returns `true` when no body is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total plaintext bytes of retained bodies.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.inner().used_bytes
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for DiskHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner();
        f.debug_struct("DiskHistory")
            .field("dir", &self.dir)
            .field("budget_bytes", &self.budget_bytes)
            .field("len", &inner.items.len())
            .field("bytes", &inner.used_bytes)
            .finish()
    }
}

/// One body discovered by the startup rebuild.
struct DiskBody {
    id: BaseId,
    name: String,
    size: u64,
    mtime: SystemTime,
}

/// Rebuilds the in-memory index from the names and sizes found on disk.
///
/// The newest prefix that fits the budget is kept; everything older (and every
/// body smaller than a block) is deleted. Sort ties fall back to the name so
/// rebuilding is deterministic on filesystems with coarse timestamps.
fn rebuild_index(
    dir: &Path,
    budget_bytes: u64,
) -> Result<(Vec<Arc<Candidate>>, u64), HistoryError> {
    let mut bodies = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| HistoryError::io(dir, error))? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id) = parse_body_name(name) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let mtime = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        bodies.push(DiskBody {
            id,
            name: name.to_owned(),
            size: metadata.len(),
            mtime,
        });
    }
    bodies.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)));

    let mut items = Vec::new();
    let mut used_bytes = 0u64;
    let mut admit = true;
    for body in bodies {
        let path = dir.join(&body.name);
        if !admit {
            let _ = fs::remove_file(&path);
            continue;
        }
        let announced = body.size;
        if announced < u64::try_from(BLOCK_SIZE).unwrap_or(u64::MAX) {
            let _ = fs::remove_file(&path);
            continue;
        }
        if announced > budget_bytes.saturating_sub(used_bytes) {
            let _ = fs::remove_file(&path);
            admit = false;
            continue;
        }
        let Ok(contents) = fs::read(&path) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        let size = contents.len();
        if size < BLOCK_SIZE {
            let _ = fs::remove_file(&path);
            continue;
        }
        let size_u64 = u64::try_from(size).unwrap_or(u64::MAX);
        if size_u64 > budget_bytes.saturating_sub(used_bytes) {
            let _ = fs::remove_file(&path);
            admit = false;
            continue;
        }
        used_bytes = used_bytes.saturating_add(size_u64);
        items.push(Arc::new(Candidate {
            id: body.id,
            size,
            path,
            sketch: sketch_for(&contents),
        }));
    }
    Ok((items, used_bytes))
}

fn ensure_directory(dir: &Path) -> Result<(), HistoryError> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(HistoryError::NotADirectory {
            path: dir.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_directory(dir).map_err(|error| HistoryError::io(dir, error))
        }
        Err(error) => Err(HistoryError::io(dir, error)),
    }
}

fn create_directory(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Deletes every file whose name this crate owns, then leaves the directory
/// itself alone. Foreign files and all directories survive.
fn wipe_own_files(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if is_own_name(name) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Best-effort removal of leftover `<hex>.<pid>.<nanos>.tmp` files.
///
/// Failures are ignored: a stale temp is harmless and will be retried on the
/// next open.
fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if is_temp_name(name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn write_body(dir: &Path, id: &BaseId, body: &[u8]) -> io::Result<()> {
    let target = dir.join(body_name(id));
    let observed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        });
    let temp = dir.join(temp_name(id, std::process::id(), unique_tick(observed)));
    if let Err(error) = write_private(&temp, body) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

/// Writes a file with owner-only permissions where the platform allows it.
///
/// Bodies are a rebuildable cache: no fsync, a crash may cost one delta base
/// and the next request simply sends full.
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
