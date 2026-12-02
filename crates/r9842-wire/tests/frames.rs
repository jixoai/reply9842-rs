//! End-to-end wire tests: typed round-trips, golden vectors, limit enforcement
//! and rejection paths.

use std::fmt::Debug;

use bytes::Bytes;
use r9842_wire::{
    AuthMode, Cancel, DEFAULT_MAX_FRAME, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT,
    DecodeError, DecodeLimits, DecodePayload, DeltaMiss, EncodeError, EncodePayload, ErrorCode,
    ErrorFrame, Feature, Frame, FrameDirection, FrameType, Header, HeaderError, HeaderPart,
    Headers, Hello, HelloAck, PROTOCOL_VERSION, Ping, Pong, Request, RequestEncoding, RequestFlags,
    RequestStructureError, ResponseChunk, ResponseEncoding, ResponseEnd, ResponseFlags,
    ResponseHead, Resume, ResumeFlags, ResumeInfo, ResumeInfoFlags, Writer, decode_headers,
};

fn arr32(hex_string: &str) -> [u8; 32] {
    hex::decode(hex_string)
        .unwrap()
        .try_into()
        .expect("32-byte hex")
}

fn sample_headers() -> Headers {
    Headers::from(vec![
        Header::new("Content-Type", "application/json"),
        Header::new("x-dup", "one"),
        Header::new("X-Dup", "two"),
    ])
}

fn round_trip<T>(value: &T) -> T
where
    T: EncodePayload + DecodePayload + PartialEq + Debug,
{
    let frame = value.to_frame().unwrap();
    assert_eq!(frame.frame_type, <T as EncodePayload>::FRAME_TYPE);

    let encoded = frame.encode().unwrap();
    let raw = Frame::decode(&encoded).unwrap();
    assert_eq!(raw.frame_type, <T as DecodePayload>::FRAME_TYPE);
    assert_eq!(&raw.payload, &frame.payload);

    let decoded = T::from_frame(&raw).unwrap();
    assert_eq!(&decoded, value);

    // Payload-only decoding must agree with whole-frame decoding.
    let payload_only = T::decode_payload(&frame.payload).unwrap();
    assert_eq!(&payload_only, value);
    decoded
}

fn sample_hello() -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "r9842-rs/0.1.0".to_owned(),
        features: Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
        max_frame: DEFAULT_MAX_FRAME,
        auth_token: Bytes::from_static(b"secret-token"),
    }
}

fn sample_hello_ack() -> HelloAck {
    HelloAck {
        protocol_version: PROTOCOL_VERSION,
        features: Feature::AI_SSE,
        max_frame: DEFAULT_MAX_FRAME,
        max_request_bytes: 33_554_432,
        resume_ttl_secs: 600,
        auth_mode: AuthMode::TokenRequired,
        server: "r9842-server/0.1.0".to_owned(),
    }
}

fn sample_request() -> Request {
    Request {
        request_id: 7,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: [0x33; 32],
        flags: RequestFlags::ACCEPT_DOWN_ZSTD | RequestFlags::STREAM_EXPECTED,
        encoding: RequestEncoding::Dcz2,
        method: "POST".to_owned(),
        path: "/v1/messages?beta=1".to_owned(),
        headers: sample_headers(),
        body: Bytes::from_static(b"compressed-body"),
    }
}

fn sample_response_head() -> ResponseHead {
    let mut headers = sample_headers();
    headers.push("content-encoding", "zstd");
    ResponseHead {
        request_id: 7,
        status: 200,
        flags: ResponseFlags::NONE,
        encoding: ResponseEncoding::Zstd,
        body_len: 1234,
        headers,
    }
}

fn sample_error() -> ErrorFrame {
    ErrorFrame::new(0, ErrorCode::AuthRequired, "token required")
}

fn sample_resume() -> Resume {
    Resume {
        request_id: 8,
        idem_key: [0x44; 32],
        from: 1024,
        event_id: "evt-42".to_owned(),
        flags: ResumeFlags::ACCEPT_DOWN_ZSTD,
    }
}

fn sample_resume_info(status: u16) -> ResumeInfo {
    ResumeInfo {
        request_id: 8,
        status,
        flags: if status == 0 {
            ResumeInfoFlags::NONE
        } else {
            ResumeInfoFlags::COMPRESSED | ResumeInfoFlags::COMPLETE
        },
        written: 1024,
        headers: if status == 0 {
            Headers::new()
        } else {
            sample_headers()
        },
        upstream_error: String::new(),
    }
}

#[test]
fn hello_and_hello_ack_round_trip() {
    round_trip(&sample_hello());
    round_trip(&sample_hello_ack());
}

#[test]
fn request_round_trips() {
    round_trip(&sample_request());

    let empty = Request {
        request_id: 1,
        idem_key: [1; 32],
        result_id: [0; 32],
        base_id: [0; 32],
        flags: RequestFlags::NONE,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: Bytes::new(),
    };
    round_trip(&empty);
}

#[test]
fn response_frames_round_trip() {
    round_trip(&sample_response_head());
    round_trip(&ResponseChunk {
        request_id: 7,
        data: Bytes::from_static(b"chunk-bytes"),
    });
    round_trip(&ResponseChunk {
        request_id: 7,
        data: Bytes::new(),
    });
    round_trip(&ResponseEnd {
        request_id: 7,
        body_written: 1234,
    });
    round_trip(&ErrorFrame::new(7, ErrorCode::UpstreamTimeout, "timed out"));
    round_trip(&sample_error());
    round_trip(&DeltaMiss { request_id: 7 });
}

#[test]
fn resume_frames_round_trip() {
    round_trip(&sample_resume());
    round_trip(&sample_resume_info(200));
    round_trip(&sample_resume_info(0));
}

#[test]
fn control_frames_round_trip() {
    round_trip(&Ping {
        nonce: 0xdead_beef_cafe_babe,
    });
    round_trip(&Pong { nonce: 0 });
    round_trip(&Cancel {
        request_id: 8,
        keep_upstream: true,
    });
    round_trip(&Cancel {
        request_id: 8,
        keep_upstream: false,
    });
}

#[test]
fn frame_type_values() {
    let types = [
        (1, FrameType::Hello),
        (2, FrameType::HelloAck),
        (3, FrameType::Request),
        (4, FrameType::ResponseHead),
        (5, FrameType::ResponseChunk),
        (6, FrameType::ResponseEnd),
        (7, FrameType::Error),
        (8, FrameType::Resume),
        (9, FrameType::ResumeInfo),
        (10, FrameType::DeltaMiss),
        (11, FrameType::Ping),
        (12, FrameType::Pong),
        (13, FrameType::Cancel),
    ];
    for (byte, frame_type) in types {
        assert_eq!(FrameType::from_u8(byte), Some(frame_type));
        assert_eq!(frame_type.as_u8(), byte);
        assert_eq!(FrameType::try_from(byte), Ok(frame_type));
    }
    assert_eq!(FrameType::from_u8(0), None);
    assert_eq!(FrameType::from_u8(14), None);
    assert_eq!(FrameType::try_from(14), Err(14));
}

#[test]
fn direction_matrix_matches_the_specification() {
    use FrameDirection::{Both, ClientToServer, ServerToClient};

    let matrix = [
        (FrameType::Hello, ClientToServer, true, false),
        (FrameType::HelloAck, ServerToClient, false, true),
        (FrameType::Request, ClientToServer, true, false),
        (FrameType::ResponseHead, ServerToClient, false, true),
        (FrameType::ResponseChunk, ServerToClient, false, true),
        (FrameType::ResponseEnd, ServerToClient, false, true),
        (FrameType::Error, Both, true, true),
        (FrameType::Resume, ClientToServer, true, false),
        (FrameType::ResumeInfo, ServerToClient, false, true),
        (FrameType::DeltaMiss, ServerToClient, false, true),
        (FrameType::Ping, Both, true, true),
        (FrameType::Pong, Both, true, true),
        (FrameType::Cancel, ClientToServer, true, false),
    ];
    for (frame_type, direction, client_to_server, server_to_client) in matrix {
        assert_eq!(frame_type.direction(), direction, "{frame_type}");
        assert_eq!(
            frame_type.is_client_to_server(),
            client_to_server,
            "{frame_type}"
        );
        assert_eq!(
            frame_type.is_server_to_client(),
            server_to_client,
            "{frame_type}"
        );
    }
}

