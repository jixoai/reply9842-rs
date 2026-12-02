//! End-to-end wire tests: typed round-trips, golden vectors and rejection
//! paths.

use std::fmt::Debug;

use bytes::Bytes;
use r9842_wire::{
    Cancel, DEFAULT_MAX_FRAME, DecodeError, DecodePayload, DeltaMiss, EncodeError, EncodePayload,
    ErrorCode, ErrorFrame, Feature, Frame, FrameType, Header, Headers, Hello, HelloAck,
    PROTOCOL_VERSION, Ping, Pong, Request, RequestEncoding, RequestFlags, RequestStructureError,
    ResponseChunk, ResponseEncoding, ResponseEnd, ResponseFlags, ResponseHead, Resume, ResumeFlags,
    ResumeInfo, ResumeInfoFlags, Writer,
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
        auth_mode: r9842_wire::AuthMode::TokenRequired,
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
        flags: ResponseFlags::COMPRESSED,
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
        flags: ResumeInfoFlags::COMPRESSED | ResumeInfoFlags::COMPLETE,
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

// ---------------------------------------------------------------------------
// Golden vectors, hard-coded as hex.
// ---------------------------------------------------------------------------

/// HELLO: version 3, client "r9842-rs/0.1.0", all four feature bits,
/// max_frame 32 MiB, empty auth token.
const HELLO_GOLDEN: &str =
    "5246393803010000001c0003000e72393834322d72732f302e312e300000000f020000000000";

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

fn decode_hex(value: &str) -> Vec<u8> {
    hex::decode(value).unwrap()
}

#[test]
fn golden_hello() {
    let hello = Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "r9842-rs/0.1.0".to_owned(),
        features: Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
        max_frame: DEFAULT_MAX_FRAME,
        auth_token: Bytes::new(),
    };

    let encoded = hello.to_frame().unwrap().encode().unwrap();
    assert_eq!(hex::encode(&encoded), HELLO_GOLDEN);

    let bytes = decode_hex(HELLO_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Hello);
    assert_eq!(Hello::from_frame(&frame).unwrap(), hello);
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

    let encoded = request.to_frame().unwrap().encode().unwrap();
    assert_eq!(hex::encode(&encoded), REQUEST_EMPTY_BODY_GOLDEN);

    let bytes = decode_hex(REQUEST_EMPTY_BODY_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::Request);
    assert_eq!(Request::from_frame(&frame).unwrap(), request);
}

#[test]
fn golden_resume_info() {
    let info = ResumeInfo {
        request_id: 42,
        status: 200,
        flags: ResumeInfoFlags::COMPRESSED | ResumeInfoFlags::COMPLETE,
        written: 1024,
        headers: Headers::from(vec![Header::new("content-type", "text/event-stream")]),
        upstream_error: String::new(),
    };

    let encoded = info.to_frame().unwrap().encode().unwrap();
    assert_eq!(hex::encode(&encoded), RESUME_INFO_GOLDEN);

    let bytes = decode_hex(RESUME_INFO_GOLDEN);
    let frame = Frame::decode(&bytes).unwrap();
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);
    assert_eq!(ResumeInfo::from_frame(&frame).unwrap(), info);
}

// ---------------------------------------------------------------------------
// Rejection paths.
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
    assert_rejected(&DeltaMiss { request_id: 7 });
    assert_rejected(&Ping { nonce: 1 });
    assert_rejected(&Pong { nonce: 1 });
    assert_rejected(&Cancel {
        request_id: 7,
        keep_upstream: false,
    });
}

#[test]
fn truncated_typed_payloads_are_rejected() {
    let payload = sample_hello().encode_payload().unwrap();
    for cut in 0..payload.len() {
        assert!(
            Hello::decode_payload(&payload[..cut]).is_err(),
            "cut {cut} unexpectedly decoded"
        );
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

#[test]
fn request_structural_checks_are_shallow() {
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
