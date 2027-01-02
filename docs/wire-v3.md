# reply9842 wire protocol v3

Status: **draft, normative for the Rust implementation**. The Rust workspace does
not aim for wire compatibility with the Go `reply9842` v1/v2 protocols.

Everything is big-endian. All length prefixes are byte counts. Strings are UTF-8.
A decoder MUST reject truncated frames, lengths that exceed the frame payload,
invalid UTF-8 in string fields, and trailing bytes in fixed-layout frames.

## 1. Transport and framing

- ALPN: `reply9842/3` (exactly one protocol name is offered).
- If the peer does not select `reply9842/3`, the connection MUST be rejected.
  For TCP this is a post-handshake check (TLS can complete without ALPN); for
  QUIC the handshake fails when there is no common protocol.
- Two transports:
  - **TCP + TLS** (required): one connection carries sessions serially.
  - **QUIC** (optional feature): one bidirectional stream per session; the QUIC
    connection may be reused across streams.
- TLS 1.3 is required for QUIC; TCP+TLS requires at least TLS 1.2 with a
  modern cipher suite. Server certificates are verified unless the caller
  explicitly enables `insecure` for a self-signed deployment.
- Frame header (10 bytes):

| offset | size | field |
|---|---|---|
| 0 | 4 | magic `52 46 39 38` (`"RF98"`) |
| 4 | 1 | version `3` |
| 5 | 1 | frame type |
| 6 | 4 | payload length (u32) |

- `payload length` MUST NOT exceed the negotiated `max_frame` (default 32 MiB).
- A frame is delivered atomically. Unknown frame types are a protocol error.

## 2. Primitives

| name | layout |
|---|---|
| `u8/u16/u32/u64/i64` | big-endian fixed width |
| `str16` | u16 length + UTF-8 bytes (≤ 65535) |
| `blob16` | u16 length + arbitrary bytes |
| `blob32` | exactly 32 bytes |
| `headers` | u32 length + repeated lines `name: value\n` |
| `body` | u64 length + that many bytes |

`headers` rules:

- One line per value; duplicate names are preserved and sent in order.
- `name` MUST be an RFC 9110 token: ASCII letters, digits and
  `!#$%&'*+-.^_`|~`. Empty names and leading whitespace are invalid.
- `value` MUST be UTF-8 and MUST NOT contain CR, LF, NUL, other C0 controls
  (except HTAB) or DEL. A value MUST NOT begin with SP/HTAB (no obs-fold).
- The canonical encoder form is `name: value\n` with exactly one SP after the
  colon. Decoders accept zero or one SP after the colon; any further leading
  SP/HTAB is rejected (no obs-fold).
- A header block MUST be at most 256 KiB and at most 1024 lines. Both sides
  MUST enforce this **before allocating the parsed representation**; the limit
  is fixed in v3 and is not negotiated.
- Case is preserved on the wire. Consumers compare names case-insensitively.
- Hop-by-hop headers (`Connection`, `Transfer-Encoding`, `Content-Length`,
  `Host`, `Keep-Alive`, `Upgrade`, `Proxy-*`, `TE`, `Trailer`) are owned by the
  proxy and MUST NOT be forwarded. The server sets `Host` from its upstream
  target and owns body framing.

## 3. Features

Feature bits are negotiated once per connection (TCP) or per stream (QUIC):

| bit | name | meaning |
|---|---|---|
| 0x01 | `DELTA` | client may send `encoding=dcz2`; server maintains a base dictionary store |
| 0x02 | `DOWNLINK_ZSTD` | server may compress response chunks with zstd |
| 0x04 | `RESUME` | server retains responses for resume/replay |
| 0x08 | `IDEMPOTENT_REPLAY` | server may replay a completed response for an identical `idem_key` |

The server advertises its enabled set in `HELLO_ACK`; the effective set is the
intersection. A client MUST NOT use a per-request flag whose feature was not
negotiated; the server rejects it with `1003 UNSUPPORTED_FEATURE`.

Unknown feature bits are ignored in the intersection (forward compatibility).
Unknown **request** flag bits are rejected with `1003`; unknown **response**
flag bits are ignored. An unknown `auth_mode` is rejected.

`DELTA`, `DOWNLINK_ZSTD` and `RESUME` are the **AI-SSE** optimization group. The
Rust crates expose them as Cargo features and runtime switches (off / auto /
on). `auto` applies them only to requests that look like AI/SSE traffic; the
core tunnel proxy works with all of them disabled.

## 4. Frames

### 4.1 HELLO (type 1, client → server)

| field | type |
|---|---|
| protocol_version | u16, must be 3 |
| client | str16 (e.g. `reply9842-rs/0.1.0`) |
| features | u32 (client's supported bits) |
| max_frame | u32 |
| auth_token | blob16 (empty when none) |

### 4.2 HELLO_ACK (type 2, server → client)

| field | type |
|---|---|
| protocol_version | u16 |
| features | u32 (enabled intersection) |
| max_frame | u32 |
| max_request_bytes | u64 |
| resume_ttl_secs | u32 |
| auth_mode | u8 (0 = anonymous allowed, 1 = token required and verified) |
| server | str16 |

On bad version, bad token or policy refusal the server sends `ERROR` with
`request_id=0` and closes the connection.

### 4.3 REQUEST (type 3, client → server)

| field | type |
|---|---|
| request_id | u64, non-zero, unique among in-flight requests |
| idem_key | blob32 (BLAKE3-256 over the request identity, see §6) |
| result_id | blob32 (BLAKE3-256 of the plaintext body) |
| base_id | blob32 (BLAKE3-256 of the plaintext base body; all-zero when none) |
| flags | u32 |
| encoding | u8 (0 identity, 1 zstd, 2 dcz2) |
| method | str16 |
| path | str16 (origin-form, including query) |
| headers | headers |
| body | body (encoded form; `body.len` is the encoded length) |

`method` MUST be an RFC 9110 token (non-empty, no SP/CTL/CR/LF/NUL). `path` MUST
be origin-form: it starts with `/` and contains no SP, HTAB, CR, LF, NUL, other
C0 controls, DEL or `#`; absolute-form, authority-form and `*` are invalid. The
server MUST reject violations with `1007 INVALID_REQUEST` before touching the
upstream.

