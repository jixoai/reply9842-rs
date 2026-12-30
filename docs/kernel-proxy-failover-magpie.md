# Kernel: proxy transport, dual-route failover, and HTTP-level 9842

This note documents three kernel behaviours fixed in the 2026-12-23 change
`fix-kernel-proxy-failover-magpie` and how they relate to the gateway.

## 1. Proxy routes (`r9842-transport::proxy`)

Supported proxy URL schemes:

| scheme | transport | default port | auth |
|---|---|---|---|
| `http://` | TCP + HTTP `CONNECT` | 80 | `Proxy-Authorization: Basic` from `user:pass@` |
| `https://` | TLS to the proxy, then HTTP `CONNECT` | 443 | same; proxy certificate verified unless the route has `insecure` |
| `socks5://` / `socks5h://` | SOCKS5 RFC 1928 CONNECT | 1080 | RFC 1929 username/password from `user:pass@` |

Credentials are percent-decoded; an empty username, extra `@`, path/query or
control characters are rejected. SOCKS5 and HTTP CONNECT are TCP tunnels only;
a proxy route with `transport quic` is refused immediately with a readable
"proxy error" rather than waiting for a timeout.

The target authority from `route.server` is passed to the proxy verbatim, so
the proxy performs remote DNS (both HTTP CONNECT and SOCKS5 domain-name
addressing). A local DNS lookup is never performed for a proxy route, which
avoids feeding Fake-IP addresses such as `198.18.0.0/15` into CONNECT.

The CLI's additional `-route` entries inherit the global `-server-name`,
`-insecure`, and `-transport` when the route does not set its own values.

## 2. Dual-route failover (`r9842-client::route`)

All enabled routes (direct/proxy tunnel lines and `RouteTarget::Service` plain
HTTPS) compete in one completion-time model: each request chooses the route
minimising `penalty(t) * (1 + uncertainty) * (connect + overhead + (inflight +
bytes) / bandwidth + slot_wait)`, with bytes priced in the route's actual byte
domain (compressed tunnel bytes vs plaintext for service), connection/head-wait
phases excluded from bandwidth fitting, and a robust five-minute recency-weighted
fit with stale/dispersion uncertainty (see `docs/kernel-load-balance.md`).
In-flight reservations and the 32-slot concurrency cap make requests overflow
automatically when a line reaches its bandwidth/concurrency cap. A failed route
enters a 30-second cooldown (`FAIL_COOLDOWN`): while any healthy route exists
the cooled-down route is skipped, so a dead primary does not consume a full
dial timeout on every subsequent request. If every candidate is cooling down,
a second pass still selects the least-bad route with reason
`failed-cooldown-fallback`. A success clears the failure count, and once the
cooldown expires the line competes again with its decaying penalty.

`RoutePool` gives deadpool's create deadline a 250 ms margin over the inner
dial budget, so the real dial error surfaces instead of a generic pool
timeout; rebinding a pool compares the full `RouteConfig` plus head timeout,
not only id/server.

## 3. Gateway HTTP-level 9842

The gateway's "9842" is **not** the reply9842 wire-v3 tunnel protocol. It is
HTTP-level RFC 9842 Dictionary-Compressed Zstandard between two gateway
instances:

- request: `User-Agent: magpie/<version>`, `X-Magpie-Keep-Body: dcz`, and for
  a dictionary-compressed body `Content-Encoding: dcz`,
  `Available-Dictionary: :base64(sha256(dict)):`,
  `X-Magpie-Body-Digest: :base64(sha256(plaintext)):`;
- response: `X-Magpie-Kept-Body: :base64(sha256(body)):`, or
  `400` + `X-Magpie-Dictionary-Miss: 1` when the dictionary is absent;
- body: `magic (8 B) || sha256(dict) (32 B) || zstd stream with raw dict, no
  dict ID`.

The Rust kernel does not originate this negotiation (the Go client does not
either). When a gateway instance is configured to point at the upstream
service's local listener, it produces these headers and the
`dcz` body. The kernel preserves the headers (including duplicate lines),
query string, status code, and `Content-Encoding: dcz` body byte for byte over
both the wire-v3 tunnel and the service-direct HTTPS/CDN edge line. Wire-v3
`dcz2` is a separate tunnel-internal encoding and is not interchangeable with
gateway's HTTP-level `dcz`; it may be used on the tunnel leg without corrupting
the opaque HTTP body, including the client's dcz2 baseline path and downlink
zstd.

### Live verification (2026-12-23)

A Go probe using `klauspost/compress` tested the gateway protocol against
`https://edge.example.com` (CDN edge) and to the same destination through a
running Rust kernel service route:

1. `POST` an 26,800-byte body with `User-Agent: magpie/0.0.1` and
   `X-Magpie-Keep-Body: dcz` → HTTP 404, `X-Magpie-Kept-Body` equal to
   `:base64(sha256(body)):`, `EO-LOG-UUID` present.
2. `POST` the same body altered in its first bytes, encoded as gateway `dcz`
   against the kept body (134 bytes on the wire), with `Content-Encoding: dcz`,
   `Available-Dictionary` and `X-Magpie-Body-Digest` → HTTP 404 with no
   `X-Magpie-Dictionary-Miss` and the digest of the new plaintext echoed in
   `X-Magpie-Kept-Body`.
3. The same two requests through `r9842 -route edge:service:edge.example.com:443|`
   produced the same responses and headers; the kernel log shows
   `route=edge`, `transport=https`, `request_encoding=identity`, `up_raw=134`
   for the compressed request, proving the body was forwarded unchanged.

This means Gateway↔gateway dictionary compression works over the CDN edge service
line whenever the local gateway uses this kernel as its Remote gateway.
It requires the gateway upstream to receive `User-Agent: magpie/...`; the
kernel does not rewrite a client's `User-Agent`.

### Tests in the repository

- `crates/r9842-transport/tests/proxy.rs`: HTTP CONNECT, HTTPS proxy,
  SOCKS5 no-auth and RFC 1929 auth, remote DNS authority, 407/rejection.
- `crates/r9842-client/tests/proxy.rs`: proxy route carries a request end to
  end through a CONNECT proxy; target host is resolved by the proxy.
- `crates/r9842-client/tests/service.rs`: service line HTTPS forwarding,
  primary→service failover with no redial while cooling down, gateway headers
  and body passthrough, and 400 + `X-Magpie-Dictionary-Miss` passthrough.
- `crates/r9842-server/tests/magpie_passthrough.rs`: real client → real
  `r9842-server` → fake upstream: 5 gateway headers, duplicate headers,
  `dcz` body byte-identical, 400 miss and multi-value response headers,
  two similar `dcz` bodies through the client's zstd/dcz2 delta path, and a
  large `Content-Encoding: dcz` response through downlink zstd.