// ---------------------------------------------------------------------------
// Golden vectors, hard-coded as hex.
//
// Every frame type has at least one byte-exact vector. The bytes are laid out
// field by field, independent of the encoder implementation, and the tests
// assert decoded field values rather than only round-tripping.
// ---------------------------------------------------------------------------

fn decode_hex(value: &str) -> Vec<u8> {
    hex::decode(value).unwrap()
}

fn assert_encodes_to<T: EncodePayload>(value: &T, bytes: &[u8]) {
    let encoded = value.to_frame().unwrap().encode().unwrap();
    assert_eq!(&encoded[..], bytes);
}

/// HELLO: version 3, client "r9842-rs/0.1.0", all four feature bits,
/// max_frame 32 MiB, empty auth token.
const HELLO_GOLDEN: &str = concat!(
    "5246393803010000001c",
    "0003",
    "000e72393834322d72732f302e312e30",
    "0000000f",
    "02000000",
    "0000",
);

/// HELLO with empty client, no features, zero max_frame and empty token.
const HELLO_EMPTY_GOLDEN: &str = concat!(
    "5246393803010000000e",
    "0003",
    "0000",
    "00000000",
    "00000000",
    "0000",
);

/// HELLO_ACK with every numeric field at its maximum, token auth mode and an
/// empty server string.
const HELLO_ACK_MAX_GOLDEN: &str = concat!(
    "52463938030200000019",
    "0003",
    "ffffffff",
    "ffffffff",
    "ffffffffffffffff",
    "ffffffff",
    "01",
    "0000",
);

/// REQUEST: id 1, idem_key 00..1f, BLAKE3-256 of the empty body as result_id,
/// zero base_id, STREAM_EXPECTED, identity encoding, GET /, no headers/body.
const REQUEST_EMPTY_BODY_GOLDEN: &str = concat!(
    "52463938030300000081",
    "0000000000000001",
    "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
    "0000000000000000000000000000000000000000000000000000000000000000",
    "00000008",
    "00",
    "0003474554",
    "00012f",
    "00000000",
    "0000000000000000",
);

/// REQUEST with maximum id and flags, dcz2 encoding, a body and one header.
const REQUEST_MAX_GOLDEN: &str = concat!(
    "52463938030300000090",
    "ffffffffffffffff",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "ffffffff",
    "02",
    "00055041544348",
    "00062f783f713d31",
    "00000005613a20620a",
    "0000000000000003616263",
);

/// RESPONSE_HEAD: status 599, reserved flags 0, identity encoding, unknown body
/// length (-1), no headers.
const RESPONSE_HEAD_GOLDEN: &str = concat!(
    "5246393803040000001b",
    "0000000000000001",
    "0257",
    "00000000",
    "00",
    "ffffffffffffffff",
    "00000000",
);

/// RESPONSE_HEAD: status 200, zstd encoding, body length 1234, one header.
const RESPONSE_HEAD_ZSTD_GOLDEN: &str = concat!(
    "5246393803040000003b",
    "0000000000000007",
    "00c8",
    "00000000",
    "01",
    "00000000000004d2",
    "00000020",
    "636f6e74656e742d747970653a20746578742f6576656e742d73747265616d0a",
);

/// RESPONSE_CHUNK with the maximum request id and empty data.
const RESPONSE_CHUNK_EMPTY_GOLDEN: &str = concat!("52463938030500000008", "ffffffffffffffff");

/// RESPONSE_CHUNK with request id 7 and "abc".
const RESPONSE_CHUNK_DATA_GOLDEN: &str =
    concat!("5246393803050000000b", "0000000000000007", "616263");

/// RESPONSE_END with both u64 fields at their maximum.
const RESPONSE_END_GOLDEN: &str = concat!(
    "52463938030600000010",
    "ffffffffffffffff",
    "ffffffffffffffff",
);

/// ERROR: connection-level id 0, unknown code 4242, retryable, empty message.
const ERROR_UNKNOWN_CODE_GOLDEN: &str = concat!(
    "5246393803070000000d",
    "0000000000000000",
    "1092",
    "01",
    "0000",
);

/// RESUME: maximum id and offset, empty event id, all flag bits set.
const RESUME_GOLDEN: &str = concat!(
    "52463938030800000036",
    "ffffffffffffffff",
    "4444444444444444444444444444444444444444444444444444444444444444",
    "ffffffffffffffff",
    "0000",
    "ffffffff",
);

/// RESUME_INFO: id 42, status 200, COMPRESSED|COMPLETE, 1024 bytes written,
/// one content-type header, no upstream error.
const RESUME_INFO_GOLDEN: &str = concat!(
    "5246393803090000003c",
    "000000000000002a",
    "00c8",
    "00000003",
    "0000000000000400",
    "00000020",
    "636f6e74656e742d747970653a20746578742f6576656e742d73747265616d0a",
    "0000",
);

/// RESUME_INFO: status 0, no flags, nothing written, no headers.
const RESUME_INFO_STATUS_ZERO_GOLDEN: &str = concat!(
    "5246393803090000001c",
    "0000000000000009",
    "0000",
    "00000000",
    "0000000000000000",
    "00000000",
    "0000",
);

/// DELTA_MISS with the maximum request id.
const DELTA_MISS_GOLDEN: &str = concat!("52463938030a00000008", "ffffffffffffffff");

/// PING with the maximum nonce.
const PING_GOLDEN: &str = concat!("52463938030b00000008", "ffffffffffffffff");

/// PONG with a zero nonce.
const PONG_GOLDEN: &str = concat!("52463938030c00000008", "0000000000000000");

/// CANCEL with the maximum request id and keep_upstream=1.
const CANCEL_GOLDEN: &str = concat!("52463938030d00000009", "ffffffffffffffff", "01");

#[test]
fn golden_hello() {
    let bytes = decode_hex(HELLO_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Hello);

    let hello = Hello::from_frame(&frame).unwrap();
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hello.client, "r9842-rs/0.1.0");
    assert_eq!(hello.features, Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY);
    assert_eq!(hello.max_frame, DEFAULT_MAX_FRAME);
    assert!(hello.auth_token.is_empty());
    assert_encodes_to(&hello, &bytes);
}

#[test]
fn golden_hello_empty_fields() {
    let bytes = decode_hex(HELLO_EMPTY_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let hello = Hello::from_frame(&frame).unwrap();
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hello.client, "");
    assert_eq!(hello.features, Feature::NONE);
    assert_eq!(hello.max_frame, 0);
    assert!(hello.auth_token.is_empty());
    assert_encodes_to(&hello, &bytes);
}

#[test]
fn golden_hello_ack_max_fields() {
    let bytes = decode_hex(HELLO_ACK_MAX_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::HelloAck);

    let ack = HelloAck::from_frame(&frame).unwrap();
    assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
    assert_eq!(ack.features, Feature::from_bits(u32::MAX));
    assert_eq!(ack.max_frame, u32::MAX);
    assert_eq!(ack.max_request_bytes, u64::MAX);
    assert_eq!(ack.resume_ttl_secs, u32::MAX);
    assert_eq!(ack.auth_mode, AuthMode::TokenRequired);
    assert_eq!(ack.server, "");
    assert_encodes_to(&ack, &bytes);
}

#[test]
fn golden_request_with_empty_body() {
    let request = Request {
        request_id: 1,
        idem_key: arr32("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"),
        result_id: arr32("af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"),
        base_id: [0; 32],
        flags: RequestFlags::STREAM_EXPECTED,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: Bytes::new(),
    };

    let bytes = decode_hex(REQUEST_EMPTY_BODY_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Request);

    let decoded = Request::from_frame(&frame).unwrap();
    assert_eq!(decoded, request);
    assert_eq!(decoded.request_id, 1);
    assert_eq!(decoded.flags, RequestFlags::STREAM_EXPECTED);
    assert_eq!(decoded.encoding, RequestEncoding::Identity);
    assert_eq!(decoded.method, "GET");
    assert_eq!(decoded.path, "/");
    assert!(decoded.headers.is_empty());
    assert!(decoded.body.is_empty());
    assert_encodes_to(&request, &bytes);
}

