/// # The ledger: what the tunnel saved, as numbers and as text
///
/// This file holds the panel's arithmetic and its formatting, and nothing
/// else — no components, no signals, no native calls. `App.tsx` renders what
/// these functions return; `ledger.test.ts` asserts them against **real
/// records** the Owner measured through the Rust chain:
///
/// ```text
/// 103,883 B → 38,244 B   zstd    0 reused       2.7×
/// 103,883 B →  1,801 B   dcz2    81,920 reused  57.7×
/// 112,793 B →  5,448 B   dcz2    86,016 reused  20.7×
/// ```
///
/// The unit of everything here is the **request body**: `up_raw` is the
/// plaintext bytes a client wrote, `up_wire` the bytes that entered the
/// tunnel (encoding frame included). Their difference is the one number this
/// screen exists to show, and the two ways it can be unflattering are stated
/// rather than hidden:
///
///  * a request that did not compress (`identity`, small body) is **larger**
///    on the wire than off it — the frame header is overhead — so the text is
///    `多花 266 B`, never a negative "saving";
///  * a request that compressed a little (`zstd`, no base to reuse) is shown
///    with its own ratio (2.7×) and its own label, never beside a hit as if
///    the two were the same.
///
/// # Why this is a separate module
///
/// `nsh test` reads an app's rendered text, so a component can be tested end
/// to end; but a test that only reads a screen cannot say what the *rule* is
/// for a number it happens to feed. The rules live here as pure functions, so
/// a test can assert `formatSaved(103_883, 1_801)` is exactly `"省下 100 KB"`
/// without opening a window — and the screen asserts the same string through
/// the same functions, not through a copy.

/// The three observations the screen can total. Every one is request-side
/// (`up_*`): the tunnel compresses both directions, but the figure the Owner
/// asked for is the upload, and mixing the two would make one number mean two
/// things.
export type Totals = {
  /// Completed requests with a complete response.
  requests: number;
  /// Plaintext request bytes.
  upRaw: number;
  /// Request bytes actually written to the tunnel, encoding frames included.
  upWire: number;
};

/// One request, as the native module reports it (`RecordView`).
///
/// Same fields, camelCase, and no derived value: a row's ratio and its
/// signed byte delta are computed from `upRaw`/`upWire` here, so the stream
/// and the headline cannot disagree about what a request saved.
export type RecordView = {
  requestId: number;
  timeMs: number;
  method: string;
  path: string;
  status: number;
  ok: boolean;
  requestEncoding: string;
  responseEncoding: string;
  upRaw: number;
  upWire: number;
  deltaReusedBytes: number;
  downRaw: number;
  downWire: number;
  msTotal: number;
  route: string;
  transport: string;
  err: string;
};

