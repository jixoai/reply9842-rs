//! Response streaming: head access, plaintext chunks, compression and SSE ids.

use std::fmt;
use std::io;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;

use r9842_codec::{Error as CodecError, StreamDecoder};
use r9842_wire::{
    DEFAULT_MAX_RESPONSE_BYTES, DecodePayload, ErrorFrame, FrameType, Headers, ResponseChunk,
    ResponseEncoding, ResponseEnd, ResponseHead,
};

use crate::error::SessionError;
use crate::feed::{self, Feed, FeedState};
use crate::session::Session;
use crate::sse::SseIdScanner;

/// Scratch size for each decoder read.
const DECODE_CHUNK: usize = 32 * 1024;

/// Longest possible zstd frame header (magic, descriptor, window descriptor,
/// dictionary id and frame content size).
///
/// Chunks are accumulated up to this many bytes before the decoder is created,
/// so the decoder's synchronous header peek can never block on the async feed.
/// A shorter response is decoded once `RESPONSE_END` closes the feed.
const ZSTD_MAX_HEADER: usize = 18;

/// Maximum accepted zstd window log for response streams (`docs/wire-v3.md`
/// §7: 27, i.e. a 128 MiB window).
const WINDOW_LOG_MAX: u32 = 27;

/// Plaintext ceiling for one response (`docs/wire-v3.md` §7/§9).
///
/// The effective limit is the smaller of this ceiling and
/// `RESPONSE_HEAD.body_len` when the head declares a length. A `body_len` of
/// `-1` means the producer states no length in advance, so only this ceiling
/// applies — a streaming response is cut off here rather than buffered without
/// limit. A resume starts from `ResumeSpec::from`, so the ceiling covers the
/// whole logical response, not just the bytes of the new legs.
const RESPONSE_LIMIT: u64 = DEFAULT_MAX_RESPONSE_BYTES;

/// One active response stream.
///
/// Borrowed from [`Session`] for its whole lifetime, so a session can only have
/// one reader. Dropping it before the response ends leaves the session unusable
/// (the remaining response frames would otherwise be consumed by the next
/// exchange); call [`Session::cancel`] first when the request id is known.
pub struct ResponseReader<'a, S> {
    session: &'a mut Session<S>,
    request_id: u64,
    head: Option<ResponseHead>,
    headers: Headers,
    encoding: ResponseEncoding,
    written: u64,
    /// Sum of `RESPONSE_CHUNK` payload lengths consumed on this stream.
    ///
    /// These are the bytes the server counted as `down_wire`: the compressed
    /// zstd stream when the head declared `Zstd`, the plaintext otherwise.
    /// Frame headers and the per-chunk `request_id` prefix are excluded.
    wire_payload: u64,
    /// Time to encode and write the request frame (uplink phase).
    write_time: Duration,
    /// Time from the request write finishing to the response head.
    head_wait_time: Duration,
    /// `RESPONSE_END` was received.
    finished: bool,
    /// `RESPONSE_END.body_written` awaiting the final plaintext check (zstd).
    declared_end: Option<u64>,
    /// The compressed stream was fully decoded.
    stream_complete: bool,
    /// The exchange ended normally or with an error already reported.
    terminal: bool,
    sse: SseIdScanner,
    feed: Option<Arc<Mutex<FeedState>>>,
    decoder: Option<StreamDecoder<Feed>>,
    prebuf: Vec<u8>,
    scratch: Vec<u8>,
    output: Vec<u8>,
}