#[test]
fn golden_request_max_fields() {
    let request = Request {
        request_id: u64::MAX,
        idem_key: [0xaa; 32],
        result_id: [0xbb; 32],
        base_id: [0xcc; 32],
        flags: RequestFlags::from_bits(u32::MAX),
        encoding: RequestEncoding::Dcz2,
        method: "PATCH".to_owned(),
        path: "/x?q=1".to_owned(),
        headers: Headers::from(vec![Header::new("a", "b")]),
        body: Bytes::from_static(b"abc"),
    };

    let bytes = decode_hex(REQUEST_MAX_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let decoded = Request::from_frame(&frame).unwrap();
    assert_eq!(decoded, request);
    assert_eq!(decoded.request_id, u64::MAX);
    assert_eq!(decoded.idem_key, [0xaa; 32]);
    assert_eq!(decoded.result_id, [0xbb; 32]);
    assert_eq!(decoded.base_id, [0xcc; 32]);
    assert_eq!(decoded.flags.bits(), u32::MAX);
    assert_eq!(decoded.encoding, RequestEncoding::Dcz2);
    assert_eq!(decoded.method, "PATCH");
    assert_eq!(decoded.path, "/x?q=1");
    assert_eq!(decoded.headers.get("a"), Some("b"));
    assert_eq!(&decoded.body[..], b"abc");
    assert_encodes_to(&request, &bytes);
}

#[test]
fn golden_response_head_unknown_body_len() {
    let head = ResponseHead {
        request_id: 1,
        status: 599,
        flags: ResponseFlags::NONE,
        encoding: ResponseEncoding::Identity,
        body_len: -1,
        headers: Headers::new(),
    };

    let bytes = decode_hex(RESPONSE_HEAD_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::ResponseHead);

    let decoded = ResponseHead::from_frame(&frame).unwrap();
    assert_eq!(decoded, head);
    assert_eq!(decoded.status, 599);
    assert_eq!(decoded.flags, ResponseFlags::NONE);
    assert_eq!(decoded.encoding, ResponseEncoding::Identity);
    assert_eq!(decoded.body_len, -1);
    assert!(decoded.headers.is_empty());
    assert_encodes_to(&head, &bytes);
}

#[test]
fn golden_response_head_zstd() {
    let head = ResponseHead {
        request_id: 7,
        status: 200,
        flags: ResponseFlags::NONE,
        encoding: ResponseEncoding::Zstd,
        body_len: 1234,
        headers: Headers::from(vec![Header::new("content-type", "text/event-stream")]),
    };

    let bytes = decode_hex(RESPONSE_HEAD_ZSTD_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let decoded = ResponseHead::from_frame(&frame).unwrap();
    assert_eq!(decoded, head);
    assert_eq!(decoded.encoding, ResponseEncoding::Zstd);
    assert_eq!(
        decoded.headers.get("content-type"),
        Some("text/event-stream")
    );
    assert_encodes_to(&head, &bytes);
}

#[test]
fn golden_response_chunk_empty() {
    let chunk = ResponseChunk {
        request_id: u64::MAX,
        data: Bytes::new(),
    };

    let bytes = decode_hex(RESPONSE_CHUNK_EMPTY_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let decoded = ResponseChunk::from_frame(&frame).unwrap();
    assert_eq!(decoded, chunk);
    assert_eq!(decoded.request_id, u64::MAX);
    assert!(decoded.data.is_empty());
    assert_encodes_to(&chunk, &bytes);
}

#[test]
fn golden_response_chunk_data() {
    let chunk = ResponseChunk {
        request_id: 7,
        data: Bytes::from_static(b"abc"),
    };

    let bytes = decode_hex(RESPONSE_CHUNK_DATA_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let decoded = ResponseChunk::from_frame(&frame).unwrap();
    assert_eq!(decoded, chunk);
    assert_eq!(&decoded.data[..], b"abc");
    assert_encodes_to(&chunk, &bytes);
}

#[test]
fn golden_response_end() {
    let end = ResponseEnd {
        request_id: u64::MAX,
        body_written: u64::MAX,
    };

    let bytes = decode_hex(RESPONSE_END_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::ResponseEnd);

    let decoded = ResponseEnd::from_frame(&frame).unwrap();
    assert_eq!(decoded, end);
    assert_eq!(decoded.request_id, u64::MAX);
    assert_eq!(decoded.body_written, u64::MAX);
    assert_encodes_to(&end, &bytes);
}

#[test]
fn golden_error_unknown_code() {
    let error = ErrorFrame {
        request_id: 0,
        code: ErrorCode::Unknown(4242),
        retryable: true,
        message: String::new(),
    };

    let bytes = decode_hex(ERROR_UNKNOWN_CODE_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Error);

    let decoded = ErrorFrame::from_frame(&frame).unwrap();
    assert_eq!(decoded, error);
    assert_eq!(decoded.code, ErrorCode::Unknown(4242));
    assert_eq!(decoded.code.as_u16(), 4242);
    // The wire byte is authoritative: unknown codes can still be retryable.
    assert!(decoded.is_retryable());
    assert!(!decoded.code.is_retryable());
    assert_eq!(decoded.message, "");
    assert_encodes_to(&error, &bytes);
}

#[test]
fn golden_resume_max_fields() {
    let resume = Resume {
        request_id: u64::MAX,
        idem_key: [0x44; 32],
        from: u64::MAX,
        event_id: String::new(),
        flags: ResumeFlags::from_bits(u32::MAX),
    };

    let bytes = decode_hex(RESUME_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Resume);

    let decoded = Resume::from_frame(&frame).unwrap();
    assert_eq!(decoded, resume);
    assert_eq!(decoded.request_id, u64::MAX);
    assert_eq!(decoded.idem_key, [0x44; 32]);
    assert_eq!(decoded.from, u64::MAX);
    assert_eq!(decoded.event_id, "");
    assert_eq!(decoded.flags.bits(), u32::MAX);
    assert_encodes_to(&resume, &bytes);
}

#[test]
fn golden_resume_info_status_zero() {
    let info = ResumeInfo {
        request_id: 9,
        status: 0,
        flags: ResumeInfoFlags::NONE,
        written: 0,
        headers: Headers::new(),
        upstream_error: String::new(),
    };

    let bytes = decode_hex(RESUME_INFO_STATUS_ZERO_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);

    let decoded = ResumeInfo::from_frame(&frame).unwrap();
    assert_eq!(decoded, info);
    assert_eq!(decoded.status, 0);
    assert_eq!(decoded.flags, ResumeInfoFlags::NONE);
    assert_eq!(decoded.written, 0);
    assert!(decoded.headers.is_empty());
    assert_eq!(decoded.upstream_error, "");
    assert_encodes_to(&info, &bytes);
}

#[test]
fn golden_resume_info_with_headers() {
    let info = ResumeInfo {
        request_id: 42,
        status: 200,
        flags: ResumeInfoFlags::COMPRESSED | ResumeInfoFlags::COMPLETE,
        written: 1024,
        headers: Headers::from(vec![Header::new("content-type", "text/event-stream")]),
        upstream_error: String::new(),
    };

    let bytes = decode_hex(RESUME_INFO_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    let decoded = ResumeInfo::from_frame(&frame).unwrap();
    assert_eq!(decoded, info);
    assert_eq!(decoded.status, 200);
    assert!(decoded.flags.contains(ResumeInfoFlags::COMPRESSED));
    assert!(decoded.flags.contains(ResumeInfoFlags::COMPLETE));
    assert_eq!(decoded.written, 1024);
    assert_eq!(
        decoded.headers.get("content-type"),
        Some("text/event-stream")
    );
    assert_encodes_to(&info, &bytes);
}

#[test]
fn golden_delta_miss() {
    let miss = DeltaMiss {
        request_id: u64::MAX,
    };

    let bytes = decode_hex(DELTA_MISS_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::DeltaMiss);
    assert_eq!(DeltaMiss::from_frame(&frame).unwrap(), miss);
    assert_encodes_to(&miss, &bytes);
}

#[test]
fn golden_ping() {
    let ping = Ping { nonce: u64::MAX };

    let bytes = decode_hex(PING_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Ping);
    let decoded = Ping::from_frame(&frame).unwrap();
    assert_eq!(decoded, ping);
    assert_eq!(decoded.nonce, u64::MAX);
    assert_encodes_to(&ping, &bytes);
}

#[test]
fn golden_pong() {
    let pong = Pong { nonce: 0 };

    let bytes = decode_hex(PONG_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Pong);
    assert_eq!(Pong::from_frame(&frame).unwrap(), pong);
    assert_encodes_to(&pong, &bytes);
}

#[test]
fn golden_cancel() {
    let cancel = Cancel {
        request_id: u64::MAX,
        keep_upstream: true,
    };

    let bytes = decode_hex(CANCEL_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Cancel);
    let decoded = Cancel::from_frame(&frame).unwrap();
    assert_eq!(decoded, cancel);
    assert_eq!(decoded.request_id, u64::MAX);
    assert!(decoded.keep_upstream);
    assert_encodes_to(&cancel, &bytes);
}

// ---------------------------------------------------------------------------
// Frame-level rejection and prefix decoding.
// ---------------------------------------------------------------------------

#[test]
fn frame_level_rejections() {
    let valid = Ping { nonce: 9 }.to_frame().unwrap().encode().unwrap();

    assert_eq!(
        Frame::decode(&[]).unwrap_err(),
        DecodeError::TruncatedHeader { available: 0 }
    );

    let mut bad_magic = valid.to_vec();
    bad_magic[0] = b'X';
    assert!(matches!(
        Frame::decode(&bad_magic).unwrap_err(),
        DecodeError::BadMagic { .. }
    ));

    let mut bad_version = valid.to_vec();
    bad_version[4] = 4;
    assert_eq!(
        Frame::decode(&bad_version).unwrap_err(),
        DecodeError::UnsupportedVersion { found: 4 }
    );

    let mut unknown_type = valid.to_vec();
    unknown_type[5] = 0;
    assert_eq!(
        Frame::decode(&unknown_type).unwrap_err(),
        DecodeError::UnknownFrameType(0)
    );

    let mut oversized = valid[..6].to_vec();
    oversized.extend_from_slice(&(DEFAULT_MAX_FRAME + 1).to_be_bytes());
    assert_eq!(
        Frame::decode(&oversized).unwrap_err(),
        DecodeError::PayloadTooLarge {
            len: DEFAULT_MAX_FRAME + 1,
            max: DEFAULT_MAX_FRAME,
        }
    );

    assert_eq!(
        Frame::decode(&valid[..12]).unwrap_err(),
        DecodeError::TruncatedPayload {
            declared: 8,
            available: 2,
        }
    );

    let mut trailing = valid.to_vec();
    trailing.push(0);
    assert_eq!(
        Frame::decode(&trailing).unwrap_err(),
        DecodeError::TrailingBytes { remaining: 1 }
    );
    let (frame, consumed) = Frame::decode_prefix(&trailing).unwrap();
    assert_eq!(frame.frame_type, FrameType::Ping);
    assert_eq!(consumed, valid.len());
}

#[test]
fn every_truncated_prefix_is_rejected_without_panicking() {
    let bytes = sample_hello().to_frame().unwrap().encode().unwrap();
    for cut in 0..bytes.len() {
        let error = Frame::decode(&bytes[..cut]).unwrap_err();
        if cut < Frame::HEADER_LEN {
            assert_eq!(
                error,
                DecodeError::TruncatedHeader { available: cut },
                "cut {cut}"
            );
        } else {
            assert!(
                matches!(error, DecodeError::TruncatedPayload { .. }),
                "cut {cut}: {error:?}"
            );
        }
    }
}

#[test]
fn decode_prefix_with_limit_checks_exact_boundaries() {
    let bytes = Ping { nonce: 7 }.to_frame().unwrap().encode().unwrap();
    assert_eq!(bytes.len(), 18);

    let (frame, consumed) = Frame::decode_prefix_with_limit(&bytes, 8).unwrap();
    assert_eq!(consumed, 18);
    assert_eq!(frame, Ping { nonce: 7 }.to_frame().unwrap());

    assert_eq!(
        Frame::decode_prefix_with_limit(&bytes, 7).unwrap_err(),
        DecodeError::PayloadTooLarge { len: 8, max: 7 }
    );
    assert_eq!(
        Frame::decode_prefix_with_limit(&bytes[..9], 8).unwrap_err(),
        DecodeError::TruncatedHeader { available: 9 }
    );
    assert_eq!(
        Frame::decode_prefix_with_limit(&bytes[..12], 8).unwrap_err(),
        DecodeError::TruncatedPayload {
            declared: 8,
            available: 2,
        }
    );

    let limits = DecodeLimits::new(8, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT);
    assert_eq!(
        Frame::decode_prefix_with_limits(&bytes, &limits).unwrap().1,
        18
    );
    let tight = DecodeLimits::new(7, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT);
    assert_eq!(
        Frame::decode_prefix_with_limits(&bytes, &tight).unwrap_err(),
        DecodeError::PayloadTooLarge { len: 8, max: 7 }
    );
}

#[test]
fn incomplete_errors_are_reported_explicitly() {
    assert!(DecodeError::TruncatedHeader { available: 0 }.is_incomplete());
    assert!(
        DecodeError::TruncatedPayload {
            declared: 8,
            available: 2,
        }
        .is_incomplete()
    );
    assert!(!DecodeError::BadMagic { found: *b"XXXX" }.is_incomplete());
    assert!(!DecodeError::TrailingBytes { remaining: 1 }.is_incomplete());
    assert!(!DecodeError::HeaderBlockTooLarge { len: 1, max: 0 }.is_incomplete());
}

#[test]
fn frame_encode_into_matches_encode() {
    let frame = sample_request().to_frame().unwrap();
    let mut out = Vec::new();
    frame.encode_into(&mut out).unwrap();
    assert_eq!(out, &frame.encode().unwrap()[..]);

    out.clear();
    frame.encode_into(&mut out).unwrap();
    assert_eq!(out, &frame.encode().unwrap()[..]);
}

// ---------------------------------------------------------------------------
// Typed payload rejection paths.
// ---------------------------------------------------------------------------

#[test]
fn fixed_layout_payloads_reject_trailing_bytes() {
    fn assert_rejected<T>(value: &T)
    where
        T: EncodePayload + DecodePayload + Debug,
    {
        let mut payload = value.encode_payload().unwrap().to_vec();
        payload.push(0);
        assert_eq!(
            T::decode_payload(&payload).unwrap_err(),
            DecodeError::TrailingBytes { remaining: 1 }
        );
    }

    assert_rejected(&sample_hello());
    assert_rejected(&sample_hello_ack());
    assert_rejected(&Request {
        body: Bytes::new(),
        ..sample_request()
    });
    assert_rejected(&sample_response_head());
    assert_rejected(&ResponseEnd {
        request_id: 7,
        body_written: 1,
    });
    assert_rejected(&sample_error());
    assert_rejected(&sample_resume());
    assert_rejected(&sample_resume_info(200));
    assert_rejected(&sample_resume_info(0));
    assert_rejected(&DeltaMiss { request_id: 7 });
    assert_rejected(&Ping { nonce: 1 });
    assert_rejected(&Pong { nonce: 1 });
    assert_rejected(&Cancel {
        request_id: 7,
        keep_upstream: false,
    });
}

fn assert_all_truncations_rejected<T>(value: &T)
where
    T: EncodePayload + DecodePayload + Debug,
{
    let payload = value.encode_payload().unwrap();
    for cut in 0..payload.len() {
        assert!(
            T::decode_payload(&payload[..cut]).is_err(),
            "cut {cut} of {} unexpectedly decoded",
            std::any::type_name::<T>()
        );
    }
}

#[test]
fn every_typed_payload_rejects_every_truncation() {
    assert_all_truncations_rejected(&sample_hello());
    assert_all_truncations_rejected(&sample_hello_ack());
    assert_all_truncations_rejected(&sample_request());
    assert_all_truncations_rejected(&sample_response_head());
    assert_all_truncations_rejected(&ResponseEnd {
        request_id: 7,
        body_written: 1,
    });
    assert_all_truncations_rejected(&sample_error());
    assert_all_truncations_rejected(&sample_resume());
    assert_all_truncations_rejected(&sample_resume_info(200));
    assert_all_truncations_rejected(&sample_resume_info(0));
    assert_all_truncations_rejected(&DeltaMiss { request_id: 7 });
    assert_all_truncations_rejected(&Ping { nonce: 1 });
    assert_all_truncations_rejected(&Pong { nonce: 1 });
    assert_all_truncations_rejected(&Cancel {
        request_id: 7,
        keep_upstream: true,
    });
}

#[test]
fn response_chunk_allows_truncated_data_but_not_truncated_id() {
    let payload = ResponseChunk {
        request_id: 7,
        data: Bytes::from_static(b"chunk"),
    }
    .encode_payload()
    .unwrap();

    for cut in 0..8 {
        assert!(
            ResponseChunk::decode_payload(&payload[..cut]).is_err(),
            "cut {cut}"
        );
    }
    for cut in 8..payload.len() {
        let decoded = ResponseChunk::decode_payload(&payload[..cut]).unwrap();
        assert_eq!(decoded.request_id, 7);
        assert_eq!(&decoded.data[..], &payload[8..cut]);
    }
}

#[test]
fn every_frame_truncation_is_incomplete() {
    let samples: [Frame; 13] = [
        sample_hello().to_frame().unwrap(),
        sample_hello_ack().to_frame().unwrap(),
        sample_request().to_frame().unwrap(),
        sample_response_head().to_frame().unwrap(),
        ResponseChunk {
            request_id: 1,
            data: Bytes::from_static(b"abc"),
        }
        .to_frame()
        .unwrap(),
        ResponseEnd {
            request_id: 1,
            body_written: 1,
        }
        .to_frame()
        .unwrap(),
        sample_error().to_frame().unwrap(),
        sample_resume().to_frame().unwrap(),
        sample_resume_info(200).to_frame().unwrap(),
        DeltaMiss { request_id: 1 }.to_frame().unwrap(),
        Ping { nonce: 1 }.to_frame().unwrap(),
        Pong { nonce: 1 }.to_frame().unwrap(),
        Cancel {
            request_id: 1,
            keep_upstream: false,
        }
        .to_frame()
        .unwrap(),
    ];

    for frame in samples {
        let bytes = frame.encode().unwrap();
        for cut in 0..bytes.len() {
            let error = Frame::decode(&bytes[..cut]).unwrap_err();
            assert!(error.is_incomplete(), "cut {cut}: {error:?}");
        }
    }
}

#[test]
fn string_fields_validate_utf8() {
    // HELLO with a 2-byte, invalid UTF-8 client field.
    let mut writer = Writer::new();
    writer.u16(PROTOCOL_VERSION);
    writer.u16(2);
    writer.raw(&[0xff, 0xfe]);
    writer.u32(0);
    writer.u32(0);
    writer.u16(0);
    let payload = writer.into_bytes();
    assert_eq!(
        Hello::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidUtf8 {
            field: "hello.client"
        }
    );
}

#[test]
fn headers_are_validated_during_typed_decoding() {
    // RESPONSE_HEAD with a header value containing CR.
    let mut writer = Writer::new();
    writer.u64(1);
    writer.u16(200);
    writer.u32(0);
    writer.u8(0);
    writer.i64(-1);
    writer.u32(6);
    writer.raw(b"a: b\r\n");
    let payload = writer.into_bytes();
    assert!(matches!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidHeader { .. }
    ));

    // Missing the terminating newline.
    let mut writer = Writer::new();
    writer.u64(1);
    writer.u16(200);
    writer.u32(0);
    writer.u8(0);
    writer.i64(-1);
    writer.u32(4);
    writer.raw(b"a: b");
    let payload = writer.into_bytes();
    assert!(matches!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidHeader { .. }
    ));
}

#[test]
fn unknown_and_invalid_field_values_are_rejected() {
    // REQUEST.encoding = 9. Offset: id(8)+idem(32)+result(32)+base(32)+flags(4).
    let mut payload = sample_request().encode_payload().unwrap().to_vec();
    payload[108] = 9;
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::UnknownEncoding(9)
    );

    // RESPONSE_HEAD.encoding = 2. Offset: id(8)+status(2)+flags(4).
    let mut payload = sample_response_head().encode_payload().unwrap().to_vec();
    payload[14] = 2;
    assert_eq!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::UnknownEncoding(2)
    );

    // RESPONSE_HEAD.flags = 1 is reserved in v3.
    let mut payload = sample_response_head().encode_payload().unwrap().to_vec();
    payload[10..14].copy_from_slice(&1u32.to_be_bytes());
    assert_eq!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::ReservedFlagsNonZero { bits: 1 }
    );

    // RESPONSE_HEAD.status = 99. Offset: id(8).
    let mut payload = sample_response_head().encode_payload().unwrap().to_vec();
    payload[8..10].copy_from_slice(&99u16.to_be_bytes());
    assert_eq!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidStatus(99)
    );

    // RESPONSE_HEAD.body_len = -2. Offset: id(8)+status(2)+flags(4)+encoding(1).
    let mut payload = sample_response_head().encode_payload().unwrap().to_vec();
    payload[15..23].copy_from_slice(&(-2i64).to_be_bytes());
    assert_eq!(
        ResponseHead::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidBodyLen(-2)
    );

    // RESUME_INFO.status = 50.
    let mut payload = sample_resume_info(200).encode_payload().unwrap().to_vec();
    payload[8..10].copy_from_slice(&50u16.to_be_bytes());
    assert_eq!(
        ResumeInfo::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidStatus(50)
    );

    // ERROR.retryable = 2. Offset: id(8)+code(2).
    let mut payload = sample_error().encode_payload().unwrap().to_vec();
    payload[10] = 2;
    assert_eq!(
        ErrorFrame::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidBoolean {
            field: "error.retryable",
            value: 2,
        }
    );

    // CANCEL.keep_upstream = 2. Offset: id(8).
    let mut payload = Cancel {
        request_id: 7,
        keep_upstream: false,
    }
    .encode_payload()
    .unwrap()
    .to_vec();
    payload[8] = 2;
    assert_eq!(
        Cancel::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidBoolean {
            field: "cancel.keep_upstream",
            value: 2,
        }
    );

    // HELLO_ACK.auth_mode = 2. Offset: version(2)+features(4)+max_frame(4)
    // +max_request_bytes(8)+resume_ttl(4).
    let mut payload = sample_hello_ack().encode_payload().unwrap().to_vec();
    payload[22] = 2;
    assert_eq!(
        HelloAck::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidAuthMode(2)
    );

    // HELLO.protocol_version = 2 and HELLO_ACK.protocol_version = 2.
    let mut payload = sample_hello().encode_payload().unwrap().to_vec();
    payload[0..2].copy_from_slice(&2u16.to_be_bytes());
    assert_eq!(
        Hello::decode_payload(&payload).unwrap_err(),
        DecodeError::UnsupportedProtocolVersion(2)
    );
    let mut payload = sample_hello_ack().encode_payload().unwrap().to_vec();
    payload[0..2].copy_from_slice(&2u16.to_be_bytes());
    assert_eq!(
        HelloAck::decode_payload(&payload).unwrap_err(),
        DecodeError::UnsupportedProtocolVersion(2)
    );
}

