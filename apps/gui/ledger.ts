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
/// plaintext bytes a client wrote, `up_wire` the encoded body bytes the
/// request put on the tunnel (the `REQUEST` payload; frame headers and the
/// fixed fields are excluded — the same rule as the server's `up_wire`, #21).
/// Their difference is the one number this screen exists to show:
///
///  * a request that did not compress (`identity`, small body) has
///    `up_wire == up_raw` under payload accounting, so the honest text is
///    分文未省, not an invented overhead;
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
  /// Encoded request body bytes written to the tunnel.
  ///
  /// The `REQUEST` payload only, which is the same figure the server books as
  /// `up_wire` (#21). Frame headers are not counted on either side.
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
  /// The long explanation behind `err` (a proxy path's possible causes and
  /// the order to verify them); empty when there is none. The row's tooltip
  /// and the 诊断 pane read it; the row's own text stays `err`.
  errHint: string;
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

/// The overhead a request paid where its wire figure exceeded its plaintext,
/// as a positive number.
///
/// Under payload accounting (#21) a chosen plan is never larger than the
/// plaintext, so this is normally `null` for real records. It stays because a
/// `wire > raw` pair is still a possible reading — a server that re-encodes a
/// body against a different dictionary, or a future encoding whose frame is
/// bigger than the body — and the screen must state it in the direction it
/// went rather than as a negative saving. `null` when nothing was added: a
/// zero is not an overhead to report.
///
/// Example: `overheadBytes(72, 338)` is `266`; `overheadBytes(103_883, 1_801)`
/// is `null`.
export function overheadBytes(raw: number, wire: number): number | null {
  const overhead = wire - raw;
  return overhead > 0 ? overhead : null;
}

/// The headline: `省下 100 KB`, `多花 266 B`, or `null` when nothing moved.
///
/// The two verbs are the whole honesty rule of this screen. A negative
/// "省下 -266 B" is a contradiction a reader has to decode; `多花 266 B` says
/// the same fact in the direction the tunnel actually went. Under payload
/// accounting an `identity` request reaches 分文未省 (the frame is not
/// counted), which is the truthful reading rather than a fabricated overhead.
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

/// The row's comparison token, in colour-coded units: `57.7×` for a hit,
/// `2.7×` for a plain zstd run, `+266 B` for the (now rare) wire > raw pair, and
/// `未压缩` when the two figures are equal — which under payload accounting is
/// what an `identity` request reads, because the frame is not counted (#21).
///
/// A test pins each case, because the distinction between them is the point of
/// the screen: a reader must be able to see at a glance which requests
/// benefited and which moved nothing.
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