Flags:

| bit | name | meaning |
|---|---|---|
| 0x01 | `ACCEPT_DOWN_ZSTD` | this response may be compressed |
| 0x02 | `RESUME_ENABLED` | server may retain the response after disconnect |
| 0x04 | `IDEMPOTENT_REPLAY` | allow replay/attachment by `idem_key` |
| 0x08 | `STREAM_EXPECTED` | caller expects a streaming (SSE/long) response |

`encoding=2` (dcz2) requires `DELTA` to be negotiated and a non-zero `base_id`.
The server resolves `base_id` to a stored base body, verifies the dcz2 header's
SHA-256 against that body, decodes, and verifies `result_id`. Any mismatch is
`1011 INTEGRITY_MISMATCH`; it MUST NOT reach the upstream.

If the base is unknown the server replies `DELTA_MISS` **before** contacting the
upstream. The client may then resend the same logical request (same `idem_key`)
with `encoding=0` or `1` and a new `request_id` on the same connection.

### 4.4 RESPONSE_HEAD (type 4, server → client)

| field | type |
|---|---|
| request_id | u64 |
| status | u16 (100–599) |
| flags | u32 (reserved; MUST be 0 in v3) |
| encoding | u8 (0 identity, 1 zstd, 2 replay) |
| body_len | i64 (plaintext length; −1 when unknown) |
| headers | headers |

`encoding` is the single authority for response compression; there is no
duplicate flag. When `encoding=1`, the chunk payloads concatenate into one zstd
stream. When `encoding=0`, chunks are plaintext. Any value other than 0, 1 or 2
is invalid.

`encoding=2` (replay) means the response was **not** produced by the upstream.
It was served from the idempotency region for a repeated `idem_key` (§6), and
the chunk payloads are the stored body written verbatim. Because the retained
region is **plaintext-only**, `encoding=2` decodes exactly like `encoding=0`; the
byte adds provenance, not a decode rule. A client that treats 2 as identity
returns the correct bytes.

> **The condition under which this stops working.** `Replay` and "these chunks
> are compressed" are two independent facts, and one byte can express only one
> of them. Today they cannot co-occur because no response is stored
> compressed. If a compressed response path (e.g. `DOWNLINK_ZSTD`) ever
> retains zstd bodies, "served from the region" must move to a
> `RESPONSE_HEAD.flags` bit and `encoding` must go back to answering only
> "how do I decode" — do not allocate a value per (origin, encoding) pair.

When `encoding=1`, the zstd stream starts with the first chunk after the head
and ends at `RESPONSE_END`. No dictionary is used; CRC is enabled.