#[test]
fn typed_helper_rejects_mismatched_frame_type() {
    let frame = Ping { nonce: 1 }.to_frame().unwrap();
    assert_eq!(
        Hello::from_frame(&frame).unwrap_err(),
        DecodeError::UnexpectedFrameType {
            expected: FrameType::Hello,
            actual: FrameType::Ping,
        }
    );
}

// ---------------------------------------------------------------------------
// Request structure, method/path and header syntax.
// ---------------------------------------------------------------------------

#[test]
fn request_structural_checks_cover_ids_encoding_and_syntax() {
    let valid_delta = sample_request();
    assert_eq!(valid_delta.validate_structure(), Ok(()));

    let valid_identity = Request {
        request_id: 1,
        idem_key: [1; 32],
        result_id: [0; 32], // Zero result_id is not a structural error.
        base_id: [0; 32],
        flags: RequestFlags::NONE,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: Bytes::new(),
    };
    assert_eq!(valid_identity.validate_structure(), Ok(()));

    let zero_request_id = Request {
        request_id: 0,
        ..valid_identity.clone()
    };
    assert_eq!(
        zero_request_id.validate_structure(),
        Err(RequestStructureError::ZeroRequestId)
    );

    let zero_idem_key = Request {
        idem_key: [0; 32],
        ..valid_identity.clone()
    };
    assert_eq!(
        zero_idem_key.validate_structure(),
        Err(RequestStructureError::ZeroIdemKey)
    );

    let delta_without_base = Request {
        base_id: [0; 32],
        ..valid_delta.clone()
    };
    assert_eq!(
        delta_without_base.validate_structure(),
        Err(RequestStructureError::MissingDeltaBase)
    );

    let identity_with_base = Request {
        encoding: RequestEncoding::Identity,
        ..valid_delta
    };
    assert_eq!(
        identity_with_base.validate_structure(),
        Err(RequestStructureError::UnexpectedDeltaBase)
    );
}

