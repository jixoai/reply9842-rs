//! Protocol errors, wire error codes and structural request validation errors.

use std::fmt;

use crate::frame::FrameType;

/// A header name or value cannot be represented on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HeaderError {
    /// The header name is empty; a line would start with `:`.
    #[error("header name is empty")]
    EmptyName,
    /// The header name contains `:`, which would make the line ambiguous.
    #[error("header name contains ':'")]
    ColonInName,
    /// A header part contains a byte that is forbidden there: CR, LF, NUL,
    /// another C0 control (HTAB is allowed in values) or DEL.
    #[error("header {part} contains forbidden byte {byte:#04x}")]
    ForbiddenByte {
        /// Which part of the header contained the byte.
        part: HeaderPart,
        /// The offending byte.
        byte: u8,
    },
    /// The header name contains a byte outside the RFC 9110 token set.
    ///
    /// Leading whitespace, non-ASCII bytes and other separators are rejected
    /// so a re-encoded line cannot be parsed as an obs-fold continuation.
    #[error("header name contains non-token byte {byte:#04x}")]
    InvalidNameByte {
        /// The offending byte.
        byte: u8,
    },
    /// The header value begins with SP or HTAB.
    ///
    /// Such a value would look like an obs-fold continuation line when the
    /// header is forwarded as HTTP/1.1.
    #[error("header value begins with whitespace byte {byte:#04x}")]
    LeadingWhitespace {
        /// The offending leading byte.
        byte: u8,
    },
    /// A header line has no `:` separator.
    #[error("header line is missing ':'")]
    MissingColon,
    /// A header line has no terminating `\n`.
    #[error("header line is missing the terminating newline")]
    MissingNewline,
    /// A header name or value is not valid UTF-8.
    #[error("header {part} is not valid UTF-8")]
    InvalidUtf8 {
        /// Which part of the header was invalid.
        part: HeaderPart,
    },
}

/// Identifies the name or value portion of a header line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderPart {
    /// The header name.
    Name,
    /// The header value.
    Value,
}

impl HeaderPart {
    /// Lowercase name used in diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Value => "value",
        }
    }
}