`RESPONSE_HEAD.flags` is a reserved field, not the feature bitmask of §3.
Feature negotiation happens once in `HELLO`/`HELLO_ACK`; a response head carries
no per-request capability bits in v3. Decoders MUST reject non-zero values.

### 4.5 RESPONSE_CHUNK (type 5, server → client)

| field | type |
|---|---|
| request_id | u64 |
| data | remaining payload bytes (plaintext, or a slice of the zstd stream) |

### 4.6 RESPONSE_END (type 6, server → client)

| field | type |
|---|---|
| request_id | u64 |
| body_written | u64 (plaintext bytes produced for this response) |

`RESPONSE_END` is the only normal terminator. A connection close without it is
an interrupted response and may be resumed when `RESUME` is negotiated.

### 4.7 ERROR (type 7, server → client)

| field | type |
|---|---|
| request_id | u64 (0 = connection-level, fatal) |
| code | u16 |
| retryable | u8 (0/1) |
| message | str16 |

A request-level error ends that request; the connection remains usable. A
connection-level error closes the connection after the frame is written.

### 4.8 RESUME (type 8, client → server)

| field | type |
|---|---|
| request_id | u64, new id for the resumed stream |
| idem_key | blob32 |
| from | u64 (plaintext bytes already delivered downstream) |
| event_id | str16 (last SSE event id; may be empty) |
| flags | u32 (bit 0x01 = `ACCEPT_DOWN_ZSTD`) |

### 4.9 RESUME_INFO (type 9, server → client)

| field | type |
|---|---|
| request_id | u64 |
| status | u16 (0 when the upstream has not produced headers yet) |
| flags | u32 (bit 0x01 compressed, bit 0x02 complete) |
| written | u64 (plaintext bytes stored so far) |
| headers | headers |
| upstream_error | str16 (diagnostic; empty when none) |

After `RESUME_INFO`:

- If `status != 0`, the client already has the response head; chunks follow.
- If `status == 0`, headers MUST be empty and `COMPLETE` MUST NOT be set; a
  `RESPONSE_HEAD` frame with the **same `request_id`** follows when headers
  become available, then chunks.
- `COMPLETE` implies `status != 0`.
- `from` is authoritative. Servers MAY use `event_id` to refine the offset when
  they maintain an index; if the event id is unknown, `from` wins.
- If the entry is gone, expired, not resumable, or completed with a non-reusable
  response, the server replies `DELTA_MISS` instead.

### 4.10 DELTA_MISS (type 10, server → client)

| field | type |
|---|---|
| request_id | u64 |

Means "cannot continue this request from existing state". The client must
re-issue a full `REQUEST` with the same `idem_key`. This is used both for an
unknown delta base and for an unresumable/expired response.

### 4.11 PING / PONG (types 11 / 12)

| field | type |
|---|---|
| nonce | u64 |

Either side may send `PING` when idle; the peer echoes it as `PONG`.

### 4.12 CANCEL (type 13, client → server)

| field | type |
|---|---|
| request_id | u64 |
| keep_upstream | u8 |

Sent when the downstream HTTP client disappears. `keep_upstream=1` asks the
server to finish and retain the response for resume; `0` aborts the upstream
request.

## 5. Session lifecycle

TCP:

1. Connect, TLS handshake with ALPN `reply9842/3`.
2. `HELLO` → `HELLO_ACK`.
3. At most one request in flight per connection.
4. `REQUEST` → (`DELTA_MISS` → new `REQUEST`) → `RESPONSE_HEAD` →
   `RESPONSE_CHUNK`* → `RESPONSE_END`.
5. The connection returns to idle and may carry another request.
6. A request-level `ERROR` also returns the connection to idle.

QUIC: the same sequence on one bidirectional stream; the QUIC connection may
host multiple concurrent streams, each with its own `HELLO`.

Client disconnect mid-response:

- With `RESUME_ENABLED`, the server continues the upstream request and retains
  the response for `resume_ttl_secs`; a later `RESUME` continues it.
- Without it, the server sends `CANCEL(keep_upstream=0)` semantics internally
  and aborts.

Not supported in v3 (implementations MUST NOT invent frames for them):

- interim 1xx responses: the server collapses them and forwards only the final
  response head;
- HTTP trailers: they are dropped;
- streaming request uploads: the request body is one complete frame (≤ 32 MiB);
- response multiplexing: one request in flight per TCP connection / QUIC stream.

### 5.1 Direction matrix