fn valid_identity_request() -> Request {
    Request {
        request_id: 1,
        idem_key: [1; 32],
        result_id: [0; 32],
        base_id: [0; 32],
        flags: RequestFlags::NONE,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: Bytes::new(),
    }
}

#[test]
fn method_must_be_an_rfc9110_token() {
    for method in [
        "",
        "GE T",
        "GET\r\nX-Injected: 1",
        "GET\t",
        "PÄTCH",
        "GE(T)",
    ] {
        let request = Request {
            method: method.to_owned(),
            ..valid_identity_request()
        };
        assert_eq!(
            request.validate_http_syntax(),
            Err(RequestStructureError::InvalidMethod),
            "method {method:?}"
        );
        assert_eq!(
            request.encode_payload().unwrap_err(),
            EncodeError::InvalidRequest(RequestStructureError::InvalidMethod),
            "method {method:?}"
        );
    }

    for method in ["GET", "POST", "PATCH", "M-SEARCH", "X!y"] {
        let request = Request {
            method: method.to_owned(),
            ..valid_identity_request()
        };
        assert_eq!(request.validate_http_syntax(), Ok(()), "method {method:?}");
    }
}

#[test]
fn path_must_be_origin_form() {
    for path in [
        "",
        "GET / HTTP/1.1",
        "a/b",
        "http://evil.example/",
        "evil.example:443",
        "*",
        "/a b",
        "/a\tb",
        "/a\rb",
        "/a\nb",
        "/a\0b",
        "/a\u{1}b",
        "/a\u{7f}b",
        "/a#fragment",
    ] {
        let request = Request {
            path: path.to_owned(),
            ..valid_identity_request()
        };
        assert_eq!(
            request.validate_http_syntax(),
            Err(RequestStructureError::InvalidPath),
            "path {path:?}"
        );
        assert_eq!(
            request.encode_payload().unwrap_err(),
            EncodeError::InvalidRequest(RequestStructureError::InvalidPath),
            "path {path:?}"
        );
    }

    for path in ["/", "/v1/messages?beta=1", "/a%20b"] {
        let request = Request {
            path: path.to_owned(),
            ..valid_identity_request()
        };
        assert_eq!(request.validate_http_syntax(), Ok(()), "path {path:?}");
    }
}

