//! Bridge between asynchronous frame reads and the synchronous zstd decoder.
//!
//! `r9842_codec::StreamDecoder` is a synchronous `BufRead` consumer. The
//! session receives compressed chunks asynchronously, so the chunks are pushed
//! into a small `Mutex`-guarded queue and [`Feed`] exposes it as a `BufRead`:
//!
//! - a queued chunk is handed out zero-copy as a [`Bytes`] slice;
//! - an empty queue while the response is still open returns
//!   [`io::ErrorKind::WouldBlock`], which the reader treats as "read another
//!   frame and retry";
//! - an empty queue after `RESPONSE_END` returns EOF, so a truncated zstd
//!   stream surfaces as a decoder error.
//!
//! The mutex is a short-lived data hand-off (never held across an `.await`); it
//! is not used to enforce one-reader-at-a-time (the `&mut Session` borrow does
//! that).

use std::io::{self, BufRead, ErrorKind};
use std::sync::{Arc, Mutex};

use bytes::{Buf, Bytes, BytesMut};

use crate::error::SessionError;

/// Compressed bytes waiting for the decoder plus the end-of-stream flag.
#[derive(Debug, Default)]
pub(crate) struct FeedState {
    pending: BytesMut,
    eof: bool,
}

/// Appends compressed bytes for the decoder.
pub(crate) fn push(state: &Mutex<FeedState>, data: &[u8]) -> Result<(), SessionError> {
    let mut guard = state
        .lock()
        .map_err(|_| SessionError::Unusable("compressed stream feed is poisoned"))?;
    guard.pending.extend_from_slice(data);
    Ok(())
}

/// Number of compressed bytes still queued for the decoder.
pub(crate) fn pending_len(state: &Mutex<FeedState>) -> Result<usize, SessionError> {
    let guard = state
        .lock()
        .map_err(|_| SessionError::Unusable("compressed stream feed is poisoned"))?;
    Ok(guard.pending.len())
}

/// Marks the compressed stream as complete.
pub(crate) fn close(state: &Mutex<FeedState>) -> Result<(), SessionError> {
    let mut guard = state
        .lock()
        .map_err(|_| SessionError::Unusable("compressed stream feed is poisoned"))?;
    guard.eof = true;
    Ok(())
}

/// A `BufRead` view of the shared queue, owned by the zstd decoder.
pub(crate) struct Feed {
    state: Arc<Mutex<FeedState>>,
    head: Bytes,
}

impl Feed {
    /// Wraps the shared queue.
    pub(crate) fn new(state: Arc<Mutex<FeedState>>) -> Self {
        Self {
            state,
            head: Bytes::new(),
        }
    }

    /// Compressed bytes the decoder has not consumed yet (queued plus the
    /// chunk currently handed to zstd).
    pub(crate) fn buffered(&self, state: &Mutex<FeedState>) -> Result<usize, SessionError> {
        Ok(self.head.len() + pending_len(state)?)
    }
}

impl io::BufRead for Feed {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.head.is_empty() {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| io::Error::other("compressed stream feed is poisoned"))?;
            if guard.pending.is_empty() {
                if guard.eof {
                    return Ok(&[]);
                }
                return Err(io::Error::from(ErrorKind::WouldBlock));
            }
            self.head = guard.pending.split().freeze();
        }
        Ok(&self.head)
    }

    fn consume(&mut self, amount: usize) {
        let consumed = amount.min(self.head.len());
        self.head.advance(consumed);
        if self.head.is_empty() {
            self.head = Bytes::new();
        }
    }
}

impl io::Read for Feed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let data = self.fill_buf()?;
        if data.is_empty() {
            return Ok(0);
        }
        let len = data.len().min(buf.len());
        buf[..len].copy_from_slice(&data[..len]);
        self.consume(len);
        Ok(len)
    }
}
