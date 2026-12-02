//! Error type for history setup.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Errors reported by [`DiskHistory::open`](crate::DiskHistory::open).
///
/// Runtime operations (`remember`, `pick`, `forget`) treat the history as a
/// best-effort cache and never surface an error; only opening the store can
/// fail because there is no usable directory to fall back to.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HistoryError {
    /// A directory or body operation failed.
    #[error("history I/O error at {}: {source}", .path.display())]
    Io {
        /// Path whose operation failed.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },

    /// A regular file already occupies the history directory path.
    #[error("history path {} exists but is not a directory", .path.display())]
    NotADirectory {
        /// Path that was passed to `open`.
        path: PathBuf,
    },
}

impl HistoryError {
    pub(crate) fn io(path: &std::path::Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}