fn request_payload_with(method: &str, path: &str) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u64(1);
    writer.bytes32(&[1; 32]);
    writer.bytes32(&[2; 32]);
    writer.bytes32(&[0; 32]);
    writer.u32(0);
    writer.u8(0);
    writer.str16("request.method", method).unwrap();
    writer.str16("request.path", path).unwrap();
    writer.u32(0);
    writer.body(b"").unwrap();
    writer.into_bytes().to_vec()
}

#[test]
fn decode_rejects_structural_and_http_violations() {
    // Zero request_id.
    let mut payload = request_payload_with("GET", "/");
    payload[0..8].copy_from_slice(&0u64.to_be_bytes());
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidRequest(RequestStructureError::ZeroRequestId)
    );

    // Zero idem_key.
    let mut payload = request_payload_with("GET", "/");
    for byte in &mut payload[8..40] {
        *byte = 0;
    }
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::InvalidRequest(RequestStructureError::ZeroIdemKey)
    );

    // Invalid method and path injected through the decoder.
    for (method, path, expected) in [
        (
            "GET\r\nX-Injected: 1",
            "/",
            RequestStructureError::InvalidMethod,
        ),
        (
            "GET",
            "/x\r\nHost: evil",
            RequestStructureError::InvalidPath,
        ),
        ("GET", "/a b", RequestStructureError::InvalidPath),
        ("GET", "/\0", RequestStructureError::InvalidPath),
        (
            "GET",
            "http://evil.example/",
            RequestStructureError::InvalidPath,
        ),
    ] {
        let payload = request_payload_with(method, path);
        assert_eq!(
            Request::decode_payload(&payload).unwrap_err(),
            DecodeError::InvalidRequest(expected),
            "method {method:?} path {path:?}"
        );
    }
}

fn encoded_block(lines: usize) -> Vec<u8> {
    // Four bytes per valid, empty-valued line: "a: \n".
    let mut block = Vec::with_capacity(lines * 4);
    for _ in 0..lines {
        block.extend_from_slice(b"a: \n");
    }
    block
}

fn headers_primitive(block: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + block.len());
    out.extend_from_slice(&u32::try_from(block.len()).unwrap().to_be_bytes());
    out.extend_from_slice(block);
    out
}

fn request_payload_with_declared_headers(declared: u32, block: &[u8]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u64(1);
    writer.bytes32(&[1; 32]);
    writer.bytes32(&[0; 32]);
    writer.bytes32(&[0; 32]);
    writer.u32(0);
    writer.u8(0);
    writer.str16("request.method", "GET").unwrap();
    writer.str16("request.path", "/").unwrap();
    writer.u32(declared);
    writer.raw(block);
    writer.body(b"").unwrap();
    writer.into_bytes().to_vec()
}

#[test]
fn header_block_limit_is_checked_before_allocation() {
    // The declaration alone (no block bytes) must be rejected as too large.
    // If the limit were checked after slicing, this would be UnexpectedEof.
    let payload = request_payload_with_declared_headers(DEFAULT_MAX_HEADER_BLOCK + 1, &[]);
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::HeaderBlockTooLarge {
            len: DEFAULT_MAX_HEADER_BLOCK + 1,
            max: DEFAULT_MAX_HEADER_BLOCK,
        }
    );

    // A full 1 MiB malicious block is rejected by the same pre-allocation
    // check.
    let block = encoded_block(1024 * 1024 / 4);
    assert_eq!(block.len(), 1024 * 1024);
    let payload = request_payload_with_declared_headers(1024 * 1024, &block);
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::HeaderBlockTooLarge {
            len: 1024 * 1024,
            max: DEFAULT_MAX_HEADER_BLOCK,
        }
    );

    // u32::MAX declared without bytes: the limit still wins.
    let payload = request_payload_with_declared_headers(u32::MAX, &[]);
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::HeaderBlockTooLarge {
            len: u32::MAX,
            max: DEFAULT_MAX_HEADER_BLOCK,
        }
    );

    // Raising the limit lets the decoder reach the truncation check. The
    // body-length prefix (8 bytes) sits right after the declared block, so
    // eight bytes remain before the EOF.
    let relaxed = DecodeLimits::new(DEFAULT_MAX_FRAME, u32::MAX, DEFAULT_MAX_HEADER_COUNT);
    assert_eq!(
        Request::decode_payload_with_limits(&payload, &relaxed).unwrap_err(),
        DecodeError::UnexpectedEof {
            needed: u32::MAX as usize,
            remaining: 8,
        }
    );
}

#[test]
fn header_line_limit_is_enforced_before_allocating_the_excess() {
    let block = encoded_block(usize::try_from(DEFAULT_MAX_HEADER_COUNT).unwrap());
    let headers = decode_headers(&headers_primitive(&block)).unwrap();
    assert_eq!(headers.len(), 1024);

    let block = encoded_block(usize::try_from(DEFAULT_MAX_HEADER_COUNT).unwrap() + 1);
    assert_eq!(
        decode_headers(&headers_primitive(&block)).unwrap_err(),
        DecodeError::TooManyHeaders {
            max: DEFAULT_MAX_HEADER_COUNT,
        }
    );

    // The same limit applies inside a typed REQUEST payload.
    let payload =
        request_payload_with_declared_headers(u32::try_from(block.len()).unwrap(), &block);
    assert_eq!(
        Request::decode_payload(&payload).unwrap_err(),
        DecodeError::TooManyHeaders {
            max: DEFAULT_MAX_HEADER_COUNT,
        }
    );
}