| frame | client → server | server → client |
|---|---|---|
| HELLO | yes | — |
| HELLO_ACK | — | yes |
| REQUEST | yes | — |
| RESPONSE_HEAD / CHUNK / END | — | yes |
| ERROR | yes | yes |
| RESUME | yes | — |
| RESUME_INFO / DELTA_MISS | — | yes |
| PING / PONG | yes | yes |
| CANCEL | yes | — |

Receiving a frame on the wrong side is a connection-level `1001 BAD_FRAME`.

## 6. Request identity and replay

`idem_key` is BLAKE3-256 over a length-prefixed tuple:

```
caller_id || method || path || selected_headers || body_plaintext
```

- `caller_id` is a short hash of the caller credential (Authorization or
  X-Api-Key); use a fixed `anon` value when absent.
- `selected_headers` are the headers that can change model output
  (content-type, anthropic-version, anthropic-beta, openai-beta, accept).
- The key is mandatory in v3. A zero key is a protocol error.

Replay rules (only when `IDEMPOTENT_REPLAY` is negotiated and the request sets
the flag):

- A completed entry is **reusable** iff: complete, no upstream/transport error,
  2xx status, and `body_written > 0`.
- Reusable entry → replay `RESPONSE_HEAD` + chunks + `RESPONSE_END` without
  contacting the upstream. The head declares `encoding=2` (replay, §4.4) so the
  client can tell a replay from a fresh upstream call; the chunk payloads are
  the stored plaintext, so they decode exactly like `encoding=0`.
- In-flight entry → attach the new request to it and stream from offset 0.
- Completed but non-reusable entry (3xx/4xx/5xx, empty 2xx, interrupted
  upstream) → discard it and execute the upstream again. Failure MUST NOT be
  frozen into the cache.
- No entry → execute.

Implementation notes (`r9842-server`, `src/replay.rs`):

- `IDEMPOTENT_REPLAY` is offered **separately** from the AI-SSE group
  (`DELTA | DOWNLINK_ZSTD | RESUME`). An operator can disable replay
  (`-no-replay`) without losing any compression layer.
- The per-request flag is conditional on negotiation. A server that does not
  offer the bit answers a flagged request with `1003`, i.e. it **rejects** the
  request rather than degrading it; clients therefore set the flag only when
  `HELLO_ACK` contained it.
- Retention is an **implication** of replay, not an independent option: a
  request that asks only for replay still has its response retained
  (`RESUME_ENABLED` is not required). Replay without retention could only ever
  hit a body that some other request happened to keep.
- `final` is persisted in the sidecar and required by the judge. The Go server
  marks every hydrated entry `complete: true` (`spool.go:1487`), so it cannot
  distinguish a finished response from one truncated by a crash; Rust can.
- A rejected entry is **removed**, not merely flagged. Go only sets
  `uncacheable` (`spool.go:871`) and leaves the body occupying the region until
  LRU eviction.
- The criteria remain **structural** (status, length, completion, error). No
  implementation checks the response *body*: a `200` whose payload is
  `{"error": …}`, or an SSE stream closed without a terminal event, is
  replayable. The Go repository contains no such check either — see
  `src/replay.rs` for the grep evidence.
- `caller_id` is still client-supplied: the server has no credential binding
  yet (`HELLO_ACK.auth_mode = Anonymous`), so whoever knows an `idem_key` can
  replay its response. This is a **known limitation**, not a solved
  invariant.

## 7. Compression

- Request `encoding=1` (zstd): standard zstd frame, no dictionary, CRC on.
- Request `encoding=2` (dcz2): 40-byte dcz header + zstd stream:
  - bytes 0–7: `5e 2a 4d 18 20 00 00 00` (zstd skippable frame magic + length 32)
  - bytes 8–39: SHA-256 of the plaintext base body (raw content dictionary)
  - bytes 40–: zstd stream compressed with that dictionary, **no dictionary ID
    in the frame header** (ID 0), CRC enabled.
- Response compression: when `encoding=1`, chunks concatenate into one zstd
  stream (no dictionary, CRC on). The server MUST flush when 4 KiB of plaintext
  has accumulated or 200 ms have elapsed since the last flush, so SSE events
  stay real-time.
- Each response stream is independent; a resume starts a fresh zstd stream at
  the requested plaintext offset.
- A server MAY leave a response uncompressed even when the client set
  `ACCEPT_DOWN_ZSTD`: a body below a size threshold compresses to *more* bytes
  than the plaintext (measured: a 172-byte error body grew once frame overhead
  was counted). The head's `encoding` byte is authoritative for what the chunks
  are; `ACCEPT_DOWN_ZSTD` means "zstd is acceptable", not "zstd is mandatory".
