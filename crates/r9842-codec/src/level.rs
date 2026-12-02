//! Semantic zstd compression levels and size-based selection.

/// Semantic zstd compression levels.
///
/// The numeric values are zstd levels. They are a small, portable subset of
/// the range zstd accepts; callers that need a level outside this set should
/// extend the enum rather than bypass it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(i32)]
pub enum Level {
    /// zstd level 1: fastest.
    Fast = 1,
    /// zstd level 3: zstd's own default.
    Default = 3,
    /// zstd level 6: used for delta bodies above 8 MiB.
    ///
    /// This is not part of the body-level scale; it exists so
    /// [`pick_delta_level`] can mirror the Go reference implementation's
    /// `PickDeltaLevel` exactly.
    Delta = 6,
    /// zstd level 9: good ratio with bounded memory.
    Better = 9,
    /// zstd level 12: body level for the 2–8 MiB range.
    ///
    /// This mirrors the Go reference implementation's `PickLevel` middle tier.
    Balanced = 12,
    /// zstd level 19: best ratio, much slower.
    Best = 19,
}

impl Level {
    /// Returns the numeric zstd level.
    #[must_use]
    pub const fn zstd(self) -> i32 {
        self as i32
    }
}

impl From<Level> for i32 {
    fn from(level: Level) -> Self {
        level.zstd()
    }
}

/// Picks the compression level for a plain request/response body.
///
/// Mirrors the Go reference implementation's `PickLevel` exactly:
///
/// - `len <= 2 MiB` → [`Level::Best`] (19)
/// - `len <= 8 MiB` → [`Level::Balanced`] (12)
/// - larger → [`Level::Better`] (9)
///
/// The choice only affects compressed size and CPU time, never decodability.
#[must_use]
pub const fn pick_body_level(len: usize) -> Level {
    if len <= 2 * 1024 * 1024 {
        Level::Best
    } else if len <= 8 * 1024 * 1024 {
        Level::Balanced
    } else {
        Level::Better
    }
}

/// Picks the compression level for a delta (dcz2) body.
///
/// - `len <= 8 MiB` → [`Level::Better`] (9)
/// - larger → [`Level::Delta`] (6)
///
/// This matches the Go reference implementation's `PickDeltaLevel`. Most delta
/// bytes are dictionary copies whose cost is independent of the level; level 9
/// keeps the encoder's per-request memory far below level 19 at almost no size
/// cost. The chosen level only affects compressed size and speed, not what a
/// decoder can read.
#[must_use]
pub const fn pick_delta_level(len: usize) -> Level {
    if len <= 8 * 1024 * 1024 {
        Level::Better
    } else {
        Level::Delta
    }
}