impl fmt::Display for HeaderPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors produced while encoding a wire value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EncodeError {
    /// A raw frame payload is longer than the u32 length field can express.
    #[error("frame payload is {len} bytes, exceeding the u32 wire limit")]
    PayloadTooLarge {
        /// Observed payload length.
        len: usize,
    },
    /// A `str16` or `blob16` field is longer than 65535 bytes.
    #[error("field `{field}` is {len} bytes, exceeding the u16 wire limit")]
    FieldTooLong {
        /// Logical field name used in diagnostics.
        field: &'static str,
        /// Observed length.
        len: usize,
    },
    /// A header block is longer than the u32 length field can express.
    #[error("header block is {len} bytes, exceeding the u32 wire limit")]
    HeaderBlockTooLarge {
        /// Observed block length.
        len: usize,
    },
    /// A header block exceeds the fixed v3 limit (256 KiB).
    ///
    /// `docs/wire-v3.md` §2 makes the limit non-negotiable and requires both
    /// sides to enforce it, so encoding refuses to produce a frame that a
    /// conforming peer must reject.
    #[error("header block is {len} bytes, exceeding the v3 limit of {max} bytes")]
    HeaderBlockExceedsLimit {
        /// Observed encoded block length.
        len: usize,
        /// Fixed v3 maximum block length.
        max: u32,
    },
    /// A header block has more lines than the fixed v3 limit (1024).
    #[error("header block has {count} lines, exceeding the v3 limit of {max}")]
    TooManyHeaders {
        /// Observed line count.
        count: usize,
        /// Fixed v3 maximum line count.
        max: u32,
    },
    /// A `RESUME` violates a structural invariant.
    #[error("invalid resume: {0}")]
    InvalidResume(#[from] ResumeStructureError),
    /// A body is longer than the u64 length field can express.
    #[error("body is {len} bytes, exceeding the u64 wire limit")]
    BodyTooLarge {
        /// Observed body length.
        len: usize,
    },
    /// A field value is outside the range allowed by the specification.
    #[error("invalid value {value} for field `{field}`")]
    InvalidValue {
        /// Logical field name used in diagnostics.
        field: &'static str,
        /// The rejected value.
        value: i64,
    },
    /// A `HELLO`/`HELLO_ACK` protocol version is not 3.
    #[error("unsupported protocol version {0}")]
    UnsupportedProtocolVersion(u16),
    /// A `RESUME_INFO` field combination violates the v3 invariants.
    #[error("invalid resume info: {reason}")]
    InvalidResumeInfo {
        /// Human-readable description of the violated invariant.
        reason: &'static str,
    },
    /// A `REQUEST` violates a structural or HTTP-syntax invariant.
    #[error("invalid request: {0}")]
    InvalidRequest(#[from] RequestStructureError),
    /// A header name or value cannot be encoded.
    #[error(transparent)]
    Header(#[from] HeaderError),
}

/// Errors produced while decoding a wire value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeError {
    /// The input ended before the complete 10-byte frame header.
    #[error("input has {available} bytes, fewer than the 10-byte frame header")]
    TruncatedHeader {
        /// Bytes available in the input.
        available: usize,
    },
    /// The frame header declares more payload than the input contains.
    #[error("frame payload declares {declared} bytes but only {available} are available")]
    TruncatedPayload {
        /// Payload length declared by the frame header.
        declared: u32,
        /// Payload bytes available after the header.
        available: usize,
    },
    /// The frame magic is not `RF98`.
    #[error("bad frame magic {found:02x?}")]
    BadMagic {
        /// The four bytes that were read instead.
        found: [u8; 4],
    },
    /// The frame header version byte is not 3.
    #[error("unsupported frame version {found}")]
    UnsupportedVersion {
        /// Version byte that was read.
        found: u8,
    },
    /// The frame type byte is outside 1..=13.
    #[error("unknown frame type {0}")]
    UnknownFrameType(u8),
    /// The declared payload length exceeds the configured limit.
    #[error("frame payload length {len} exceeds the configured maximum {max}")]
    PayloadTooLarge {
        /// Declared payload length.
        len: u32,
        /// Limit supplied by the caller.
        max: u32,
    },
    /// A primitive field ended before its declared width.
    #[error("needed {needed} bytes but only {remaining} remain")]
    UnexpectedEof {
        /// Bytes required by the current field.
        needed: usize,
        /// Bytes left in the reader.
        remaining: usize,
    },
    /// A string field is not valid UTF-8.
    #[error("invalid UTF-8 in {field}")]
    InvalidUtf8 {
        /// Logical field name used in diagnostics.
        field: &'static str,
    },
    /// A header line is malformed; `line` is zero-based.
    #[error("invalid header at line {line}: {source}")]
    InvalidHeader {
        /// Zero-based line index within the header block.
        line: usize,
        /// Underlying header problem.
        #[source]
        source: HeaderError,
    },
    /// Bytes remain after decoding a value that must consume its whole input.
    #[error("{remaining} trailing bytes after decoded value")]
    TrailingBytes {
        /// Number of unconsumed bytes.
        remaining: usize,
    },
    /// A typed payload helper was called with the wrong frame type.
    #[error("expected frame type {expected:?}, got {actual:?}")]
    UnexpectedFrameType {
        /// Frame type required by the target payload.
        expected: FrameType,
        /// Frame type actually present.
        actual: FrameType,
    },
    /// A `HELLO`/`HELLO_ACK` protocol version is not 3.
    #[error("unsupported protocol version {0}")]
    UnsupportedProtocolVersion(u16),
    /// A request or response encoding byte is unknown.
    #[error("unknown encoding {0}")]
    UnknownEncoding(u8),
    /// `HELLO_ACK.auth_mode` is not 0 or 1.
    #[error("invalid auth mode {0}")]
    InvalidAuthMode(u8),
    /// `RESPONSE_HEAD.status` is outside 100–599, or `RESUME_INFO.status` is
    /// outside 0 and 100–599.
    #[error("invalid HTTP status {0}")]
    InvalidStatus(u16),
    /// `RESPONSE_HEAD.body_len` is below −1.
    #[error("invalid response body length {0}")]
    InvalidBodyLen(i64),
    /// A wire boolean field is not 0 or 1.
    #[error("invalid boolean value {value} for {field}")]
    InvalidBoolean {
        /// Logical field name used in diagnostics.
        field: &'static str,
        /// Value that was read.
        value: u8,
    },
    /// A u64 length does not fit the platform's address space.
    #[error("length {len} of `{field}` does not fit in memory")]
    LengthOverflow {
        /// Logical field name used in diagnostics.
        field: &'static str,
        /// Declared length.
        len: u64,
    },
    /// The declared header block length exceeds the configured limit.
    ///
    /// This is checked against the u32 length prefix before the block is
    /// sliced, parsed or allocated.
    #[error("header block declares {len} bytes, exceeding the configured maximum {max}")]
    HeaderBlockTooLarge {
        /// Declared block length.
        len: u32,
        /// Configured maximum.
        max: u32,
    },
    /// The header block contains more lines than the configured maximum.
    #[error("header block has more than {max} header lines")]
    TooManyHeaders {
        /// Configured maximum line count.
        max: u32,
    },
    /// A `REQUEST` violates a structural or HTTP-syntax invariant.
    #[error("invalid request: {0}")]
    InvalidRequest(#[from] RequestStructureError),
    /// A `RESUME` violates a structural invariant.
    #[error("invalid resume: {0}")]
    InvalidResume(#[from] ResumeStructureError),
    /// `RESPONSE_HEAD.flags` is reserved and must be zero in v3.
    #[error("RESPONSE_HEAD reserved flags must be zero, got {bits:#010x}")]
    ReservedFlagsNonZero {
        /// The non-zero flag bits that were read.
        bits: u32,
    },
    /// `RESUME_INFO` carries headers although its status is 0.
    #[error("RESUME_INFO with status 0 must not carry headers")]
    ResumeInfoHeadersWithoutStatus,
    /// `RESUME_INFO` is marked COMPLETE although its status is 0.
    #[error("RESUME_INFO with status 0 must not be COMPLETE")]
    ResumeInfoCompleteWithoutStatus,
}

impl DecodeError {
    /// Whether the input is a valid prefix of a frame that is not complete yet.
    ///
    /// This is `true` for [`DecodeError::TruncatedHeader`] and
    /// [`DecodeError::TruncatedPayload`]. A streaming reader should retain the
    /// buffered bytes and retry after reading more; every other error is fatal
    /// for the current input.
    #[must_use]
    pub const fn is_incomplete(&self) -> bool {
        matches!(
            self,
            Self::TruncatedHeader { .. } | Self::TruncatedPayload { .. }
        )
    }
}

/// Protocol error code (wire `ERROR.code`, u16).
///
/// Unknown values are preserved as [`ErrorCode::Unknown`] so a decoder can
/// forward new server codes without failing the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// 1001 `BAD_FRAME`: malformed frame, bad lengths, invalid UTF-8.
    BadFrame,
    /// 1002 `BAD_VERSION`: unsupported protocol version.
    BadVersion,
    /// 1003 `UNSUPPORTED_FEATURE`: a per-request flag without negotiation.
    UnsupportedFeature,
    /// 1004 `AUTH_FAILED`: token mismatch.
    AuthFailed,
    /// 1005 `AUTH_REQUIRED`: the server requires a token.
    AuthRequired,
    /// 1006 `FRAME_TOO_LARGE`: frame or request exceeds the negotiated limit.
    FrameTooLarge,
    /// 1007 `INVALID_REQUEST`: malformed method/path/headers or bad idem key.
    InvalidRequest,
    /// 1008 `SESSION_BUSY`: a request is already in flight.
    SessionBusy,
    /// 1009 `TIMEOUT_NO_HEAD`: upstream produced no response head in time.
    TimeoutNoHead,
    /// 1010 `CANCELED`: the request was cancelled by the peer.
    Canceled,
    /// 1011 `INTEGRITY_MISMATCH`: result/base hash or dcz header mismatch.
    IntegrityMismatch,
    /// 2001 `UPSTREAM_CONNECT`: cannot connect to upstream.
    UpstreamConnect,
    /// 2002 `UPSTREAM_TIMEOUT`: upstream timed out.
    UpstreamTimeout,
    /// 2003 `UPSTREAM_RESET`: upstream connection reset mid-response.
    UpstreamReset,
    /// 2004 `UPSTREAM_BAD_RESPONSE`: upstream response cannot be parsed.
    UpstreamBadResponse,
    /// 3001 `STORAGE_IO`: spool or dictionary I/O failure.
    StorageIo,
    /// 3002 `STORAGE_FULL`: resume/dictionary budget exhausted.
    StorageFull,
    /// 4001 `DOWNSTREAM_GONE`: the local HTTP client disappeared.
    DownstreamGone,
    /// 9001 `INTERNAL`: unexpected internal error.
    Internal,
    /// A code this crate does not know. Such codes are not retryable.
    Unknown(u16),
}

impl ErrorCode {
    /// Converts the numeric wire code, preserving unknown values.
    #[must_use]
    pub const fn from_u16(code: u16) -> Self {
        match code {
            1001 => Self::BadFrame,
            1002 => Self::BadVersion,
            1003 => Self::UnsupportedFeature,
            1004 => Self::AuthFailed,
            1005 => Self::AuthRequired,
            1006 => Self::FrameTooLarge,
            1007 => Self::InvalidRequest,
            1008 => Self::SessionBusy,
            1009 => Self::TimeoutNoHead,
            1010 => Self::Canceled,
            1011 => Self::IntegrityMismatch,
            2001 => Self::UpstreamConnect,
            2002 => Self::UpstreamTimeout,
            2003 => Self::UpstreamReset,
            2004 => Self::UpstreamBadResponse,
            3001 => Self::StorageIo,
            3002 => Self::StorageFull,
            4001 => Self::DownstreamGone,
            9001 => Self::Internal,
            other => Self::Unknown(other),
        }
    }

    /// Returns the numeric wire code.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::BadFrame => 1001,
            Self::BadVersion => 1002,
            Self::UnsupportedFeature => 1003,
            Self::AuthFailed => 1004,
            Self::AuthRequired => 1005,
            Self::FrameTooLarge => 1006,
            Self::InvalidRequest => 1007,
            Self::SessionBusy => 1008,
            Self::TimeoutNoHead => 1009,
            Self::Canceled => 1010,
            Self::IntegrityMismatch => 1011,
            Self::UpstreamConnect => 2001,
            Self::UpstreamTimeout => 2002,
            Self::UpstreamReset => 2003,
            Self::UpstreamBadResponse => 2004,
            Self::StorageIo => 3001,
            Self::StorageFull => 3002,
            Self::DownstreamGone => 4001,
            Self::Internal => 9001,
            Self::Unknown(code) => code,
        }
    }

    /// Whether the specification marks this code as retryable.
    ///
    /// This is only the **default** used when constructing an
    /// [`ErrorFrame`](crate::ErrorFrame). After decoding, the wire
    /// `retryable` byte is authoritative; use
    /// [`ErrorFrame::is_retryable`](crate::ErrorFrame::is_retryable) instead.
    /// Unknown codes are not retryable by default.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::SessionBusy
                | Self::TimeoutNoHead
                | Self::UpstreamConnect
                | Self::UpstreamTimeout
                | Self::UpstreamReset
                | Self::StorageIo
                | Self::StorageFull
                | Self::Internal
        )
    }
}