- `RESUME_INFO.COMPRESSED` (bit 0x01) describes the stream that **follows** the
  frame — the resumed bytes — and must agree with the `encoding` of the
  `RESPONSE_HEAD` that may come after it. It does not describe how the retained
  body is stored, which is always plaintext.
- Response `encoding=2` (replay) is **not** a compression layer: the retained
  body is stored plaintext, and a replay is served as plaintext even when the
  client negotiated and requested `DOWNLINK_ZSTD`. Compressing a replayed body
  would make "served from the region" and "the chunks are a zstd stream"
  simultaneous, which one `encoding` byte cannot express; see §4.4 for what
  that would require instead.

Additional requirements:

- A dcz2 payload MUST contain exactly one complete zstd frame. A header-only
  payload (40 bytes with no zstd frame), a truncated frame, or concatenated
  frames are invalid.
- The zstd frame MUST have `Dict_ID_flag=0` and `Content_Checksum_flag=1`.
- `Content_Size_flag` may be set or clear. A frame that declares a content size
  uses zstd's single-segment form, where the content size doubles as the window,
  so the window is no larger than the plaintext. A frame that declares none
  leaves the window at the compression level's default: level 19 writes window
  log 23 regardless of body size, so a decoder must size for that window even
  when the body is one megabyte. Encoders SHOULD declare the content size when
  they know it, and decoders MUST accept both forms. This matters for memory,
  not for compatibility: the declared window is the largest single allocation a
  request can force, and it is 8 MiB for every dcz2 request whose frame omits
  the content size.
- Request decoders MUST enforce a window log ≤ `min(27, max(23, ceil(log2 U)))`,
  where `U` is the effective output limit in bytes: 32 MiB or the negotiated
  `max_request_bytes`, whichever is smaller. The bound tracks `U` instead of
  sitting at the protocol maximum because a window log is a per-level encoder
  parameter, not a function of body size: at level 19, a dictionary of 256 KiB
  or more already declares window log 23, even when the encoded payload is only
  a few hundred bytes. A cap derived only from `U` would reject frames this
  profile's own encoder produces, so 23 is the floor.
- Response decoders MUST enforce a window log ≤ 27 (128 MiB).
- Decoders MUST enforce an output limit on the decoded plaintext, with a
  different source per direction, because the two heads carry different fields:
  - **Request** decoding (the client's `body`, whose `body.len` is the **encoded**
    length): the limit is 32 MiB, or the negotiated `max_request_bytes` from
    `HELLO_ACK`, whichever is smaller. A `REQUEST` carries no plaintext length.
  - **Response** decoding (the server's `body`, plus `RESPONSE_HEAD.body_len`,
    the **plaintext** length or −1 when unknown): the limit is 32 MiB, or
    `body_len` when it is ≥ 0, whichever is smaller. A `body_len` of −1 means the
    producer does not state a length in advance, so only the 32 MiB ceiling
    applies — a streaming response must still be cut off at that bound rather
    than buffered without limit.
  Exceeding the applicable bound, by window declaration or by output, is `1006
  FRAME_TOO_LARGE`; corrupt or non-conforming frames are `1011
  INTEGRITY_MISMATCH`.
- Compressed bytes are **not** normative. Encoders may emit different bytes for
  the same plaintext; do not compare or hash compressed bytes across
  implementations or zstd versions. Only the decoded plaintext (and its
  `result_id`) is authoritative.

The request window bound is a memory bound, not a compression-quality rule.
At the default `U` = 32 MiB the bound is `ceil(log2 U)` = 25. A peer that
configures long-range matching (`--long=24..27`) can declare a window beyond
that bound — the window is requested per encoder, not derived from the body —
and receives `1006 FRAME_TOO_LARGE`. This is deliberate: the worst-case window
reservation a decoder must make for one request is 32 MiB rather than the
128 MiB the protocol maximum permits, and the floor keeps it at 8 MiB even
when a much smaller `max_request_bytes` is negotiated. The rule this expresses
is: **one request must never be able to ask a decoder to reserve more memory
than the decoder process itself is expected to use.**

Compatibility note: the Go v1/v2 reference implementation writes an empty-body
dcz2 frame without CRC and can produce a header-only payload. v3 implementations
MUST NOT accept either form; the Go behavior is non-conforming to this spec.