/// `02:14:08` with hours, `14:08` without, from the kernel's own `uptime`.
///
/// Formatting, never a clock: the seconds come from the Rust side's `Instant`.
/// Shared by the footer and the menu bar's status line, one formatter: two
/// callers that printed one uptime differently would read as two kernels.
export function duration(seconds: number): string {
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const rest = Math.round(seconds % 60);
  if (hours > 0) return `${pad(hours)}:${pad(minutes)}:${pad(rest)}`;
  return `${pad(minutes)}:${pad(rest)}`;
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

/// The failure as the request row's error column shows it.
///
/// The column is narrow (56 points, one line, 10.5 pt) and a kernel error can
/// be 100+ characters: printing it whole showed `proxy CO…`, which names
/// neither the line nor the fault (#22). A proxy failure therefore becomes a
/// **label** — the same fact the kernel's error states, in a phrase that
/// fits — and the full text stays in the row's tooltip (`ErrorHint`) and in
/// 诊断.
///
/// # What the 56-point column actually holds
///
/// Measured with the theme's own stack (`system-ui` → SF for Latin, PingFang
/// SC for CJK) at 10.5 pt, tabular figures as the cell asks:
///
/// ```text
/// 代理                    20.9 pt     a CJK glyph  10.5 pt
/// a tabular digit          6.7 pt     `/` 3.3 pt    `·` 5.0 pt
/// ```
///
/// So 56 pt is `代理` + **two more glyphs** (42.0 pt) or `代理` + a separator
/// + **three digits** (44.4 pt) — and never both. The old `代理握手失败`
/// measured 63.0 pt, so the column clipped it to `代理握手…` (#23).
///
/// # Why the cause wins the two glyphs
///
/// A wrong cause is worse than a missing address. The old label said
/// `代理未应答` ("no answer") for a `407`, but a `407` **is** an answer: the
/// proxy replied and asked for credentials. `403` is a different answer still
/// (policy, no credentials involved). So the two glyphs are the fact the
/// kernel wrote, and the shape of the failure decides which fact.
///
/// # The widths are in one place, and it is not this comment
///
/// Every label below was measured, but the numbers live in
/// `App.test.tsx`'s `shortError` test, which recomputes them from the glyph
/// classes and asserts each result against the 56 pt column — a table of
/// hand-copied figures here drifted from the implementation once already (a
/// `403` row claimed 42.4 where the real width is 41.1). This table states
/// what each label **means**; the test states what each label **measures**.
///
/// | kernel text | label | meaning |
/// |---|---|---|
/// | `proxy CONNECT to … succeeded, but no TLS handshake followed …` | `代理握手` | `CONNECT` succeeded, TLS died behind it |
/// | `… answered status 407 …` | `代理407` | the proxy answered: credentials required |
/// | `… answered status 403 …` | `代理403` | the proxy answered: policy refused |
/// | `… answered status <n> …` | `代理<n>` | the proxy answered with that status |
/// | `… uses SOCKS5, which this build does not dial …` | `代理S5` | HTTP `CONNECT` only |
/// | `… DNS lookup for … failed …` | `代理域名` | a name did not resolve (proxy or target) |
/// | `TCP connect to the proxy … failed …` | `代理未启` | nothing listened — Clash is off |
/// | `… did not complete … never answered …` | `代理超时` | accepted, then silent |
/// | any other `proxy error:` | `代理/<port>` | no cause to state; the code keeps lines apart |
///
/// # The address, and where it goes
///
/// A `host:port` cannot join the cause in 56 pt, so it does not compete for
/// those two glyphs. It travels where the kernel wrote it, and every path
/// below carries it:
///
///  * the row's **accessible description** — the kernel's whole `err` text
///    plus its hint. For a *proxy-side* failure that text names the target
///    **and** the proxy; for a *target-side* DNS miss it names the target
///    that would not resolve, which is the address the user must fix.
///  * the row's **tooltip** (`ErrorHint`), which prints those same two parts
///    verbatim. It does **not** add the route name: `RecordView.err` is the
///    kernel's text and the tooltip must not become a second diagnosis, so
///    the route is read from the request row's own `route` field rather than
///    invented here.
///  * the unknown-cause fallback's **`代理/<port>`**, which keeps two proxy
///    lines apart in the row itself without a hover. The code is the proxy
///    port's first three digits (`代理/178` for `17890`, `代理/789` for
///    `7890`): a suffix would map those two — the very ports this app uses —
///    to the same code, and a prefix separates them within the column
///    (44.4 pt). Any truncation collides for some pair; the kernel's exact
///    address, in the accessible text, settles the rest — and that
///    imprecision is stated rather than hidden.
///
/// Two proxy lines whose failures are **named causes** (`代理407`,
/// `代理未启`, …) share that label by design: the cause is the fact worth the
/// two glyphs, and the addresses are one hover (or one screen reader) away.
/// Only the cause-less fallback spends its glyphs on the line.
///
/// Every other error is already short (`tls handshake eof`, `connection closed
/// by peer`), so it is returned unchanged; nothing is rewritten that the
/// column can hold. The function is pure, so a test pins the shapes — and the
/// widths — without opening a window.
export function shortError(err: string): string {
  const text = err.trim();
  if (text === "") return "";
  // `proxy CONNECT to <authority> succeeded, but no TLS handshake followed…`
  if (/^proxy CONNECT (?:to|for) /.test(text)) return "代理握手";
  if (/^proxy error: /.test(text)) {
    // The proxy's own answer, in the proxy's own terms: the status it sent is
    // the clearest statement of which fact this is. `407` (credentials) and
    // `403` (policy) are different answers, and both are answers — neither
    // may read as silence (#23).
    const status = text.match(/\banswered status (\d{3})\b/);
    if (status) return `代理${status[1]}`;
    // A capability refusal of this build, on a proxy route.
    if (text.includes("SOCKS5")) return "代理S5";
    // A resolver failure on the proxy route (the proxy's own name or the
    // target's — both are resolved before TLS).
    if (/DNS lookup for /.test(text)) return "代理域名";
    // Nothing listened on the proxy's socket: the most common real-world case
    // on the shipped `Clash` route (`127.0.0.1:17890`, proxy not started).
    if (/TCP connect to the proxy .*failed/.test(text)) return "代理未启";
    // Accepted, then silent: the `CONNECT` exchange's own deadline.
    if (/did not complete|never answered/.test(text)) return "代理超时";
    // No cause to name: keep the line apart by its proxy's port.
    const port = proxyPortOf(text);
    return port === null ? "代理拒绝" : `代理/${portCode(port)}`;
  }
  // Anything this column cannot hold in one piece: cut it rather than let the
  // layout cut it mid-word with no tooltip behind the remainder.
  return text.length <= 28 ? text : `${text.slice(0, 27)}…`;
}

/// The port of the proxy a `proxy error:` text names, or `null`.
///
/// The kernel writes the proxy's authority in one of three places, so these
/// are the shapes the match is written against:
///
/// ```text
/// CONNECT to 118.26.39.57:28444 through 127.0.0.1:17890 answered status 407 …
/// TCP connect to the proxy 127.0.0.1:17890 failed: Connection refused …
/// DNS lookup for the proxy 127.0.0.1:17890 failed: …
/// ```
function proxyPortOf(text: string): number | null {
  const after = text.match(/\bthrough ([^ ]+)/) ?? text.match(/\bthe proxy ([^ ]+)/);
  if (!after) return null;
  const port = after[1].match(/:(\d{1,5})\b/);
  if (!port) return null;
  const value = Number(port[1]);
  return Number.isInteger(value) && value > 0 && value <= 65_535 ? value : null;
}

/// A proxy port as the inline code: its **first** three digits, which is what
/// fits beside `代理/` with room to spare (44.4 pt measured of the 56 pt
/// column; four digits would be 51.1 pt and five 57.8 pt, over).
///
/// The **prefix** rather than the suffix is deliberate: the two ports this app
/// actually meets are `17890` (the shipped `Clash` route) and `7890` (Clash's
/// mixed port), and a four-digit suffix maps both to `7890` — the same code for
/// the two lines a reader is trying to tell apart (#23). Leading digits
/// separate them (`178` vs `789`) while staying inside the column. Ports
/// shorter than three digits are kept whole (`代理/80`).
///
/// Any truncation collides for *some* pair; three leading digits keep every
/// port this app's routes use distinct, and the tooltip's exact address settles
/// the rest.
function portCode(port: number): string {
  return String(port).slice(0, 3);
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

// ---------------------------------------------------------------------------
// 上行体积对比：时间桶与堆叠柱的几何
// ---------------------------------------------------------------------------

/// # Where these numbers come from
///
/// The Go panel (`cmd/gui/view.go`) plots `stats.Agg.Series`: 30 buckets, each
/// a `Bucket{UpRaw, UpWire, Count, MsSum, …}` the collector accumulated
/// server-side. The Rust side has no such accumulator series — the only
/// history it keeps is the 50-entry `RecordView` ring (`recent()`), each
/// record carrying its **own** `timeMs`. So the buckets here are computed from
/// exactly those records and their real timestamps:
///
///   * the window is the span the 显示区间 row picked (the **last hour** by
///     default, which is what the Go panel's `最近一小时` totals describe);
///   * the window is cut into `VOLUME_BUCKETS` equal slots, newest last;
///   * a record lands in the slot its `timeMs` falls in — no value is invented,
///     and a slot with no record stays a zeroed bucket (the chart draws nothing
///     there instead of a fake bar).
///
/// Every plotted byte field is a real `upRaw`/`upWire` sum (`msTotal` for the
/// latency reading); `deltaReusedBytes` is not added into either, because
/// `upWire` already contains what the delta layer wrote.
///
/// # Why 30 buckets
///
/// The Go panel's number, kept: at the card's ~760pt plot width a slot is
/// ~25pt, so a single request is still a recognisable column, and 30 slots
/// cover an hour at two-minute resolution without pretending to more.
export const VOLUME_BUCKETS = 30;

/// The window the chart spans: the last hour, the same span the hero's
/// `最近一小时` scale totals. The **default**, not the only choice: the
/// settings page's 显示区间 picks another span and passes it in
/// (`bucketSeries`'s third argument), so the bars and their summary keep
/// naming the same span — that was the reason this used to be a constant.
export const VOLUME_WINDOW_MS = 60 * 60 * 1000;

/// The chart windows the settings page offers, with the Go
/// `relayclient.WindowOptions`' span set (30 分钟 and 24 小时 were in the
/// Go list; 15 分钟 replaces the two short ones because this side's ring
/// holds 50 records, so a 1-minute window would usually be empty).
///
/// `value` is what persistence stores and the `Select`'s `onChange` reports;
/// `ms` is the real span every chart function divides by. One table so the
/// label, the value and the arithmetic cannot drift.
export type ChartWindow = { value: string; title: string; ms: number };

export const CHART_WINDOWS: ChartWindow[] = [
  { value: "15m", title: "15 分钟", ms: 15 * 60 * 1000 },
  { value: "1h", title: "1 小时", ms: 60 * 60 * 1000 },
  { value: "6h", title: "6 小时", ms: 6 * 60 * 60 * 1000 },
  { value: "24h", title: "24 小时", ms: 24 * 60 * 60 * 1000 },
];

/// The span a persisted `ChartWindow.value` names, or the default when the
/// value is absent or unknown (an old storage entry, a hand-edited one).
export function chartWindowMs(value: string | null | undefined): number {
  const found = CHART_WINDOWS.find((window) => window.value === value);
  return found === undefined ? VOLUME_WINDOW_MS : found.ms;
}

/// A span as a chart's summary names it: `1 小时`, `15 分钟`, `24 小时`.
///
/// The summary says `最近 1 小时：…`, so this is what keeps that sentence
/// true after the 显示区间 row picks another span. A span the dropdown offers
/// prints **its own title** (one word for the control and one for the
/// sentence, from one table); anything else falls back to the arithmetic.
export function windowLabel(ms: number): string {
  const offered = CHART_WINDOWS.find((window) => window.ms === ms);
  if (offered !== undefined) return offered.title;
  const minutes = Math.round(ms / 60_000);
  if (minutes < 60) return `${minutes} 分钟`;
  const hours = ms / 3_600_000;
  if (hours < 24) return `${Number.isInteger(hours) ? hours : hours.toFixed(1)} 小时`;
  const days = hours / 24;
  return `${Number.isInteger(days) ? days : days.toFixed(1)} 天`;
}

/// One slot's width for a window: 30 slots always, so a longer span means
/// coarser columns rather than more of them.
///
/// This is the same 30-bucket rule the window was cut on (`VOLUME_BUCKETS`),
/// stated as a function because the width now depends on the span.
export function slotMs(windowMs: number): number {
  return windowMs / VOLUME_BUCKETS;
}

/// A slot's width as the caption says it: `2 分钟`, `30 秒`, `48 分钟`.
///
/// The caption used to hardcode `每格 2 分钟` beside a one-hour window; with
/// a selectable span that sentence has to follow the window, or it would
/// describe a grid the bars do not use.
export function slotLabel(windowMs: number): string {
  const width = slotMs(windowMs);
  if (width < 60_000) return `${Math.round(width / 1_000)} 秒`;
  const minutes = Math.round(width / 60_000);
  if (minutes < 60) return `${minutes} 分钟`;
  return `${Number.isInteger(minutes / 60) ? minutes / 60 : (minutes / 60).toFixed(1)} 小时`;
}

/// One slot's width in a **built** series, read from the buckets themselves
/// so a summary cannot describe a different grid than the bars it sits under.
export function slotWidthOf(buckets: VolumeBucket[]): number {
  if (buckets.length < 2) return VOLUME_SLOT_MS;
  const width = buckets[1].startMs - buckets[0].startMs;
  return width > 0 ? width : VOLUME_SLOT_MS;
}

/// The span a **built** series covers, from its own slot grid: the window
/// `bucketSeries` was given, read back off the data.
///
/// The callers that know the 显示区间 pass it explicitly (so the sentence
/// matches the choice even for a synthetic series); this is the fallback for
/// a series handed in without its span (a test's zeroed buckets, a caller
/// that only has the rows).
export function windowMsOf(buckets: VolumeBucket[]): number {
  return slotWidthOf(buckets) * VOLUME_BUCKETS;
}

/// One slot's width of the **default** window: 30 slots across the hour,
/// i.e. two minutes each. The span the 显示区间 row picks has its own width
/// (`slotMs`); this stays the default's, so a caller that does not care about
/// the span keeps exactly the two-minute grid it always had.
///
/// A slot is only meaningful to a reader if they can say **which** two
/// minutes it is: the axis labels (`timeAxisTicks`) and the peak-column line
/// (`peakSlotText`) both print `start → start + SLOT_MS` as real clocks, and
/// they read the width from the buckets (`slotWidthOf`) so the printed spans
/// cannot drift from the grid the buckets were cut on.
export const VOLUME_SLOT_MS = VOLUME_WINDOW_MS / VOLUME_BUCKETS;

/// One time slot of the chart: the real bytes that landed in it.
///
/// Two charts read this one series: the volume card plots `upRaw` (with
/// `upWire` as its bottom layer) and the traffic card plots
/// `upWire + downWire` (with those two as its layers). The bucket carries
/// both because they are different questions about the same two minutes —
/// "how much was saved" and "how much moved" — and cutting the ring twice
/// could let the two cards disagree about which requests fell in a slot.
export type VolumeBucket = {
  /// Slot start, Unix ms (aligned to the bucket grid, not to a request).
  startMs: number;
  /// Requests in the slot, completed or not (a failed attempt still happened;
  /// its bytes are excluded below, as everywhere else on this screen).
  count: number;
  /// Completed requests' plaintext request bytes.
  upRaw: number;
  /// Completed requests' tunnel bytes (encoding frames included).
  upWire: number;
  /// Completed requests' tunnel bytes **coming back** — the response body as
  /// the tunnel carried it. The traffic card's top layer; never added into
  /// the volume card, which is about the upload only.
  downWire: number;
  /// Completed requests' `msTotal` sum; `count` with a sample is what
  /// `hasLatencySample` reads.
  msTotal: number;
  /// Completed requests whose `msTotal` is a real measurement (> 0). The
  /// latency reading divides by this, never by `count`: a request that
  /// reported 0 ms did not measure anything.
  msSamples: number;
};

/// Cuts the record ring into `VOLUME_BUCKETS` slots of `windowMs` (the last
/// hour unless the 显示区间 row picked another span), newest slot last, from
/// the records' own `timeMs`.
///
/// # The slot grid is anchored to the clock, not to `now`
///
/// The Go collector puts a record in slot `Unix() / bucketSecs` — an absolute
/// grid that only advances when a whole slot has passed. This does the same:
/// `width` is a whole number of milliseconds and the grid starts at an
/// absolute multiple of it (flooring the timestamp). Anchor the grid to `now`
/// instead and every column slides leftwards once a second under a reader's
/// eyes, which reads as unreliable — bars must stand still within a slot, and
/// only the window's right edge moves.
///
/// The last slot is the one `now` falls in, and it is the slot that is still
/// filling: the same reading the Go `seriesLocked` produces.
///
/// Records outside the window are dropped, not clamped into the edge slots:
/// clamping would claim a request happened in a slot it did not, and the ring
/// is capped at 50 entries anyway, so the honest reading is "this window".
///
/// `now` is passed in rather than read here, so a test can pin the window
/// and the screen can pass the same instant it shows in the footer.
export function bucketSeries(
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): VolumeBucket[] {
  const buckets: VolumeBucket[] = [];
  // One width for every span: 30 slots across a whole number of milliseconds,
  // so the grid and the window's edge line up exactly and no slot straddles it.
  const width = windowMs / VOLUME_BUCKETS;
  // The end of the slot `now` is in, on the absolute grid: a slot is only
  // complete once its width has elapsed since the epoch multiple.
  const end = (Math.floor(now / width) + 1) * width;
  const start = end - windowMs;
  for (let i = 0; i < VOLUME_BUCKETS; i += 1) {
    buckets.push({
      startMs: start + i * width,
      count: 0,
      upRaw: 0,
      upWire: 0,
      downWire: 0,
      msTotal: 0,
      msSamples: 0,
    });
  }
  for (const record of records) {
    // A stamp before the window, or after `now` (a clock that went backwards)
    // lands in no slot: dropping it is the honest reading, not pushing it into
    // an edge slot it did not belong to.
    if (!(record.timeMs >= start) || record.timeMs > now) continue;
    const index = Math.min(
      VOLUME_BUCKETS - 1,
      Math.floor((record.timeMs - start) / width),
    );
    const bucket = buckets[index];
    bucket.count += 1;
    // Bytes only from completed requests, the same rule as `sumRecords`:
    // a failed request moved nothing that it could save.
    if (!record.ok) continue;
    bucket.upRaw += record.upRaw;
    bucket.upWire += record.upWire;
    bucket.downWire += record.downWire;
    if (record.msTotal > 0) {
      bucket.msTotal += record.msTotal;
      bucket.msSamples += 1;
    }
  }
  return buckets;
}

/// The full-scale denominator of the volume chart: the largest single slot's
/// `upRaw`, or 1 when there is none (never 0 — it is a divisor).
///
/// `upRaw`, not `upWire`, for the same reason the Go panel uses it: this
/// chart answers "which slot carried more, and how much of it was saved".
/// Normalising by wire would mix "a big request" with "a well-compressed
/// request" into one height.
export function volumePeak(buckets: VolumeBucket[]): number {
  let peak = 1;
  for (const bucket of buckets) {
    if (bucket.upRaw > peak) peak = bucket.upRaw;
  }
  return peak;
}

/// `minBarPx` — the smallest total column height that reads as a column.
///
/// Shared by both plots in the Go panel (`minBarPx` in `view.go`). Only applied
/// to slots that carry at least `minBarFrac` of the peak (below).
export const MIN_BAR_PX = 3;

/// `minBarFrac` — the share of the peak below which a slot is drawn at its
/// true size instead of being lifted to `MIN_BAR_PX`.
///
/// The Go comment's reasoning, kept: real single-slot traffic is heavy-tailed,
/// so a 1% slot is already "one normal request"; raising everything nonzero to
/// 3px instead turns an empty right half into a row of 3px stubs that read as
/// debris on the baseline.
export const MIN_BAR_FRAC = 0.01;

/// `minWirePx` — the wire segment's minimum visible height.
///
/// At 99.9% compression the wire segment is under 0.2px and antialiasing
/// erases it, which would render the column as pure green and lose the fact
/// that **something was still sent**. 1px states existence only; the
/// quantities are in the column height and in the summary text.
export const MIN_WIRE_PX = 1;

/// The two segments of one stacked volume column, in points.
export type BarSegments = {
  /// Total column height = this slot's `upRaw` against the peak.
  bar: number;
  /// Blue, bottom: the bytes that actually went on the wire.
  wire: number;
  /// Green, top: the bytes the tunnel saved.
  saved: number;
};

/// A column's two segment heights, rule for rule the Go `volumeBarSegments`
/// (`cmd/gui/view.go:982`).
///
/// ```text
/// frac   = raw / maxRaw
/// bar    = frac * plotH                       // whole column = plaintext
/// wire   = bar * wire / raw                   // blue, bottom
/// saved  = bar - wire                         // green, top
/// ```
///
/// The clamps, each copied deliberately rather than re-derived:
///
///  1. **Minimum visible total** — a slot at or above `MIN_BAR_FRAC` of the
///     peak but shorter than `MIN_BAR_PX` is lifted to `MIN_BAR_PX`; one below
///     that share keeps its true (sub-pixel) height.
///  2. **Sub-pixel column draws nothing** — if the total height is under
///     `MIN_WIRE_PX`, all three values are 0. Two sub-pixel rectangles land on
///     the same pixel row and the blue one, drawn last, covers the green: the
///     column would read "pure blue, nothing saved", the exact opposite of the
///     truth. Invisible is the honest option, and it is the same existence
///     standard the traffic plot uses for slots under 1% of its peak.
///  3. **Minimum visible wire segment** — any nonzero wire is at least
///     `MIN_WIRE_PX` tall, so "something was sent" survives 99.9% compression.
///  4. **Both segments visible** — when the wire is smaller than the raw and
///     the green segment would fall under `MIN_WIRE_PX`, the total is raised to
///     `wire + MIN_WIRE_PX`. That is the "each segment at least 1px" floor
///     (~2px total), the same kind of existence lift as rule 1.
///  5. **Wire clamped to the total** — a body that grew on the wire
///     (`wire > raw`, possible for a small identity body paying the frame
///     header) is clamped so the blue segment cannot exceed the column.
///
/// Rules 1 and 3 both *raise* heights, rule 2 removes a column entirely and
/// rule 5 lowers a segment: the return is `{bar: 0, wire: 0, saved: 0}` only
/// when the column is not drawn at all (raw ≤ 0, no peak, no plot height, or
/// rule 2).
export function volumeBarSegments(
  raw: number,
  wire: number,
  maxRaw: number,
  plotH: number,
): BarSegments {
  const none: BarSegments = { bar: 0, wire: 0, saved: 0 };
  if (!(raw > 0) || !(maxRaw > 0) || !(plotH > 0)) return none;

  const frac = raw / maxRaw;
  let bar = frac * plotH;
  // Rule 1: a slot with real traffic but under the pixel floor gets one.
  if (frac >= MIN_BAR_FRAC && bar < MIN_BAR_PX) bar = MIN_BAR_PX;
  // Rule 2: sub-pixel columns are not drawn at all (see the note above).
  if (bar < MIN_WIRE_PX) return none;

  let wireH = 0;
  if (wire > 0) {
    wireH = (bar * wire) / raw;
    // Rule 3: the wire segment's existence floor.
    if (wireH < MIN_WIRE_PX) wireH = MIN_WIRE_PX;
    // Rule 4: leave the saved segment its own pixel.
    if (wire < raw && bar - wireH < MIN_WIRE_PX) bar = wireH + MIN_WIRE_PX;
  }
  // Rule 5: a grown body cannot make the blue segment taller than the column.
  if (wireH > bar) wireH = bar;

  return { bar, wire: wireH, saved: bar - wireH };
}

// ---------------------------------------------------------------------------
// 流量与延迟：第二张图（柱 = 上行 + 下行，线 = 本窗口的延迟）
// ---------------------------------------------------------------------------

/// The full-scale denominator of the traffic chart: the largest single slot's
/// `upWire + downWire`, or 1 when there is none (never 0 — it is a divisor).
///
/// The Go `trafficPlot` (`view.go:699`) normalises by the **sum** of both
/// directions for one reason: the two layers are stacked, so a slot's height
/// has to mean "how much moved through this slot in both directions". Scaling
/// up and down by separate peaks would let a slot with 1 KB up and 1 KB down
/// draw taller than a slot with 40 KB up and no down.
///
/// Note this is a different denominator from the volume card's `upRaw`: the
/// peak slot of one chart need not be the peak slot of the other. That is
/// deliberate — each card answers its own question on its own full scale,
/// and the axis ticks printed beside each card are that card's own.
export function trafficPeak(buckets: VolumeBucket[]): number {
  let peak = 1;
  for (const bucket of buckets) {
    const total = bucket.upWire + bucket.downWire;
    if (total > peak) peak = total;
  }
  return peak;
}

/// One slot's tunnel bytes, both directions, added.
export function bucketTrafficBytes(bucket: VolumeBucket): number {
  return bucket.upWire + bucket.downWire;
}

/// A traffic column's two layers, in points.
export type TrafficSegments = {
  /// Total column height = this slot's `upWire + downWire` against the peak.
  bar: number;
  /// Blue, drawn from the baseline: request bytes written to the tunnel.
  up: number;
  /// Green, drawn on top: response bytes read from it.
  down: number;
};

/// A traffic column's two layer heights, rule for rule the Go
/// `trafficBarHeight` + the `trafficPlot` split (`view.go:699`):
///
/// ```text
/// total  = upWire + downWire
/// frac   = total / maxBytes
/// bar    = frac * plotH                       // whole column
/// up     = bar * upWire / total               // blue, bottom
/// down   = bar - up                           // green, on top
/// ```
///
/// # The clamps, and how they differ from the volume card's
///
/// The existence rule is the **same** one the Go panel shares between its two
/// charts, because a small slot must not be treated differently on one card
/// than on the other: a slot at or above `MIN_BAR_FRAC` of the peak but
/// shorter than `MIN_BAR_PX` is lifted to `MIN_BAR_PX`; a slot under 1% keeps
/// its true (possibly sub-pixel) height.
///
/// What differs is the layering. The volume card splits a fixed column into
/// "what was sent" and "what was saved", and its clamps exist to keep the two
/// **segments** visible (each ≥1px) at 99.9% compression. The traffic card's
/// two layers are both real traffic, at comparable magnitudes, so no segment
/// floor is needed — instead the split must be exact: `up + down` always
/// equals `bar`, so a reader comparing the two colours is comparing the two
/// directions and not a rounding artifact.
///
/// A column under 1px is returned as zeros rather than drawn: two sub-pixel
/// rectangles land on one pixel row, the second drawn (green) covers the
/// first (blue), and the column would read "all downlink" for a slot that was
/// all uplink. Invisible is the honest option, exactly as on the volume card
/// (rule 2 there).
export function trafficBarSegments(
  upWire: number,
  downWire: number,
  maxBytes: number,
  plotH: number,
): TrafficSegments {
  const none: TrafficSegments = { bar: 0, up: 0, down: 0 };
  const total = upWire + downWire;
  if (!(total > 0) || !(maxBytes > 0) || !(plotH > 0)) return none;

  const frac = total / maxBytes;
  let bar = frac * plotH;
  // The shared existence floor: real traffic above 1% of the peak gets 3px.
  if (frac >= MIN_BAR_FRAC && bar < MIN_BAR_PX) bar = MIN_BAR_PX;
  // Sub-pixel columns are not drawn at all (see the note above).
  if (bar < MIN_WIRE_PX) return none;

  let up = 0;
  if (upWire > 0) {
    up = (bar * upWire) / total;
    // A layer that exists must be visible, or the column reads as one
    // direction only. The floor is 1px, the same "existence" standard as the
    // volume card's wire segment, and the other layer keeps the remainder.
    if (up < MIN_WIRE_PX && downWire > 0) up = MIN_WIRE_PX;
    if (up > bar) up = bar;
  }
  return { bar, up, down: bar - up };
}

/// The latency readings of the whole window, as the traffic card compares
/// them: the last sampled slot, the worst slot, and the window's average —
/// each `null` when nothing was sampled.
///
/// The Go `trafficSummary` (`view.go:886`) prints all three, and they answer
/// three different questions: `current` is the latest slot with a sample
/// ("how is it right now"), `peak` the worst slot in the window ("how bad did
/// it get"), `mean` the window's average. Returning them together from one
/// pass keeps the three numbers consistent with one another — computing a
/// "current" from one traversal and a "peak" from another is how a line and a
/// caption end up disagreeing.
///
/// A slot with requests but no measured round trip is not a sample
/// (`hasLatencySample`), so it neither sets `current` nor moves `mean`: the
/// average is over the samples, never over the requests.
export type LatencyReadings = {
  current: number | null;
  peak: number | null;
  mean: number | null;
};

export function latencyReadings(buckets: VolumeBucket[]): LatencyReadings {
  let current: number | null = null;
  let peak: number | null = null;
  let msTotal = 0;
  let msSamples = 0;
  for (const bucket of buckets) {
    if (!hasLatencySample(bucket)) continue;
    const ms = bucket.msTotal / bucket.msSamples;
    current = ms; // walks forward, so the last sampled slot wins
    if (peak === null || ms > peak) peak = ms;
    msTotal += bucket.msTotal;
    msSamples += bucket.msSamples;
  }
  return {
    current,
    peak,
    mean: msSamples > 0 ? msTotal / msSamples : null,
  };
}

/// The latency scale's top label: `延迟峰值 180 ms`, or `延迟峰值 —`.
///
/// This label exists because the traffic plot **shares one drawing area
/// between two quantities**. The left gutter labels the byte scale (the
/// columns); the latency line is normalised on its own peak, so without a
/// printed number a reader has no way to know what its height means. The Go
/// panel put these readings only in the summary line below the plot; printing
/// the peak at the top of the plot is what makes the line's scale readable
/// *where the line is*.
///
/// `—` rather than `0 ms` with no sample: the scale has no top when nothing
/// was measured, and `0 ms` would read as "instantaneous".
export function latencyPeakLabel(peak: number | null): string {
  return peak === null ? "延迟峰值 —" : `延迟峰值 ${formatMs(peak)}`;
}

/// The byte axis's top label, prefixed with which chart it belongs to:
/// `柱高峰值 1.2 MB`.
///
/// Two cards, two byte axes, and each needs to say whose it is. Without the
/// prefix a reader comparing the two cards' gutters sees the same shape twice
/// and cannot tell the numbers describe different quantities (plaintext
/// volume vs. tunnel traffic).
export function trafficAxisLabel(peak: number): string {
  const unit = byteUnit(peak);
  return `柱高峰值 ${axisBytes(peak, unit)}`;
}

/// The traffic card's summary: `最近 1 小时 · ↑38 KB · ↓212 KB · 12 次请求`.
///
/// The Go `trafficSummary`'s first line, with the window named from the same
/// constant the buckets were cut on. `↑`/`↓` rather than 上行/下行 in words:
/// the legend right above already names the two colours, so four more
/// characters here would only push the line toward an ellipsis at narrow
/// widths.
///
/// Empty (no traffic at all) returns `null`: the card prints its empty state
/// instead of an all-zero sentence.
export function trafficSummary(
  buckets: VolumeBucket[],
  windowMs: number = VOLUME_WINDOW_MS,
): string | null {
  let up = 0;
  let down = 0;
  let requests = 0;
  for (const bucket of buckets) {
    up += bucket.upWire;
    down += bucket.downWire;
    requests += bucket.count;
  }
  if (requests === 0) return null;
  return `最近 ${windowLabel(windowMs)} · ↑${formatBytes(up)} · ↓${formatBytes(
    down,
  )} · ${requests} 次请求`;
}

/// The traffic card's second summary line: the three latency readings and the
/// holes, if any.
///
/// `延迟 当前 58 ms / 峰值 180 ms / 均值 96 ms` — the Go wording, with one
/// addition the Owner asked for: `（毫秒）` after the word 延迟, because the
/// line shares a card with a byte axis and `58 ms` alone could be read as
/// bytes by someone scanning quickly.
export function trafficLatencySummary(buckets: VolumeBucket[], gaps: boolean): string {
  const readings = latencyReadings(buckets);
  if (readings.mean === null) {
    const parts = ["延迟 —（窗口内没有测到隧道往返）"];
    if (gaps) parts.push("断点=无样本");
    return parts.join(" · ");
  }
  const parts = [
    `延迟（毫秒）当前 ${formatMs(readings.current ?? 0)} / 峰值 ${formatMs(
      readings.peak ?? 0,
    )} / 均值 ${formatMs(readings.mean)}`,
  ];
  if (gaps) parts.push("断点=无样本");
  return parts.join(" · ");
}

/// The axis labels of a byte plot: `[peak, half, "0"]`, both byte labels in
/// the **peak's** unit.
///
/// The Go panel's `humanBytesAxis` (`cmd/gui/format.go:54`) exists because
/// formatting each label independently straddles a unit boundary: a 2,050,000
/// peak prints `2.0 MB` while its half prints `1001.0 KB`, and one axis then
/// speaks two units. Both labels here go through `formatBytes` with the peak's
/// unit forced, so `2.0 MB / 1.0 MB`.
export function axisTicks(peak: number): string[] {
  const unit = byteUnit(peak);
  const format = (bytes: number) => axisBytes(bytes, unit);
  return [format(peak), format(peak / 2), "0"];
}

/// A byte unit as `formatBytes` uses it, but chosen once so two labels can
/// share it.
export type AxisUnit = { div: number; suffix: string };

/// The unit a byte figure is read in, 1024-based and matching `formatBytes`:
/// exact bytes under 1 KB, then one decimal under 10 units, then whole units.
export function byteUnit(bytes: number): AxisUnit {
  const value = Math.abs(bytes);
  if (value < 1024) return { div: 1, suffix: "B" };
  if (value < 1024 * 1024) return { div: 1024, suffix: "KB" };
  if (value < 1024 * 1024 * 1024) return { div: 1024 * 1024, suffix: "MB" };
  return { div: 1024 * 1024 * 1024, suffix: "GB" };
}

/// A byte count written in a fixed unit: the axis's own formatting.
///
/// The precision rule is `formatBytes`': below ten units one decimal, above
/// that whole units, exact bytes below 1 KB. Applying it in a fixed unit is
/// what makes `2.0 MB` and `1.0 MB` a pair.
export function axisBytes(bytes: number, unit: AxisUnit): string {
  if (!(bytes > 0)) return "0";
  // Exact bytes are integers, so their half is floored: half of a 1-byte peak
  // is 0 B, not `1 B` (which would label a full peak as its own half).
  if (unit.div === 1) return `${Math.floor(bytes)} B`;
  const scaled = bytes / unit.div;
  const text = scaled < 10 ? scaled.toFixed(1) : String(Math.round(scaled));
  return `${text} ${unit.suffix}`;
}

/// How many buckets carry a latency sample: `count > 0` **and** a real
/// `msTotal` sum.
///
/// Rule for rule the Go `hasLatencySample` (`view.go:824`): a bucket with
/// requests but no measured round trip has an average of 0, and drawing it on
/// the baseline invents a reading out of a missing one. The readout is
/// therefore absent, not zero.
export function hasLatencySample(bucket: VolumeBucket): boolean {
  return bucket.count > 0 && bucket.msSamples > 0 && bucket.msTotal > 0;
}

/// A bucket's mean measured round trip, or `null` when it has no sample.
///
/// `null`, not 0: the Go `AvgMs` returns 0 for an empty bucket, and the
/// summary line had to special-case it back out (`hasLatencySample`). Returning
/// the absence here means the render path cannot accidentally print `0 ms`.
export function bucketLatencyMs(bucket: VolumeBucket): number | null {
  if (!hasLatencySample(bucket)) return null;
  return bucket.msTotal / bucket.msSamples;
}

/// Whether a run of samples is broken by an empty bucket **between** two
/// sampled ones.
///
/// The Go `latencyHasGaps` (`view.go:933`), same rule: only a hole that sits
/// between samples counts. Empty buckets before the first sample or after the
/// last one do not break the line, because there is no line on either side of
/// them to break.
export function latencyHasGaps(buckets: VolumeBucket[]): boolean {
  let seen = false;
  let gap = false;
  for (const bucket of buckets) {
    if (hasLatencySample(bucket)) {
      if (gap) return true;
      seen = true;
      continue;
    }
    if (seen) gap = true;
  }
  return false;
}

/// The buckets that carry volume: `upRaw > 0`.
export function bucketsWithVolume(buckets: VolumeBucket[]): VolumeBucket[] {
  return buckets.filter((bucket) => bucket.upRaw > 0);
}

/// The three one-line readings under the chart, from the same buckets the
/// bars are drawn from.
export type VolumeReadings = {
  /// Plaintext bytes summed over the window.
  upRaw: number;
  /// Tunnel bytes summed over the window.
  upWire: number;
  /// Completed requests in the window.
  requests: number;
  /// Mean measured round trip across the window, or `null` with no sample.
  meanMs: number | null;
};

export function volumeReadings(buckets: VolumeBucket[]): VolumeReadings {
  let upRaw = 0;
  let upWire = 0;
  let requests = 0;
  let msTotal = 0;
  let msSamples = 0;
  for (const bucket of buckets) {
    upRaw += bucket.upRaw;
    upWire += bucket.upWire;
    requests += bucket.count;
    msTotal += bucket.msTotal;
    msSamples += bucket.msSamples;
  }
  return {
    upRaw,
    upWire,
    requests,
    meanMs: msSamples > 0 ? msTotal / msSamples : null,
  };
}

/// The caption under the chart: `最近 1 小时：13,444 B → 779 B · 省下 94.2%`.
///
/// The Go `chartSummary` (`view.go:1221`), with one deliberate difference:
/// exact bytes rather than `humanBytes`, because the panel's own stream rows
/// print exact bytes (`pairText`) and two roundings of the same quantity on
/// one screen is the bug the hero card was written to avoid. The span is read
/// off the buckets (`windowMsOf`), never hardcoded, so text and bars describe
/// the same window after 显示区间 changes it.
export function volumeSummary(
  buckets: VolumeBucket[],
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): string {
  const readings = volumeReadings(buckets);
  if (!(readings.upRaw > 0)) {
    return emptyChartNote(buckets, records, now, windowMs);
  }
  const saved = readings.upRaw - readings.upWire;
  const share = saved > 0 ? ` · 省下 ${((saved / readings.upRaw) * 100).toFixed(1)}%` : "";
  return `最近 ${windowLabel(windowMs)}：${pairText(
    readings.upRaw,
    readings.upWire,
  )}${share} · ${readings.requests} 次请求`;
}

/// What the chart says when it has no bars. Four cases, because the next step
/// differs in all four (the Go `emptyChartNote`, `view.go:1048`):
///
///  * nothing in the ring → wait for the first request;
///  * requests in the window, but none carried a body (`GET`/`HEAD`) → say so,
///    rather than contradict the "N requests" the stream shows;
///  * volume in the window but no drawable column → say the slot is too small
///    to draw, never "no requests";
///  * volume only **outside** the window → say the window is quiet and name
///    when the last one was: the ring still holds that history, so "waiting
///    for the first request" would read as data loss.
///
/// `windowMs` is the span the caller's chart covers (its 显示区间), so the
/// quiet-window sentence names the window the reader is looking at.
export function emptyChartNote(
  buckets: VolumeBucket[],
  records: RecordView[],
  _now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): string {
  const readings = volumeReadings(buckets);
  if (readings.upRaw > 0) {
    return "这段时间有上行体积，但没有可画的时间桶";
  }
  if (readings.requests > 0) {
    return "窗口内只有无请求体的请求（GET 等），上行体积图为空";
  }
  // The ring is newest-first, so the first record is the latest one seen.
  const latest = records.length > 0 ? records[0] : null;
  if (latest !== null) {
    return `最近 ${windowLabel(windowMs)}没有请求（最近一条在 ${clockOf(latest.timeMs)}）`;
  }
  return "等待第一个请求经过本地代理";
}

// ---------------------------------------------------------------------------
// 绘图区的几何（Canvas 只负责填色，算全在这里，所以能单测）
// ---------------------------------------------------------------------------

/// The plot's top inset and the extra headroom the scale gives the peak
/// (Go's `plotTopInset` + `plotTopHeadroom`).
///
/// The axis labels sit at the inset (`PLOT_TOP_INSET`), the scale's top is
/// `PLOT_TOP_INSET + PLOT_TOP_HEADROOM`, so a peak column stops 3pt short of the
/// topmost label's centre instead of touching the coordinate frame.
export const PLOT_TOP_INSET = 8;
export const PLOT_TOP_HEADROOM = 3;
/// The plot's bottom inset: the lowest label's descender room (Go's
/// `plotBottomInset`).
export const PLOT_BOTTOM_INSET = 6;
/// The bar gap in points (Go's `const gap float32 = 3`).
export const BAR_GAP = 3;

/// A column's painted geometry: where it is and how tall each segment is.
export type VolumeColumn = {
  /// Index into the bucket series.
  index: number;
  /// Left edge, in points, inside the canvas.
  x: number;
  /// The bar's width in points.
  width: number;
  /// The column's height above the baseline (0: not drawn).
  bar: number;
  /// Blue segment height, drawn from the baseline up.
  wire: number;
  /// Green segment height, drawn from the column top down.
  saved: number;
};

/// One vertex of the latency line.
export type LatencyPoint = { x: number; y: number };

/// The horizontal and vertical frame both plots share: the y of the two
/// scale ends, the slot width and the bar width.
///
/// The two cards sit one above the other with the same gutter and the same
/// 30-slot grid, so their columns must line up on one x and their baselines on
/// one y. Factoring the frame out of the per-card geometry is what makes that
/// a structural fact instead of two copies of the same arithmetic.
export type PlotFrame = {
  /// The y of frac = 0 (Go's `plotScale.base`).
  top: number;
  /// `base - top`: the height a peak column gets.
  base: number;
  plotH: number;
  /// The width of one bucket slot in points.
  slot: number;
  /// The column width in points (a slot less the gap).
  barWidth: number;
};

/// The y of a fraction on the scale: 0 → baseline, 1 → top.
///
/// The single conversion entry, as in the Go `plotScale.y` — the bar tops,
/// bar bottoms, latency vertices and axis labels all pass through it, so one
/// fraction always lands on one point.
export function plotY(frac: number, top: number, base: number): number {
  const f = Math.min(1, Math.max(0, frac));
  return base - f * (base - top);
}

/// The y of a byte axis's three ticks (top, half, baseline) in a plot of
/// `height` points.
///
/// The axis labels are placed by layout, not by the canvas, so they need the
/// same two scale ends the canvas uses without a bucket series to measure:
/// the frame's `top` and `base` are functions of the height alone (the slot
/// width does not move them). Passing the bucket count here would make the
/// labels depend on a number they do not use — and would be the one place a
/// bucket-count change could silently move the ticks.
export function axisTickYs(height: number): number[] {
  const frame = plotFrame(1, height, 1);
  return [frame.top, plotY(0.5, frame.top, frame.base), frame.base];
}

/// The rules both plots follow, in the order they apply:
///
///  1. the scale spans `PLOT_TOP_INSET + PLOT_TOP_HEADROOM` to
///     `height - 1 - PLOT_BOTTOM_INSET` (Go's `newPlotScale`);
///  2. `slot = width / bucketCount` — the bucket grid is the **whole** series,
///     empty slots included, so time is linear across the chart and a quiet
///     hour does not stretch its few bars (Go's `series` is always 30 long);
///  3. `barWidth = max(slot - BAR_GAP, 1)` — 1pt is the floor that keeps 30
///     slots readable (Go's `bw := max(slot-gap, 1)`);
///  4. latency vertices are at the **bucket centres** (`(i + 0.5) * slot`),
///     which is the same x the bars are centred on — the Go bug this fixes was
///     the line sitting on slot boundaries, half a slot left of its own bars.
export function plotFrame(width: number, height: number, count: number): PlotFrame {
  const plotH = Math.max(0, height - 1 - PLOT_BOTTOM_INSET - (PLOT_TOP_INSET + PLOT_TOP_HEADROOM));
  const top = PLOT_TOP_INSET + PLOT_TOP_HEADROOM;
  const base = top + plotH;
  if (!(width > 0) || !(height > 0) || count <= 0) {
    return { top, base, plotH, slot: 0, barWidth: 0 };
  }
  const slot = width / count;
  return { top, base, plotH, slot, barWidth: Math.max(slot - BAR_GAP, 1) };
}

/// The latency line's whole picture: its normalised runs, its lone samples
/// and the endpoints that touch a hole.
///
/// # The scale
///
/// The line is normalised on its own peak — the largest **sampled mean** in
/// the window (`maxMs`) — not on the bytes peak. Two quantities of different
/// units share one drawing area, and giving the line the bytes scale would
/// make its height meaningless (180 ms against a 1.2 MB peak is a flat scratch
/// on the baseline).
///
/// # Runs, dots, and breaks
///
/// A run is a maximal stretch of sampled slots: it breaks where a slot has no
/// sample, so the line is never drawn across a hole (the Go `runs`). A run of
/// one vertex cannot be a segment (`lineTo` from a point to itself paints
/// nothing), so it becomes a dot (`dots`).
///
/// `breakDots` are the vertices **adjacent to a hole**, one on each side:
/// a reader must be able to tell "the line stopped here because no request was
/// sampled" from "the line happened not to be drawn that far". Without the
/// dots a hole in a line reads as a rendering fault. Only holes *between* two
/// runs produce them: there is no line before the first sample or after the
/// last one to break (Go's `latencyHasGaps`).
export type LatencyPath = {
  /// The latency scale's top, in ms (1 when nothing was sampled).
  maxMs: number;
  runs: LatencyPoint[][];
  dots: LatencyPoint[];
  breakDots: LatencyPoint[];
};

/// Walks the buckets once into the latency path.
///
/// One traversal means one answer for the lines, the dots and the gap marks —
/// three separate walks that each decide "is this a sample" is how a line and
/// its caption drift apart.
export function latencyPath(buckets: VolumeBucket[], frame: PlotFrame): LatencyPath {
  const maxMs = latencyPeakMs(buckets);
  const runs: LatencyPoint[][] = [];
  const dots: LatencyPoint[] = [];
  const breakDots: LatencyPoint[] = [];
  const slot = frame.slot;

  let run: LatencyPoint[] = [];
  let runStart = -1;
  /// The index of the last sampled slot in the previous run, or -1 before any
  /// run. A run of one sets it too: `latencyHasGaps` counts a lone sample as a
  /// sample, so a hole beside it is a break, and the two walks have to agree
  /// on where one starts.
  let previousEnd = -1;
  const flush = (index: number) => {
    if (run.length === 0) return;
    const first = runStart;
    const last = index - 1;
    if (run.length === 1) {
      dots.push(run[0]);
    } else {
      runs.push(run);
    }
    // A hole sits between this run and the previous one when the sample
    // indices are not adjacent. The vertices on both sides of that hole are
    // the break's endpoints — the line's own end and the line's own start.
    // A lone sample on either side has a dot at exactly that vertex, so the
    // break's disc lands on it: one mark saying both "a sample here" and
    // "the line stops here", which is the truth for a one-sample run.
    if (previousEnd >= 0 && first > previousEnd + 1) {
      const before = buckets[previousEnd];
      const after = buckets[first];
      breakDots.push({
        x: (previousEnd + 0.5) * slot,
        y: plotY(
          (before.msTotal / before.msSamples) / maxMs,
          frame.top,
          frame.base,
        ),
      });
      breakDots.push({
        x: (first + 0.5) * slot,
        y: plotY(
          (after.msTotal / after.msSamples) / maxMs,
          frame.top,
          frame.base,
        ),
      });
    }
    previousEnd = last;
    run = [];
    runStart = -1;
  };

  for (let i = 0; i < buckets.length; i += 1) {
    const ms = bucketLatencyMs(buckets[i]);
    if (ms === null) {
      flush(i);
      continue;
    }
    if (runStart < 0) runStart = i;
    run.push({
      x: (i + 0.5) * slot,
      y: plotY(ms / maxMs, frame.top, frame.base),
    });
  }
  flush(buckets.length);

  return { maxMs, runs, dots, breakDots };
}

/// The latency scale's denominator: the largest sampled mean in the window,
/// or 1 when nothing was sampled (never 0 — it is a divisor).
export function latencyPeakMs(buckets: VolumeBucket[]): number {
  let maxMs = 1;
  for (const bucket of buckets) {
    const ms = bucketLatencyMs(bucket);
    if (ms !== null && ms > maxMs) maxMs = ms;
  }
  return maxMs;
}

/// The plot's columns, in canvas points. Drawing reads only this, so every
/// number a test asserts is the number the canvas paints.
export type VolumeGeometry = {
  /// The y of frac = 0 (Go's `plotScale.base`).
  base: number;
  /// The y of frac = 1 (Go's `plotScale.top`, i.e. bar tops of a peak slot).
  top: number;
  /// `base - top`: the height a peak column gets.
  plotH: number;
  /// One column per bucket that carries volume.
  columns: VolumeColumn[];
  /// Consecutive runs of latency vertices; a run breaks where a bucket has no
  /// sample, so the line is never drawn across a hole (Go's `runs`).
  latencyRuns: LatencyPoint[][];
  /// The brim of each single-point run: the vertices that must be drawn as a
  /// dot instead of a segment (`StrokePolyline` skips a lone point).
  latencyDots: LatencyPoint[];
  /// The endpoints that touch a hole, one on each side (`latencyPath`).
  latencyBreakDots: LatencyPoint[];
  /// The y of the byte ticks (frac 1, 0.5, 0), for the label column.
  tickYs: number[];
};

/// Lays out a volume plot of `width` × `height` points from the bucket
/// series: the frame, then one column per slot that carries `upRaw`.
///
/// A bucket's column geometry is `volumeBarSegments` verbatim (the five
/// clamps, each tested case for case); the latency fields come from the shared
/// `latencyPath` walker, which the traffic card's geometry also uses. This
/// card paints only the columns — Go's `chartCard` has no line, its second
/// card owns the latency reading — but the walker's answer is still computed
/// here so a caller that wants both series from one grid cannot compute them
/// two different ways.
export function volumeGeometry(
  buckets: VolumeBucket[],
  width: number,
  height: number,
): VolumeGeometry {
  const frame = plotFrame(width, height, buckets.length);
  const path = latencyPath(buckets, frame);
  const empty = (): VolumeGeometry => ({
    base: frame.base,
    top: frame.top,
    plotH: frame.plotH,
    columns: [],
    latencyRuns: path.runs,
    latencyDots: path.dots,
    latencyBreakDots: path.breakDots,
    tickYs: [frame.top, plotY(0.5, frame.top, frame.base), frame.base],
  });
  if (frame.slot <= 0) return empty();

  const peak = volumePeak(buckets);
  const columns: VolumeColumn[] = [];
  for (let i = 0; i < buckets.length; i += 1) {
    const bucket = buckets[i];
    if (!(bucket.upRaw > 0)) continue; // a quiet slot draws nothing at all
    const segments = volumeBarSegments(bucket.upRaw, bucket.upWire, peak, frame.plotH);
    if (segments.bar <= 0) continue;
    columns.push({
      index: i,
      x: i * frame.slot + (frame.slot - frame.barWidth) / 2,
      width: frame.barWidth,
      bar: segments.bar,
      wire: segments.wire,
      saved: segments.saved,
    });
  }
  return {
    base: frame.base,
    top: frame.top,
    plotH: frame.plotH,
    columns,
    latencyRuns: path.runs,
    latencyDots: path.dots,
    latencyBreakDots: path.breakDots,
    tickYs: [frame.top, plotY(0.5, frame.top, frame.base), frame.base],
  };
}

/// A traffic column's painted geometry.
export type TrafficColumn = {
  /// Index into the bucket series.
  index: number;
  /// Left edge, in points, inside the canvas.
  x: number;
  /// The bar's width in points.
  width: number;
  /// Total height above the baseline (0: not drawn).
  bar: number;
  /// Blue layer height, drawn from the baseline up.
  up: number;
  /// Green layer height, drawn above the blue one.
  down: number;
};

/// The traffic plot's whole picture.
export type TrafficGeometry = {
  base: number;
  top: number;
  plotH: number;
  columns: TrafficColumn[];
  /// The latency scale's top in ms (1 with no sample).
  maxMs: number;
  latencyRuns: LatencyPoint[][];
  latencyDots: LatencyPoint[];
  latencyBreakDots: LatencyPoint[];
  tickYs: number[];
};

/// Lays out the traffic plot: one column per slot that carried any tunnel
/// traffic, split into the two directions, plus the latency line on its own
/// scale (the Go `trafficPlot`).
///
/// The two scales are computed here and nowhere else: the byte scale from
/// `trafficPeak` (largest slot of `upWire + downWire`) and the latency scale
/// from `latencyPeakMs` (largest sampled mean). Both share the same drawing
/// frame — column tops and the peak latency vertex land on the same `top` —
/// which is why each card must print its own axis numbers: equal heights do
/// not mean equal quantities.
export function trafficGeometry(
  buckets: VolumeBucket[],
  width: number,
  height: number,
): TrafficGeometry {
  const frame = plotFrame(width, height, buckets.length);
  const path = latencyPath(buckets, frame);
  const empty: TrafficGeometry = {
    base: frame.base,
    top: frame.top,
    plotH: frame.plotH,
    columns: [],
    maxMs: path.maxMs,
    latencyRuns: path.runs,
    latencyDots: path.dots,
    latencyBreakDots: path.breakDots,
    tickYs: [frame.top, plotY(0.5, frame.top, frame.base), frame.base],
  };
  if (frame.slot <= 0) return empty;

  const peak = trafficPeak(buckets);
  const columns: TrafficColumn[] = [];
  for (let i = 0; i < buckets.length; i += 1) {
    const bucket = buckets[i];
    const total = bucketTrafficBytes(bucket);
    if (!(total > 0)) continue;
    const segments = trafficBarSegments(bucket.upWire, bucket.downWire, peak, frame.plotH);
    if (segments.bar <= 0) continue;
    columns.push({
      index: i,
      x: i * frame.slot + (frame.slot - frame.barWidth) / 2,
      width: frame.barWidth,
      bar: segments.bar,
      up: segments.up,
      down: segments.down,
    });
  }
  return {
    base: frame.base,
    top: frame.top,
    plotH: frame.plotH,
    columns,
    maxMs: path.maxMs,
    latencyRuns: path.runs,
    latencyDots: path.dots,
    latencyBreakDots: path.breakDots,
    tickYs: [frame.top, plotY(0.5, frame.top, frame.base), frame.base],
  };
}

// ---------------------------------------------------------------------------
// 横轴：真实时钟刻度（「图看不出在说什么」的第一件事）
// ---------------------------------------------------------------------------

/// A clock as a chart axis prints it: `14:20`, no seconds.
///
/// Seconds would turn every label into `14:20:07` — four more characters per
/// label at 11px, and the slot is two minutes wide, so the seconds are noise
/// that pushes labels into each other at the narrowest window.
export function clockHM(timeMs: number): string {
  const date = new Date(timeMs);
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  return `${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/// One tick of the time axis: where it sits across the plot and what it says.
export type TimeTick = {
  /// Position across the plot: `0` is the left edge, `0.5` the middle, `1`
  /// the right edge. A fraction rather than points, because the plot's width
  /// is the canvas's — known to `draw`, not to the layout that places the
  /// labels — and three ticks at the same fractions of any width stay aligned
  /// to it.
  frac: number;
  /// Which edge of the label sits on the tick: the first and last labels
  /// anchor to the plot's own edges (`left` / `right`), the middle one is
  /// centred on its position.
  align: "left" | "center" | "right";
  label: string;
};

/// The three real clocks under a plot: the window's start, its middle, its
/// end — `14:20` / `14:50` / `15:20`.
///
/// # Why these three, and why they are clocks
///
/// A reader who sees 30 columns and no labels can only say "the right-hand
/// ones are recent". The Owner's complaint was exactly that: "图看不出在
/// 说什么" — there is a bar, but which two minutes does it cover? The Go
/// panel's axis said `60 分前 / 30 分前 / 现在`, which is a duration the reader
/// has to subtract from the clock in their head; printing the actual times
/// (the same `HH:MM` the request rows print) lets a column be matched to an
/// event without arithmetic.
///
/// Three ticks rather than 30: one label per slot would collide at 30 slots
/// and ~20pt each, and a reader can interpolate between three known points on
/// a linear axis — which is what the caption's `每格 …` states.
///
/// The middle is the series' own midpoint (`windowMsOf`), so a span other than
/// an hour still gets a truthful middle tick.
export function timeAxisTicks(buckets: VolumeBucket[]): TimeTick[] {
  if (buckets.length === 0) return [];
  const start = buckets[0].startMs;
  const end = buckets[buckets.length - 1].startMs + slotWidthOf(buckets);
  return [
    { frac: 0, align: "left", label: clockHM(start) },
    { frac: 0.5, align: "center", label: clockHM(start + windowMsOf(buckets) / 2) },
    { frac: 1, align: "right", label: clockHM(end) },
  ];
}

/// One slot's span as a reader reads it: `14:24–14:26`.
///
/// The en dash, not a hyphen: it is a range, and the two clocks keep their
/// `HH:MM` shape. Used by the summaries that name the peak column, so a
/// reader can go from "the tallest bar" to "these two minutes" in one step.
/// `widthMs` is the series' own slot width: a 24-hour window's slots are 48
/// minutes, and naming a 2-minute span there would describe a bar that
/// covers 48.
export function slotSpanText(startMs: number, widthMs: number = VOLUME_SLOT_MS): string {
  return `${clockHM(startMs)}–${clockHM(startMs + widthMs)}`;
}

/// The volume card's summary, with the peak column named by its **clock**.
///
/// `最近 1 小时：207,766 B → 40,045 B · 省下 80.7% · 2 次请求 · 最高柱 14:24–14:26`
///
/// The trailing clause is the answer to "which bar is which two minutes",
/// which the bars alone cannot give at 30 slots: the tallest column is named
/// by its real span, so a reader can jump from the shape to the event list.
/// It is omitted when no slot has volume — in that case `volumeSummary`'s
/// empty note says what is going on instead.
export function volumeSummaryWithPeak(
  buckets: VolumeBucket[],
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): string {
  const base = volumeSummary(buckets, records, now, windowMs);
  const peak = peakVolumeBucket(buckets);
  if (peak === null) return base;
  return `${base} · 最高柱 ${slotSpanText(peak.startMs, slotWidthOf(buckets))}`;
}

/// The slot that carried the most plaintext bytes, or `null` when no slot did.
///
/// Ties go to the **newest** slot: two slots with the same total are
/// indistinguishable in the shape, and naming the recent one is what a reader
/// checking "was that just now?" wants.
export function peakVolumeBucket(buckets: VolumeBucket[]): VolumeBucket | null {
  let best: VolumeBucket | null = null;
  for (const bucket of buckets) {
    if (!(bucket.upRaw > 0)) continue;
    if (best === null || bucket.upRaw >= best.upRaw) best = bucket;
  }
  return best;
}

/// The slot that carried the most tunnel traffic, or `null`. The traffic
/// card's counterpart of `peakVolumeBucket`, with its own measure.
export function peakTrafficBucket(buckets: VolumeBucket[]): VolumeBucket | null {
  let best: VolumeBucket | null = null;
  for (const bucket of buckets) {
    const total = bucketTrafficBytes(bucket);
    if (!(total > 0)) continue;
    if (best === null || total >= bucketTrafficBytes(best)) best = bucket;
  }
  return best;
}

/// What the traffic card says when it has no columns. The cases mirror
/// `emptyChartNote`, with the traffic card's own subject (tunnel bytes in
/// either direction, not plaintext upload):
///
///  * no requests at all in the window → wait for the first one (or say when
///    the last one was, if the ring still holds history);
///  * requests but neither direction moved a byte → the tunnel carried
///    nothing measurable, which is not the same as "no requests".
///
/// `windowMs` is the span the caller's chart covers (its 显示区间), so the
/// sentence names the window the reader is actually looking at.
export function emptyTrafficNote(
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): string {
  const latest = records.length > 0 ? records[0] : null;
  if (latest !== null && latest.timeMs < now - windowMs) {
    return `最近 ${windowLabel(windowMs)}没有请求（最近一条在 ${clockOf(latest.timeMs)}）`;
  }
  if (latest !== null) {
    return "窗口内的请求没有可计的隧道字节（上下行都是 0）";
  }
  return "等待第一个请求经过本地代理";
}

// ---------------------------------------------------------------------------
// Go 版面板里那些「不是图表」的行：保留期总览 · 线路分布 · 绘图窗口口径
// ---------------------------------------------------------------------------
//
// Go 的 `panelPane`（`cmd/gui/view.go:338`）在两张图上面只放了两样东西：
// `failureLine`（启动失败时才有）和 `routeMixStrip`（多线路时才有）。
// 图下两行摘要由 `summaryLine` 统一排版，一张卡两行、高度因此恒定。
//
// 这一节把这几行的**文案口径**也搬过来，但保留本版自己的单位选择：字节
// 一律精确（`pairText`），因为这张屏的请求流逐条也是精确字节，同一屏上
// 同一个量出现两种舍入是上一版明确要避免的 bug。

/// The retention overview, as the volume card's **first** summary line.
///
/// The Go `retentionStatsLine` (`view.go:1257`): `近 1 小时 N 请求 · 节省 …`.
/// This panel has no server-side retention window — the ring holds 50 records —
/// so the line states that bound instead of inventing a retention period. What
/// it still carries is the two facts the Go line was written for: how many
/// requests the app has seen **in total** (not just in the chart's window),
/// and how much the tunnel saved over all of them.
///
/// Why it moved off the (deleted) hero card: the same information, in the same
/// card as the bars it annotates — which is where the Go panel put it, so the
/// figure and the shape are read in one glance.
///
/// Empty (`""`) when nothing has completed yet: the caller renders the empty
/// note instead, and a retention line of zeros would be a claim about data
/// that does not exist.
export function retentionStatsLine(records: RecordView[]): string {
  const totals = sumRecords(records);
  if (totals.requests === 0) return "";
  const saved = savedBytes(totals);
  const verb = saved > 0 ? "节省" : saved < 0 ? "多花" : "持平";
  const amount = saved > 0 ? saved : -saved;
  return `近 ${records.length} 条记录 ${grouped(totals.requests)} 请求 · ${verb} ${formatBytes(
    amount,
  )} · 完成率 ${Math.round((totals.requests / records.length) * 100)}%`;
}

/// The volume card's two summary lines, in the Go panel's reading order.
///
/// Go's `chartCard` prints `retentionStatsLine` then `chartSummary`
/// (`view.go:490-491`): first "how much in total", then "what this chart's
/// window saw". Both are here in one return so the card cannot print one
/// without the other, and so the empty state (which prints only the note) and
/// the filled state (two lines) are the same decision site.
export function volumeSummaryLines(
  buckets: VolumeBucket[],
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): [string, string] {
  return [
    retentionStatsLine(records),
    volumeSummaryWithPeak(buckets, records, now, windowMs),
  ];
}

/// One route's share of the window's uplink tunnel bytes.
export type RouteMix = {
  /// Route id, as configured.
  id: string;
  /// `upWire` summed over the window's buckets for this route.
  bytes: number;
  /// Requests attributed to this route in the window.
  count: number;
};

/// Aggregates the record ring into a per-route mix, **newest window only**.
///
/// The Go `routeMix` (`view.go:1755`) sums `Bucket.ByRoute.UpWire` over the
/// window's series — the same span the two charts describe. This side has no
/// per-bucket route breakdown (the ring carries one route per record), so the
/// sum is over the records inside `windowMs` from `now`, which is the same
/// span the buckets were cut on (the 显示区间 row's choice). Mixing a longer
/// span would put a 24-hour share beside a 15-minute chart, exactly the
/// misreading the Go comment warns about.
///
/// Order: bytes descending, ties by id, so a steady second does not reorder
/// rows (the Go `routeMix`'s sort, kept — map iteration order is random).
export function routeMix(
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): { rows: RouteMix[]; total: number } {
  const start = now - windowMs;
  const byId = new Map<string, RouteMix>();
  let total = 0;
  for (const record of records) {
    if (!record.ok) continue;
    if (!(record.timeMs >= start) || record.timeMs > now) continue;
    // A record with no route id cannot be attributed; the kernel always tags
    // one, so an empty id means "a record from an older bridge", not a route.
    if (record.route === "") continue;
    const row = byId.get(record.route) ?? { id: record.route, bytes: 0, count: 0 };
    row.bytes += record.upWire;
    row.count += 1;
    byId.set(record.route, row);
    total += record.upWire;
  }
  const rows = Array.from(byId.values()).sort((left, right) =>
    right.bytes !== left.bytes ? right.bytes - left.bytes : left.id < right.id ? -1 : 1,
  );
  return { rows, total };
}

/// One chip of the route strip: a route id and the share it carried.
///
/// Structured rather than pre-formatted, so the view can put a colour dot in
/// front of each without re-splitting a sentence: `label` is the text
/// (`Rust 28444 100%`), `index` is the dot's palette slot. Formatting a
/// number and colouring a dot are two different jobs, and the strip is the
/// only place that needs both.
export type RouteMixChip = {
  /// The chip's text, as the strip prints it.
  label: string;
  /// Palette index for the dot; wraps after five (`ROUTE_COLORS` in App.tsx).
  index: number;
};

/// The strip's chips, or `null` when there is nothing to distinguish.
///
/// `null` for fewer than two routes in the window, or no bytes at all: the Go
/// `routeMixStrip` (`view.go:1803`) returns early in exactly those cases — a
/// one-route system has no "who carried it" to answer, and a single 100% chip
/// is noise above a two-chart panel.
///
/// At most four routes are named; the rest fold into one `其他 N 条 X%` chip
/// (the Go `shown[:4]` rule), so the strip never grows into a second row.
/// The percentage is `Math.round` of the byte share — whole percent, because
/// the strip answers "roughly who", and the precise bytes are in the charts.
export function routeMixChips(
  records: RecordView[],
  now: number,
  windowMs: number = VOLUME_WINDOW_MS,
): RouteMixChip[] | null {
  const { rows, total } = routeMix(records, now, windowMs);
  if (rows.length < 2 || total <= 0) return null;
  const share = (bytes: number) => Math.round((bytes / total) * 100);
  const shown = rows.slice(0, 4);
  const chips: RouteMixChip[] = shown.map((row, index) => ({
    label: `${row.id} ${share(row.bytes)}%`,
    index,
  }));
  const rest = rows.slice(4);
  if (rest.length > 0) {
    let restBytes = 0;
    for (const row of rest) restBytes += row.bytes;
    // The fold's dot slot is the fifth one: it is a group, not a route, and
    // the fixed slot keeps its colour stable as routes come and go.
    chips.push({ label: `其他 ${rest.length} 条 ${share(restBytes)}%`, index: 4 });
  }
  return chips;
}

/// The transport the kernel actually used, as the footer's first clause.
///
/// The Go `effectiveTransportLabel` (`view.go:1723`): the **fact** from the
/// last record, not the setting's intent — `自动选择传输` stops carrying
/// information once something ran. `—` with no record: never the configured
/// value, which is what the user meant, not what happened.
export function transportLabel(records: RecordView[]): string {
  const latest = records.length > 0 ? records[0] : null;
  const transport = latest === null ? "" : latest.transport.trim().toUpperCase();
  return transport === "" ? "—" : transport;
}

/// The footer's live rate: `↑ 12.3 KB/s · ↓ 40 KB/s`, from cumulative
/// counters sampled twice.
///
/// The Go `rateLabel` (`view.go:1737`) prints the **slope** of the cumulative
/// byte counters — how fast it is going *now* — and this version now has the
/// same two counters to slope: the native module reports cumulative tunnel
/// bytes in each direction (`upWire` / `downWire`), so a one-second difference
/// is a real reading of the socket rather than an average over the ring.
///
/// `null` before the first baseline exists (nothing to difference yet) and
/// when the counters went backwards (a restart resets nothing — the counters
/// describe the app's run — but a value read out of order must not print a
/// negative rate). `—` is the Go panel's "I do not know" form, never `0 B/s`.
export function deltaRate(previous: number, next: number, elapsedMs: number): number | null {
  if (!(elapsedMs > 0)) return null;
  if (!(previous >= 0) || !(next >= previous)) return null;
  return (next - previous) / (elapsedMs / 1000);
}

/// The footer's rate label, in the Go panel's wording.
///
/// `↑ 12.3 KB/s · ↓ 4.4 KB/s` when both ends have a slope, `↑ — · ↓ —` when
/// they do not. The two arrows are the glyphs the traffic card's legend uses,
/// so the footer and the chart name the same two directions with the same
/// marks. Bytes-per-second formatting goes through `formatBytes`, the same
/// conversion as every other figure on screen.
export function rateLabel(upPerSecond: number | null, downPerSecond: number | null): string {
  if (upPerSecond === null || downPerSecond === null) return "↑ — · ↓ —";
  const rate = (bytes: number) => `${formatBytes(Math.round(bytes))}/s`;
  return `↑ ${rate(upPerSecond)} · ↓ ${rate(downPerSecond)}`;
}




// ---------------------------------------------------------------------------
// 测试连接：一次真实拨号的结果，压成一行
// ---------------------------------------------------------------------------

/// A probe's state, as the 测试连接 row reads it.
///
/// One record, three cases, the Go `probeRow`'s switch (`routes_pane.go`):
/// `testing` is 正在拨号…, `failed` carries the kernel's own message verbatim,
/// `ok` carries the measurements. It lives here rather than in `App.tsx` for
/// the reason this file's header states: the rules, not the components, so a
/// test can assert the line without opening a window.
export type ProbeState =
  | { phase: "idle" }
  | { phase: "testing" }
  | { phase: "failed"; message: string }
  | {
      phase: "ok";
      /// The negotiated protocol (`reply9842/3`).
      protocol: string;
      /// Dial + TLS + HELLO, milliseconds.
      handshakeMs: number;
      /// PING round trip, milliseconds.
      rttMs: number;
      /// `tcp` or `quic`.
      transport: string;
      /// The peers negotiated `DELTA` (dcz2).
      dcz2: boolean;
    };

/// The line the 测试连接 row prints, in the Go `probeRow`'s words:
/// `通了 · 隧道 v3 (dcz2) · 握手 257 ms · 往返 52 ms · tcp`.
///
/// Three rules, taken from the Go panel rather than invented:
///
///  * a **rejection** is the kernel's message verbatim (`tls handshake eof`,
///    `connection closed by peer`, `remote error 1003: …`). The Go
///    `explainDialErr` appends a "→ 该改哪儿" hint to the same text; hiding
///    which layer failed sends the user to the wrong field, so the text is
///    not rewritten here either.
///  * the protocol is named **as the peer negotiated it**: `reply9842/3`
///    prints as 隧道 v3 (the Go `protocolLabel`'s mapping), and a non-tunnel
///    ALPN would print its own name rather than being rounded to "tunnel".
///  * `dcz2` and the transport are appended when the handshake established
///    them, because they are readings of this dial and the user's next
///    question is "did it agree on the fast encoding".
///
/// # One paragraph, because the row has one line's worth of height
///
/// `SessionError::ProxyTunnel`'s `Display` is `{message}\n{hint}` — the
/// observation, then the ~600-character list of possible causes and the order
/// to verify them. Printed whole in 测试连接 it pushed the 启用/测试连接 row
/// off its own line: a probe note is a row note, not a diagnostics pane
/// (#23). So a failure keeps only the **first paragraph**, which is the
/// observation the message field exists for; the long explanation belongs to
/// a request's tooltip and 诊断 (`Record::err_hint`), where there is room.
/// `probeNoteFullText` is what the row's `accessibilityDescription` carries,
/// so a screen reader still gets both paragraphs.
export function probeLine(state: ProbeState): string {
  switch (state.phase) {
    case "idle":
      return "建议先测一次再应用";
    case "testing":
      return "正在拨号…";
    case "failed":
      return firstParagraph(state.message);
    case "ok": {
      const tunnel = state.protocol === "reply9842/3" ? "隧道 v3" : state.protocol;
      const bits = state.dcz2 ? " (dcz2)" : "";
      return `通了 · ${tunnel}${bits} · 握手 ${state.handshakeMs} ms · 往返 ${state.rttMs} ms · ${state.transport}`;
    }
  }
}

/// The paragraph a one-line row can show, from a message that may carry two.
///
/// A `\r\n` and a lone `\r` are folded too: the kernel writes `\n`, and a
/// platform contract that ever wrote a Windows newline must not leak a second
/// line into a row. Returns the message unchanged when it has one paragraph,
/// so every existing text stays verbatim.
function firstParagraph(message: string): string {
  const cut = message.search(/\r\n|\r|\n/);
  return cut === -1 ? message : message.slice(0, cut).trimEnd();
}

/// The whole diagnosis behind a failed probe, for the row's accessible
/// description: the observation **and** the long explanation, when the
/// kernel's message carries both (#23).
///
/// The visible note is one paragraph (`probeLine`); this is what a screen
/// reader reads, so nothing the kernel wrote is lost to the height limit.
export function probeNoteFullText(state: ProbeState): string {
  return state.phase === "failed" ? state.message : probeLine(state);
}

/// The long explanation behind a failed probe, for the collapsible block
/// under the one-line note (#22/#23).
///
/// `SessionError::ProxyTunnel`'s `Display` is `{message}\n{hint}`: the
/// observation fits the row, and the hint is the part that says what to check
/// and in what order. Before this the hint existed only in the row's
/// accessible description, so a sighted user saw a truncated sentence and
/// never the one piece of advice that makes a proxy failure actionable.
///
/// Returns `""` for a one-paragraph message — a direct dial failure, a
/// success, or the idle/testing states — so the block is rendered only when
/// the kernel actually wrote an explanation.
export function probeHint(state: ProbeState): string {
  if (state.phase !== "failed") return "";
  const cut = state.message.search(/\r\n|\r|\n/);
  return cut === -1 ? "" : state.message.slice(cut).trim();
}

/// Whether the protocol the peer negotiated is a reply9842 tunnel.
///
/// A TLS handshake that completed with a **different** ALPN is a real
/// finding, not a failure of the probe: the address answers, but it is not
/// this tunnel (the Go `ProbeRoute`'s 「对面的地址是 …，不是 reply9842 的隧道
/// 服务端」 case). `probeLine` prints the raw name so a reader can tell those
/// apart without a legend.
export function probeIsTunnel(state: ProbeState): boolean {
  return state.phase === "ok" && state.protocol === "reply9842/3";
}

/// The kernel's configuration as one line per route, for the 内核配置 row:
/// `Rust 28444 → 118.26.39.57:28444 (magpie.aiweb.xin)`.
///
/// A **disabled** route is marked `（停用）` so the line states what the kernel
/// may dial instead of listing a route it will never select, and no route is
/// `（未配置）`: a configuration with no routes cannot start, so that case is
/// an absence of the kernel, reported by the caller's own 实际监听 row.
export function activeRouteLine(rows: ActiveRouteReading[]): string {
  if (rows.length === 0) return "（内核没有线路）";
  return rows
    .map((row) => {
      const sni = row.serverName === null || row.serverName === "" ? "" : ` (${row.serverName})`;
      const state = row.enabled ? "" : "（停用）";
      return `${row.id} → ${row.server}${sni}${state}`;
    })
    .join(" · ");
}

/// One route as the kernel holds it (`Listener.activeRoutes`), the shape the
/// 内核配置 row and the tests read.
export type ActiveRouteReading = {
  id: string;
  server: string;
  serverName?: string | null;
  proxy?: string | null;
  insecure: boolean;
  enabled: boolean;
};

// ---------------------------------------------------------------------------
// 健康卡：成功 / 失败，粗颗粒度在卡面，细颗粒度在 hover
// ---------------------------------------------------------------------------

/// # What this card may and may not count
///
/// The Owner's ruling (2026-12-09): 「A 算成功，属于是重试之后成功」 —
/// a replay hit is a success (the request eventually got its answer), and a
/// replay **reject** is not a failure either (the plugin stepped aside and the
/// request went upstream; its own outcome is counted separately).
///
/// The health card is built **only** from the client-side counters this GUI
/// already has (`Listener.requestsStarted` / `requestsCompleted` /
/// `requestsFailed` and the 50-entry `RecordView` ring). There is deliberately
/// no channel to the server's snapshot: the health listener is single-route,
/// and a GUI that fetched `server-stats.json` would need a second route it
/// is not allowed to have.
///
/// That bounds what the card can honestly say, and the difference matters:
///
///  * **成功** — `requestsCompleted`, the kernel's own count of responses that
///    fully arrived. Replay hits are already inside it and are counted as the
///    success they are, per the Owner's framing. Since
///    `ResponseEncoding::Replay` landed the client *can* also recognise them:
///    the replayed head declares it, `pipeline.rs` records it as `"replay"`,
///    and `healthTotals` counts those over the ring. That is a refinement on
///    top of 成功, not a reclassification of it.
///  * **失败** — `requestsFailed`. These are **transport-run** failures: no
///    complete response arrived (a dial that never reached the server, a
///    tunnel that broke mid-stream, `downstream gone`). An upstream 4xx/5xx
///    is **not** here: the client received a complete response with that
///    status, so the kernel emits `Completed` and it counts as a success. That
///    is the same rule the server's own `failure_cause` uses (2xx vs the rest),
///    applied from the only side this GUI can see.
///
/// So the server's `failed_4xx` / `failed_5xx` / `failed_transport` /
/// `failed_other` buckets **cannot** be reconstructed on this side, and this
/// card does not pretend to: it reports 失败 as one coarse number and
/// classifies it by the kernel's own failure text (`Record::err`), which is
/// the evidence the panel actually holds. The four client-visible causes are
/// the ones `pipeline.rs` produces, and a test pins each against its real
/// string rather than a guess:

/// Which coarse cause a client-side failure belongs to.
///
/// The four causes partition the failures this GUI can see, so their counts
/// sum to 失败 by construction (`healthTotals` increments both in one place).
/// The names follow the server's vocabulary where the meaning is the same
/// (`transport`), and are deliberately *not* `4xx`/`5xx`: a client failure
/// never carries an upstream status, and a bucket named `5xx` here would claim
/// knowledge this side does not have.
export type FailureCause = "transport" | "route" | "downstream" | "other";

/// The order the card and the tooltip print causes in: transport first
/// because it is the most common real-world failure (a dial that died), then
/// the cause that says the *configuration* is wrong, then the local one.
export const FAILURE_CAUSES: FailureCause[] = ["transport", "route", "downstream", "other"];

/// What each cause is called on screen, in user language.
///
/// `连接` rather than 传输: a reader asking "why did it fail" thinks in terms
/// of the line, not of the transport layer, and 传输 is already the word the
/// footer uses for `TCP`/`QUIC`. `配置` rather than 线路 for the `route`
/// bucket: a *dead* route produces transport errors, so the only failures in
/// that bucket are configuration refusals (`is not configured`, every route
/// excluded) — naming it 线路 would invite exactly the wrong diagnosis.
export const FAILURE_CAUSE_LABELS: Record<FailureCause, string> = {
  transport: "连接",
  route: "配置",
  downstream: "下游",
  other: "其它",
};

/// `Record::err` → coarse cause, from the kernel's own strings.
///
/// # Why the text, not a status
///
/// A client-side `Failed` record always carries `status: 502` (`pipeline.rs`
/// `fail`/`abort`), so the status says nothing about *why* — every failure
/// would land in one bucket. The kernel writes the reason into
/// `Record::err` (`SessionErrorExt::summary`, `SessionError`'s `Display`), and
/// that text is the only per-cause evidence on this side of the tunnel. The
/// mapping below is therefore written against the strings the kernel can
/// actually produce, each cited:
///
///  * `transport` — the tunnel or the route never delivered a complete
///    response: IO/TLS/dial errors (`tls handshake eof`, …), phase timeouts
///    (`timeout while waiting for dial`), a remote `ERROR` frame that ended
///    the response, `connection closed by peer`, `session is unusable: …`,
///    `no route could complete the request`, `tunnel exchange failed`, and
///    the **proxy path in every shape** (#23): a proxy that is not running
///    (`TCP connect to the proxy … failed`), the proxy's own `407`/`403`
///    answer, a resolver miss on the proxy route, a SOCKS5 refusal, and the
///    post-`CONNECT` handshake failure (`proxy CONNECT to … succeeded, but
///    no TLS handshake followed`).
///  * `route` — the *configuration* refused before a dial:
///    `route \`x\` is not configured`, `every route was excluded for this
///    request` (`RoutePolicy::pick`), `route pool index out of range`, the
///    two deterministic handshake answers (`authentication failed`,
///    `unsupported feature: …`), and a proxy URL this build cannot use
///    (`invalid transport configuration: proxy URL …`, `proxy authentication
///    is not implemented yet`) — the user typed something the parser rejects,
///    so the fix is in 设置. The kernel now wraps that refusal as
///    `SessionError::Proxy`, so its text starts `proxy error:`; the bucket is
///    decided by the sentence **inside**, not by the prefix (see the order
///    note below).
///  * `downstream` — the local HTTP client vanished (`downstream gone`);
///    a fault of the caller, not of the tunnel.
///  * `other` — anything else: an empty `err` (the kernel always fills one, so
///    this is a bug, not a state) or a string this build does not know. It is
///    counted, never dropped, so the four buckets still sum to 失败.
///
/// # Order matters, and the test is why
///
/// `session is unusable: route pool has no dial parameters` contains the
/// substring `route pool`, so a broad `includes("route pool")` in the
/// configuration branch would swallow it and report a *config* fault for what
/// is really an unusable session. The configuration branch therefore matches
/// whole phrases that only a configuration refusal produces, and the
/// transport branch matches the `session is unusable:` wrapper — a test pins
/// both strings so a reordering cannot silently re-bucket a failure.
///
/// A second ordering constraint comes from #23: the proxy-URL refusal is the
/// one **configuration** answer that arrives with the `proxy error:` prefix,
/// so its phrase test must sit *before* the prefix test. Moving it below
/// (where it used to live) makes `proxy error: invalid transport
/// configuration: …` read as 连接 — blaming the network for a typo in 设置.
/// `a client failure is bucketed by the kernel's own error text` pins it.
export function failureCause(err: string): FailureCause {
  const text = err.trim().toLowerCase();
  if (text === "") return "other";
  if (text === "downstream gone") return "downstream";
  // The configuration answers that can also arrive with a `proxy error:`
  // wrapper. A proxy URL the parser rejects is a field the user typed, so the
  // fix is in 设置 and the bucket is 配置 — even though the kernel now reports
  // it as `SessionError::Proxy` (a proxy-route configuration fault, not a
  // session protocol event, #23). This test therefore comes **before** the
  // prefix rule below: the prefix alone would file it under 连接, which would
  // blame the network for a typo.
  if (
    text.includes("invalid transport configuration") ||
    text.includes("proxy authentication is not implemented")
  ) {
    return "route";
  }
  // Every proxy-path failure, told by its own prefix. It is a transport
  // failure of the chosen path, never a configuration refusal and never 其它:
  // the rule is explicit because a proxy message contains no `tls`/`timeout`
  // word (CONNECT happens before TLS), so the later branches only matched it
  // by accident (`timed out after`, if at all).
  //
  // #23 widened this from "the CONNECT exchange" to "the proxy path": a
  // refused proxy socket (`TCP connect to the proxy … failed`), the proxy's
  // `407`/`403` answer, the proxy's or the target's DNS miss and the SOCKS5
  // refusal all arrive with this prefix, and all of them are 连接 — the line
  // could not carry the request.
  if (text.startsWith("proxy connect") || text.startsWith("proxy error")) {
    return "transport";
  }
  // Configuration refusals. Each is a whole phrase the policy or the handshake
  // writes; none of them is a substring of a transport message. (Before this,
  // `route pool` alone matched `session is unusable: route pool has no dial
  // parameters` and mis-filed a broken session as a bad configuration.)
  if (
    text.includes("is not configured") ||
    text.includes("every route was excluded") ||
    text.includes("route pool index out of range") ||
    // Handshake refusals are deterministic configuration answers, not a
    // transient transport fault: the token is wrong or the server does not
    // speak a feature this client asked for. Retrying changes nothing.
    text.includes("authentication failed") ||
    text.includes("unsupported feature")
  ) {
    return "route";
  // Everything the tunnel did wrong. These are the shapes the session layer
  // produces: an IO/TLS/dial error, a phase timeout, a remote ERROR frame, a
  // closed or unusable session (its `Unusable` wrapper included), and the two
  // catches the pipeline adds when no route completed.
  }
  if (
    text.includes("timeout while waiting") ||
    text.includes("timed out after") ||
    text.includes("remote error") ||
    text.includes("connection closed") ||
    text.includes("session is unusable") ||
    // `SessionError::Unusable("route pool is closed")` is the kernel having
    // stopped, not a bad configuration: the dial never happened. Filing it as
    // a transport failure is what a reader would expect from 连接.
    text.includes("route pool is closed") ||
    text.includes("tls") ||
    // An ALPN mismatch is a completed TLS handshake that negotiated another
    // protocol (the shipped `Go 28443` route's `No ALPN negotiated`): the
    // address answers, but not this tunnel. A transport fact, not a
    // configuration field — and before #23 it fell through to 其它, which is
    // exactly the bucket this rule exists to keep empty (#23).
    text.includes("alpn") ||
    text.includes("dns lookup") ||
    text.includes("no route could complete") ||
    text.includes("tunnel exchange failed")
  ) {
    return "transport";
  }
  return "other";
}

/// The health card's coarse numbers, from the kernel's own counters.
///
/// `started` is what the card calls 承载: one per request however many routes
/// it tried, so a failover is still one request. The invariant this type
/// exists to state is `ok + failed <= started` — a request still in flight is
/// in neither, which is why the card can say 成功 and 失败 without their sum
/// having to equal 承载.
export type HealthTotals = {
  /// Requests the kernel started (`requestsStarted`).
  started: number;
  /// Requests that delivered a complete response (`requestsCompleted`) —
  /// replay hits included, because they are completions.
  ok: number;
  /// Requests that ended without a complete response (`requestsFailed`).
  failed: number;
  /// The failures this client can classify, by coarse cause.
  causes: Record<FailureCause, number>;
  /// Responses the server served from its idempotency region, **counted over
  /// the ring only** — not over the run.
  ///
  /// This is a measured number since `ResponseEncoding::Replay` exists:
  /// `pipeline.rs` writes `"replay"` into `Record::response_encoding` for a
  /// replayed head, and the native bridge passes it through unchanged. It is
  /// deliberately scoped to the ring: the kernel's cumulative counters have no
  /// replay field, so a run-wide total would have to be invented. `ring` is
  /// carried alongside so the tooltip can say which window the count covers.
  replay: number;
  /// How many records the ring actually holds (0–50).
  ///
  /// The denominator of `replay`, and what separates "no replays observed"
  /// from "unknown": with `ring === 0` nothing has been measured yet.
  ring: number;
};

/// Builds [`HealthTotals`] from the run's counters and the record ring.
///
/// # Why the counters *and* the ring
///
/// The totals (`ok`/`failed`) are cumulative and never decay, so they are the
/// truthful headline. The ring is only the last 50 outcomes — it is the
/// **cause** evidence, and the tooltip must say so rather than present an
/// old run as if it were the whole story. `causes` therefore describes the
/// ring, not the run, and the card's tooltip prints both counts so a reader
/// can see when the two disagree (`近 50 条` against 失败's total).
///
/// `failed` is recomputed from the ring only for the causes; the total comes
/// from the counter. A ring that holds more failures than the counter would
/// mean records leaked between runs, which the kernel's own `emit` cannot do.
export function healthTotals(
  started: number,
  ok: number,
  failed: number,
  records: RecordView[],
): HealthTotals {
  const causes: Record<FailureCause, number> = {
    transport: 0,
    route: 0,
    downstream: 0,
    other: 0,
  };
  let replay = 0;
  for (const record of records) {
    // A replayed response is a *completed* request whose head says `replay`.
    // Counting only `ok` keeps a failure out of the replay tally: the
    // encoding describes the response, and a request that produced no complete
    // response has none.
    if (record.ok && record.responseEncoding === "replay") replay += 1;
    if (record.ok) continue;
    causes[failureCause(record.err)] += 1;
  }
  return {
    started: Math.max(0, Math.trunc(started)),
    ok: Math.max(0, Math.trunc(ok)),
    failed: Math.max(0, Math.trunc(failed)),
    causes,
    replay,
    ring: records.length,
  };
}

/// The card's headline: 成功 / 失败 / 承载, in that order.
///
/// # The zero states
///
/// A day with no replay hit is normal (measured: 312 resumes in 163,872
/// requests = 0.19%), so nothing here is a percentage. A run with **no
/// request yet** is not "0% success" either — it is a card that has not
/// started counting, and `healthHeadline` says so in words:
///
/// ```text
/// 还没有请求           (nothing ran yet)
/// 成功 N               (nothing failed)
/// 成功 N · 失败 M       (some failed)
/// ```
///
/// 承载 is **not** in this line: it is the card's own label before the number
/// (see the card's layout), because a reader comparing it with `N + M` would
/// otherwise have to work out why a request still in flight makes them differ.
///
/// The 失败 term is **omitted while zero**, for the same reason the footer
/// omits it: a permanent `失败 0` trains a reader to ignore the field, and the
/// day it stops being zero is the day they have stopped looking. The tooltip
/// prints it unconditionally, because a reader who hovered asked for detail.
export function healthHeadline(totals: HealthTotals): string {
  if (totals.started === 0 && totals.ok === 0 && totals.failed === 0) {
    return "还没有请求";
  }
  const words = [`成功 ${grouped(totals.ok)}`];
  if (totals.failed > 0) words.push(`失败 ${grouped(totals.failed)}`);
  return words.join(" · ");
}

/// How many of the run's failures the record ring could classify.
///
/// `causes` is summed over the ring (at most 50 outcomes), while `failed` is
/// the kernel's cumulative counter. They agree only when every failed request
/// still sits in the ring. Every line that prints a cause therefore has to say
/// which scope it describes, and this function is the one place that decides
/// whether it covers the total.
export function classifiedFailures(totals: HealthTotals): number {
  return FAILURE_CAUSES.reduce((sum, cause) => sum + totals.causes[cause], 0);
}

/// The card's second line: what the failures are, in coarse form, or what a
/// healthy run means.
///
/// # The scope is part of the sentence, not a footnote
///
/// A cause comes from `Record::err` on a record in the ring, and the ring
/// keeps 50 outcomes. Printing `连接 3 · 配置 1` under `失败 12` would invite a
/// reader to add the parts and find they do not equal the whole. So the four
/// states say their own scope:
///
/// ```text
/// 还没有请求   →  等第一个请求经过本地代理        (nothing to judge)
/// 失败 0       →  全部到达                        (healthy, no cause to list)
/// 全部可归类   →  连接 3 · 配置 1                  (the ring holds every failure)
/// 部分可归类   →  连接 3 · 配置 1（其余 9 次更早）  (the rest fell out of the ring)
/// 无一可归类   →  12 次失败都不在最近 50 条内
/// ```
///
/// `全部到达` rather than `0 失败`: the card already says 失败 only when it
/// is non-zero, and a line repeating "failure is zero" in the failure slot
/// would make the healthy case read like a category with no entries.
export function healthCausesLine(totals: HealthTotals): string {
  if (totals.started === 0 && totals.ok === 0 && totals.failed === 0) {
    return "等第一个请求经过本地代理";
  }
  if (totals.failed === 0) return "全部到达";
  const classified = classifiedFailures(totals);
  if (classified === 0) {
    return `${grouped(totals.failed)} 次失败都不在最近 50 条内`;
  }
  // Biggest first: the cause with the most failures is the one to fix. Ties
  // keep `FAILURE_CAUSES`' order, so the line is stable across renders.
  const byCount = [...FAILURE_CAUSES].sort((a, b) => totals.causes[b] - totals.causes[a]);
  const parts: string[] = [];
  for (const cause of byCount) {
    const count = totals.causes[cause];
    if (count > 0) parts.push(`${FAILURE_CAUSE_LABELS[cause]} ${grouped(count)}`);
  }
  const older = totals.failed - classified;
  if (older > 0) parts.push(`其余 ${grouped(older)} 次更早`);
  return parts.join(" · ");
}

/// The tooltip's fine detail, one string per line.
///
/// The Owner asked for coarse buckets on the card and fine detail under the
/// pointer, so everything this side can say at a finer grain is here and
/// nowhere else. What it can say — and, importantly, what it cannot:
///
/// ```text
/// 成功 1,204（含重放）          成功 is complete; a replay is inside it
/// 失败 0                        the run's cumulative failure counter
/// 承载 1,204                    one per request, failovers included
/// 到达率 100%                   ok / (ok + failed); omitted with no outcome
/// 最近 50 条中的失败：连接 2 · 下游 1   the ring's causes, the per-cause evidence
/// 重放命中 3（最近 50 条中）      measured, over the ring
/// 重放命中 0（最近 12 条中）      zero *observed* over 12 records, not unknown
/// 重放命中未观测（本端尚无记录）· 拒放未知   no records yet: genuinely unknown
/// ```
///
/// # The replay line, and the three states it must keep apart
///
/// Before `ResponseEncoding::Replay` existed the wire carried no replay
/// signal, so the honest line was 「重放命中未知」. That is no longer the
/// only option: `pipeline.rs` records `"replay"` for a replayed head and the
/// native bridge forwards the string, so the ring **does** count hits.
///
/// The distinction the old line protected still applies, and the new line
/// keeps it:
///
///  * **a count** — the ring holds records and some are replays: `重放命中 N`;
///  * **an observed zero** — the ring holds records and none is a replay:
///    `重放命中 0`, qualified with how many records were actually looked at,
///    so the reader can tell a zero over 3 records from one over 50;
///  * **unknown** — the ring is empty, so nothing was measured: printing
///    `重放 0` here would be exactly the fabricated claim the original test
///    existed to prevent.
///
/// 拒放 (replay **rejects**) stays unknown in every state: a rejected entry
/// is a decision the server makes *before* answering, so the response the
/// client eventually receives is a normal upstream one with no marker. There
/// is no wire signal for it, and `HealthTotals` has no field for it.
export function healthTooltipLines(totals: HealthTotals): string[] {
  const lines: string[] = [`成功 ${grouped(totals.ok)}（含重放）`, `失败 ${grouped(totals.failed)}`];
  lines.push(`承载 ${grouped(totals.started)}`);
  // 到达率 only with an outcome: a rate over zero is not 0%, it is undefined,
  // and printing `0%` would say every request failed on a card that has seen
  // none. This is the same rule `successRate` uses (`null`, not `0`).
  //
  // It is called 到达率, not 完成率, because the volume card's retention line
  // already prints 完成率 — but over a *different* denominator (`ok / ring
  // size`, which counts requests that fell out of the ring as incomplete).
  // Two numbers with one label and two meanings is exactly the untrustworthy
  // panel this card exists to avoid, so this one names its own scope:
  // 到达率 = `ok / (ok + failed)`, i.e. "of the requests that reached an
  // outcome, how many arrived whole".
  const outcomes = totals.ok + totals.failed;
  if (outcomes > 0) {
    const percent = Math.floor((totals.ok / outcomes) * 1000) / 10;
    lines.push(`到达率 ${percent}%`);
  }
  const classified = classifiedFailures(totals);
  if (classified > 0) {
    const parts: string[] = [];
    for (const cause of FAILURE_CAUSES) {
      const count = totals.causes[cause];
      if (count > 0) parts.push(`${FAILURE_CAUSE_LABELS[cause]} ${grouped(count)}`);
    }
    lines.push(`最近 50 条中的失败：${parts.join(" · ")}`);
  }
  // The replay line: a measured count when the ring holds records, and an
  // explicit "not observed" when it does not. See the function's doc for why
  // the empty-ring case must not print `0`. 拒放 stays unknown in every state
  // for the reason stated there: a refusal leaves no marker on the wire.
  if (totals.ring > 0) {
    lines.push(`重放命中 ${grouped(totals.replay)}（最近 ${grouped(totals.ring)} 条中）`);
  } else {
    lines.push("重放命中未观测（本端尚无记录）· 拒放未知（本端看不到服务端计数器）");
  }
  return lines;
}
