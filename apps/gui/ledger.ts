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
///   * the window is the **last hour**, matching the hero's `最近一小时`;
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
/// `最近一小时` scale totals. Not configurable here — one window means the
/// chart and the headline can never describe different spans.
export const VOLUME_WINDOW_MS = 60 * 60 * 1000;

/// One time slot of the volume chart: the real bytes that landed in it.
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
  /// Completed requests' `msTotal` sum; `count` with a sample is what
  /// `hasLatencySample` reads.
  msTotal: number;
  /// Completed requests whose `msTotal` is a real measurement (> 0). The
  /// latency reading divides by this, never by `count`: a request that
  /// reported 0 ms did not measure anything.
  msSamples: number;
};

/// Cuts the record ring into `VOLUME_BUCKETS` slots of `VOLUME_WINDOW_MS`,
/// newest slot last, from the records' own `timeMs`.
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
/// is capped at 50 entries anyway, so the honest reading is "this hour".
///
/// `now` is passed in rather than read here, so a test can pin the window
/// and the screen can pass the same instant it shows in the footer.
export function bucketSeries(records: RecordView[], now: number): VolumeBucket[] {
  const buckets: VolumeBucket[] = [];
  // `width` divides a whole hour evenly (2,000 ms), so the grid and the hour
  // boundary line up exactly and no slot straddles the window's edge.
  const width = VOLUME_WINDOW_MS / VOLUME_BUCKETS;
  // The end of the slot `now` is in, on the absolute grid: a slot is only
  // complete once its width has elapsed since the epoch multiple.
  const end = (Math.floor(now / width) + 1) * width;
  const start = end - VOLUME_WINDOW_MS;
  for (let i = 0; i < VOLUME_BUCKETS; i += 1) {
    buckets.push({
      startMs: start + i * width,
      count: 0,
      upRaw: 0,
      upWire: 0,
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
/// one screen is the bug the hero card was written to avoid. The span is
/// derived from the window, never hardcoded, so text and bars describe the
/// same hour.
export function volumeSummary(buckets: VolumeBucket[], records: RecordView[], now: number): string {
  const readings = volumeReadings(buckets);
  if (!(readings.upRaw > 0)) {
    return emptyChartNote(buckets, records, now);
  }
  const saved = readings.upRaw - readings.upWire;
  const share = saved > 0 ? ` · 省下 ${((saved / readings.upRaw) * 100).toFixed(1)}%` : "";
  return `最近 1 小时：${pairText(readings.upRaw, readings.upWire)}${share} · ${readings.requests} 次请求`;
}

/// What the chart says when it has no bars. Four cases, because the next step
/// differs in all four (the Go `emptyChartNote`, `view.go:1048`):
///
///  * nothing in the ring → wait for the first request;
///  * requests in the window, but none carried a body (`GET`/`HEAD`) → say so,
///    rather than contradict the "N requests" the stream shows;
///  * volume in the window but no drawable column → say the slot is too small
///    to draw, never "no requests";
///  * volume only **outside** the hour → say the window is quiet and name when
///    the last one was: the ring still holds that history, so "waiting for the
///    first request" would read as data loss.
export function emptyChartNote(
  buckets: VolumeBucket[],
  records: RecordView[],
  _now: number,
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
    return `最近 1 小时没有请求（最近一条在 ${clockOf(latest.timeMs)}）`;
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

/// The plot's whole picture, in canvas points. Drawing reads only this, so
/// every number a test asserts is the number the canvas paints.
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
  /// The y of the byte ticks (frac 1, 0.5, 0), for the label column.
  tickYs: number[];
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

/// Lays out a plot of `width` × `height` points from the bucket series.
///
/// The rules, in the order they apply:
///
///  1. the scale spans `PLOT_TOP_INSET + PLOT_TOP_HEADROOM` to
///     `height - 1 - PLOT_BOTTOM_INSET` (Go's `newPlotScale`);
///  2. `slot = width / bucketCount` — the bucket grid is the **whole** series,
///     empty slots included, so time is linear across the chart and a quiet
///     hour does not stretch its few bars (Go's `series` is always 30 long);
///  3. `barWidth = max(slot - BAR_GAP, 1)` — 1pt is the floor that keeps 30
///     slots readable (Go's `bw := max(slot-gap, 1)`);
///  4. a bucket's column geometry is `volumeBarSegments` verbatim;
///  5. latency vertices are at the **bucket centres** (`(i + 0.5) * slot`),
///     which is the same x the bars are centred on — the Go bug this fixes was
///     the line sitting on slot boundaries, half a slot left of its own bars;
///  6. the peak of the byte scale is `volumePeak` (largest single-slot
///     `upRaw`), and the latency scale is the largest sampled mean in the
///     window, each normalised on its own.
export function volumeGeometry(
  buckets: VolumeBucket[],
  width: number,
  height: number,
): VolumeGeometry {
  const n = buckets.length;
  const plotH = Math.max(0, height - 1 - PLOT_BOTTOM_INSET - (PLOT_TOP_INSET + PLOT_TOP_HEADROOM));
  const top = PLOT_TOP_INSET + PLOT_TOP_HEADROOM;
  const base = top + plotH;
  const empty: VolumeGeometry = {
    base,
    top,
    plotH,
    columns: [],
    latencyRuns: [],
    latencyDots: [],
    tickYs: [top, plotY(0.5, top, base), base],
  };
  if (!(width > 0) || !(height > 0) || n === 0) return empty;

  const slot = width / n;
  const barWidth = Math.max(slot - BAR_GAP, 1);
  const peak = volumePeak(buckets);

  const columns: VolumeColumn[] = [];
  for (let i = 0; i < n; i += 1) {
    const bucket = buckets[i];
    if (!(bucket.upRaw > 0)) continue; // a quiet slot draws nothing at all
    const segments = volumeBarSegments(bucket.upRaw, bucket.upWire, peak, plotH);
    if (segments.bar <= 0) continue;
    columns.push({
      index: i,
      x: i * slot + (slot - barWidth) / 2,
      width: barWidth,
      bar: segments.bar,
      wire: segments.wire,
      saved: segments.saved,
    });
  }

  // The latency scale: the largest sampled mean in this window, and the same
  // second conversion entry for its points.
  let maxMs = 1;
  for (const bucket of buckets) {
    const ms = bucketLatencyMs(bucket);
    if (ms !== null && ms > maxMs) maxMs = ms;
  }
  const latencyRuns: LatencyPoint[][] = [];
  const latencyDots: LatencyPoint[] = [];
  let run: LatencyPoint[] = [];
  const flush = () => {
    if (run.length === 1) latencyDots.push(run[0]);
    else if (run.length > 1) latencyRuns.push(run);
    run = [];
  };
  for (let i = 0; i < n; i += 1) {
    const ms = bucketLatencyMs(buckets[i]);
    if (ms === null) {
      flush();
      continue;
    }
    run.push({
      x: (i + 0.5) * slot,
      y: plotY(ms / maxMs, top, base),
    });
  }
  flush();

  return {
    base,
    top,
    plotH,
    columns,
    latencyRuns,
    latencyDots,
    tickYs: [top, plotY(0.5, top, base), base],
  };
}