## 8. Error codes

| code | name | retryable | meaning |
|---|---|---|---|
| 1001 | BAD_FRAME | no | malformed frame, bad lengths, invalid UTF-8 |
| 1002 | BAD_VERSION | no | unsupported protocol version |
| 1003 | UNSUPPORTED_FEATURE | no | per-request flag without negotiation |
| 1004 | AUTH_FAILED | no | token mismatch |
| 1005 | AUTH_REQUIRED | no | server requires a token |
| 1006 | FRAME_TOO_LARGE | no | frame or request exceeds negotiated limit |
| 1007 | INVALID_REQUEST | no | malformed method/path/headers or bad idem key |
| 1008 | SESSION_BUSY | yes | a request is already in flight on this connection |
| 1009 | TIMEOUT_NO_HEAD | yes | upstream produced no response head in time |
| 1010 | CANCELED | no | request cancelled by the peer |
| 1011 | INTEGRITY_MISMATCH | no | result/base hash or dcz header mismatch |
| 2001 | UPSTREAM_CONNECT | yes | cannot connect to upstream |
| 2002 | UPSTREAM_TIMEOUT | yes | upstream timed out |
| 2003 | UPSTREAM_RESET | yes | upstream connection reset mid-response |
| 2004 | UPSTREAM_BAD_RESPONSE | no | upstream response cannot be parsed |
| 3001 | STORAGE_IO | yes | spool/dictionary I/O failure |
| 3002 | STORAGE_FULL | yes | resume/dictionary budget exhausted |
| 4001 | DOWNSTREAM_GONE | no | local HTTP client disappeared |
| 9001 | INTERNAL | yes | unexpected internal error |

The `retryable` byte on the wire is authoritative. The table's retryable column
is only the default used when constructing an `ERROR` frame; if they disagree,
the receiver MUST follow the wire byte. Unknown codes are surfaced with their
wire value and retryable flag.

Upstream 4xx/5xx responses are **valid responses**, not `ERROR` frames. They
are forwarded with their real status and are never reusable.

## 9. Limits and timers

| item | default |
|---|---|
| DNS + TCP connect | 5 s |
| TLS/QUIC handshake | 5 s (starts after the transport is connected) |
| total dial budget | 10 s (connect + handshake) |
| response head timeout | 90 s for bodies < 1 MiB, 180 s for bodies ≥ 1 MiB (server upstream tiers, matching Go); 190 s client session |
| upstream body silence | 600 s (the Go server's 10-minute upstream request budget) |
| idle connection | 120 s without any frame |
| heartbeat interval | 30 s; 2 consecutive unanswered PINGs also close the connection (whichever comes first) |
| downstream flush | 4 KiB or 200 ms |
| max frame | 32 MiB |
| max request body | 32 MiB |
| max header block | 256 KiB |
| max decoded body | 32 MiB |
| max zstd window log | 27 (128 MiB) for responses; for requests `min(27, max(23, ceil(log2 U)))`, i.e. 25 at the 32 MiB default — see §7 |
| resume retention | 600 s |
| max resume attempts (client) | 3, backoff 300 ms × attempt |
| resume byte offset | plaintext bytes delivered downstream |

Idle/heartbeat enforcement belongs to the session layer for TCP; QUIC also sets
the transport-level `idle_timeout` to 120 s and a 30 s keepalive. DNS is the
caller's responsibility when dialing by `SocketAddr`; `connect_host` puts DNS,
connect and TLS under one budget.

## 10. Security notes

- The auth token is carried inside TLS. It MUST NOT be logged.
- Comparison is constant-time.
- `auth_mode=0` is for loopback/trusted deployments only; the server logs a
  warning at startup.
- The server MUST strip hop-by-hop headers and MUST NOT allow the client to
  choose the upstream host via `Host` or an absolute-form path.

## 11. Conformance

The `r9842-conformance` crate owns golden vectors and cross-crate tests:

- Byte-exact encode/decode vectors for every frame type, including empty and
  maximal fields.
- Decoder rejection vectors: truncated payload, length overflow, invalid UTF-8,
  trailing bytes, unknown frame type, oversized frame.
- dcz2 round-trip vectors produced by an independent encoder; compressed bytes
  are not compared across encoders, only decoded content.
- Fuzz targets for `Frame::decode` and `decode_headers`.
- A scripted in-memory client/server harness covering: auth failure, delta miss,
  resume miss, resume after disconnect, non-reusable entry re-execution, and
  downlink compression.