#[test]
fn header_block_exact_limit_boundary() {
    // 1024 lines of 256 bytes each = 262,144 = 256 KiB exactly.
    let line = {
        let mut line = Vec::with_capacity(256);
        line.extend_from_slice(b"a: ");
        line.extend(std::iter::repeat_n(b'x', 252));
        line.push(b'\n');
        line
    };
    assert_eq!(line.len(), 256);

    let mut block = Vec::with_capacity(256 * 1024);
    for _ in 0..1024 {
        block.extend_from_slice(&line);
    }
    assert_eq!(block.len(), 256 * 1024);
    let headers = decode_headers(&headers_primitive(&block)).unwrap();
    assert_eq!(headers.len(), 1024);

    // One extra line exceeds the block limit even though the line count is
    // checked second; the declared-length check fires first.
    block.extend_from_slice(&line);
    assert_eq!(
        decode_headers(&headers_primitive(&block)).unwrap_err(),
        DecodeError::HeaderBlockTooLarge {
            len: 256 * 1024 + 256,
            max: DEFAULT_MAX_HEADER_BLOCK,
        }
    );
}

#[test]
fn header_name_must_be_a_token() {
    for (name, byte) in [
        (" ", b' '),
        ("\tX", b'\t'),
        ("X Y", b' '),
        ("x@y", b'@'),
        ("naïve", 0xc3),
        ("\u{7f}", 0x7f),
    ] {
        let headers = Headers::from(vec![Header::new(name, "v")]);
        assert_eq!(
            r9842_wire::encode_headers(&headers).unwrap_err(),
            EncodeError::Header(HeaderError::InvalidNameByte { byte }),
            "name {name:?}"
        );
    }

    // Decoder applies the same rule to wire bytes.
    for (name, byte) in [
        (" ", b' '),
        ("\tX", b'\t'),
        ("X Y", b' '),
        ("x@y", b'@'),
        ("naïve", 0xc3),
        ("\u{7f}", 0x7f),
    ] {
        let mut line = Vec::new();
        line.extend_from_slice(name.as_bytes());
        line.extend_from_slice(b": v\n");
        assert_eq!(
            decode_headers(&headers_primitive(&line)).unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::InvalidNameByte { byte },
            },
            "name {name:?}"
        );
    }

    // Colon remains a dedicated diagnostic (and would otherwise split the
    // name/value at the first colon).
    let headers = Headers::from(vec![Header::new("a:b", "v")]);
    assert_eq!(
        r9842_wire::encode_headers(&headers).unwrap_err(),
        EncodeError::Header(HeaderError::ColonInName)
    );
}

#[test]
fn header_value_syntax_is_enforced_on_encode_and_decode() {
    for value in [" b", "\tb"] {
        let headers = Headers::from(vec![Header::new("a", value)]);
        assert_eq!(
            r9842_wire::encode_headers(&headers).unwrap_err(),
            EncodeError::Header(HeaderError::LeadingWhitespace {
                byte: value.as_bytes()[0],
            }),
            "value {value:?}"
        );
    }

    for byte in [b'\r', b'\n', 0, 0x01, 0x1f, 0x7f] {
        let value = String::from_utf8(vec![b'a', byte, b'b']).unwrap();
        let headers = Headers::from(vec![Header::new("a", value)]);
        assert_eq!(
            r9842_wire::encode_headers(&headers).unwrap_err(),
            EncodeError::Header(HeaderError::ForbiddenByte {
                part: HeaderPart::Value,
                byte,
            }),
            "byte {byte:#04x}"
        );
    }

    // Internal HTAB is legal and preserved (after the one-space delimiter).
    let headers = decode_headers(b"\0\0\0\x07a: b\tc\n").unwrap();
    assert_eq!(headers[0].name, "a");
    assert_eq!(headers[0].value, "b\tc");

    // A HTAB immediately after the colon would begin the value and is
    // rejected.
    assert_eq!(
        decode_headers(b"\0\0\0\x05a:\tb\n").unwrap_err(),
        DecodeError::InvalidHeader {
            line: 0,
            source: HeaderError::LeadingWhitespace { byte: b'\t' },
        }
    );

    // Two spaces: one is the delimiter, the second makes the value start with
    // whitespace, which is rejected as an obs-fold hazard.
    assert_eq!(
        decode_headers(b"\0\0\0\x06a:  b\n").unwrap_err(),
        DecodeError::InvalidHeader {
            line: 0,
            source: HeaderError::LeadingWhitespace { byte: b' ' },
        }
    );

    // One space then HTAB is also a leading whitespace value.
    assert_eq!(
        decode_headers(b"\0\0\0\x06a: \tb\n").unwrap_err(),
        DecodeError::InvalidHeader {
            line: 0,
            source: HeaderError::LeadingWhitespace { byte: b'\t' },
        }
    );

    // Internal spaces are preserved.
    let headers = decode_headers(b"\0\0\0\x08a: b  c\n").unwrap();
    assert_eq!(headers[0].value, "b  c");

    // Decoder rejects every forbidden value byte. LF is the line separator
    // and therefore cannot occur inside a line; it is covered by the encoder
    // test above and by the missing-newline checks.
    for byte in [b'\r', 0, 0x01, 0x1f, 0x7f] {
        let mut line = Vec::new();
        line.extend_from_slice(b"a: x");
        line.push(byte);
        line.extend_from_slice(b"y\n");
        assert_eq!(
            decode_headers(&headers_primitive(&line)).unwrap_err(),
            DecodeError::InvalidHeader {
                line: 0,
                source: HeaderError::ForbiddenByte {
                    part: HeaderPart::Value,
                    byte,
                },
            },
            "byte {byte:#04x}"
        );
    }
}

#[test]
fn headers_mutation_and_measurement_helpers() {
    let mut headers = sample_headers();
    assert_eq!(headers.encoded_len(), 53);

    let name = String::from("x-dup");
    let values: Vec<_> = headers.get_all(&name).collect();
    assert_eq!(values, ["one", "two"]);
    assert_eq!(
        headers.get_all(&String::from("X-DUP")).collect::<Vec<_>>(),
        ["one", "two"]
    );

    assert_eq!(headers.remove_all("X-Dup"), 2);
    assert_eq!(headers.get("x-dup"), None);

    headers.push("x-keep", "yes");
    headers.push("x-drop", "no");
    headers.retain(|header| header.value != "no");
    assert_eq!(headers.get("x-keep"), Some("yes"));
    assert_eq!(headers.get("x-drop"), None);
}

// ---------------------------------------------------------------------------
// Encode/decode value-domain symmetry and limits.
// ---------------------------------------------------------------------------