impl<S> fmt::Debug for ResponseReader<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseReader")
            .field("request_id", &self.request_id)
            .field("status", &self.head.as_ref().map_or(0, |head| head.status))
            .field("encoding", &self.encoding)
            .field("written", &self.written)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<'a, S> ResponseReader<'a, S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    /// Builds a reader.
    ///
    /// `head` is `Some` for a fresh request or a resume whose status was
    /// already known. It is `None` when `RESUME_INFO.status == 0`; the reader
    /// then waits for the following `RESPONSE_HEAD`, which must carry the same
    /// request id.
    pub(crate) fn new(
        session: &'a mut Session<S>,
        request_id: u64,
        head: Option<ResponseHead>,
        encoding: ResponseEncoding,
        written: u64,
        write_time: Duration,
        head_wait_time: Duration,
    ) -> Self {
        let headers = match head.as_ref() {
            Some(head) => head.headers.clone(),
            None => Headers::default(),
        };
        Self {
            session,
            request_id,
            head,
            headers,
            encoding,
            written,
            wire_payload: 0,
            write_time,
            head_wait_time,
            finished: false,
            declared_end: None,
            stream_complete: false,
            terminal: false,
            sse: SseIdScanner::default(),
            feed: None,
            decoder: None,
            prebuf: Vec::new(),
            scratch: vec![0u8; DECODE_CHUNK],
            output: Vec::new(),
        }
    }

    /// Request id that names this response stream.
    #[must_use]
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Time to encode and write the request frame.
    #[must_use]
    pub fn request_write_time(&self) -> Duration {
        self.write_time
    }

    /// Time from the request write finishing to the response head.
    #[must_use]
    pub fn head_wait_time(&self) -> Duration {
        self.head_wait_time
    }

    /// Response head, waiting for it when a resumed stream has none yet.
    ///
    /// The wait is bounded by
    /// [`SessionConfig::head_timeout`](crate::SessionConfig::head_timeout) and
    /// uses phase `response head`. PING frames are answered while waiting.
    ///
    /// # Errors
    ///
    /// [`SessionError::Timeouts`] when the head does not arrive in time,
    /// [`SessionError::Remote`] for an `ERROR` frame and
    /// [`SessionError::Protocol`] for a foreign or unexpected frame.
    pub async fn head(&mut self) -> Result<&ResponseHead, SessionError> {
        self.wait_for_head().await?;
        self.head
            .as_ref()
            .ok_or_else(|| SessionError::protocol("response head is unavailable"))
    }

    /// Response status, or `0` while a resumed stream has no head yet.
    #[must_use]
    pub fn status(&self) -> u16 {
        self.head.as_ref().map_or(0, |head| head.status)
    }

    /// Response headers; empty while a resumed stream has no head yet.
    #[must_use]
    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    /// Response body encoding.
    ///
    /// For a resumed stream whose head has not arrived yet this reflects
    /// `RESUME_INFO.COMPRESSED`; `RESPONSE_HEAD.encoding` replaces it once the
    /// head arrives.
    #[must_use]
    pub fn encoding(&self) -> ResponseEncoding {
        self.encoding
    }

    /// Plaintext bytes produced so far.
    ///
    /// For a fresh request this starts at zero; for a resumed stream it starts
    /// at [`ResumeSpec::from`](crate::ResumeSpec::from), because the server
    /// resends plaintext from that offset. The value is the next resume offset.
    #[must_use]
    pub fn plaintext_written(&self) -> u64 {
        self.written
    }

    /// Sum of `RESPONSE_CHUNK` payload lengths consumed so far.
    ///
    /// This is the `down_wire` counterpart of [`Self::plaintext_written`]:
    /// compressed bytes for `encoding=zstd`, plaintext otherwise. It counts
    /// every chunk frame the reader consumed, including a chunk that carries
    /// only the zstd frame footer and therefore produces no plaintext.
    #[must_use]
    pub fn wire_payload(&self) -> u64 {
        self.wire_payload
    }

    /// Last SSE `id:` value seen; empty when none.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        self.sse.last()
    }

    /// Next plaintext chunk; `None` after `RESPONSE_END`.
    ///
    /// PING frames are answered transparently and PONG frames are ignored. For
    /// `encoding=1` the concatenated chunk payloads are decoded as one zstd
    /// stream with a window limit of 2^27; the returned bytes are always
    /// plaintext.
    ///
    /// # Errors
    ///
    /// [`SessionError::Remote`] for an `ERROR` frame,
    /// [`SessionError::Codec`] for corrupt or truncated compressed data,
    /// [`SessionError::Protocol`] for foreign request ids, a second head,
    /// plaintext beyond the smaller of the declared `body_len` and the
    /// protocol ceiling, and transport/decode errors.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, SessionError> {
        if self.finished && self.terminal {
            return Ok(None);
        }
        if self.head.is_none() {
            self.wait_for_head().await?;
        }
        if self.encoding == ResponseEncoding::Zstd {
            self.next_zstd().await
        } else {
            self.next_identity().await
        }
    }

    async fn next_identity(&mut self) -> Result<Option<Bytes>, SessionError> {
        loop {
            let frame = match self.session.read_frame_with_heartbeats().await {
                Ok(frame) => frame,
                Err(err) => return Err(self.session.fail_exchange(err)),
            };
            match frame.frame_type {
                FrameType::ResponseChunk => {
                    let chunk = match ResponseChunk::from_frame(&frame) {
                        Ok(chunk) => chunk,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    if chunk.request_id != self.request_id {
                        return Err(self.foreign_id("RESPONSE_CHUNK", chunk.request_id));
                    }
                    self.wire_payload = self.wire_payload.saturating_add(chunk.data.len() as u64);
                    if chunk.data.is_empty() {
                        continue;
                    }
                    self.account(chunk.data.len())?;
                    self.sse.scan(&chunk.data);
                    return Ok(Some(chunk.data));
                }
                FrameType::ResponseEnd => {
                    let end = match ResponseEnd::from_frame(&frame) {
                        Ok(end) => end,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    if end.request_id != self.request_id {
                        return Err(self.foreign_id("RESPONSE_END", end.request_id));
                    }
                    self.check_end(end.body_written)?;
                    self.complete();
                    return Ok(None);
                }
                FrameType::Error => {
                    let error = match ErrorFrame::from_frame(&frame) {
                        Ok(error) => error,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    return Err(self.remote(error));
                }
                FrameType::ResponseHead => return Err(self.duplicate_head()),
                FrameType::DeltaMiss => return Err(self.resume_miss()),
                other => {
                    self.session
                        .mark_unusable("unexpected frame during response");
                    return Err(SessionError::unexpected(other, "RESPONSE_CHUNK"));
                }
            }
        }
    }

    async fn next_zstd(&mut self) -> Result<Option<Bytes>, SessionError> {
        loop {
            if !self.output.is_empty() {
                return self.take_output();
            }

            if !self.stream_complete {
                if let Some(pump) = self.pump_decoder()? {
                    match pump {
                        Pump::Output => continue,
                        Pump::Completed => {
                            self.stream_complete = true;
                            if self.finished {
                                return self.finish_stream();
                            }
                        }
                        Pump::NeedsMore => {}
                    }
                } else if self.finished {
                    // `RESPONSE_END` arrived before the first chunk: an empty
                    // or header-only compressed response is invalid.
                    return Err(
                        self.invalid_compressed("compressed response ended without a zstd frame")
                    );
                }
            } else if self.finished {
                return self.finish_stream();
            }

            let frame = match self.session.read_frame_with_heartbeats().await {
                Ok(frame) => frame,
                Err(err) => return Err(self.session.fail_exchange(err)),
            };
            match frame.frame_type {
                FrameType::ResponseChunk => {
                    let chunk = match ResponseChunk::from_frame(&frame) {
                        Ok(chunk) => chunk,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    if chunk.request_id != self.request_id {
                        return Err(self.foreign_id("RESPONSE_CHUNK", chunk.request_id));
                    }
                    self.wire_payload = self.wire_payload.saturating_add(chunk.data.len() as u64);
                    if chunk.data.is_empty() {
                        continue;
                    }
                    if self.stream_complete {
                        self.session
                            .mark_unusable("chunk after the compressed stream ended");
                        return Err(SessionError::protocol(
                            "RESPONSE_CHUNK after the zstd stream was complete",
                        ));
                    }
                    if self.decoder.is_some() {
                        if let Some(state) = &self.feed {
                            feed::push(state, &chunk.data)?;
                        }
                    } else {
                        self.prebuf.extend_from_slice(&chunk.data);
                        if self.prebuf.len() >= ZSTD_MAX_HEADER {
                            self.start_decoder()?;
                        }
                    }
                }
                FrameType::ResponseEnd => {
                    let end = match ResponseEnd::from_frame(&frame) {
                        Ok(end) => end,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    if end.request_id != self.request_id {
                        return Err(self.foreign_id("RESPONSE_END", end.request_id));
                    }
                    // zstd completeness is not plaintext completeness: the
                    // resolved plaintext length is checked after the decoder
                    // drains, in `finish_stream`.
                    self.declared_end = Some(end.body_written);
                    self.finished = true;
                    if self.decoder.is_some() {
                        if let Some(state) = &self.feed {
                            feed::close(state)?;
                        }
                    } else if self.prebuf.is_empty() {
                        return Err(self
                            .invalid_compressed("compressed response ended without a zstd frame"));
                    } else {
                        self.start_decoder()?;
                        if let Some(state) = &self.feed {
                            feed::close(state)?;
                        }
                    }
                }
                FrameType::Error => {
                    let error = match ErrorFrame::from_frame(&frame) {
                        Ok(error) => error,
                        Err(err) => {
                            return Err(self.session.fail_unusable(SessionError::Frame(err)));
                        }
                    };
                    return Err(self.remote(error));
                }
                FrameType::ResponseHead => return Err(self.duplicate_head()),
                FrameType::DeltaMiss => return Err(self.resume_miss()),
                other => {
                    self.session
                        .mark_unusable("unexpected frame during compressed response");
                    return Err(SessionError::unexpected(other, "RESPONSE_CHUNK"));
                }
            }
        }
    }

    /// Creates the streaming decoder from the buffered prefix.
    fn start_decoder(&mut self) -> Result<(), SessionError> {
        let state = Arc::new(Mutex::new(FeedState::default()));
        feed::push(&state, &self.prebuf)?;
        self.prebuf.clear();
        let feed = Feed::new(Arc::clone(&state));
        // `docs/wire-v3.md` §7/§9: a response zstd stream must not declare a
        // window above 2^27.
        let decoder = match StreamDecoder::new_with_window_log_max(feed, WINDOW_LOG_MAX) {
            Ok(decoder) => decoder.single_frame(),
            Err(err) => {
                self.session.mark_unusable("compressed response is invalid");
                return Err(SessionError::Codec(err));
            }
        };
        self.decoder = Some(decoder);
        self.feed = Some(state);
        Ok(())
    }

    /// Reads one decoder output buffer.
    ///
    /// Returns `None` when there is no decoder yet. `Pump::NeedsMore` means the
    /// zstd decoder needs another chunk; `Pump::Completed` means the stream
    /// ended cleanly.
    fn pump_decoder(&mut self) -> Result<Option<Pump>, SessionError> {
        if self.decoder.is_none() {
            return Ok(None);
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        let read = match self.decoder.as_mut() {
            Some(decoder) => decoder.read(&mut scratch),
            None => {
                self.scratch = scratch;
                return Ok(None);
            }
        };
        let pump = match read {
            Ok(0) => Pump::Completed,
            Ok(len) => {
                self.output.extend_from_slice(&scratch[..len]);
                Pump::Output
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Pump::NeedsMore,
            Err(err) => {
                self.scratch = scratch;
                self.session.mark_unusable("compressed response is corrupt");
                return Err(SessionError::Codec(err.into()));
            }
        };
        self.scratch = scratch;
        Ok(Some(pump))
    }

    /// Accounts for one plaintext chunk and checks the effective length limit.
    ///
    /// The limit is the smaller of [`RESPONSE_LIMIT`] and the declared
    /// `body_len` when the head states one (`>= 0`). A `body_len` of `-1`
    /// means the producer does not state a length in advance, so the ceiling
    /// alone applies: without it a buggy or hostile server could stream an
    /// unbounded inflate into the client (the window limit bounds decoder
    /// memory, not plaintext).
    fn account(&mut self, len: usize) -> Result<(), SessionError> {
        let written = self.written.saturating_add(len as u64);
        let declared = match &self.head {
            Some(head) if head.body_len >= 0 => Some(head.body_len as u64),
            // `-1` (unknown) and, before the head arrives, no declaration at
            // all: only the protocol ceiling applies.
            _ => None,
        };
        let limit = declared.map_or(RESPONSE_LIMIT, |len| len.min(RESPONSE_LIMIT));
        if written > limit {
            if declared.is_some_and(|len| len < RESPONSE_LIMIT) {
                self.session
                    .mark_unusable("response exceeds its declared body_len");
                return Err(SessionError::protocol(format!(
                    "response produced more plaintext than the declared body_len of {} bytes",
                    declared.unwrap_or(0)
                )));
            }
            self.session
                .mark_unusable("response exceeds the plaintext ceiling");
            return Err(SessionError::protocol(format!(
                "response produced more than the {RESPONSE_LIMIT}-byte plaintext ceiling \
                 (body_len {})",
                self.head
                    .as_ref()
                    .map_or("-1".to_owned(), |head| { head.body_len.to_string() })
            )));
        }
        self.written = written;
        Ok(())
    }

    fn take_output(&mut self) -> Result<Option<Bytes>, SessionError> {
        let out: Bytes = std::mem::take(&mut self.output).into();
        self.account(out.len())?;
        self.sse.scan(&out);
        Ok(Some(out))
    }

    /// Ends a compressed response after `RESPONSE_END`.
    ///
    /// The zstd stream must have ended exactly at the terminator: bytes still
    /// queued after the frame footer mean a concatenated frame or trailing
    /// data, which v3 does not allow in a response stream.
    fn finish_stream(&mut self) -> Result<Option<Bytes>, SessionError> {
        let trailing = match (&self.decoder, &self.feed) {
            (Some(decoder), Some(state)) => decoder.get_ref().buffered(state)?,
            _ => 0,
        };
        if trailing > 0 {
            self.session
                .mark_unusable("trailing compressed data after the zstd frame");
            return Err(SessionError::Codec(CodecError::TrailingData { trailing }));
        }
        if let Some(body_written) = self.declared_end {
            self.check_end(body_written)?;
        }
        self.terminal = true;
        self.sse.finish();
        self.session.mark_idle();
        Ok(None)
    }

    /// Validates `RESPONSE_END.body_written` against the plaintext produced.
    ///
    /// `body_written` is the total plaintext for the logical response: it must
    /// equal `plaintext_written`, which already starts at `ResumeSpec::from`
    /// for a resumed stream. A declared `body_len` must also be met exactly,
    /// otherwise a short response could end "cleanly" while truncated.
    fn check_end(&mut self, body_written: u64) -> Result<(), SessionError> {
        if body_written != self.written {
            self.session
                .mark_unusable("RESPONSE_END.body_written does not match the plaintext produced");
            return Err(SessionError::protocol(format!(
                "RESPONSE_END reports {body_written} plaintext bytes but {} were produced",
                self.written
            )));
        }
        if let Some(head) = &self.head
            && head.body_len >= 0
            && self.written != head.body_len as u64
        {
            self.session
                .mark_unusable("response ended before the declared body_len");
            return Err(SessionError::protocol(format!(
                "response ended after {} plaintext bytes but declared body_len was {}",
                self.written, head.body_len
            )));
        }
        Ok(())
    }

    fn invalid_compressed(&mut self, reason: &'static str) -> SessionError {
        self.session.mark_unusable("compressed response is invalid");
        SessionError::Codec(CodecError::BadZstdFrame { reason })
    }

    async fn wait_for_head(&mut self) -> Result<(), SessionError> {
        if self.head.is_some() {
            return Ok(());
        }
        let head_timeout = self.session.head_timeout();
        let frame =
            match tokio::time::timeout(head_timeout, self.session.read_frame_with_heartbeats())
                .await
            {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => return Err(self.session.fail_exchange(err)),
                Err(_) => {
                    self.session.mark_unusable("response head timeout");
                    return Err(SessionError::Timeouts {
                        phase: "response head",
                    });
                }
            };
        match frame.frame_type {
            FrameType::ResponseHead => {
                let head = match ResponseHead::from_frame(&frame) {
                    Ok(head) => head,
                    Err(err) => return Err(self.session.fail_unusable(SessionError::Frame(err))),
                };
                if head.request_id != self.request_id {
                    return Err(self.foreign_id("RESPONSE_HEAD", head.request_id));
                }
                self.headers = head.headers.clone();
                self.encoding = head.encoding;
                self.head = Some(head);
                Ok(())
            }
            FrameType::Error => {
                let error = match ErrorFrame::from_frame(&frame) {
                    Ok(error) => error,
                    Err(err) => return Err(self.session.fail_unusable(SessionError::Frame(err))),
                };
                Err(self.remote(error))
            }
            FrameType::DeltaMiss => Err(self.resume_miss()),
            other => {
                self.session
                    .mark_unusable("unexpected frame while waiting for response head");
                Err(SessionError::unexpected(other, "RESPONSE_HEAD"))
            }
        }
    }

    /// Reports an `ERROR` frame.
    ///
    /// Only an `ERROR` naming this stream (or `request_id == 0`, which is
    /// connection-level) belongs to this exchange. Any other id means a frame
    /// from a different exchange was consumed, so the session is closed
    /// instead of being returned to idle with an unknown stream position.
    fn remote(&mut self, error: ErrorFrame) -> SessionError {
        if error.request_id == 0 {
            self.session.mark_unusable("connection-level error");
        } else if error.request_id == self.request_id {
            self.session.mark_idle();
        } else {
            self.session
                .mark_unusable("ERROR frame carries a foreign request id");
        }
        self.terminal = true;
        SessionError::Remote(error)
    }

    fn complete(&mut self) {
        self.finished = true;
        self.terminal = true;
        self.sse.finish();
        self.session.mark_idle();
    }

    fn foreign_id(&mut self, frame: &'static str, found: u64) -> SessionError {
        self.session
            .mark_unusable("response frame carries a foreign request id");
        SessionError::protocol(format!(
            "{frame} request_id {found} does not match this response ({})",
            self.request_id
        ))
    }

    fn duplicate_head(&mut self) -> SessionError {
        self.session.mark_unusable("duplicate RESPONSE_HEAD");
        SessionError::protocol("received a second RESPONSE_HEAD for this response")
    }

    fn resume_miss(&mut self) -> SessionError {
        self.session
            .mark_unusable("DELTA_MISS during an active response");
        SessionError::ResumeMiss {
            request_id: self.request_id,
        }
    }
}

impl<S> Drop for ResponseReader<'_, S> {
    fn drop(&mut self) {
        if !self.terminal {
            self.session.mark_unusable_dropped();
        }
    }
}

/// Outcome of one decoder read.
enum Pump {
    /// Plaintext was appended to the output buffer.
    Output,
    /// More compressed input is needed.
    NeedsMore,
    /// The zstd stream ended cleanly.
    Completed,
}