/// Bytes as a person reads them, in the units the screen's headline uses.
///
/// The boundaries are chosen so a figure that moves does not change shape at
/// the wrong moment: below one KB it is exact bytes (a 72 B body is a 72 B
/// body, not `0.1 KB`), below 10 KB and below 10 MB it keeps one decimal (so
/// `1.7 MB` is possible), and between those it is whole units (so
/// `103,883 B` prints as `101 KB`, which is the precision a scan needs).
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 10 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  if (bytes < 10 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes < 1024 * 1024 * 1024) return `${Math.round(bytes / (1024 * 1024))} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

/// `103883` → `103,883`: thousands separators without `Intl`, which is not
/// something an app can assume of every host's JS engine.
export function grouped(value: number): string {
  const sign = value < 0 ? "-" : "";
  const digits = String(Math.abs(Math.trunc(value)));
  let out = "";
  for (let i = 0; i < digits.length; i += 1) {
    if (i > 0 && (digits.length - i) % 3 === 0) out += ",";
    out += digits[i];
  }
  return sign + out;
}

/// The signed difference between plaintext and wire bytes: **positive means
/// saved**, negative means the tunnel added overhead.
export function savedBytes(totals: Totals): number {
  return totals.upRaw - totals.upWire;
}

/// `103,883 B → 1,801 B`: the two ends of one request's body, in exact bytes.
///
/// Exact on purpose — this is the evidence line, and rounding it would make
/// `1,801 B` and `1,800 B` look alike. The headline above it rounds; this
/// does not.
export function pairText(raw: number, wire: number): string {
  return `${grouped(raw)} B → ${grouped(wire)} B`;
}

/// How many times the body shrank: `57.7×`, one decimal.
///
/// `null` when there is no honest ratio to print: no wire bytes, or wire ≥
/// raw (a body that did not shrink has no compression factor, and `0.8×`
/// would read as a measurement when the truth is "it grew").
export function ratioText(raw: number, wire: number): string | null {
  if (!(raw > 0) || !(wire > 0) || wire >= raw) return null;
  return `${(raw / wire).toFixed(1)}×`;
}

/// The overhead a non-compressing request paid, as a positive number:
/// `266` for a 72 B body that entered the tunnel as 338 B.
///
/// `null` when nothing was added — a zero is not an overhead to report.
export function overheadBytes(raw: number, wire: number): number | null {
  const overhead = wire - raw;
  return overhead > 0 ? overhead : null;
}

/// The headline: `省下 100 KB`, `多花 266 B`, or `null` when nothing moved.
///
/// The two verbs are the whole honesty rule of this screen. A negative
/// "省下 -266 B" is a contradiction a reader has to decode; `多花 266 B` says
/// the same fact in the direction the tunnel actually went.
export function savingsHeadline(total: Totals): string | null {
  if (!(total.upRaw > 0) && !(total.upWire > 0)) return null;
  const saved = savedBytes(total);
  if (saved > 0) return `省下 ${formatBytes(saved)}`;
  if (saved < 0) return `多花 ${formatBytes(-saved)}`;
  return "分文未省";
}

/// The saving of one request, as a test spells it:
/// `formatSaved(103883, 1801)` → `省下 100 KB (57.7×)`.
///
/// With no ratio to print it is just the verb and the bytes; with no movement
/// at all it is `null` (an empty row, not a fake zero).
export function formatSaved(raw: number, wire: number): string | null {
  const headline = savingsHeadline({ requests: 1, upRaw: raw, upWire: wire });
  if (headline === null) return null;
  const ratio = ratioText(raw, wire);
  return ratio === null ? headline : `${headline} (${ratio})`;
}

/// How a request's upload was encoded, and what that means for the reader.
///
///  * `hit`  — `dcz2`: a base was reused, so this is the case the tunnel is for;
///  * `miss` — `zstd`: compressed without a base (or a rejected one);
///  * `plain` — `identity`: no layer ran (a body too small to gain, or the
///    layer is off);
///  * `other` — a name this build does not know; shown as it came, never
///    mapped onto one of the above.
export type EncodingTone = "hit" | "miss" | "plain" | "other";

export function encodingTone(encoding: string): EncodingTone {
  if (encoding === "dcz2") return "hit";
  if (encoding === "zstd") return "miss";
  if (encoding === "identity") return "plain";
  return "other";
}

/// The row's comparison token, signed and in colour-coded units:
/// `省 57.7×` for a hit, `+266 B` for overhead, `2.7×` for a plain zstd run.
///
/// A test pins all three, because the distinction between them is the point
/// of the screen: a reader must be able to see at a glance which requests
/// benefited and which paid for the tunnel's framing.
export function rowVerdict(raw: number, wire: number, encoding: string): string {
  const overhead = overheadBytes(raw, wire);
  if (overhead !== null) return `+${formatBytes(overhead)}`;
  const ratio = ratioText(raw, wire);
  return ratio === null ? "未压缩" : ratio;
}

/// The wall time of one request: `412 ms`, `1.2s` above a second.
export function formatMs(ms: number): string {
  if (!(ms > 0)) return "0 ms";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

/// `18:09:01` from a Unix millisecond stamp, in the machine's time zone.
export function clockOf(timeMs: number): string {
  const date = new Date(timeMs);
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

/// The path as a row shows it: the route the tunnel carries, without a host.
///
/// Long query strings are cut at 28 characters so `原始 → 线上` keeps its
/// column; the full path is the tooltip (`accessibilityDescription`).
export function shortPath(path: string): string {
  const cut = path.split("?")[0];
  return cut.length <= 28 ? cut : `${cut.slice(0, 27)}…`;
}

/// Sums the records a caller holds, using only completed requests.
///
/// A failed request moved no bytes, and its `upRaw` is the size the client
/// *meant* to send — counting it would claim a saving for traffic that never
/// left. The same rule the kernel's own accumulator follows.
export function sumRecords(records: RecordView[]): Totals {
  let requests = 0;
  let upRaw = 0;
  let upWire = 0;
  for (const record of records) {
    if (!record.ok) continue;
    requests += 1;
    upRaw += record.upRaw;
    upWire += record.upWire;
  }
  return { requests, upRaw, upWire };
}

/// The most recent completed request, as the third scale's totals — the
/// "最近一条请求" reading.
export function lastTotals(records: RecordView[]): Totals {
  for (const record of records) {
    if (record.ok) {
      return { requests: 1, upRaw: record.upRaw, upWire: record.upWire };
    }
  }
  return { requests: 0, upRaw: 0, upWire: 0 };
}

/// The empty totals, for a listener that has not seen a request.
export const NO_TOTALS: Totals = { requests: 0, upRaw: 0, upWire: 0 };

/// How many requests the last hour brought in, as a rate: requests per
/// minute.
///
/// The span is the observed time since the window's oldest request, clamped
/// to `[1 minute, 60 minutes]`: a client that started ten seconds ago must not
/// report 300 次/分 off one request, and one that has been quiet for an hour
/// is measured over the hour it actually covers. `null` before any completed
/// request — there is no denominator, and `0` would read as "traffic stopped".
export function perMinute(records: RecordView[], now: number): number | null {
  const hour = 60 * 60 * 1000;
  const inside = records.filter(
    (record) => record.ok && record.timeMs <= now && record.timeMs + hour >= now,
  );
  if (inside.length === 0) return null;
  let oldest = now;
  for (const record of inside) {
    if (record.timeMs < oldest) oldest = record.timeMs;
  }
  const spanMs = Math.max(60 * 1000, now - oldest);
  const minutes = Math.min(60, spanMs / (60 * 1000));
  return inside.length / minutes;
}

/// A rate as the status line prints it: `12 次/分`, `1.7 次/分`, `<1 次/分`.
///
/// The last form is the honest floor: a request every twenty minutes is not
/// `0.1 次/分` (which rounds to a claim of precision this data does not
/// have), it is "less than one per minute".
export function formatRate(rate: number | null): string | null {
  if (rate === null) return null;
  if (rate >= 10) return `${Math.round(rate)} 次/分`;
  if (rate >= 1) return `${rate.toFixed(1)} 次/分`;
  if (rate > 0) return "<1 次/分";
  return null;
}

/// The share of the plaintext that never entered the tunnel, as
/// `减少 86%`; `null` when there is no plaintext to compare against.
///
/// A percentage is the caption here, never the headline: the Owner's unit is
/// bytes, and a share of an unknown total can look impressive while the
/// absolute number is trivial.
export function savedShare(total: Totals): string | null {
  if (!(total.upRaw > 0)) return null;
  const share = savedBytes(total) / total.upRaw;
  if (share <= 0) return null;
  return `减少 ${Math.round(share * 100)}%`;
}