impl From<u16> for ErrorCode {
    fn from(code: u16) -> Self {
        Self::from_u16(code)
    }
}

impl From<ErrorCode> for u16 {
    fn from(code: ErrorCode) -> Self {
        code.as_u16()
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_u16())
    }
}

/// A [`Request`](crate::Request) violates a v3 structural invariant.
///
/// These are the request checks this crate performs. Feature negotiation,
/// hop-by-hop filtering and body/hash verification are semantics owned by
/// upper layers. Method and path use the HTTP syntax rules from
/// `docs/wire-v3.md` §4.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RequestStructureError {
    /// `request_id` is zero; the specification requires a non-zero id.
    #[error("request_id must be non-zero")]
    ZeroRequestId,
    /// `idem_key` is all zero; the specification requires a non-zero key.
    #[error("idem_key must be non-zero")]
    ZeroIdemKey,
    /// `encoding=dcz2` was used without a base body hash.
    #[error("encoding=dcz2 requires a non-zero base_id")]
    MissingDeltaBase,
    /// A non-delta encoding carried a base body hash.
    #[error("base_id must be all-zero unless encoding=dcz2")]
    UnexpectedDeltaBase,
    /// `method` is empty or contains a byte outside the RFC 9110 token set.
    #[error("method must be a non-empty RFC 9110 token")]
    InvalidMethod,
    /// `path` is not origin-form or contains a forbidden byte.
    ///
    /// A valid path starts with `/` and contains no SP, HTAB, CR, LF, other C0
    /// control, DEL or `#`.
    #[error("path must be origin-form starting with '/' and contain no SP/CTL/DEL/'#'")]
    InvalidPath,
}

/// A [`Resume`](crate::Resume) violates a v3 structural invariant.
///
/// `docs/wire-v3.md` §6 makes the `idem_key` mandatory: a zero key is a
/// protocol error, exactly as for [`Request`](crate::Request). The new
/// `request_id` is non-zero for the same reason a `REQUEST` id is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResumeStructureError {
    /// `request_id` is zero; the specification requires a non-zero id.
    #[error("request_id must be non-zero")]
    ZeroRequestId,
    /// `idem_key` is all zero; the specification requires a non-zero key.
    #[error("idem_key must be non-zero")]
    ZeroIdemKey,
}