#[test]
fn encode_rejects_values_that_decode_rejects() {
    assert_eq!(
        Hello {
            protocol_version: 2,
            ..sample_hello()
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::UnsupportedProtocolVersion(2)
    );
    assert_eq!(
        HelloAck {
            protocol_version: 2,
            ..sample_hello_ack()
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::UnsupportedProtocolVersion(2)
    );

    for status in [0, 99, 600] {
        assert_eq!(
            ResponseHead {
                status,
                ..sample_response_head()
            }
            .encode_payload()
            .unwrap_err(),
            EncodeError::InvalidValue {
                field: "response_head.status",
                value: i64::from(status),
            }
        );
    }

    assert_eq!(
        ResponseHead {
            flags: ResponseFlags::from_bits(1),
            ..sample_response_head()
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidValue {
            field: "response_head.flags",
            value: 1,
        }
    );

    assert_eq!(
        ResponseHead {
            body_len: -2,
            ..sample_response_head()
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidValue {
            field: "response_head.body_len",
            value: -2,
        }
    );

    assert_eq!(
        ResumeInfo {
            status: 50,
            ..sample_resume_info(200)
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidValue {
            field: "resume_info.status",
            value: 50,
        }
    );

    assert_eq!(
        ResumeInfo {
            status: 0,
            flags: ResumeInfoFlags::NONE,
            headers: sample_headers(),
            ..sample_resume_info(0)
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidResumeInfo {
            reason: "status 0 requires empty headers",
        }
    );

    assert_eq!(
        ResumeInfo {
            status: 0,
            flags: ResumeInfoFlags::COMPLETE,
            headers: Headers::new(),
            ..sample_resume_info(0)
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidResumeInfo {
            reason: "status 0 must not be COMPLETE",
        }
    );

    assert_eq!(
        Request {
            request_id: 0,
            ..valid_identity_request()
        }
        .encode_payload()
        .unwrap_err(),
        EncodeError::InvalidRequest(RequestStructureError::ZeroRequestId)
    );
}

#[test]
fn resume_info_invariants_are_enforced_on_decode() {
    // status 0 with headers.
    let mut writer = Writer::new();
    writer.u64(1);
    writer.u16(0);
    writer.u32(0);
    writer.u64(0);
    writer.u32(5);
    writer.raw(b"a: b\n");
    writer.str16("resume_info.upstream_error", "").unwrap();
    let payload = writer.into_bytes();
    assert_eq!(
        ResumeInfo::decode_payload(&payload).unwrap_err(),
        DecodeError::ResumeInfoHeadersWithoutStatus
    );

    // status 0 marked COMPLETE.
    let mut writer = Writer::new();
    writer.u64(1);
    writer.u16(0);
    writer.u32(ResumeInfoFlags::COMPLETE.bits());
    writer.u64(0);
    writer.u32(0);
    writer.str16("resume_info.upstream_error", "").unwrap();
    let payload = writer.into_bytes();
    assert_eq!(
        ResumeInfo::decode_payload(&payload).unwrap_err(),
        DecodeError::ResumeInfoCompleteWithoutStatus
    );

    // status 200 with COMPLETE remains valid.
    let payload = sample_resume_info(200).encode_payload().unwrap();
    let decoded = ResumeInfo::decode_payload(&payload).unwrap();
    assert_eq!(decoded.status, 200);
    assert!(decoded.flags.contains(ResumeInfoFlags::COMPLETE));
}

#[test]
fn u64_max_body_length_is_rejected_with_length_overflow() {
    let mut writer = Writer::new();
    writer.u64(1);
    writer.bytes32(&[1; 32]);
    writer.bytes32(&[0; 32]);
    writer.bytes32(&[0; 32]);
    writer.u32(0);
    writer.u8(0);
    writer.str16("request.method", "GET").unwrap();
    writer.str16("request.path", "/").unwrap();
    writer.u32(0);
    writer.u64(u64::MAX);
    let payload = writer.into_bytes();

    let error = Request::decode_payload(&payload).unwrap_err();
    if usize::BITS >= u64::BITS {
        // On 64-bit targets the length fits usize, so the bounds check runs
        // and reports the missing bytes.
        assert_eq!(
            error,
            DecodeError::UnexpectedEof {
                needed: usize::MAX,
                remaining: 0,
            }
        );
    } else {
        assert_eq!(
            error,
            DecodeError::LengthOverflow {
                field: "body",
                len: u64::MAX,
            }
        );
    }
}

#[test]
fn error_code_mapping_and_retryability() {
    let table = [
        (1001, ErrorCode::BadFrame, false),
        (1002, ErrorCode::BadVersion, false),
        (1003, ErrorCode::UnsupportedFeature, false),
        (1004, ErrorCode::AuthFailed, false),
        (1005, ErrorCode::AuthRequired, false),
        (1006, ErrorCode::FrameTooLarge, false),
        (1007, ErrorCode::InvalidRequest, false),
        (1008, ErrorCode::SessionBusy, true),
        (1009, ErrorCode::TimeoutNoHead, true),
        (1010, ErrorCode::Canceled, false),
        (1011, ErrorCode::IntegrityMismatch, false),
        (2001, ErrorCode::UpstreamConnect, true),
        (2002, ErrorCode::UpstreamTimeout, true),
        (2003, ErrorCode::UpstreamReset, true),
        (2004, ErrorCode::UpstreamBadResponse, false),
        (3001, ErrorCode::StorageIo, true),
        (3002, ErrorCode::StorageFull, true),
        (4001, ErrorCode::DownstreamGone, false),
        (9001, ErrorCode::Internal, true),
    ];
    for (number, code, retryable) in table {
        assert_eq!(ErrorCode::from_u16(number), code);
        assert_eq!(code.as_u16(), number);
        assert_eq!(code.is_retryable(), retryable);
    }

    assert_eq!(ErrorCode::from_u16(42), ErrorCode::Unknown(42));
    assert_eq!(ErrorCode::Unknown(42).as_u16(), 42);
    assert!(!ErrorCode::Unknown(42).is_retryable());

    // ErrorFrame follows the wire byte, not the table.
    let from_wire = ErrorFrame {
        request_id: 1,
        code: ErrorCode::Unknown(42),
        retryable: true,
        message: "unknown but retryable".to_owned(),
    };
    assert!(from_wire.is_retryable());
    assert!(!from_wire.code.is_retryable());

    let defaulted = ErrorFrame::new(1, ErrorCode::UpstreamTimeout, "timeout");
    assert!(defaulted.is_retryable());
    let not_retryable = ErrorFrame::new(1, ErrorCode::AuthFailed, "no");
    assert!(!not_retryable.is_retryable());
}

#[test]
fn encode_errors_are_reported() {
    let too_long = "a".repeat(65_536);
    let hello = Hello {
        client: too_long,
        ..sample_hello()
    };
    assert_eq!(
        hello.encode_payload().unwrap_err(),
        EncodeError::FieldTooLong {
            field: "hello.client",
            len: 65_536,
        }
    );
}

// ---------------------------------------------------------------------------
// Zero-copy Bytes entry points.
// ---------------------------------------------------------------------------

#[test]
fn frame_decode_prefix_bytes_slices_the_payload() {
    let first = sample_request().to_frame().unwrap();
    let second = Ping { nonce: 1 }.to_frame().unwrap();
    let mut buf = Vec::new();
    buf.extend_from_slice(&first.encode().unwrap());
    buf.extend_from_slice(&second.encode().unwrap());
    let buf = Bytes::from(buf);

    let limits = DecodeLimits::default();
    let (decoded, consumed) = Frame::decode_prefix_bytes(&buf, &limits).unwrap();
    assert_eq!(consumed, first.payload.len() + Frame::HEADER_LEN);
    assert_eq!(decoded.frame_type, FrameType::Request);
    assert_eq!(&decoded.payload[..], &first.payload[..]);
    assert_eq!(
        decoded.payload.as_ptr(),
        buf[Frame::HEADER_LEN..].as_ptr(),
        "payload must be a slice of the input buffer"
    );

    let exact = Bytes::copy_from_slice(&buf[..consumed]);
    assert_eq!(Frame::decode_bytes(&exact, &limits).unwrap(), first);
}

#[test]
fn typed_bytes_decoding_slices_body_and_chunk() {
    let request = sample_request();
    let payload = request.encode_payload().unwrap();
    let limits = DecodeLimits::default();
    let decoded = Request::decode_payload_bytes(&payload, &limits).unwrap();
    assert_eq!(decoded, request);
    let body_start = payload.len() - request.body.len();
    assert_eq!(
        decoded.body.as_ptr(),
        payload[body_start..].as_ptr(),
        "request body must be a slice of the payload"
    );

    let chunk = ResponseChunk {
        request_id: 7,
        data: Bytes::from_static(b"chunk-body"),
    };
    let payload = chunk.encode_payload().unwrap();
    let decoded = ResponseChunk::decode_payload_bytes(&payload, &limits).unwrap();
    assert_eq!(decoded, chunk);
    assert_eq!(
        decoded.data.as_ptr(),
        payload[8..].as_ptr(),
        "chunk data must be a slice of the payload"
    );

    let frame = request.to_frame().unwrap();
    let from_frame = Request::from_frame_with_limits(&frame, &limits).unwrap();
    assert_eq!(
        from_frame.body.as_ptr(),
        frame.payload[body_start..].as_ptr(),
        "from_frame must reuse the frame payload"
    );
}
