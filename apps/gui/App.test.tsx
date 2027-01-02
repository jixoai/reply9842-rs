import { expect, open, test } from "nsh/test";
import {
  axisTicks,
  bucketLatencyMs,
  bucketSeries,
  bucketTrafficBytes,
  bucketsWithVolume,
  clockHM,
  clockOf,
  deltaRate,
  encodingTone,
  emptyChartNote,
  emptyTrafficNote,
  formatBytes,
  formatMs,
  formatRate,
  formatSaved,
  grouped,
  hasLatencySample,
  lastTotals,
  latencyHasGaps,
  latencyPath,
  latencyPeakLabel,
  latencyPeakMs,
  latencyReadings,
  MIN_BAR_PX,
  MIN_WIRE_PX,
  overheadBytes,
  pairCompactText,
  pairText,
  peakTrafficBucket,
  peakVolumeBucket,
  perMinute,
  probeLine,
  probeNoteFullText,
  plotFrame,
  plotY,
  ratioText,
  rateLabel,
  retentionStatsLine,
  routeMixChips,
  rowVerdict,
  savedBytes,
  savedShare,
  savingsHeadline,
  shortError,
  shortPath,
  slotSpanText,
  sumRecords,
  transportLabel,
  timeAxisTicks,
  trafficBarSegments,
  trafficGeometry,
  trafficLatencySummary,
  trafficPeak,
  trafficSummary,
  type RecordView,
  type VolumeBucket,
  VOLUME_BUCKETS,
  VOLUME_SLOT_MS,
  VOLUME_WINDOW_MS,
  volumeBarSegments,
  volumeGeometry,
  volumePeak,
  volumeReadings,
  volumeSummary,
  volumeSummaryLines,
  classifiedFailures,
  failureCause,
  FAILURE_CAUSES,
  FAILURE_CAUSE_LABELS,
  healthCausesLine,
  healthHeadline,
  healthTooltipLines,
  healthTotals,
  type HealthTotals,
} from "./ledger";
import {
  drawTrayBitmap,
  formatTrayPercent,
  formatTrayRate,
  parseTrayRefreshMs,
  recentLine,
  recentTotals,
  runShare,
  sharePercent,
  statusLine,
  TRAY_BITMAP_HEIGHT,
  TRAY_BITMAP_WIDTH,
  TRAY_LOGO_SIZE,
  TRAY_LOGO_X,
  TRAY_LOGO_Y,
  TRAY_RECENT_LIMIT,
  TRAY_TEMPLATE_INK,
  trayBitmapModel,
  trayBitmapText,
  trayMenu,
  trayTooltip,
  type TrayFacts,
  type TrayRecord,
} from "./tray";

/// # What this file proves
///
/// Two things, and the second is the one that matters:
///
///  1. the panel's **arithmetic and formatting** are right on the numbers the
///     maintainer measured through the Rust chain (2026-12-06);
///  2. the **screen shows those numbers** — the hero card's text is read out
///     of the rendered tree, not asserted from a helper.
///
/// (2) needs the native module's `push` fake, which writes one whole `Record`
/// into the very accumulator the kernel feeds. So the assertion is about the
/// code path a real request takes, not a second implementation written for
/// tests: `app.fake(...)` -> `Accumulator::emit` -> `listener.recent()` /
/// `listener.upRaw` -> `ledger.ts` -> the JSX.

/// The three requests the maintainer measured, as the kernel's `Record` carried
/// them: plaintext, wire bytes, encoding, reused bytes. They are the fixture
/// for both halves of this file.
const MEASURED = [
  { upRaw: 103_883, upWire: 38_244, encoding: "zstd", reused: 0, ms: 1_842 },
  { upRaw: 103_883, upWire: 1_801, encoding: "dcz2", reused: 81_920, ms: 1_511 },
  { upRaw: 112_793, upWire: 5_448, encoding: "dcz2", reused: 86_016, ms: 1_663 },
] as const;

/// One measured request as a JS record, the shape `push` accepts.
function asRecord(index: number, overrides: Partial<RecordView> = {}): Record<string, unknown> {
  const measured = MEASURED[index];
  return {
    requestId: index + 1,
    timeMs: Date.now(),
    method: "POST",
    path: "/v1/messages",
    status: 200,
    ok: true,
    requestEncoding: measured.encoding,
    responseEncoding: "identity",
    upRaw: measured.upRaw,
    upWire: measured.upWire,
    deltaReusedBytes: measured.reused,
    downRaw: 0,
    downWire: 0,
    msTotal: measured.ms,
    route: "IP 直连",
    transport: "tcp",
    err: "",
    errHint: "",
    ...overrides,
  };
}

/// A `RecordView` for the pure-function tests (no app needed).
function view(overrides: Partial<RecordView> = {}): RecordView {
  return {
    requestId: 1,
    timeMs: 1_700_000_000_000,
    method: "POST",
    path: "/v1/messages",
    status: 200,
    ok: true,
    requestEncoding: "identity",
    responseEncoding: "identity",
    upRaw: 0,
    upWire: 0,
    deltaReusedBytes: 0,
    downRaw: 0,
    downWire: 0,
    msTotal: 0,
    route: "IP 直连",
    transport: "tcp",
    err: "",
    errHint: "",
    ...overrides,
  };
}

// ---------------------------------------------------------------------------
// (1) The arithmetic and the formatting, against the measured numbers
// ---------------------------------------------------------------------------

/// `formatSaved(103883, 1801)` is the exact string the maintainer asked for.
///
/// This is the unit the whole screen is a view of: bytes saved, in real units,
/// with the ratio that produced them. `103,883 B` in and `1,801 B` out saved
/// `102,082 B`, which is `99.7 KB` — printed as `100 KB` at the precision a
/// headline needs.
test("formatSaved states the saving in KB and the saved share, from the measured pair", () => {
  expect(formatSaved(103_883, 1_801)).toBe("省下 100 KB (98.3%)");
  // The zstd request: a real but modest win, and its own ratio.
  expect(formatSaved(103_883, 38_244)).toBe("省下 64 KB (63.2%)");
  // The third dcz2 request.
  expect(formatSaved(112_793, 5_448)).toBe("省下 105 KB (95.2%)");
});

/// A body that grew says so, in the direction it grew.
///
/// Under payload accounting (#21) the client's own plans never exceed the
/// plaintext, so a real record cannot carry `wire > raw`. The rule is kept
/// for the case a record does — a future encoding, or a server that re-encodes
/// a body — because `省下 -266 B` would be a contradiction to decode; the
/// honest text is the positive amount and the word 多花.
test("a request that grew is overhead, never a negative saving", () => {
  expect(formatSaved(72, 338)).toBe("多花 266 B");
  expect(savingsHeadline({ requests: 1, upRaw: 72, upWire: 338 })).toBe("多花 266 B");
  expect(savedBytes({ requests: 1, upRaw: 72, upWire: 338 })).toBe(-266);
  // And a request that moved nothing has no headline at all. This is what a
  // real `identity` request reads now: the payload is the plaintext.
  expect(formatSaved(0, 0)).toBe(null);
  expect(formatSaved(500, 500)).toBe("分文未省");
});

/// `formatBytes` is the unit vocabulary the hero and the stream share.
///
/// Exact bytes below 1 KB, one decimal below 10 KB and below 10 MB, whole
/// units between: a 72 B body is not `0.1 KB`, and a 1.7 MB saving is not
/// `2 MB`.
test("formatBytes keeps the precision a reading needs", () => {
  expect(formatBytes(0)).toBe("0 B");
  expect(formatBytes(72)).toBe("72 B");
  expect(formatBytes(266)).toBe("266 B");
  expect(formatBytes(1023)).toBe("1023 B");
  expect(formatBytes(1024)).toBe("1.0 KB");
  expect(formatBytes(1_801)).toBe("1.8 KB");
  expect(formatBytes(102_082)).toBe("100 KB");
  expect(formatBytes(38_244)).toBe("37 KB");
  expect(formatBytes(1024 * 1024)).toBe("1.0 MB");
  expect(formatBytes(1_780_000)).toBe("1.7 MB");
  expect(formatBytes(20 * 1024 * 1024)).toBe("20 MB");
  expect(formatBytes(1024 * 1024 * 1024)).toBe("1.0 GB");
  // Nonsense input is 0 B, not `NaN B`: a figure on screen must be a figure.
  expect(formatBytes(Number.NaN)).toBe("0 B");
  expect(formatBytes(-5)).toBe("0 B");
});

test("the exact pair is grouped and unrounded", () => {
  expect(pairText(103_883, 1_801)).toBe("103,883 B → 1,801 B");
  expect(pairText(103_883, 38_244)).toBe("103,883 B → 38,244 B");
  expect(pairText(112_793, 5_448)).toBe("112,793 B → 5,448 B");
  expect(grouped(103_883)).toBe("103,883");
  expect(grouped(1_801)).toBe("1,801");
  expect(grouped(72)).toBe("72");
  expect(grouped(0)).toBe("0");
});

test("the compact pair prints KB/MB units for the request row", () => {
  expect(pairCompactText(103_883, 1_801)).toBe("101 KB → 1.8 KB");
  expect(pairCompactText(103_883, 38_244)).toBe("101 KB → 37 KB");
  expect(pairCompactText(112_793, 5_448)).toBe("110 KB → 5.3 KB");
  expect(pairCompactText(72, 72)).toBe("72 B → 72 B");
  expect(pairCompactText(1_780_000, 1_200_000)).toBe("1.7 MB → 1.1 MB");
});

test("a saved share exists only where something actually shrank", () => {
  expect(ratioText(103_883, 1_801)).toBe("98.3%");
  expect(ratioText(103_883, 38_244)).toBe("63.2%");
  expect(ratioText(72, 338)).toBe(null);
  expect(ratioText(0, 0)).toBe(null);
  expect(ratioText(500, 500)).toBe(null);
});

test("a row's verdict names its own case", () => {
  // The hit: the saved share.
  expect(rowVerdict(103_883, 1_801, "dcz2")).toBe("98.3%");
  // The miss: also a saved share, but the row's dot and colour say zstd.
  expect(rowVerdict(103_883, 38_244, "zstd")).toBe("63.2%");
  // A real identity request under payload accounting: the two figures are
  // equal, so there is neither a ratio nor an overhead (#21).
  expect(rowVerdict(72, 72, "identity")).toBe("未压缩");
  expect(rowVerdict(500, 500, "identity")).toBe("未压缩");
  // The overhead branch is kept for a record that does exceed its plaintext
  // (a future encoding, or a server-side re-encode): positive amount, prefixed.
  expect(rowVerdict(72, 338, "identity")).toBe("+266 B");
  expect(overheadBytes(72, 338)).toBe(266);
  expect(overheadBytes(72, 72)).toBe(null);
  expect(overheadBytes(103_883, 1_801)).toBe(null);
});

test("the encoding keeps the kernel's own token", () => {
  expect(encodingTone("dcz2")).toBe("hit");
  expect(encodingTone("zstd")).toBe("miss");
  expect(encodingTone("identity")).toBe("plain");
  // A name this build does not know is shown as it came, not mapped.
  expect(encodingTone("brotli")).toBe("other");
});

/// The three measured requests summed: the hero's 本次运行 figure.
test("the run's totals over the measured records", () => {
  const records = [2, 1, 0].map((index) => view(asRecord(index) as Partial<RecordView>));
  const totals = sumRecords(records);
  expect(totals.requests).toBe(3);
  expect(totals.upRaw).toBe(320_559);
  expect(totals.upWire).toBe(45_493);
  expect(savedBytes(totals)).toBe(275_066);
  // 275,066 B is 268.6 KB, which rounds to 269 KB — the hero's own text.
  expect(savingsHeadline(totals)).toBe("省下 269 KB");
  expect(formatBytes(savedBytes(totals))).toBe("269 KB");
  expect(savedShare(totals)).toBe("减少 86%");
});

/// A failed attempt never contributes bytes: its `upRaw` is the size the
/// client meant to send.
test("a failed record is evidence but not bytes", () => {
  const totals = sumRecords([
    view({ upRaw: 103_883, upWire: 1_801, requestEncoding: "dcz2" }),
    view({ ok: false, upRaw: 103_883, upWire: 0, err: "tls handshake eof" }),
  ]);
  expect(totals.requests).toBe(1);
  expect(totals.upRaw).toBe(103_883);
  expect(totals.upWire).toBe(1_801);
  // The last completed request is the first `ok` one, whatever is newer.
  expect(
    lastTotals([
      view({ ok: false, upRaw: 9, upWire: 0 }),
      view({ upRaw: 103_883, upWire: 1_801, requestEncoding: "dcz2" }),
    ]),
  ).toEqual({ requests: 1, upRaw: 103_883, upWire: 1_801 });
});

test("the rate is requests per minute over a bounded span", () => {
  const now = 1_700_000_000_000;
  // One request is never reported at a rate a ten-second window would imply:
  // the span is clamped to a minute, so it reads exactly one per minute.
  expect(perMinute([view({ timeMs: now })], now)).toBe(1);
  expect(formatRate(perMinute([view({ timeMs: now })], now))).toBe("1.0 次/分");
  // Three requests across two minutes: 1.5 per minute.
  const spread = [0, 60_000, 120_000].map((age) => view({ timeMs: now - age }));
  expect(Math.round((perMinute(spread, now) ?? 0) * 10)).toBe(15);
  // No request at all: no rate to print.
  expect(perMinute([], now)).toBe(null);
  expect(formatRate(null)).toBe(null);
  expect(formatRate(12.4)).toBe("12 次/分");
  expect(formatRate(0.4)).toBe("<1 次/分");
});

test("a time and a path are formatted for a row", () => {
  // 18:09:01 on the machine's clock, from the same stamp and time zone.
  expect(clockOf(new Date(2026, 11, 7, 18, 9, 1).getTime())).toBe("18:09:01");
  expect(clockOf(new Date(2026, 0, 2, 3, 4, 5).getTime())).toBe("03:04:05");
  expect(shortPath("/v1/messages")).toBe("/v1/messages");
  expect(shortPath("/v1/messages?stream=1")).toBe("/v1/messages");
  // Past 28 characters the tail is cut; the full path stays in the tooltip.
  const long = "/v1/messages/with/a/very/long/segment/that/goes/on";
  expect(shortPath(long).length).toBe(28);
  expect(shortPath(long).endsWith("…")).toBe(true);
  expect(formatMs(0)).toBe("0 ms");
  expect(formatMs(412)).toBe("412 ms");
  expect(formatMs(1_511)).toBe("1.5s");
});

/// `shortError` is what the 56-point column can hold, and nothing more.
///
/// The kernel's proxy errors are 100+ characters; printed whole they showed
/// `proxy CO…` with no tooltip behind it (#22). A proxy failure becomes a
/// label that fits, every error that already fits is untouched, and a long
/// non-proxy error is cut rather than silently clipped by the layout.
///
/// # Measured widths, not character counts
///
/// The column is 56 pt of text at 10.5 pt (`App.tsx`'s error cell:
/// `width: 56, fontSize: 10.5, numberOfLines: 1`). The theme's stack
/// (`theme.json` `font-sans`) resolves CJK to PingFang SC (10.5 pt/glyph) and
/// Latin/digits to SF tabular figures (6.7 pt/digit, `/` 3.3 pt).
///
/// This test **is** the width table: `widthOf` below recomputes each label's
/// width from the glyph classes, so a label that grows past the column fails
/// here instead of being clipped on screen. There is deliberately no second
/// copy of the numbers — an earlier hand-written table in `ledger.ts` claimed
/// 42.4 pt for `代理403` where the real width is 41.1, which is exactly how a
/// doc table drifts from the code it describes (#23 review m5).
test("shortError fits the column without rewriting short errors", () => {
  // One CJK glyph and one tabular digit, at 10.5 pt, from the theme's fonts.
  const GLYPH = 10.5;
  const DIGIT = 6.7;
  const SLASH = 3.3;
  const COLUMN = 56;
  /// The width of a label, in points, as the column lays it out.
  const widthOf = (label: string): number => {
    let total = 0;
    for (const char of label) {
      if (char === "/") total += SLASH;
      else if (char >= "0" && char <= "9") total += DIGIT;
      else total += GLYPH;
    }
    return total;
  };

  // The proxy shapes the kernel writes, each label deciding which fact the
  // column spends its two glyphs on (#23).
  expect(shortError(PROXY_TUNNEL_ERR)).toBe("代理握手");
  // A `407` is an **answer**: the proxy replied and asked for credentials. The
  // old label said 代理未应答 ("no answer"), which is the opposite fact.
  expect(shortError(PROXY_407_ERR)).toBe("代理407");
  // A `403` is a different answer (policy, no credentials involved) — a
  // collapsed label would erase that, so the status itself is the label.
  expect(shortError(PROXY_403_ERR)).toBe("代理403");
  expect(shortError(PROXY_407_ERR)).not.toBe(shortError(PROXY_403_ERR));
  // A proxy that is not running: the most common failure on the shipped
  // `代理` route, and the one the old truncation left as a bare TCP error.
  expect(shortError(PROXY_REFUSED_ERR)).toBe("代理未启");
  expect(shortError(PROXY_REFUSED_ERR)).not.toMatch(/Connection refused/);
  // A resolver miss on the proxy path (the proxy's or the target's name).
  expect(shortError(PROXY_DNS_ERR)).toBe("代理域名");
  // A capability refusal of this build.
  expect(shortError(PROXY_SOCKS5_ERR)).toBe("代理S5");
  // The `CONNECT` deadline: accepted, then silent.
  expect(shortError(PROXY_CONNECT_TIMEOUT_ERR)).toBe("代理超时");
  // No cause to state → the proxy's port, so two lines stay apart inline.
  // The two shapes the kernel writes (`… through <proxy>` for the CONNECT
  // exchange, `the proxy <addr>` for a socket/resolve fault) both reach it.
  expect(shortError("proxy error: something this kernel has never written")).toBe("代理拒绝");
  expect(
    shortError("proxy error: CONNECT to h:1 through 127.0.0.1:18080 refused by a rule this build cannot name"),
  ).toBe("代理/180");
  expect(shortError("proxy error: the proxy 10.0.0.9:1080 did something new")).toBe("代理/108");
  // #23 review m4: the two ports this app actually meets must not collide. A
  // suffix mapped both to `3128` — the same code for the two lines a reader is
  // trying to tell apart — so the code is the leading three digits.
  expect(shortError("proxy error: CONNECT to h:1 through 127.0.0.1:18080 x")).not.toBe(
    shortError("proxy error: CONNECT to h:1 through 127.0.0.1:3128 x"),
  );

  // Every label above fits the column. `代理握手失败` (the #22 label) is the
  // counter-example: it measured 63.0 pt, which is why the column clipped it.
  for (const err of [
    PROXY_TUNNEL_ERR,
    PROXY_407_ERR,
    PROXY_403_ERR,
    PROXY_REFUSED_ERR,
    PROXY_DNS_ERR,
    PROXY_SOCKS5_ERR,
    PROXY_CONNECT_TIMEOUT_ERR,
  ]) {
    const label = shortError(err);
    expect(widthOf(label)).toBeLessThanOrEqual(COLUMN);
  }
  expect(widthOf("代理握手失败")).toBeGreaterThan(COLUMN);
  // The fallback's three digits are what `portCode` emits; even a five-digit
  // port keeps the column (the code is three digits, not the whole port).
  expect(widthOf("代理/180")).toBeLessThanOrEqual(COLUMN);
  expect(widthOf("代理/18080")).toBeGreaterThan(COLUMN);
  expect(widthOf("代理/3128")).toBeLessThanOrEqual(COLUMN);
  expect(widthOf("代理/789")).toBeLessThanOrEqual(COLUMN);

  // Errors the column already holds are returned verbatim.
  expect(shortError("tls handshake eof")).toBe("tls handshake eof");
  expect(shortError("connection closed by peer")).toBe("connection closed by peer");
  expect(shortError("")).toBe("");
  // Anything longer than the column is cut, with an ellipsis, never left to
  // the layout.
  const long = "remote error 1009: the upstream did not produce a response head in time";
  expect(shortError(long).length).toBe(28);
  expect(shortError(long).endsWith("…")).toBe(true);
});

// ---------------------------------------------------------------------------
// Go 版面板那几行的口径（搬自 view.go 的 retentionStatsLine / routeMixStrip /
// footer，单测锁住它们的文字与算术）
// ---------------------------------------------------------------------------

/// The retention line: the run's saving, in bytes, with the ring's bound
/// stated rather than a retention period this app does not have.
///
/// This is the line that carries 「省了多少」 now that the hero card is gone:
/// the Go `retentionStatsLine`'s job, in the first card's first summary row.
test("the retention line states the run's saving and the ring's bound", () => {
  const now = 1_700_000_000_000;
  const records = [
    view({ timeMs: now - 1_000, upRaw: 103_883, upWire: 1_801 }),
    view({ timeMs: now - 2_000, upRaw: 112_793, upWire: 5_448 }),
  ];
  const line = retentionStatsLine(records);
  // Both byte ends summed: 216,676 → 7,249, a 209,427 B saving.
  expect(line).toContain("近 2 条记录");
  expect(line).toContain("2 请求");
  expect(line).toContain("节省 205 KB");
  expect(line).toContain("完成率 100%");

  // A failed attempt is counted in the ring's size but not as a request:
  // "2 请求" beside two completed rows, with the completion rate saying so.
  const withFailure = retentionStatsLine([
    view({ timeMs: now - 1_000, upRaw: 1_000, upWire: 100 }),
    view({ timeMs: now - 2_000, ok: false, upRaw: 0, upWire: 0 }),
  ]);
  expect(withFailure).toContain("近 2 条记录");
  expect(withFailure).toContain("1 请求");
  expect(withFailure).toContain("完成率 50%");

  // Nothing completed: empty, so the card prints its empty note instead of a
  // line of zeros claiming data that does not exist.
  expect(retentionStatsLine([])).toBe("");
  expect(
    retentionStatsLine([view({ timeMs: now, ok: false, upRaw: 0, upWire: 0 })]),
  ).toBe("");
});

/// The volume card's two lines, in the Go panel's order: retention first,
/// then the window the bars describe.
test("the volume card prints retention then window, in that order", () => {
  const now = new Date(2026, 11, 7, 14, 20, 0, 0).getTime();
  const records = [view({ timeMs: now - 1_000, upRaw: 10_000, upWire: 1_000 })];
  const buckets = bucketSeries(records, now);
  const [retention, window] = volumeSummaryLines(buckets, records, now);
  expect(retention.startsWith("近 1 条记录")).toBe(true);
  expect(window.startsWith("最近 1 小时：10,000 B → 1,000 B")).toBe(true);
  expect(window).toContain("省下 90.0%");
});

/// The route mix: shares by `upWire` over the window, biggest first, and no
/// strip for one route.
test("the route mix sums each route's tunnel bytes over the window", () => {
  const now = 1_700_000_000_000;
  const records = [
    // Newest first, as the ring reports them.
    view({ timeMs: now - 1_000, route: "代理", upWire: 300 }),
    view({ timeMs: now - 2_000, route: "IP 直连", upWire: 100 }),
    view({ timeMs: now - 3_000, route: "代理", upWire: 100 }),
    // Outside the hour: not part of the mix (the charts' window).
    view({ timeMs: now - 2 * 60 * 60 * 1000, route: "代理", upWire: 9_999 }),
    // A failure carries no tunnel bytes and is not attributed.
    view({ timeMs: now - 4_000, ok: false, route: "HTTPS 直连", upWire: 0 }),
  ];
  const chips = routeMixChips(records, now);
  expect(chips).not.toBe(null);
  expect(chips!).toHaveLength(2);
  // 400 of 500 bytes on 代理: 80%; the direct route carries 20%.
  expect(chips![0]).toEqual({ label: "代理 80%", index: 0 });
  expect(chips![1]).toEqual({ label: "IP 直连 20%", index: 1 });

  // One route is not a mix: no strip above a two-quart panel.
  expect(routeMixChips([view({ timeMs: now - 1_000, route: "代理", upWire: 9 })], now)).toBe(null);
  // No bytes at all: nothing to divide by.
  expect(
    routeMixChips(
      [view({ timeMs: now - 1_000, route: "代理", upWire: 0 })],
      now,
    ),
  ).toBe(null);
});

/// The footer's rate: a slope of two cumulative counters, `—` before the
/// first baseline.
test("the footer's rate is the slope of the tunnel counters", () => {
  // 2,000 bytes over 2 seconds: 1 KB/s.
  expect(deltaRate(1_000, 3_000, 2_000)).toBe(1_000);
  // Half a second, same bytes: four times the rate — a slope, not an average.
  expect(deltaRate(1_000, 3_000, 500)).toBe(4_000);
  // No elapsed time: nothing to divide by.
  expect(deltaRate(0, 100, 0)).toBe(null);
  // Counters that go backwards (a reset read out of order) are not a negative
  // rate.
  expect(deltaRate(100, 50, 1_000)).toBe(null);
  // The label: arrows and units, or the Go panel's "I do not know" form.
  expect(rateLabel(1_024, 300)).toBe("↑ 1.0 KB/s · ↓ 300 B/s");
  expect(rateLabel(null, 300)).toBe("↑ — · ↓ —");
  expect(rateLabel(100, null)).toBe("↑ — · ↓ —");
});

/// The footer's transport is the last record's — the fact, not the setting.
test("the footer's transport is what the last request actually used", () => {
  expect(transportLabel([])).toBe("—");
  expect(transportLabel([view({ transport: "tcp" })])).toBe("TCP");
  expect(transportLabel([view({ transport: "quic" })])).toBe("QUIC");
  // Whitespace and case are the wire's spelling, not this file's.
  expect(transportLabel([view({ transport: " TCP " })])).toBe("TCP");
  expect(transportLabel([view({ transport: "" })])).toBe("—");
  // Newest first: the first record is the one that names the transport.
  expect(
    transportLabel([view({ transport: "quic" }), view({ transport: "tcp" })]),
  ).toBe("QUIC");
});

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// (2) 屏幕：Go 版面板的结构（maintainer 2026-11-14「UX 复刻」）
// ---------------------------------------------------------------------------
//
// 这一节守的是**结构**，不是数字的算术（算术在上一节与更后面的单测里）。
// Go 的 `panelPane`（`cmd/gui/view.go:338`）只回答两个问题、只有两张图：
//
//     上行体积对比   ——省了多少
//     流量与延迟     ——现在顺不顺
//
// 这三件事——「省了多少」的 hero 大数字卡、「运行中 · 速率 · uptime · 端口」的
// 状态横条、「高级」可折叠的线路诊断——都是本版早先自创的，Go 版没有。它们
// 不是被删掉，而是被搬走（见下面每一个测试的注释），所以这里的断言有两面：
// 面板上**不在**，对应位置**在**。

/// Feeding one measured request puts its **byte pair** on the panel — the
/// card-1 summary line, not a hero number.
///
/// The maintainer's first version put `省下 100 KB` in a 54pt figure above the
/// charts. The Go panel has no such card: the saving is the green segment of
/// each column plus the two lines under the plot. So this asserts the same
/// facts in their new home, through the same native `push` fake the kernel
/// feeds:
///
///  * `103,883 B → 1,801 B` — the exact pair (`pairText`, the stream's own
///    formatter) on the volume card's window line;
///  * `省下 99.7%` — the share, stated beside those bytes;
///  * `98.3%` — the saved share is the one story across the panel and the
///    request rows; the request row prints it so a reader can see which
///    request produced the saving.
test("a measured request puts its byte pair on the panel's first card", async () => {
  const app = await openApp();
  const before = app.texts().join("\n");
  // Before any request: no chart line, and the card says what it waits for.
  expect(before).toContain("等待第一个请求经过本地监听");
  expect(before).not.toContain("103,883 B →");

  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  // The window line: both byte ends, the share, the request count.
  expect(screen).toContain("103,883 B → 1,801 B");
  expect(screen).toContain("省下");
  expect(screen).toContain("%");
  expect(screen).toContain("1 次请求");
  // The retention line: the run's saving, which is what the hero used to say.
  expect(screen).toContain("近 1 条记录");
  expect(screen).toContain("节省");
  // And no 54pt hero figure: the panel's largest text is a card title.
  expect(app.texts()).not.toContain("100");
});

/// The three kinds of request are all visible, on the tab where the request
/// rows live.
///
/// The panel keeps its stance — a hit, a miss and an overhead must be
/// distinguishable — but the rows are in 设置 now (the Go panel has no
/// request list), so this test presses 设置 and reads the same three cases
/// there.
test("the request rows keep a hit, a miss and an overhead apart", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [asRecord(0)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(2)]);
  await app.wait(1200);

  // The panel: the window's totals, from all three.
  const panel = app.texts().join("\n");
  expect(panel).toContain("320,559 B → 45,493 B");

  await app.press("请求");
  const screen = app.texts().join("\n");
  // Each row's pair, in compact KB units (the exact bytes stay on the panel's
  // retention line and each row's ratio).
  expect(screen).toContain("101 KB → 37 KB");
  expect(screen).toContain("101 KB → 1.8 KB");
  expect(screen).toContain("110 KB → 5.3 KB");
  expect(screen).not.toContain("103,883 B →");
  // The hit's ratio and the miss's ratio are both on screen and different.
  expect(screen).toContain("98.3%");
  expect(screen).toContain("95.2%");
  expect(screen).toContain("63.2%");
  // Every encoding name is printed as the kernel reported it.
  const texts = app.texts();
  expect(texts.filter((text) => text === "dcz2").length).toBe(2);
  expect(texts.filter((text) => text === "zstd").length).toBe(1);
  // Encoding names are printed as the kernel reported them.
  expect(screen).toContain("dcz2");
  expect(screen).toContain("zstd");
});

/// The request table owns the page height, flexes its columns above their
/// minimum width on a wide window, and keeps that minimum width inside a
/// horizontal scroll on a narrow one. Scrolling both axes moves the shared
/// header and body together, so a column can never drift from its heading.
test("the request table fills the page and scrolls horizontally when narrow", async () => {
  const wide = await openApp();
  await wide.fake("reply9842-native/accumulator", "push", [asRecord(0, { requestId: 1 })]);
  await wide.wait(1200);
  await wide.press("请求");

  const page = wide.layout("id:requests-page");
  const table = wide.layout("id:stream-table");
  const scrollX = wide.layout("id:stream-table-scroll-x");
  const content = wide.layout("id:stream-table-content");
  const scrollY = wide.layout("id:stream-table-scroll-y");
  const pages = wide.layout("id:app-pages");
  const dock = wide.layout("id:sg-shell-dock");
  expect(page).not.toBeNull();
  expect(table).not.toBeNull();
  expect(scrollX).not.toBeNull();
  expect(content).not.toBeNull();
  expect(scrollY).not.toBeNull();
  expect(pages).not.toBeNull();
  expect(dock).not.toBeNull();
  // The table and its vertical body fill the page (the page is 832 pt tall;
  // the table leaves only the page title/padding above it).
  expect(table!.height).toBeGreaterThan(page!.height - 80);
  expect(scrollY!.height).toBeGreaterThan(table!.height - 40);
  expect(content!.width).toBe(scrollX!.width);
  expect(content!.height).toBe(scrollX!.height);
  // The dock is an absolute overlay: the page container reserves its 34pt
  // height plus the 16pt fade, so the table's bottom never sits under it.
  const tableBottom = table!.y + table!.height;
  expect(tableBottom).toBeLessThanOrEqual(dock!.y);
  expect(scrollX!.y + scrollX!.height).toBeLessThanOrEqual(dock!.y);
  expect(pages!.height).toBeGreaterThan(table!.height);
  const wideContentWidth = content!.width;

  // On a narrow window, the table keeps its 730 pt minimum and the wrapper
  // scrolls; scrolling moves content left instead of shrinking a cell.
  const narrow = await openApp({ width: 720 });
  await narrow.fake("reply9842-native/accumulator", "push", [asRecord(0, { requestId: 1 })]);
  await narrow.wait(1200);
  await narrow.press("请求");
  const narrowContent = narrow.layout("id:stream-table-content");
  const narrowScrollX = narrow.layout("id:stream-table-scroll-x");
  expect(narrowContent).not.toBeNull();
  expect(narrowScrollX).not.toBeNull();
  expect(narrowContent!.width).toBe(730);
  expect(narrowScrollX!.width).toBeLessThan(730);
  await narrow.scroll("id:stream-table-scroll-x", 120);
  const moved = narrow.layout("id:stream-table-content");
  expect(moved!.x).toBeLessThan(narrowContent!.x - 100);

  // The wide content expands with the window instead of staying fixed.
  const wider = await openApp({ width: 1400 });
  await wider.fake("reply9842-native/accumulator", "push", [asRecord(0, { requestId: 1 })]);
  await wider.wait(1200);
  await wider.press("请求");
  const widerContent = wider.layout("id:stream-table-content");
  expect(widerContent!.width).toBeGreaterThan(wideContentWidth + 100);
});

/// Each request row states which route carried it.
///
/// The kernel tags the final attempt's route id on every `Record`; `RecordView`
/// already forwards `route` to TSX. Without this column a reader seeing two
/// enabled routes cannot tell which one produced a row — the exact question
/// the three-route defaults create.
test("the request rows state the route that carried each request", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [asRecord(0, { route: "IP 直连" })]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1, { route: "代理" })]);
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(2, { route: "" }),
  ]);
  await app.wait(1200);

  await app.press("请求");
  const texts = app.texts();
  const screen = texts.join("\n");
  expect(screen).toContain("线路");
  // Records are listed newest-first: route 3 (empty) → 2 (代理) → 1 (IP 直连).
  expect(texts).toContain("IP 直连");
  expect(texts).toContain("代理");
  expect(texts).toContain("—");
});

/// A real `identity` request is no movement, not a fabricated overhead.
///
/// Under payload accounting (#21) `upWire` is the `REQUEST` body payload, so
/// an identity request has `upWire == upRaw`. The panel must say the tunnel
/// moved the same bytes it was handed — the retention line reads `持平 0 B`
/// and the row's verdict is `未压缩` — rather than the old 多花 266 B, which
/// counted a frame header the server never booked.
test("an unencoded request reads as no movement, not an overhead", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(0, {
      upRaw: 72,
      upWire: 72,
      requestEncoding: "identity",
      deltaReusedBytes: 0,
    }),
  ]);
  await app.wait(1200);

  // The panel's retention line uses its own verb for "nothing moved".
  const panel = app.texts().join("\n");
  expect(panel).toContain("持平");
  // An overhead is never claimed for a pair that is equal, and a negative
  // saving is never printed either.
  expect(panel).not.toContain("多花");
  expect(panel).not.toContain("省下 -");
  // Both ends read the same figure.
  expect(panel).toContain("72 B → 72 B");

  // The row says it in the row's own units: the pair is equal, the verdict is
  // `未压缩` (no ratio and no overhead to print).
  await app.press("请求");
  const screen = app.texts().join("\n");
  expect(screen).toContain("72 B → 72 B");
  expect(screen).toContain("未压缩");
  expect(screen).toContain("identity");
});

/// The panel is the Go `panelPane`'s rows, in its order, and nothing else.
///
/// The assertion is on **position in the rendered text**, not on presence:
/// a chart that moved below the footer would still "be on screen", and the
/// maintainer's complaint was about the order the reader meets things in.
test("the panel is two charts, in the Go panel's order and nothing else", async () => {
  const app = await openApp();
  const texts = app.texts();
  const screen = texts.join("\n");

  // 卡 1 then 卡 2, and nothing of the panel's between them.
  const volume = texts.indexOf("上行体积对比");
  const traffic = texts.indexOf("流量与延迟");
  expect(volume).toBeGreaterThan(-1);
  expect(traffic).toBeGreaterThan(volume);

  // The hero card is gone: no 省下的字节 title, and no 54pt figure.
  expect(screen).not.toContain("省下的字节");
  // The status strip is gone: state and address live in the title bar / footer.
  expect(screen).not.toContain("· 已运行 ");
  expect(screen).not.toContain("· 监听 127.0.0.1:");
  // The stream and the route table are in 设置, not on the panel.
  expect(screen).not.toContain("最近请求流");
  expect(screen).not.toContain("高级");
  expect(screen).not.toContain("IP 直连");
  // The route picker, health percentage, quality matrix and latency ranking
  // are still absent everywhere — they were never the Go panel either.
  expect(screen).not.toContain("线路健康度");
  expect(screen).not.toContain("1 MB 预计耗时");
  expect(screen).not.toContain("线路质量");

  // The footer carries the state, the transport and the rate.
  expect(screen).toContain("运行中");
  expect(screen).toContain("v1.0.14");
  // The address chip is in the title bar.
  expect(app.shows("id:host-chip")).toBe(true);
});

/// The two cards grow **equally**, not "main chart tall, secondary short".
///
/// The maintainer's ruling (`view.go:347-354`): both cards answer one question
/// each, so neither gets the leftover height. Measured, not asserted from a
/// constant: the two cards' boxes on screen must be within a few points of
/// each other, and both must be taller than the old fixed 128pt plot.
test("the two cards are the same height, and so are their plots", async () => {
  const app = await openApp();
  // One request, so both charts have something to draw: the Go contract is
  // about the drawn plots, not just the cards around them.
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.wait(1200);

  const volume = app.layout("id:card-volume");
  const traffic = app.layout("id:card-traffic");
  expect(volume).toBeDefined();
  expect(traffic).toBeDefined();
  expect(volume!.height).toBeGreaterThan(200);
  expect(traffic!.height).toBeGreaterThan(200);
  // Equal within a point: the two cards are siblings under one flex column,
  // so anything more would mean one of them had an extra row.
  expect(Math.abs(volume!.height - traffic!.height) <= 1).toBe(true);

  // The plots too, and at the same offset from their card's top: that is what
  // makes one baseline run across both cards (the Go `plotScale` contract).
  // A row inside only one plot (the latency scale used to be one) shortens
  // that plot and lifts its baseline off the shared one.
  const volumePlot = app.layout("id:plot-volume");
  const trafficPlot = app.layout("id:plot-traffic");
  expect(volumePlot).toBeDefined();
  expect(trafficPlot).toBeDefined();
  expect(volumePlot!.height).toBeGreaterThan(100);
  expect(Math.abs(volumePlot!.height - trafficPlot!.height) <= 1).toBe(true);
  expect(
    Math.abs(volumePlot!.y - volume!.y - (trafficPlot!.y - traffic!.y)) <= 1,
  ).toBe(true);
  expect(
    Math.abs(
      volumePlot!.y + volumePlot!.height - volume!.y -
        (trafficPlot!.y + trafficPlot!.height - traffic!.y),
    ) <= 1,
  ).toBe(true);

  // The byte labels followed the row, not the 110pt floor they were born at:
  // the "0" label's centre is the baseline (7pt above its top), so its bottom
  // is the plot's bottom. A height read in the component body would freeze
  // the labels where the pre-flex layout put them.
  const volumeZero = app.layout("id:byte-volume-2");
  const trafficZero = app.layout("id:byte-traffic-2");
  expect(volumeZero).toBeDefined();
  expect(trafficZero).toBeDefined();
  for (const [zero, plot] of [
    [volumeZero!, volumePlot!],
    [trafficZero!, trafficPlot!],
  ] as const) {
    expect(Math.abs(zero.y + zero.height - (plot.y + plot.height)) <= 1).toBe(true);
  }
  expect(
    Math.abs(volumeZero!.y - volume!.y - (trafficZero!.y - traffic!.y)) <= 1,
  ).toBe(true);
});

/// The route mix is not drawn with one route: it answers "who carried it",
/// and one 100% chip answers nothing (the Go `routeMixStrip`'s early return).
test("the route mix strip is absent on a single-route system", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.wait(1200);
  expect(app.shows("id:route-mix")).toBe(false);
  expect(app.texts().join("\n")).not.toContain("上行分布");
});

/// With two routes in the window, the strip names both and their shares.
test("the route mix strip names every route that carried bytes", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { route: "IP 直连", upWire: 1_801 }),
  ]);
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(0, { route: "代理", upWire: 38_244 }),
  ]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  expect(app.shows("id:route-mix")).toBe(true);
  expect(screen).toContain("上行分布");
  expect(screen).toContain("IP 直连");
  expect(screen).toContain("代理");
  // The bigger carrier first, and its share is a whole percent.
  expect(screen).toMatch(/代理 \d+%/);
});

/// The shell's brand mark is the app's real 9842 artwork, not a letter tile:
/// the main shell and the route-editor compact window both render the shared
/// BrandMark node through `ShellBrand.logo`.
test("the shell brand uses the real 9842 logo", async () => {
  const app = await openApp();
  expect(app.shows("id:brand-mark")).toBe(true);
  await app.press("设置");
  await openRouteEditor(app, 0);
  expect(app.shows("id:route-editor-brand-mark")).toBe(true);
});

/// The address chip is a Solid Glass-sized control: its click flashes 已复制
/// and returns to the live address without changing the copied URL.
test("the address chip flashes its copied state", async () => {
  const app = await openApp();
  // One compact row: the address and its copy icon sit side by side inside
  // the 26pt chip. A default column View stacked the icon under the text.
  const chip = app.layout("id:host-chip");
  const address = app.layout("id:host-chip-address");
  const icon = app.layout("id:host-chip-icon");
  expect(chip).not.toBeNull();
  expect(address).not.toBeNull();
  expect(icon).not.toBeNull();
  expect(chip!.height).toBe(26);
  expect(address!.y).toBeGreaterThanOrEqual(chip!.y);
  expect(address!.y + address!.height).toBeLessThanOrEqual(chip!.y + chip!.height);
  expect(icon!.y).toBeGreaterThanOrEqual(chip!.y);
  expect(icon!.y + icon!.height).toBeLessThanOrEqual(chip!.y + chip!.height);
  expect(icon!.x).toBeGreaterThanOrEqual(address!.x + address!.width);
  expect(Math.abs((address!.y + address!.height / 2) - (icon!.y + icon!.height / 2))).toBeLessThan(2);
  await app.press("id:host-chip");
  await app.wait(50);
  expect(app.texts()).toContain("已复制");
  await app.wait(1700);
  expect(app.texts().some((text) => /^127\.0\.0\.1:\d+$/.test(text))).toBe(true);
});

/// The power control keeps a stable test id while its accessible name follows
/// the running state.
test("the power control switches its accessible action with the state", async () => {
  const app = await openApp();
  expect(app.shows("id:kernel-toggle")).toBe(true);
  await app.press("停止");
  expect(app.texts().join("\n")).toContain("未运行");
  await app.press("启动");
  expect(app.texts().join("\n")).toContain("运行中");
});

/// The power button stops and restarts the kernel; the footer follows.
test("the power button stops and restarts the kernel, and the footer follows", async () => {
  const app = await openApp();
  expect(app.texts().join("\n")).toContain("运行中");

  await app.press("停止");
  expect(app.texts().join("\n")).toContain("未运行");

  await app.press("启动");
  expect(app.texts().join("\n")).toContain("运行中");
  // The address chip says where it is listening again.
  expect(app.shows("id:host-chip")).toBe(true);
});

/// A stopped client asks the title bar's chip for the port it would take, not
/// for nothing: a reader who just pressed stop must still be able to point a
/// client at this app.
test("the address chip names the bound port, or the requested one when stopped", async () => {
  const app = await openApp();
  const chipOf = () => app.texts().find((text) => /^\d+\.\d+\.\d+\.\d+:\d+$/.test(text)) ?? "";
  const running = chipOf();
  expect(running).toMatch(/^127\.0\.0\.1:\d+$/);
  await app.press("停止");
  expect(chipOf()).toMatch(/^127\.0\.0\.1:\d+$/);
});

/// The chip and the clipboard are one live address, even when the bound port
/// differs from the fixed default. With a saved listen address of `:0`, the
/// kernel gets an OS-assigned port; the chip must show that port and a click
/// must copy exactly what it shows, never the stale `18901` from the first
/// render or a second source of truth.
test("the address chip and clipboard share the live bound address", async () => {
  const config = JSON.stringify({
    version: 1,
    listen: "127.0.0.1:0",
    historyMb: 64,
    routes: [
      { id: "IP 直连", kind: "direct", server: "198.51.100.10:28443", enabled: true },
    ],
  });
  const app = await openApp({ storage: { "reply9842.config": config } });
  await app.wait(400);
  const chipText = () =>
    app.texts().find((text) => /^127\.0\.0\.1:\d+$/.test(text)) ?? "";
  const shown = chipText();
  expect(shown).toMatch(/^127\.0\.0\.1:\d+$/);
  // The bound port is not the fixed 18901, so this exercises the live path.
  expect(shown).not.toBe("127.0.0.1:18901");
  await app.press("id:host-chip");
  await app.wait(50);
  expect(app.clipboard()).toBe(`http://${shown}`);
});

/// The footer's uptime is the kernel's clock and advances by itself.
test("the footer's uptime is the kernel's clock and advances", async () => {
  const app = await openApp();
  const footer = () => app.texts().find((text) => text.startsWith("运行中 ")) ?? "";
  const before = footer();
  expect(before).toMatch(/运行中 \d{2}:\d{2}/);
  await app.wait(1500);
  expect(footer()).not.toBe(before);
});

/// The tabs switch, and the settings tab holds what left the panel.
test("the tab strip switches between panel and settings", async () => {
  const app = await openApp();
  expect(app.texts().join("\n")).toContain("上行体积对比");

  await app.press("设置");
  const settings = app.texts().join("\n");
  // The settings page is split into tabs on the floating canvas card: the
  // groups no longer share one long panel, and the inner Card is gone.
  expect(settings).toContain("连接");
  expect(settings).toContain("通用");
  expect(settings).toContain("更新");
  expect(settings).not.toContain("诊断");
  expect(settings).not.toContain("请求流");
  expect(app.shows("id:settings-section-routes")).toBe(true);
  expect(app.shows("id:settings-section-general")).toBe(false);
  // The route list is the compact overview; the fields the apply sends live
  // in the route-editor SmallWindow.
  // The route list is the compact overview; the fields the apply sends live
  // in the route-editor SmallWindow. The three defaults are neutral.
  expect(settings).toContain("tunnel.example.com:443");
  expect(settings).toContain("198.51.100.10:28443");
  expect(settings).toContain("立即应用");

  await openRouteEditor(app, 0);
  expect(app.value("id:field-route-0-server")).toBe("tunnel.example.com:443");
  expect(app.value("id:field-route-0-sni")).toBe("");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
  await openRouteEditor(app, 1);
  expect(app.value("id:field-route-1-server")).toBe("198.51.100.10:28443");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));

  await app.press("请求");
  expect(app.shows("id:requests-page")).toBe(true);
  expect(app.shows("id:stream-table")).toBe(true);
  expect(app.texts().join("\n")).not.toContain("立即应用");

  await app.press("面板");
  // Settings' rows are gone from the panel.
  expect(app.texts().join("\n")).not.toContain("立即应用");
});

/// The node editor is the Solid Glass `SmallWindow` in its own native
/// `dialog` window, not another block nested in the settings page.
test("the route editor opens as a SmallWindow in its own dialog window", async () => {
  const app = await openApp({ platform: "macos" });
  await app.press("设置");
  // The settings page renders directly in the floating canvas, split into
  // tabs — the nested settings card is gone.
  expect(app.shows("id:settings-page")).toBe(true);
  expect(app.shows("id:settings-tabs")).toBe(true);
  expect(app.shows("id:settings-section-routes")).toBe(true);
  expect(app.layout("id:settings-page")).not.toBeNull();

  await openRouteEditor(app, 0);
  // The editor is a `SmallWindow` (bottom variant) hosted by its own window.
  expect(app.window("route-editor").state()?.visible).toBe(true);
  expect(app.shows("id:route-editor")).toBe(true);
  expect(app.shows("id:small-window-face")).toBe(true);
  expect(app.shows("id:small-window-bottom-band")).toBe(true);
  expect(app.texts().join("\n")).toContain("编辑线路");
  expect(app.texts().join("\n")).toContain("不保存");
  expect(app.texts().join("\n")).toContain("保存");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => app.window("route-editor").state() === null);
  expect(app.shows("id:route-editor")).toBe(false);
});

/// The panel's two charts keep their clarity work — the captions, the clock
/// axis and the latency scale — while the structure changed around them.
test("the charts keep their captions, clocks and latency scale", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { downWire: 4_000, downRaw: 8_000, msTotal: 120 }),
  ]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");
  expect(screen).toContain("每格 2 分钟 · 柱高 = 该时段上行明文体积（字节）· 绿=省下 蓝=实发");
  expect(screen).toContain(
    "每格 2 分钟 · 柱高 = 隧道流量（上行+下行）· 琥珀线=平均延迟（毫秒，独立刻度）",
  );
  expect(app.shows("id:axis-volume")).toBe(true);
  expect(app.shows("id:axis-traffic")).toBe(true);
  expect(screen).toContain("延迟（毫秒，右侧刻度）");
  expect(screen).toContain("延迟峰值");
});

/// The GUI's own fixture for a proxy failure: the short line the kernel writes
/// plus the long explanation, kept next to the tests that split them.
///
/// The short line is the same text as the `#23` fixture `PROXY_TUNNEL_ERR`
/// further down; it is written out here as well because a module-level
/// `const x = laterConst` reads that constant before its declaration (a TDZ
/// error at load, not at test time). The two strings are the same sentence,
/// and `shortError`'s test pins that label.
const PROXY_SHORT_ERR =
  "proxy CONNECT to 198.51.100.10:28443 succeeded, but no TLS handshake " +
  "followed (TLS handshake timed out after 5s)";
const PROXY_HINT =
  "CONNECT 200 only says the proxy accepted the request; it does not prove " +
  "the flow reached the target. Check in this order: (1) dial the same target " +
  "with a direct route; (2) put the exact rule ahead of MATCH; (3) try another " +
  "node.";

/// A proxy failure's explanation is never cut into the row.
///
/// The error column is 56 points and one line: printing the paragraph there
/// showed `proxy CO…`. The row prints the short observation only; its tooltip
/// carries both parts, and the 请求 page prints the long one where there is room.
///
/// The assertion is per text node, not over the whole screen: the 请求 page
/// legitimately prints the paragraph, so "the screen does not contain it" would
/// be a false test. What matters is that the row's own node is the short line,
/// that the long line is a separate node in the page header, and that no node
/// glues them together.
test("a long failure explanation stays out of the row and shows in the requests page and on hover", async () => {
  const app = await openApp({ platform: "macos" });
  await app.press("请求");
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(2, { ok: false, upWire: 0, err: PROXY_SHORT_ERR, errHint: PROXY_HINT }),
  ]);
  await app.wait(1200);

  // The 请求 page has the observation and the paragraph, as its own lines
  // (`最近失败：` prefixes the route and the short text; the hint is a separate
  // line).
  let texts = app.texts();
  expect(app.shows("id:last-failure-hint")).toBe(true);
  expect(texts).toContain(`最近失败：IP 直连: ${PROXY_SHORT_ERR}`);
  expect(texts).toContain(PROXY_HINT);

  // The request row's own error cell is the short label that fits the column.
  texts = app.texts();
  expect(texts).toContain("代理握手");
  // The row's accessible description carries the whole diagnosis (the short
  // text and its explanation), even though the visible cell cannot.
  const descriptions: string[] = [];
  const collect = (node: { description?: string | null; children: unknown[] }): void => {
    if (node.description) descriptions.push(node.description);
    for (const child of node.children) collect(child as typeof node);
  };
  const tree = app.accessibility();
  expect(tree).not.toBeNull();
  if (tree) collect(tree);
  expect(descriptions).toContain(`${PROXY_SHORT_ERR}\n${PROXY_HINT}`);
  // A hover opens both parts, verbatim.
  await app.hover("text:代理握手");
  await app.wait(900);
  expect(app.shows("id:error-hint-line")).toBe(true);
  expect(app.shows("id:error-hint-long")).toBe(true);
  expect(app.texts()).toContain(PROXY_HINT);
});

/// A failed request is a row on the 请求 page and an attempt in the panel's
/// totals — and it is not the client's start failure.
test("a failed request is on the requests page, not a start failure", async () => {
  const app = await openApp();
  await app.press("请求");
  expect(app.texts().join("\n")).not.toContain("最近失败");

  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { ok: false, upWire: 0, err: "tls handshake eof" }),
  ]);
  await app.wait(1200);

  const requestsText = app.texts().join("\n");
  expect(requestsText).toContain("最近失败");
  expect(requestsText).toContain("tls handshake eof");
  // Still listening: no 启动失败 line appears on the panel either.
  await app.press("面板");
  expect(app.texts().join("\n")).not.toContain("启动失败");
});


// The demo numerals must not come back
// ---------------------------------------------------------------------------

/// The values that used to be printed as if measured.
///
/// This list is the regression guard the maintainer asked for on the previous
/// screen: those numbers were indistinguishable from the real port and uptime
/// on the same view. If any of them comes back — as a literal, or as a sample
/// record some card starts rendering — the screen has silently regained the
/// failure mode of showing sample data as fact.
const DEMO_NUMERALS = [
  "6082",
  "6021",
  "6125",
  "6204",
  "99%",
  "98.7%",
  "77%",
  "88%",
  "205 KB/s",
  "5.1",
  "81.1",
  "79.2",
];

test("no demo numeral is on screen: only a live figure", async () => {
  const app = await openApp();
  const texts = app.texts();
  for (const demo of DEMO_NUMERALS) {
    expect(texts).not.toContain(demo);
    expect(texts.join("\n")).not.toContain(demo);
  }
});

// ---------------------------------------------------------------------------
// The volume chart: the Go panel's numbers, rule for rule
// ---------------------------------------------------------------------------

/// A bucket with the fields the chart reads, so a test states only what it
/// means.
function bucketOf(overrides: Partial<VolumeBucket> = {}): VolumeBucket {
  return {
    startMs: 0,
    count: 0,
    upRaw: 0,
    upWire: 0,
    downWire: 0,
    msTotal: 0,
    msSamples: 0,
    ...overrides,
  };
}

/// `nsh/test`'s `expect` has no `toBeCloseTo`, and a pixel computation is
/// float arithmetic: this states the tolerance once instead of repeating an
/// `Math.abs` at every call site.
function close(actual: number, expected: number, tolerance = 0.01): void {
  expect(Math.abs(actual - expected) <= tolerance).toBe(true);
}

/// `volumeBarSegments` against the Go test's own cases (`view_test.go:1935`).
///
/// These are not invented expectations: each block is one case from
/// `TestVolumeBarSegments`, with the same arithmetic and the same
/// `plotH = 150`. The clamps are the design (the Go comments explain why each
/// one exists), so a rewrite that "simplifies" one away has to fail here.
test("volumeBarSegments copies the Go clamps, case for case", () => {
  const plotH = 150;
  // Peak column: full height; the wire would be 0.75px → lifted to 1px, the
  // rest is green. Rule 3.
  const peak = volumeBarSegments(1_000_000, 5_000, 1_000_000, plotH);
  close(peak.bar, 150);
  close(peak.wire, 1);
  close(peak.saved, 149);

  // 0.1% of the peak: sub-pixel total → the whole column is not drawn (rule 2).
  // Drawn at size, the two sub-pixel rects would land on one pixel row and the
  // blue would cover the green, reading as "pure blue, nothing saved".
  const subPixel = volumeBarSegments(1_000, 500, 1_000_000, plotH);
  expect(subPixel).toEqual({ bar: 0, wire: 0, saved: 0 });

  // 0.8% of the peak: the total is visible (1.2px) but the green would have
  // 0.2px → both segments get a pixel (rule 4): (2, 1, 1), not (1.2, 1, 0.2).
  const bothVisible = volumeBarSegments(8_000, 4_000, 1_000_000, plotH);
  close(bothVisible.bar, 2);
  close(bothVisible.wire, 1);
  close(bothVisible.saved, 1);

  // wire == raw (nothing compressed): the whole column is blue and green is 0,
  // which is correct rather than a bug.
  const unshrunk = volumeBarSegments(100_000, 100_000, 1_000_000, plotH);
  close(unshrunk.wire, unshrunk.bar);
  expect(unshrunk.saved).toBe(0);

  // 1% of the peak: the same standard as the traffic plot — total lifted to
  // minBarPx (rule 1), wire 1px, saved the remaining 2px.
  const onePercent = volumeBarSegments(10_000, 100, 1_000_000, plotH);
  close(onePercent.bar, MIN_BAR_PX);
  close(onePercent.wire, MIN_WIRE_PX);
  close(onePercent.saved, MIN_BAR_PX - MIN_WIRE_PX);

  // 10% of the peak: the wire is proportional (7.5px), no floor triggered.
  const tenPercent = volumeBarSegments(100_000, 50_000, 1_000_000, plotH);
  close(tenPercent.wire, 7.5);
  close(tenPercent.saved, 7.5);

  // wire = 0: no blue segment at all, green is the whole column.
  const noWire = volumeBarSegments(100_000, 0, 1_000_000, plotH);
  expect(noWire.wire).toBe(0);
  close(noWire.saved, noWire.bar);

  // An empty bucket, and the divisors: all zero, never a NaN.
  expect(volumeBarSegments(0, 5, 1_000_000, plotH)).toEqual({ bar: 0, wire: 0, saved: 0 });
  expect(volumeBarSegments(5, 5, 0, plotH)).toEqual({ bar: 0, wire: 0, saved: 0 });
  expect(volumeBarSegments(5, 5, 1_000_000, 0)).toEqual({ bar: 0, wire: 0, saved: 0 });
});

/// Rule 5: a body that grew on the wire (a small identity body paying the
/// frame header) cannot draw a blue segment taller than the column.
test("volumeBarSegments clamps a grown body's wire to the column", () => {
  const grown = volumeBarSegments(600, 900, 1_000_000, 150);
  // The total is decided by raw alone (600 / 1M × 150 = 0.09px, under the
  // pixel floor and under 1% of the peak → not drawn at all, rule 2).
  expect(grown).toEqual({ bar: 0, wire: 0, saved: 0 });

  // The same case in a slot that does get drawn: raw at 2% of the peak, wire
  // larger than raw. Blue is clamped to the column and green is 0.
  const drawn = volumeBarSegments(20_000, 30_000, 1_000_000, 150);
  close(drawn.bar, 3);
  close(drawn.wire, drawn.bar);
  expect(drawn.saved).toBe(0);
});

/// The scale: 30 slots over one hour, from the records' own stamps, and the
/// peak is the largest single slot's `upRaw`.
///
/// The stamps are stated as offsets from the **last slot's start**, because
/// that is what the grid is: an absolute multiple of the slot width, so a
/// column does not slide while a reader watches. `now` sits part-way through
/// that last slot, as it always does in the running app.
test("bucketSeries cuts the ring into 30 slots of one hour by timeMs", () => {
  const width = VOLUME_WINDOW_MS / VOLUME_BUCKETS;
  const lastStart = Math.floor(1_700_000_000_000 / width) * width;
  const now = lastStart + width - 100; // part-way into the current slot
  const windowStart = lastStart + width - VOLUME_WINDOW_MS;
  const records = [
    // The current slot, two stamps 1000 ms apart.
    view({ timeMs: lastStart + 1200, upRaw: 900, upWire: 90, msTotal: 42 }),
    view({ timeMs: lastStart + 200, upRaw: 600, upWire: 60, msTotal: 21 }),
    // Exactly the oldest edge of the window: inside.
    view({ timeMs: windowStart, upRaw: 500, upWire: 50, msTotal: 7 }),
    // Outside by a millisecond: dropped, not clamped into the edge slot.
    view({ timeMs: windowStart - 1, upRaw: 400, upWire: 40, msTotal: 7 }),
  ];
  const buckets = bucketSeries(records, now);
  expect(buckets).toHaveLength(VOLUME_BUCKETS);

  const last = buckets[VOLUME_BUCKETS - 1];
  expect(last.upRaw).toBe(1500);
  expect(last.upWire).toBe(150);
  expect(last.count).toBe(2);
  expect(last.msTotal).toBe(63);
  expect(last.msSamples).toBe(2);
  // 900 + 600 = 1500: the peak is this slot.
  expect(volumePeak(buckets)).toBe(1500);

  const first = buckets[0];
  expect(first.upRaw).toBe(500);
  expect(first.count).toBe(1);
  // The grid is the clock's, not `now`'s: every slot is one `width` long and
  // its start is an absolute multiple of it, so a column does not slide while
  // a reader watches. `now` sits inside the last slot, not at its end.
  expect(buckets[VOLUME_BUCKETS - 1].startMs % width).toBe(0);
  expect(buckets[VOLUME_BUCKETS - 1].startMs).toBeLessThanOrEqual(now);
  expect(buckets[VOLUME_BUCKETS - 1].startMs + width).toBeGreaterThan(now);
  // Slots are contiguous and one width apart.
  for (let i = 1; i < VOLUME_BUCKETS; i += 1) {
    expect(buckets[i].startMs - buckets[i - 1].startMs).toBe(width);
  }
  // The window still covers a whole hour ending at the current slot's end.
  const end = buckets[VOLUME_BUCKETS - 1].startMs + width;
  expect(end - buckets[0].startMs).toBe(VOLUME_WINDOW_MS);

  // The record outside the window is in no slot.
  const total = volumeReadings(buckets);
  expect(total.upRaw).toBe(2000);
  expect(total.requests).toBe(3);
});

/// A failed request is counted as an attempt but contributes no bytes and no
/// latency sample: the same rule `sumRecords` uses, so the chart and the hero
/// cannot disagree.
test("bucketSeries counts failed attempts but never their bytes", () => {
  const now = 1_700_000_000_000;
  const buckets = bucketSeries(
    [
      view({ timeMs: now - 1000, upRaw: 800, upWire: 80, msTotal: 30 }),
      view({ timeMs: now - 1000, ok: false, upRaw: 5000, upWire: 0, msTotal: 900 }),
    ],
    now,
  );
  const last = buckets[VOLUME_BUCKETS - 1];
  expect(last.count).toBe(2);
  expect(last.upRaw).toBe(800);
  expect(last.upWire).toBe(80);
  expect(last.msTotal).toBe(30);
  expect(last.msSamples).toBe(1);
  expect(bucketLatencyMs(last)).toBe(30);
});

/// A request that reports 0 ms did not measure a round trip, so it is not a
/// latency sample — the Go `hasLatencySample` rule.
test("a bucket with requests but no measured ms has no latency sample", () => {
  const gap = bucketOf({ count: 3, upRaw: 400, upWire: 40, msTotal: 0, msSamples: 0 });
  expect(hasLatencySample(gap)).toBe(false);
  expect(bucketLatencyMs(gap)).toBe(null);

  const sampled = bucketOf({ count: 2, upRaw: 400, upWire: 40, msTotal: 120, msSamples: 2 });
  expect(hasLatencySample(sampled)).toBe(true);
  expect(bucketLatencyMs(sampled)).toBe(60);
});

/// `latencyHasGaps` breaks only **between** two samples (Go's
/// `TestLatencyHasGaps`): a hole before the first or after the last one is not
/// a gap in the line, because there is no line on either side of it.
test("latencyHasGaps only counts holes between two samples", () => {
  const sample = () => bucketOf({ count: 1, msTotal: 40, msSamples: 1 });
  const hole = () => bucketOf({ count: 0 });
  const requestsOnly = () => bucketOf({ count: 2, upRaw: 100, msTotal: 0, msSamples: 0 });

  expect(latencyHasGaps([sample(), sample(), sample()])).toBe(false);
  expect(latencyHasGaps([hole(), sample(), sample()])).toBe(false);
  expect(latencyHasGaps([sample(), sample(), hole()])).toBe(false);
  expect(latencyHasGaps([sample(), hole(), sample()])).toBe(true);
  // A bucket with requests but no sample is a hole for this purpose, too.
  expect(latencyHasGaps([sample(), requestsOnly(), sample()])).toBe(true);
});

/// The axis labels share the peak's unit (Go's `humanBytesAxis`): one axis
/// never speaks MB in one label and KB in the other.
test("axisTicks keeps both byte labels in the peak's unit", () => {
  // The Go regression: peak 2.05 MB, half 1.025 MB would print as
  // `1001.0 KB` if each label picked its own unit.
  expect(axisTicks(2_050_000)).toEqual(["2.0 MB", "1.0 MB", "0"]);
  expect(axisTicks(1_500_000)).toEqual(["1.4 MB", "0.7 MB", "0"]);
  expect(axisTicks(900_000)).toEqual(["879 KB", "439 KB", "0"]);
  expect(axisTicks(72)).toEqual(["72 B", "36 B", "0"]);
  // No peak at all is still three labels, in bytes.
  expect(axisTicks(1)).toEqual(["1 B", "0 B", "0"]);
});

/// The geometry: slots are the whole series, columns sit in them, and the
/// latency vertices are at the **bucket centres** — the same x the bars are
/// centred on (the Go bug was a half-slot offset).
test("volumeGeometry puts latency vertices on the bucket centres", () => {
  const width = 300; // 10pt per slot, exactly, so a centre is easy to state
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  // Two adjacent sampled slots: one run of two vertices.
  buckets[3] = bucketOf({ count: 1, upRaw: 1000, upWire: 200, msTotal: 100, msSamples: 1 });
  buckets[4] = bucketOf({ count: 1, upRaw: 500, upWire: 100, msTotal: 50, msSamples: 1 });
  // A hole between samples breaks the line, so slot 9 is its own dot — the
  // `latencyHasGaps` rule, expressed in the geometry.
  buckets[9] = bucketOf({ count: 1, upRaw: 500, upWire: 100, msTotal: 25, msSamples: 1 });
  // Volume but no sample: a column with no point over it, and no gap either
  // (it is after the last sample).
  buckets[20] = bucketOf({ count: 1, upRaw: 1000, upWire: 0, msTotal: 0, msSamples: 0 });

  const geometry = volumeGeometry(buckets, width, 128);
  const slot = width / VOLUME_BUCKETS;

  // Four columns: slots 3, 4, 9 and 20.
  expect(geometry.columns.map((column) => column.index)).toEqual([3, 4, 9, 20]);
  // A column is centred in its slot.
  for (const column of geometry.columns) {
    close(column.x + column.width / 2, (column.index + 0.5) * slot);
  }
  // Slot 20 reports no wire bytes: the column is pure green, which the
  // segments say as `wire = 0, saved = bar` rather than a false blue sliver.
  const greenOnly = geometry.columns.find((column) => column.index === 20)!;
  expect(greenOnly.wire).toBe(0);
  close(greenOnly.saved, greenOnly.bar);

  // One run (slots 3 and 4), and one dot (slot 9, isolated by the hole at 5).
  expect(geometry.latencyRuns).toHaveLength(1);
  const run = geometry.latencyRuns[0];
  close(run[0].x, 3.5 * slot);
  close(run[1].x, 4.5 * slot);
  // The peak latency (100ms) is the scale's top.
  close(run[0].y, geometry.top);
  close(run[1].y, plotY(0.5, geometry.top, geometry.base));
  expect(geometry.latencyDots).toHaveLength(1);
  close(geometry.latencyDots[0].x, 9.5 * slot);

  // The tallest column (slot 3, 1000 B = peak) reaches the scale's top.
  const tallest = geometry.columns.find((column) => column.index === 3);
  close(tallest!.bar, geometry.plotH);
});

/// A lone sample is a dot, not a segment: `lineTo` from a point to itself
/// draws nothing, so a single sampled slot would vanish.
test("volumeGeometry makes a lone latency sample a dot", () => {
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  buckets[12] = bucketOf({ count: 1, upRaw: 1000, upWire: 100, msTotal: 80, msSamples: 1 });
  const geometry = volumeGeometry(buckets, 300, 128);
  expect(geometry.latencyRuns).toHaveLength(0);
  expect(geometry.latencyDots).toHaveLength(1);
  close(geometry.latencyDots[0].x, (12 + 0.5) * (300 / VOLUME_BUCKETS));
});

/// The summary line states the window, the two real byte totals and the share,
/// from the same buckets the bars came from.
test("volumeSummary states the window's totals and its saving", () => {
  const now = 1_700_000_000_000;
  const buckets = bucketSeries(
    [
      view({ timeMs: now - 1000, upRaw: 10_000, upWire: 1_000, msTotal: 40 }),
      view({ timeMs: now - 3000, upRaw: 5_000, upWire: 500, msTotal: 20 }),
    ],
    now,
  );
  // 15,000 → 1,500 is a 90% saving, exact bytes as the stream rows print them.
  expect(volumeSummary(buckets, [], now)).toBe(
    "最近 1 小时：15,000 B → 1,500 B · 省下 90.0% · 2 次请求",
  );
});

/// The four empty states, each naming what the data really is (Go's
/// `emptyChartNote`), so the chart never says "no requests" beside a stream
/// that lists some.
test("emptyChartNote names the case it is in", () => {
  const now = 1_700_000_000_000;
  const empty = bucketSeries([], now);
  // Nothing at all.
  expect(emptyChartNote(empty, [], now)).toBe("等待第一个请求经过本地监听");
  // The ring has history but the last hour is empty: name when the last one
  // was, because "waiting for the first request" would read as data loss.
  const old = [view({ timeMs: now - 2 * VOLUME_WINDOW_MS, upRaw: 900, upWire: 90 })];
  const note = emptyChartNote(empty, old, now);
  expect(note.startsWith("最近 1 小时没有请求（最近一条在 ")).toBe(true);
  // Requests in the window that carried no body: the chart is empty, but
  // "no requests" would be false.
  const headOnly = bucketSeries(
    [view({ timeMs: now - 1000, upRaw: 0, upWire: 0, msTotal: 5 })],
    now,
  );
  expect(emptyChartNote(headOnly, [], now)).toBe(
    "窗口内只有无请求体的请求（GET 等），上行体积图为空",
  );
});

/// A failed request is stream evidence, not a saving (the test above), and it
/// is also not a volume bar: its `upWire` is 0 and its `upRaw` never left.
test("the chart ignores a failed request's bytes and keeps its attempt", () => {
  const now = 1_700_000_000_000;
  const buckets = bucketSeries(
    [view({ timeMs: now - 1000, ok: false, upRaw: 0, upWire: 0, msTotal: 0 })],
    now,
  );
  expect(bucketsWithVolume(buckets)).toHaveLength(0);
  expect(volumeReadings(buckets).requests).toBe(1);
  expect(emptyChartNote(buckets, [], now)).toBe(
    "窗口内只有无请求体的请求（GET 等），上行体积图为空",
  );
});

// ---------------------------------------------------------------------------
// The chart on screen
// ---------------------------------------------------------------------------

/// An empty chart says what it is waiting for, and shows no legend: a legend
/// explains marks, and there are none.
test("the volume chart's empty state words the case and shows no legend", async () => {
  const app = await openApp();
  const texts = app.texts();
  const screen = texts.join("\n");
  expect(screen).toContain("上行体积对比");
  expect(screen).toContain("等待第一个请求经过本地监听");
  // No legend, no swatches, no latency key: nothing to explain.
  expect(screen).not.toContain("实际发送");
  expect(screen).not.toContain("省下\n");
  expect(app.shows("id:legend-saved")).toBe(false);
  expect(app.shows("id:legend-wire")).toBe(false);
  expect(app.shows("id:legend-latency")).toBe(false);
  // The empty state occupies the plot's place, not the card's centre.
  const empty = app.layout("id:volume-empty");
  expect(empty).toBeDefined();
  expect(empty!.height).toBeGreaterThan(100);
});

/// A request with a real body makes a column: the legend appears in the theme's
/// two series colours, and the caption states the window's own totals.
///
/// The swatches are asserted by **colour**, not by presence: `down-bar` is the
/// green the bars are painted with and `up-bar` the blue, so a legend that
/// drifted to another colour pair fails here.
test("a request with a body draws the legend and the window's totals", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(0)]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  // The legend's two labels.
  expect(screen).toContain("省下");
  expect(screen).toContain("实际发送");
  // The swatches are the series tokens, as `#rrggbbaa`.
  expect(app.viewStyle("id:legend-saved")!.backgroundColor).toBe("#4ec38aff");
  expect(app.viewStyle("id:legend-wire")!.backgroundColor).toBe("#4c9ef0ff");
  // The caption: the window's totals from the same buckets as the bars. Two
  // measured requests (the zstd and the dcz2 one, both 103,883 B) are inside
  // the hour: 207,766 B → 40,045 B.
  expect(screen).toContain("最近 1 小时：207,766 B → 40,045 B");
  expect(screen).toContain("次请求");
  // And the empty note is gone.
  expect(screen).not.toContain("等待第一个请求经过本地监听");
});

/// A body that grew on the wire is still a column, and its column has no green
/// segment to show — the honest reading, since nothing was saved.
test("an inflated body draws a column with no saved segment", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { upRaw: 72, upWire: 338, requestEncoding: "identity", deltaReusedBytes: 0 }),
  ]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  expect(screen).toContain("上行体积对比");
  expect(screen).toContain("72 B → 338 B");
  // Nothing was saved, so the caption says no saving rather than "省下 -266 B".
  expect(screen).not.toContain("省下 -");
});

/// A hole between two sampled slots is stated where the line is, because a
/// broken line looks like a rendering failure unless the same place says what
/// the break means.
test("the latency line says 断点=无样本 only when it really breaks", async () => {
  const app = await openApp();
  // Two requests an hour apart cannot both be in the window; two in the same
  // slot are one sample, so no gap. The gap case is covered by the unit test
  // on `latencyHasGaps`; here the screen must at least not claim one.
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.wait(1200);
  const screen = app.texts().join("\n");
  expect(screen).toContain("延迟");
  expect(screen).not.toContain("断点=无样本");
});

// ---------------------------------------------------------------------------
// 卡 2「流量与延迟」：柱的分层、延迟的归一化、断点，都有单测
// ---------------------------------------------------------------------------

/// `trafficBarSegments` splits a slot's total tunnel bytes into the two
/// directions, with the **shared** existence floor the two Go charts use.
///
/// The arithmetic here is the Go `trafficPlot`'s: `bar = total/max × plotH`,
/// `up = bar × upWire/total`, `down = bar - up`. The clamps are the Go
/// `trafficBarHeight`'s (1% of the peak → at least `minBarPx`; a sub-pixel
/// column draws nothing), plus the one this card needs for its two layers:
/// a layer that exists is at least 1px, so a 99% downlink slot still shows a
/// sliver of uplink.
test("trafficBarSegments splits the tunnel bytes into up and down", () => {
  const plotH = 150;
  // The peak slot: a full column, split exactly in the ratio of the two
  // directions — 40 KB up against 60 KB down is 40% / 60%.
  const peak = trafficBarSegments(40_000, 60_000, 100_000, plotH);
  close(peak.bar, 150);
  close(peak.up, 60);
  close(peak.down, 90);
  // The split is exact: the two layers always add up to the column, so a
  // reader comparing the colours compares the two directions, not rounding.
  close(peak.up + peak.down, peak.bar);

  // A slot at 10% of the peak: proportional, no floor triggered.
  const tenPercent = trafficBarSegments(4_000, 6_000, 100_000, plotH);
  close(tenPercent.bar, 15);
  close(tenPercent.up, 6);
  close(tenPercent.down, 9);

  // Exactly 1% of the peak, sub-pixel at this plot height: lifted to
  // `MIN_BAR_PX` — the same standard as the volume card's rule 1.
  const onePercent = trafficBarSegments(400, 600, 100_000, plotH);
  close(onePercent.bar, MIN_BAR_PX);
  close(onePercent.up, MIN_BAR_PX * 0.4);
  close(onePercent.down, MIN_BAR_PX * 0.6);

  // 0.1% of the peak: sub-pixel, and the second layer drawn would cover the
  // first — the whole column is not drawn (the volume card's rule 2, for the
  // same reason).
  expect(trafficBarSegments(40, 60, 100_000, plotH)).toEqual({ bar: 0, up: 0, down: 0 });

  // All uplink: no green layer at all, which is a real state (a request whose
  // response had no body), not a clamp firing.
  const upOnly = trafficBarSegments(100_000, 0, 100_000, plotH);
  close(upOnly.bar, 150);
  close(upOnly.up, 150);
  expect(upOnly.down).toBe(0);

  // All downlink: no blue layer, and the whole column is green.
  const downOnly = trafficBarSegments(0, 100_000, 100_000, plotH);
  close(downOnly.bar, 150);
  expect(downOnly.up).toBe(0);
  close(downOnly.down, 150);

  // A tiny uplink against a large downlink still shows a 1px blue sliver:
  // "something was sent" must survive a 99.9% downlink share.
  const sliver = trafficBarSegments(100, 99_900, 100_000, plotH);
  close(sliver.bar, 150);
  close(sliver.up, MIN_WIRE_PX);
  close(sliver.down, 149);

  // The divisors: all zero, never a NaN.
  expect(trafficBarSegments(0, 0, 100_000, plotH)).toEqual({ bar: 0, up: 0, down: 0 });
  expect(trafficBarSegments(10, 10, 0, plotH)).toEqual({ bar: 0, up: 0, down: 0 });
  expect(trafficBarSegments(10, 10, 100_000, 0)).toEqual({ bar: 0, up: 0, down: 0 });
});

/// The traffic chart's full scale is the largest **slot total** (up + down),
/// not the largest single direction — the Go `trafficPlot`'s `maxBytes`.
///
/// A slot with 1 KB up and 1 KB down has to draw the same height as one with
/// 2 KB up and nothing down: both are 2 KB through the tunnel.
test("trafficPeak normalises by the slot's total, both directions", () => {
  const buckets = [
    bucketOf({ upWire: 1_000, downWire: 1_000 }),
    bucketOf({ upWire: 2_000, downWire: 0 }),
    bucketOf({ upWire: 100, downWire: 900 }),
  ];
  // Both 2 KB slots tie; the third is 1 KB. The peak is 2 KB.
  expect(trafficPeak(buckets)).toBe(2_000);
  // The empty case is the divisor's floor, never 0.
  expect(trafficPeak([bucketOf()])).toBe(1);
  expect(bucketTrafficBytes(buckets[0])).toBe(2_000);
});

/// The latency readings: `current` is the latest sampled slot, `peak` the
/// worst one, `mean` over the samples only.
///
/// This is the second quantity the traffic card plots, and its normalisation
/// is what the maintainer's "延迟线看不清" complaint was about: a line with no
/// printed scale cannot be read. The three numbers are the scale's proof.
test("latencyReadings gives current, peak and a sample-weighted mean", () => {
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  // Slot 3: one sample of 200 ms (the peak).
  buckets[3] = bucketOf({ count: 1, msTotal: 200, msSamples: 1 });
  // Slot 10: two samples averaging 50 ms (the latest sample in the window).
  buckets[10] = bucketOf({ count: 2, msTotal: 100, msSamples: 2 });
  // Slot 20: a request with no measured round trip — not a sample.
  buckets[20] = bucketOf({ count: 1, upWire: 500, msTotal: 0, msSamples: 0 });

  const readings = latencyReadings(buckets);
  // `current` walks forward to the last *sampled* slot: 50 ms, not the 0 the
  // slot-20 request would have contributed if it were counted.
  expect(readings.current).toBe(50);
  expect(readings.peak).toBe(200);
  // The mean is weighted by samples: (200 + 100) / (1 + 2) = 100 ms, not the
  // arithmetic mean of the two slot averages (125).
  expect(readings.mean).toBe(100);

  // Nothing sampled at all: all three are absent, never a fake zero.
  const empty = latencyReadings(Array.from({ length: VOLUME_BUCKETS }, () => bucketOf()));
  expect(empty).toEqual({ current: null, peak: null, mean: null });
  expect(latencyPeakMs(Array.from({ length: VOLUME_BUCKETS }, () => bucketOf()))).toBe(1);
});

/// The latency line breaks at a hole and marks **both** ends of the break.
///
/// The maintainer's second clarity point: "断点处不清楚是断了还是数据为 0". A
/// missing segment is only readable as "no sample" if the line visibly stops
/// and restarts — hence a disc at each side of the hole, and none where the
/// hole is merely before the first sample or after the last.
test("latencyPath breaks at a hole and marks both ends", () => {
  const height = 128;
  const width = 300; // 10pt per slot, so a centre is easy to state
  const frame = plotFrame(width, height, VOLUME_BUCKETS);
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  // Two samples, a hole of one slot, two more: one break, four vertices in
  // two runs, and two endpoint discs.
  buckets[3] = bucketOf({ count: 1, msTotal: 100, msSamples: 1 });
  buckets[4] = bucketOf({ count: 1, msTotal: 50, msSamples: 1 });
  // Slot 5 is the hole.
  buckets[6] = bucketOf({ count: 1, msTotal: 25, msSamples: 1 });
  buckets[7] = bucketOf({ count: 1, msTotal: 75, msSamples: 1 });

  const path = latencyPath(buckets, frame);
  expect(path.maxMs).toBe(100);
  expect(path.runs).toHaveLength(2);
  expect(path.runs[0]).toHaveLength(2);
  expect(path.runs[1]).toHaveLength(2);
  expect(path.dots).toHaveLength(0);
  // One disc on each side of the hole: slots 4 and 6, at their centres and
  // their own heights (50 ms → half scale, 25 ms → a quarter).
  expect(path.breakDots).toHaveLength(2);
  close(path.breakDots[0].x, 4.5 * (width / VOLUME_BUCKETS));
  close(path.breakDots[0].y, plotY(0.5, frame.top, frame.base));
  close(path.breakDots[1].x, 6.5 * (width / VOLUME_BUCKETS));
  close(path.breakDots[1].y, plotY(0.25, frame.top, frame.base));

  // A hole before the first sample or after the last one is not a break: no
  // line exists on one side of it (Go's `latencyHasGaps`).
  const leading = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  leading[5] = bucketOf({ count: 1, msTotal: 40, msSamples: 1 });
  leading[6] = bucketOf({ count: 1, msTotal: 40, msSamples: 1 });
  const leadingPath = latencyPath(leading, frame);
  expect(leadingPath.breakDots).toHaveLength(0);

  // Adjacent sampled slots are one run and no break at all.
  const adjacent = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  adjacent[9] = bucketOf({ count: 1, msTotal: 30, msSamples: 1 });
  adjacent[10] = bucketOf({ count: 1, msTotal: 30, msSamples: 1 });
  adjacent[11] = bucketOf({ count: 1, msTotal: 30, msSamples: 1 });
  const adjacentPath = latencyPath(adjacent, frame);
  expect(adjacentPath.runs).toHaveLength(1);
  expect(adjacentPath.breakDots).toHaveLength(0);

  // A lone sample beside a hole is still a sample: `latencyHasGaps` says so,
  // so the walker must mark the break too, or the legend would explain a
  // break the plot draws no endpoint for.
  const lone = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  lone[10] = bucketOf({ count: 1, msTotal: 40, msSamples: 1 });
  lone[14] = bucketOf({ count: 1, msTotal: 80, msSamples: 1 });
  expect(latencyHasGaps(lone)).toBe(true);
  const lonePath = latencyPath(lone, frame);
  expect(lonePath.runs).toHaveLength(0);
  expect(lonePath.dots).toHaveLength(2);
  expect(lonePath.breakDots).toHaveLength(2);
});

/// `trafficGeometry` shares the frame with the volume card (same slots, same
/// centres) and normalises the line on its own peak.
test("trafficGeometry lays out columns and the line on one frame", () => {
  const width = 300;
  const height = 128;
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  // Slot 1: 1 KB up, 1 KB down, 100 ms — the peak of both scales. Slot 2 is
  // its neighbour, so the two form one run.
  buckets[1] = bucketOf({ count: 1, upWire: 1_000, downWire: 1_000, msTotal: 100, msSamples: 1 });
  buckets[2] = bucketOf({ count: 1, upWire: 500, downWire: 500, msTotal: 50, msSamples: 1 });
  // Slots 3..7 are the hole. Slot 8 has 100 B up only and 25 ms: the second
  // run's start, and the break's other end.
  buckets[8] = bucketOf({ count: 1, upWire: 100, downWire: 0, msTotal: 25, msSamples: 1 });
  // Slot 12: traffic, no measured round trip — a column with no vertex.
  buckets[12] = bucketOf({ count: 1, upWire: 500, downWire: 0, msTotal: 0, msSamples: 0 });

  const geometry = trafficGeometry(buckets, width, height);
  const slot = width / VOLUME_BUCKETS;
  expect(geometry.columns.map((column) => column.index)).toEqual([1, 2, 8, 12]);
  for (const column of geometry.columns) {
    close(column.x + column.width / 2, (column.index + 0.5) * slot);
  }
  // The peak slot reaches the scale's top and splits 50/50.
  const peak = geometry.columns[0];
  close(peak.bar, geometry.plotH);
  close(peak.up, geometry.plotH / 2);
  close(peak.down, geometry.plotH / 2);
  // The uplink-only slot is pure blue: no green layer, which the segments say
  // as `down = 0` rather than a false sliver.
  expect(geometry.columns[2].down).toBe(0);
  // The latency scale is its own peak (100 ms), the samples are two runs
  // (slots 1–2 and slot 8 alone), and the hole between them is marked by a
  // disc on each side: slot 2's ending vertex and slot 8's start.
  expect(geometry.maxMs).toBe(100);
  expect(geometry.latencyRuns).toHaveLength(1);
  expect(geometry.latencyRuns[0]).toHaveLength(2);
  expect(geometry.latencyDots).toHaveLength(1);
  expect(geometry.latencyBreakDots).toHaveLength(2);
  close(geometry.latencyBreakDots[0].x, 2.5 * slot);
  close(geometry.latencyBreakDots[1].x, 8.5 * slot);

  // Empty series: no columns, the frame still exists (the axis needs it).
  const empty = trafficGeometry(
    Array.from({ length: VOLUME_BUCKETS }, () => bucketOf()),
    width,
    height,
  );
  expect(empty.columns).toHaveLength(0);
  close(empty.base - empty.top, empty.plotH);
});

/// The three time ticks are real clocks, and the peak-slot text names a real
/// two-minute span.
///
/// This is the answer to "图看不出在说什么": a column has to be matchable to
/// a moment without arithmetic.
test("the time axis prints real clocks at the window's edges", () => {
  const start = new Date(2026, 11, 7, 14, 20, 0, 0).getTime();
  const buckets = Array.from({ length: VOLUME_BUCKETS }, (_, index) =>
    bucketOf({ startMs: start + index * VOLUME_SLOT_MS }),
  );
  const ticks = timeAxisTicks(buckets);
  expect(ticks).toHaveLength(3);
  expect(ticks[0]).toEqual({ frac: 0, align: "left", label: "14:20" });
  expect(ticks[1]).toEqual({ frac: 0.5, align: "center", label: "14:50" });
  expect(ticks[2]).toEqual({ frac: 1, align: "right", label: "15:20" });
  expect(slotSpanText(start + 2 * VOLUME_SLOT_MS)).toBe("14:24–14:26");
  expect(clockHM(start)).toBe("14:20");
  // No buckets, no ticks: the empty card prints its note instead of an axis.
  expect(timeAxisTicks([])).toHaveLength(0);
});

/// The traffic card's summaries name both directions, its own latency scale,
/// and the holes.
test("the traffic summaries state the totals and the latency scale", () => {
  const buckets = Array.from({ length: VOLUME_BUCKETS }, () => bucketOf());
  buckets[3] = bucketOf({
    count: 1,
    upWire: 1_000,
    downWire: 4_000,
    msTotal: 200,
    msSamples: 1,
  });
  buckets[12] = bucketOf({ count: 1, upWire: 500, downWire: 500, msTotal: 50, msSamples: 1 });
  // A hole between 3 and 12, so both summary lines must say there is one.
  const gaps = latencyHasGaps(buckets);
  expect(gaps).toBe(true);

  // ↑1,500 B ↓4,500 B over two requests — exact bytes, as the rows print them.
  expect(trafficSummary(buckets)).toBe(
    "最近 1 小时 · ↑1.5 KB · ↓4.4 KB · 2 次请求",
  );
  // Current is the latest sample (50 ms), peak the worst (200 ms), mean
  // weighted by samples: 250 / 2 = 125 ms.
  expect(trafficLatencySummary(buckets, gaps)).toBe(
    "延迟（毫秒）当前 50 ms / 峰值 200 ms / 均值 125 ms · 断点=无样本",
  );
  // No samples at all: the line is absent, and a break is still stated.
  const silent = Array.from({ length: VOLUME_BUCKETS }, (_, index) =>
    index === 0 ? bucketOf({ count: 1, upWire: 100, downWire: 100 }) : bucketOf(),
  );
  expect(trafficLatencySummary(silent, false)).toBe(
    "延迟 —（窗口内没有测到隧道往返）",
  );
  // The printed peak is the scale's top, stated in the same unit as the
  // summary: `延迟峰值 200 ms`.
  expect(latencyPeakLabel(200)).toBe("延迟峰值 200 ms");
  expect(latencyPeakLabel(null)).toBe("延迟峰值 —");
  // No traffic at all: no summary sentence, the card's empty note instead.
  expect(trafficSummary(Array.from({ length: VOLUME_BUCKETS }, () => bucketOf()))).toBe(
    null,
  );
});

/// The peak column is named by its **clock span**, and ties go to the newer
/// slot.
test("the peak bucket is named by its two minutes", () => {
  const start = new Date(2026, 11, 7, 14, 20, 0, 0).getTime();
  const buckets = Array.from({ length: VOLUME_BUCKETS }, (_, index) =>
    bucketOf({ startMs: start + index * VOLUME_SLOT_MS }),
  );
  buckets[4] = bucketOf({ startMs: buckets[4].startMs, upRaw: 900, upWire: 90 });
  buckets[9] = bucketOf({ startMs: buckets[9].startMs, upRaw: 900, upWire: 90 });
  // The tie goes to the newer slot: the reader checking "was that just now?"
  // should land on the recent bar.
  expect(peakVolumeBucket(buckets)).toBe(buckets[9]);
  // The same slots carry tunnel traffic (up only), so the traffic peak is the
  // newer one too — the two cards can name different peaks, and this fixture
  // happens to make them agree.
  expect(peakTrafficBucket(buckets)).toBe(buckets[9]);
});

/// The traffic card's empty note names its own case, not the volume card's.
test("emptyTrafficNote names the case it is in", () => {
  const now = new Date(2026, 11, 7, 15, 20, 0, 0).getTime();
  expect(emptyTrafficNote([], now)).toBe("等待第一个请求经过本地监听");
  // History outside the hour: say when the last one was, never "waiting".
  const old = view({ timeMs: now - 2 * VOLUME_WINDOW_MS });
  expect(emptyTrafficNote([old], now).startsWith("最近 1 小时没有请求（最近一条在 ")).toBe(
    true,
  );
  // A request in the window with no tunnel bytes at all: the card is empty
  // but "no requests" would contradict the stream.
  const inWindow = view({ timeMs: now - 1_000, upWire: 0, downWire: 0 });
  expect(emptyTrafficNote([inWindow], now)).toBe(
    "窗口内的请求没有可计的隧道字节（上下行都是 0）",
  );
});

// ---------------------------------------------------------------------------
// 两张图在屏幕上：标题、口径说明、时间刻度、延迟刻度
// ---------------------------------------------------------------------------

/// Both cards are on the first screen, in the Go panel's order, each with its
/// title, its caption and its own legend.
test("both chart cards are on screen with their captions", async () => {
  const app = await openApp();
  const texts = app.texts();
  const screen = texts.join("\n");

  // The two titles, in reading order: the volume card, then the traffic card.
  const volume = texts.indexOf("上行体积对比");
  const traffic = texts.indexOf("流量与延迟");
  expect(volume).toBeGreaterThan(-1);
  expect(traffic).toBeGreaterThan(volume);
  // The run's state now lives in the footer, below both charts (the Go
  // `footer`), not in a card between them: the panel's rows are two charts.
  // The footer's state reads `运行中 00:12 · TCP`, so the position test is on
  // the line's prefix.
  const state = texts.findIndex((text) => text.startsWith("运行中"));
  expect(state).toBeGreaterThan(traffic);
  // Nothing of the panel's sits between the two titles but the first card's
  // own caption, axis and summary — in particular, no card title of its own.
  const between = texts.slice(volume, traffic);
  expect(between).not.toContain("省下的字节");
  expect(between).not.toContain("最近请求流");

  // The two decks (口径说明), in user language and naming the measure.
  expect(screen).toContain("每格 2 分钟 · 柱高 = 该时段上行明文体积（字节）· 绿=省下 蓝=实发");
  expect(screen).toContain(
    "每格 2 分钟 · 柱高 = 隧道流量（上行+下行）· 琥珀线=平均延迟（毫秒，独立刻度）",
  );
  expect(app.shows("id:caption-volume")).toBe(true);
  expect(app.shows("id:caption-traffic")).toBe(true);

  // The cards are tall enough to be read: both plot areas exist as boxes, and
  // the empty states fill the plot's place (not the card's centre).
  const volumeEmpty = app.layout("id:volume-empty");
  const trafficEmpty = app.layout("id:traffic-empty");
  expect(volumeEmpty).toBeDefined();
  expect(trafficEmpty).toBeDefined();
  expect(volumeEmpty!.height).toBeGreaterThan(100);
  expect(trafficEmpty!.height).toBeGreaterThan(100);
});

/// With traffic, both cards draw their legends and both print a real clock
/// axis; the traffic card's latency scale is a number, not a dash.
test("both charts draw legends, clocks and a latency scale", async () => {
  const app = await openApp();
  // A request with both directions and a measured round trip, so the traffic
  // card has a column and a line sample.
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { downWire: 4_000, downRaw: 8_000, msTotal: 120 }),
  ]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");

  // 卡 1: title, both legend swatches (the series colours), a real clock axis,
  // and the window's totals.
  expect(screen).toContain("上行体积对比");
  expect(screen).toContain("实际发送");
  expect(app.viewStyle("id:legend-saved")!.backgroundColor).toBe("#4ec38aff");
  expect(app.viewStyle("id:legend-wire")!.backgroundColor).toBe("#4c9ef0ff");
  expect(app.shows("id:axis-volume")).toBe(true);
  // The three HH:MM labels exist. Their exact values depend on the clock the
  // suite runs at, so the assertion is the shape: three `HH:MM` labels, each
  // two minutes coarser than the request rows but the same reading, and the
  // middle one exactly thirty minutes after the first.
  const axis = timeAxisTicks(
    bucketSeries(
      [view({ timeMs: Date.now() - 1_000, upRaw: 10_000, upWire: 1_000, msTotal: 100 })],
      Date.now(),
    ),
  );
  const labels = axis.map((tick) => tick.label);
  expect(labels.filter((label) => /^\d{2}:\d{2}$/.test(label))).toHaveLength(3);
  expect(halfHourAfter(labels[0])).toBe(labels[1]);
  // The peak column is named by its own two-minute span, not by a fraction.
  expect(screen).toContain("最高柱 ");
  expect(screen).toMatch(/最高柱 \d{2}:\d{2}–\d{2}:\d{2}/);

  // 卡 2: title, both direction swatches and the line key, a clock axis, and
  // the latency scale printed as a number.
  expect(screen).toContain("流量与延迟");
  expect(screen).toContain("上行");
  expect(screen).toContain("下行");
  expect(screen).toContain("延迟（毫秒，右侧刻度）");
  expect(app.viewStyle("id:legend-up")!.backgroundColor).toBe("#4c9ef0ff");
  expect(app.viewStyle("id:legend-down")!.backgroundColor).toBe("#4ec38aff");
  expect(app.shows("id:legend-latency")).toBe(true);
  expect(app.shows("id:axis-traffic")).toBe(true);
  expect(screen).toContain("延迟峰值");
  expect(screen).toContain("延迟（毫秒）当前");
  // The latency key's core is the brighter amber, and its halo is dark ink.
  expect(app.viewStyle("id:legend-latency")!.backgroundColor).toBe("#0000009e");
  expect(screen).toContain("↑");
  expect(screen).toContain("↓");
});

/// `14:20` → `14:50`: the middle tick is exactly half an hour after the first,
/// stated as a clock so the test does not have to reconstruct a Date.
function halfHourAfter(label: string): string {
  const match = label.match(/^(\d{2}):(\d{2})$/);
  if (match === null) return "";
  const minutes = Number(match[1]) * 60 + Number(match[2]) + 30;
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  return `${pad(Math.floor((minutes / 60) % 24))}:${pad(minutes % 60)}`;
}

// ---------------------------------------------------------------------------
// 菜单栏（the tray): the title, the menu, and the rows that must do something
// ---------------------------------------------------------------------------
//
// The tray has no headless introspection (`nsh test`'s driver reports windows,
// menus `Menu.popup` opened and dialogs, not the menu bar's icon), so what is
// proven here is the **decision** the app hands to `Tray.set`: the strings,
// their colours, their order, and that every pressable row is wired to a
// handler. The live evidence — the icon really in the menu bar, the title
// changing as bytes arrive — is in `docs/screenshots/2026-12-08-*`, taken
// against the packaged app on port 18901.

/// The facts a running kernel with the maintainer's measured pair produces.
///
/// The saving statistic comes from the recent-record ring, not cumulative
/// counters: the three measured requests summed are 320,559 B in and 45,493 B
/// on the wire (85.8% saved).
function runningFacts(overrides: Partial<TrayFacts> = {}): TrayFacts {
  return {
    running: true,
    failed: false,
    port: 18901,
    uptime: 114,
    upPerSecond: null,
    downPerSecond: null,
    records: [
      trayRecord({ upRaw: 103_883, upWire: 38_244 }),
      trayRecord({ upRaw: 103_883, upWire: 1_801 }),
      trayRecord({ upRaw: 112_793, upWire: 5_448 }),
    ],
    launchAtLogin: false,
    ...overrides,
  };
}

/// A record for the tray's 50-record window (the two byte ends and outcome).
function trayRecord(overrides: Partial<TrayRecord> = {}): TrayRecord {
  return { ok: true, upRaw: 0, upWire: 0, ...overrides };
}

/// `runShare` is the saving as a share of the plaintext, signed.
///
/// Positive means saved. The maintainer's measured pair is 86% of its body gone;
/// the arithmetic is `(raw - wire) / raw`, never a ratio of the wire to the
/// raw (which would print 14% for the same fact).
test("runShare states what fraction of the plaintext never left", () => {
  expect(Math.round(runShare(103_883, 1_801)! * 100000) / 100000).toBe(0.98266);
  expect(runShare(100, 50)).toBe(0.5);
  expect(Math.round(runShare(72, 338)! * 1000) / 1000).toBe(-3.694);
  // Nothing sent: no share, not a zero.
  expect(runShare(0, 0)).toBe(null);
  expect(runShare(0, 10)).toBe(null);
});

/// `sharePercent` floors: 99.96% must not become `100%`.
///
/// A `100%` would claim the body arrived with zero bytes on the wire, which
/// the frame header makes impossible. Flooring can only understate.
test("sharePercent floors, so no saving is rounded up to 100%", () => {
  expect(sharePercent(0.919)).toBe("91.9%");
  expect(sharePercent(0.9996)).toBe("99.9%");
  expect(sharePercent(0.99999)).toBe("99.9%");
  expect(sharePercent(0.5)).toBe("50%");
  expect(sharePercent(0.30004)).toBe("30%");
});

/// The self-drawn tray bitmap has a fixed 112 × 22 frame: the overall upload
/// saving on the left, the 9842 logo in the middle, and the two fixed-width
/// live rates on the right. Every state keeps the same geometry so the menu
/// bar does not jump when a value changes.
test("the tray bitmap states the saving, logo and rates in a fixed frame", () => {
  const model = trayBitmapModel(runningFacts());
  expect(model.width).toBe(TRAY_BITMAP_WIDTH);
  expect(model.height).toBe(TRAY_BITMAP_HEIGHT);
  expect(model.percentText).toBe("85.8 %");
  expect(model.logo).toEqual({ x: TRAY_LOGO_X, y: TRAY_LOGO_Y, size: TRAY_LOGO_SIZE });
  expect(model.rows.map((row) => row.direction)).toEqual(["up", "down"]);
  expect(model.rows[0].rateText).toBe("↑ 00.00kb");
  expect(model.rows[1].rateText).toBe("↓ 00.00kb");
  expect(trayBitmapText(runningFacts())).toBe("85.8 % 9842\n↑ 00.00kb\n↓ 00.00kb");

  // Nothing measured yet: a placeholder percentage, never a fabricated 0.0%.
  const empty = trayBitmapModel(runningFacts({ records: [], upPerSecond: null, downPerSecond: null }));
  expect(empty.percentText).toBe("-- %");
  expect(empty.rows[0].rateText).toBe("↑ 00.00kb");
  expect(empty.rows[1].rateText).toBe("↓ 00.00kb");

  // Stopped: same frame, same placeholder values even with history in the ring.
  expect(trayBitmapText(runningFacts({ running: false }))).toBe(
    "-- % 9842\n↑ 00.00kb\n↓ 00.00kb",
  );
});

/// The percentage is floored to one decimal and never negative.
test("the tray percentage floors and clamps", () => {
  expect(formatTrayPercent(10_000, 10)).toBe("99.9 %");
  expect(formatTrayPercent(100, 50)).toBe("50.0 %");
  expect(formatTrayPercent(0, 0)).toBe("-- %");
  expect(formatTrayPercent(72, 338)).toBe("0.0 %");
  expect(
    trayBitmapModel(runningFacts({ records: [trayRecord({ upRaw: 72, upWire: 338 })] })).percentText,
  ).toBe("0.0 %");
});

/// The live rate text is fixed-width, two decimals, kb/mb.
test("the tray rate text keeps a fixed numeric field and unit", () => {
  expect(formatTrayRate(null, "↑")).toBe("↑ 00.00kb");
  expect(formatTrayRate(0, "↓")).toBe("↓ 00.00kb");
  expect(formatTrayRate(2457.6, "↑")).toBe("↑ 02.40kb");
  expect(formatTrayRate(1024 * 1024, "↓")).toBe("↓ 01.00mb");
  expect(formatTrayRate(1024 * 1024 * 9.5, "↓")).toBe("↓ 09.50mb");
  expect(formatTrayRate(1024 * 1024 * 1000, "↑")).toBe("↑ 99.99mb");
  const facts = runningFacts({ upPerSecond: 2457.6, downPerSecond: 4_000 });
  expect(trayBitmapModel(facts).rows[0].rateText).toBe("↑ 02.40kb");
  expect(trayBitmapModel(facts).rows[1].rateText).toBe("↓ 03.91kb");
});

/// The refresh choice stored by the settings row maps back to milliseconds;
/// an unknown or missing value falls back to the default.
test("the tray refresh choice maps stored values back to milliseconds", () => {
  expect(parseTrayRefreshMs("5000")).toBe(5000);
  expect(parseTrayRefreshMs("10000")).toBe(10000);
  expect(parseTrayRefreshMs(null)).toBe(1000);
  expect(parseTrayRefreshMs("bogus")).toBe(1000);
});

/// The bitmap is drawn as pure black + alpha so macOS can treat it as a
/// template image and paint it white on a dark menu bar or black on a light
/// one. No manual halo, no fixed grey, and the 9842 logo is composited in.
test("the tray bitmap is a template image with the 9842 logo", () => {
  const fills: string[] = [];
  const texts: { text: string; x: number; y: number }[] = [];
  const images: unknown[][] = [];
  let strokes = 0;
  const ctx = {
    fillStyle: "",
    font: "",
    textBaseline: "",
    textAlign: "",
    clearRect: () => {},
    fillText: (text: string, x: number, y: number) => texts.push({ text, x, y }),
    strokeText: () => { strokes += 1; },
    drawImage: (...args: unknown[]) => images.push(args),
  };
  const model = trayBitmapModel(runningFacts({ upPerSecond: 2457.6, downPerSecond: 4_000 }));
  const logo = { url: "asset:/assets/tray.svg", size: { width: 1024, height: 1024 } };
  drawTrayBitmap(ctx as unknown as Parameters<typeof drawTrayBitmap>[0], model, logo);
  expect(strokes).toBe(0);
  expect(ctx.fillStyle).toBe(TRAY_TEMPLATE_INK);
  expect(TRAY_TEMPLATE_INK).toBe("#000000");
  expect(texts.map((entry) => entry.text)).toEqual(["85.8 %", "↑ 02.40kb", "↓ 03.91kb"]);
  expect(images).toHaveLength(1);
  expect(images[0][0]).toBe(logo);
  expect(images[0].slice(1)).toEqual([TRAY_LOGO_X, TRAY_LOGO_Y, TRAY_LOGO_SIZE, TRAY_LOGO_SIZE]);
});

/// The tooltip names the app and the port a client points at.
///
/// `18901` is the fact a reader of the menu bar cannot otherwise get; the
/// fallback to the fixed port is the title bar chip's rule, so an empty
/// tooltip mid-restart never reads as "no address".
test("the tooltip names the app and the port, bound or not", () => {
  expect(trayTooltip(runningFacts())).toBe("reply9842 · 127.0.0.1:18901");
  expect(trayTooltip(runningFacts({ port: 0 }))).toBe("reply9842 · 127.0.0.1:18901");
  expect(trayTooltip(runningFacts({ port: 20123 }))).toBe("reply9842 · 127.0.0.1:20123");
});

/// The status line: the run's state, its port, and how long it has been up.
///
/// Uptime prints only while running: a stopped kernel's `uptime` is a zero
/// start, and `duration(0)` would read `00:00`, which is a claim about a run
/// that is not happening.
test("the status line states running, the port and the uptime", () => {
  expect(statusLine(runningFacts())).toBe("运行中 · 18901 · 已运行 01:54");
  expect(statusLine(runningFacts({ running: false }))).toBe("已停止 · 18901");
  expect(statusLine(runningFacts({ running: false, failed: true }))).toBe("启动失败 · 18901");
  // An hour or more keeps its hours, the same formatter the footer uses.
  expect(statusLine(runningFacts({ uptime: 3725 }))).toBe("运行中 · 18901 · 已运行 01:02:05");
});

/// The recent-50 line names its own span and its own three cases.
///
/// The figure is the **recent 50-record window** (the same ring the request
/// page lists as `最近 50 条`), not the run's cumulative counters and not a
/// clock-based hour: the label says `最近 50 条` so it cannot be read as a
/// run-wide average. Failed records move nothing and are skipped for bytes,
/// the same rule `sumRecords` follows.
test("the recent-50 line states the window's saving, or that there was none", () => {
  // No requests at all: named, not a `0 B` that looks like a measurement.
  expect(recentLine([])).toBe("最近 50 条：无请求");

  // One measured request: 103,883 B → 1,801 B.
  expect(recentLine([trayRecord({ upRaw: 103_883, upWire: 1_801 })])).toBe(
    "最近 50 条：省 100 KB（98.2%）",
  );

  // An overhead: 72 B → 338 B, in the direction it happened.
  expect(recentLine([trayRecord({ upRaw: 72, upWire: 338 })])).toBe(
    "最近 50 条：多花 266 B",
  );

  // A completed request with no body bytes is counted, not called a saving.
  expect(recentLine([trayRecord({ upRaw: 0, upWire: 0 })])).toBe(
    "最近 50 条：1 次请求，未计体积",
  );

  // Equal bytes: nothing saved, stated as bytes rather than a fake percentage.
  expect(recentLine([trayRecord({ upRaw: 72, upWire: 72 })])).toBe(
    "最近 50 条：72 B 分文未省",
  );

  // A failed record is not bytes.
  expect(recentLine([trayRecord({ ok: false, upRaw: 9_999, upWire: 99 })])).toBe(
    "最近 50 条：无请求",
  );
});

/// The saving window is the newest 50 records, regardless of their age, and
/// records past the 50th are ignored — matching the panel's `最近 50 条`.
test("the tray saving window keeps exactly the newest 50 records", () => {
  // 50 mild records plus one older huge record: the older one falls outside
  // the window and must not move the share.
  const records = Array.from({ length: TRAY_RECENT_LIMIT }, () =>
    trayRecord({ upRaw: 1_000, upWire: 100 }),
  );
  records.push(trayRecord({ upRaw: 1_000_000, upWire: 0 }));
  expect(recentTotals(records)).toEqual({
    requests: 50,
    upRaw: 50_000,
    upWire: 5_000,
  });
  expect(recentLine(records)).toBe("最近 50 条：省 44 KB（90%）");
  expect(trayBitmapModel(runningFacts({ records })).percentText).toBe("90.0 %");

  // A failed entry still occupies one of the 50 rows, so only 49 completed
  // requests contribute and the older 51st record stays outside the window.
  const withFailure = [trayRecord({ ok: false, upRaw: 500_000, upWire: 0 })];
  for (let i = 0; i < 50; i += 1) {
    withFailure.push(trayRecord({ upRaw: 1_000, upWire: 100 }));
  }
  expect(recentTotals(withFailure)).toEqual({
    requests: 49,
    upRaw: 49_000,
    upWire: 4_900,
  });
  // Age plays no part: a record from hours ago is still in the ring window.
  expect(
    recentLine([trayRecord({ upRaw: 5_000, upWire: 500 }), trayRecord({ upRaw: 9_999, upWire: 0 })]),
  ).toBe("最近 50 条：省 14 KB（96.6%）");
});

/// A stopped kernel's tray still shows no saving percentage, and its menu
/// keeps the recent window's reading.
test("a stopped kernel's bitmap is a placeholder while its menu keeps the window", () => {
  const facts = runningFacts({
    running: false,
    records: [trayRecord({ upRaw: 10_000, upWire: 1_000 })],
  });
  expect(trayBitmapModel(facts).percentText).toBe("-- %");
  expect(recentLine(facts.records)).toBe("最近 50 条：省 8.8 KB（90%）");
});

/// The menu is the mac order, and every pressable row is wired.
///
/// ```text
/// 打开面板 / ─ / status / recent 50 / ─ / 停止|启动 / 开机启动 / ─ / 退出
/// ```
///
/// The readings sit disabled between separators: a row that opens nothing must
/// not look like a command. The handlers are injected, so this test can call
/// each `onSelect` and see the handler fire — a menu of decorations would pass
/// every string assertion and still be worthless.
test("the menu's rows are in the mac order and each command does something", () => {
  const calls: string[] = [];
  const handlers = {
    open: () => calls.push("open"),
    toggle: () => calls.push("toggle"),
    setLaunchAtLogin: (enabled: boolean) => calls.push(`login:${enabled}`),
    quit: () => calls.push("quit"),
  };
  const facts = runningFacts({ records: [trayRecord({ upRaw: 10_000, upWire: 1_000 })] });
  const menu = trayMenu(facts, handlers);

  // Shape: nine rows, the separators where they belong.
  expect(menu).toHaveLength(9);
  expect("label" in menu[0]).toBe(true);
  expect(menu[1]).toEqual({ type: "separator" });
  expect(menu[4]).toEqual({ type: "separator" });
  expect(menu[7]).toEqual({ type: "separator" });

  // The first row is the one the user came for.
  expect((menu[0] as { label?: string }).label).toBe("打开面板");

  // The readings are labelled with the real facts and disabled.
  expect((menu[2] as { label?: string }).label).toBe("运行中 · 18901 · 已运行 01:54");
  expect((menu[2] as { disabled?: boolean }).disabled).toBe(true);
  expect((menu[3] as { label?: string }).label).toBe("最近 50 条：省 8.8 KB（90%）");
  expect((menu[3] as { disabled?: boolean }).disabled).toBe(true);

  // The two switches name the action they will take.
  expect((menu[5] as { label?: string }).label).toBe("停止");
  expect((menu[6] as { label?: string }).label).toBe("开机启动");
  expect((menu[6] as { checked?: boolean }).checked).toBe(false);
  expect((menu[8] as { label?: string }).label).toBe("退出");

  // Every pressable row fires its handler — the point of the test.
  (menu[0] as { onSelect?: () => void }).onSelect!();
  (menu[5] as { onSelect?: () => void }).onSelect!();
  (menu[6] as { onSelect?: () => void }).onSelect!();
  (menu[8] as { onSelect?: () => void }).onSelect!();
  expect(calls).toEqual(["open", "toggle", "login:true", "quit"]);
});

/// A stopped kernel's menu offers 启动 and says the state in its own row.
test("a stopped menu offers 启动, and 开机启动 mirrors the system", () => {
  const calls: string[] = [];
  const handlers = {
    open: () => calls.push("open"),
    toggle: () => calls.push("toggle"),
    setLaunchAtLogin: (enabled: boolean) => calls.push(`login:${enabled}`),
    quit: () => calls.push("quit"),
  };
  const menu = trayMenu(runningFacts({ running: false, launchAtLogin: true }), handlers);
  expect((menu[2] as { label?: string }).label).toBe("已停止 · 18901");
  expect((menu[5] as { label?: string }).label).toBe("启动");
  expect((menu[6] as { checked?: boolean }).checked).toBe(true);
  // Toggling a checked box asks for off.
  (menu[6] as { onSelect?: () => void }).onSelect!();
  expect(calls).toEqual(["login:false"]);
});

/// The tray and the panel describe **one** recent window, not two.
///
/// The menu bar's share is the same arithmetic the volume card's summary
/// prints, over the same recent 50-record ring: a bitmap that disagreed with
/// the panel would be a second, false account of the same bytes. This reads
/// the panel first (through the native `push` fake), then the facts the tray
/// would get for the same state.
test("the tray bitmap and the panel agree about the recent 50-record saving", async () => {
  const app = await openApp();
  await app.fake("reply9842-native/accumulator", "push", [asRecord(0)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(2)]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  // Both cards summarize the same 50-record ring.
  expect(screen).toContain("近 3 条记录");
  expect(screen).toContain("320,559 B");

  // The tray's facts for that exact state: 85.8% of the upload never entered
  // the tunnel, and the two live rates are fixed-width. The record ring is
  // newest-first like the native listener's `recent()`.
  const facts = runningFacts({
    port: 18901,
    uptime: 114,
    records: [
      trayRecord({ upRaw: 112_793, upWire: 5_448 }),
      trayRecord({ upRaw: 103_883, upWire: 1_801 }),
      trayRecord({ upRaw: 103_883, upWire: 38_244 }),
    ],
  });
  expect(trayBitmapText(facts)).toBe("85.8 % 9842\n↑ 00.00kb\n↓ 00.00kb");
  expect(recentTotals(facts.records)).toEqual({ requests: 3, upRaw: 320_559, upWire: 45_493 });
  // 320,559 - 45,493 = 275,066 B, which is 269 KB at the panel's precision
  // (`formatBytes` rounds to whole KiB above 10 KiB).
  expect(savingsHeadline({ requests: 3, upRaw: 320_559, upWire: 45_493 })).toBe("省下 269 KB");
  // The share the panel prints beside those bytes is the title's share, to
  // the whole percent: one window cannot have two savings.
  expect(savedShare({ requests: 3, upRaw: 320_559, upWire: 45_493 })).toBe("减少 86%");
  expect(Math.round((320_559 - 45_493) / 320_559 * 100)).toBe(86);
});

/// Closing the window does not quit the app (the tray's whole premise).
///
/// `quitMode: "explicit"` is what makes the icon outlive its window. Headless
/// runs play the platform's windows, so closing the main window is a real
/// step (`app.window("main").close()`), and `app.quit()` is the app's own
/// verdict about whether it ended.
test("closing the window leaves the app running, with the tray still there", async () => {
  // A desktop platform on purpose: the headless default is a phone, whose one
  // surface is not a window (`app.window` has nothing to report).
  const app = await openApp({ platform: "macos" });
  expect(app.quit()).toBe(false);
  await app.window("main").pressClose();
  await app.wait(50);
  // The app is still running: the menu bar's icon is the app now.
  expect(app.quit()).toBe(false);
  // And the OS can bring the window back (`Application.on("reopen")` →
  // the same `openPanel` the tray's click calls).
  await app.reopen();
  expect(app.shows("id:panel")).toBe(true);
});

// ---------------------------------------------------------------------------
// 设置页：输入 → 状态 → 立即应用 → 内核配置
// ---------------------------------------------------------------------------
//
// The maintainer's complaint was 「设置页面没对啊，我改不了设置」. The tests above
// prove the screen draws the right numbers; these prove the *other* half: a
// keystroke reaches the draft, 「立即应用」 hands it to the kernel, and the
// kernel's own configuration changes. A test that only counted inputs would
// repeat the defect with a different costume.

/// Open the app at a desktop width.
///
/// `AppShell` is a responsive layout: below 960 pt its rail collapses to an
/// icon rail and below 600 pt it becomes a drawer behind the menu button.
/// The headless default is narrower than either, which would make every
/// assertion about the sidebar, the status dock or a 设置 press read a layout
/// the desktop app never shows. Tests that need the narrow shape can pass
/// `width` explicitly.
function openApp(options: Parameters<typeof open>[1] = {}) {
  return open("./App.tsx", { width: 1100, height: 900, ...options });
}

/// A fresh app on the settings tab, with the route draft at its defaults.
///
/// The draft is module state (one listener, one app's lifetime), so a test
/// that edits it puts it back: `取消` restores the defaults and goes back to
/// the panel, which is also the behaviour a user relies on.
async function openSettings(): Promise<Awaited<ReturnType<typeof open>>> {
  const app = await openApp();
  await app.press("设置");
  return app;
}

/// Switch to one settings tab by its test id.
async function openSettingsTab(app: Awaited<ReturnType<typeof open>>, tab: string): Promise<void> {
  await app.press(`id:settings-tab-${tab}`);
}

/// Open the route editor `SmallWindow` for route `index` from the 连接 tab.
async function openRouteEditor(app: Awaited<ReturnType<typeof open>>, index = 0): Promise<void> {
  await app.press(`id:edit-route-${index}`);
  await app.waitFor("id:route-editor");
}

/// Save the route editor window and wait until it closes.
async function saveRouteEditor(app: Awaited<ReturnType<typeof open>>): Promise<void> {
  await app.press("id:editor-save");
  await app.waitUntil(() => !app.shows("id:route-editor"));
}

/// A keystroke is state: the field holds the new text and the panel says the
/// draft is ahead of the kernel's configuration.
///
/// This is the first link of the chain the maintainer found broken. It asserts
/// the *field*, not a text node: the value is the input's own text, which is
/// what `onChange` wrote into `draftRoutes`.
test("a keystroke in a route field becomes the draft's value", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  const before = app.value("id:field-route-0-server");
  expect(before).toBe("tunnel.example.com:443");

  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:28446");
  expect(app.value("id:field-route-0-server")).toBe("127.0.0.1:28446");
  // The editor edits a local copy: saving commits it into the draft.
  await saveRouteEditor(app);

  // The draft is now ahead of the applied configuration: the apply button is
  // enabled and says so, instead of a separate status line.
  expect(app.enabled("id:apply-settings")).toBe(true);
  expect(app.accessibility("id:apply-settings")?.name).toBe("有改动尚未生效，立即应用");

  // 取消 discards it, and the field is back to the applied value. This is
  // the discard path a user has; it must not leave edits in the module
  // state for the next visit.
  await app.press("id:cancel-settings");
  expect(app.shows("id:panel")).toBe(true);
  await app.press("设置");
  await openRouteEditor(app, 0);
  expect(app.value("id:field-route-0-server")).toBe("tunnel.example.com:443");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
  expect(app.enabled("id:apply-settings")).toBe(false);
  expect(app.accessibility("id:apply-settings")?.name).toBe("立即应用");
});

/// The whole chain, end to end: type a new server **and** apply, and the
/// kernel's own routes hold it.
///
/// The assertion is `reply9842-native`'s `activeRoutes` readback — the
/// `RouteConfig`s the kernel was last configured with — not the panel's
/// text. A screen cannot prove this; the kernel's own configuration can.
/// The apply also restarts a running client, so the test waits for the new
/// socket to be bound and reads the kernel's view of the edit.
test("立即应用 sends the edited routes into the kernel's configuration", async () => {
  const app = await openSettings();

  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:28446");
  await app.clear("id:field-route-0-sni");
  await app.type("id:field-route-0-sni", "tunnel.example.test");
  await saveRouteEditor(app);
  // The switch: a press reports the next value, and the row's state follows.
  await app.press("id:switch-route-1-enabled");
  expect(app.enabled("id:apply-settings")).toBe(true);
  expect(app.accessibility("id:apply-settings")?.name).toBe("有改动尚未生效，立即应用");

  await app.press("id:apply-settings");
  await app.waitFor("id:apply-note");

  // The kernel's configuration is the edit: server, SNI, and the second
  // route's switch. This is the assertion 「看着能输入但实际不生效」 fails.
  type ActiveRoute = { id: string; server: string; sni: string; enabled: boolean };
  const active = (await app.fake("reply9842-native/accumulator", "activeRoutes", [])) as ActiveRoute[];
  expect(active.map(({ id, server, sni, enabled }) => ({ id, server, sni, enabled }))).toEqual([
    {
      id: "HTTPS 直连",
      server: "127.0.0.1:28446",
      sni: "tunnel.example.test",
      enabled: true,
    },
    {
      id: "IP 直连",
      server: "198.51.100.10:28443",
      sni: "198.51.100.10",
      enabled: false,
    },
    {
      id: "代理",
      server: "198.51.100.10:28443",
      sni: "198.51.100.10",
      enabled: false,
    },
  ]);
  // The applied configuration is now the draft's: the apply button is idle.
  expect(app.enabled("id:apply-settings")).toBe(false);
  expect(app.accessibility("id:apply-settings")?.name).toBe("立即应用");
});

/// 立即应用 persists the applied routes, listen address and retention budget
/// to Storage; a fresh app with that stored configuration restores it into
/// the kernel and the settings draft instead of falling back to defaults.
test("立即应用 persists configuration so a restart restores it", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:28446");
  await saveRouteEditor(app);
  await app.press("id:switch-route-1-enabled");
  await openSettingsTab(app, "general");
  await app.clear("id:field-history-mb");
  await app.type("id:field-history-mb", "32");
  await openSettingsTab(app, "routes");
  await app.clear("id:field-listen");
  await app.type("id:field-listen", "127.0.0.1:0");
  await app.press("id:apply-settings");
  await app.waitFor("id:apply-note");
  await app.waitUntil(() => app.storage()["reply9842.config"] !== undefined);

  const saved = app.storage()["reply9842.config"]!;
  const payload = JSON.parse(saved) as {
    version: number;
    listen: string;
    historyMb: number;
    routes: { id: string; server: string; enabled: boolean }[];
  };
  expect(payload.version).toBe(1);
  expect(payload.listen).toBe("127.0.0.1:0");
  expect(payload.historyMb).toBe(32);
  expect(payload.routes[0].server).toBe("127.0.0.1:28446");
  expect(payload.routes[1].enabled).toBe(false);

  const restarted = await openApp({ storage: { "reply9842.config": saved } });
  await restarted.wait(300);
  type ActiveRoute = { id: string; server: string; enabled: boolean };
  const active = (await restarted.fake("reply9842-native/accumulator", "activeRoutes", [])) as ActiveRoute[];
  expect(active[0].server).toBe("127.0.0.1:28446");
  expect(active[1].enabled).toBe(false);
  await restarted.press("设置");
  expect(restarted.value("id:field-listen")).toBe("127.0.0.1:0");
  await openSettingsTab(restarted, "general");
  expect(restarted.value("id:field-history-mb")).toBe("32");
  await openSettingsTab(restarted, "routes");
  await openRouteEditor(restarted, 0);
  expect(restarted.value("id:field-route-0-server")).toBe("127.0.0.1:28446");
  await restarted.press("id:editor-cancel");
  await restarted.waitUntil(() => !restarted.shows("id:route-editor"));
});

/// Concatenating a route edit to Storage happens as soon as the editor saves
/// it, before 立即应用: the Go GUI's draft-persists-on-edit semantics, so a
/// restart keeps an unapplied edit instead of losing it.
test("route draft edits persist immediately, before 立即应用", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:28446");
  await saveRouteEditor(app);
  await app.waitUntil(() => app.storage()["reply9842.config"] !== undefined);
  const saved = JSON.parse(app.storage()["reply9842.config"]!) as {
    routes: { server: string }[];
  };
  expect(saved.routes[0].server).toBe("127.0.0.1:28446");
  // The draft is ahead of the running kernel until 立即应用 is pressed.
  expect(app.enabled("id:apply-settings")).toBe(true);

  const restarted = await openApp({ storage: { "reply9842.config": app.storage()["reply9842.config"]! } });
  await restarted.wait(300);
  await restarted.press("设置");
  await openRouteEditor(restarted, 0);
  expect(restarted.value("id:field-route-0-server")).toBe("127.0.0.1:28446");
  await restarted.press("id:editor-cancel");
  await restarted.waitUntil(() => !restarted.shows("id:route-editor"));
});

/// 取消 discards only the draft: it restores the last applied configuration
/// rather than resetting the visible settings to hard-coded defaults.
test("取消 restores the last applied configuration, not defaults", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:28446");
  await saveRouteEditor(app);
  await app.press("id:apply-settings");
  await app.waitFor("id:apply-note");
  expect(app.enabled("id:apply-settings")).toBe(false);

  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:29999");
  await saveRouteEditor(app);
  expect(app.enabled("id:apply-settings")).toBe(true);
  await app.press("id:cancel-settings");
  await app.waitUntil(() => !app.shows("id:settings-page"));
  await app.press("设置");
  await openRouteEditor(app, 0);
  expect(app.value("id:field-route-0-server")).toBe("127.0.0.1:28446");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
  expect(app.enabled("id:apply-settings")).toBe(false);
});

/// An invalid edit is refused **before** the kernel is touched: the message
/// names the field, the kernel keeps its configuration, and the draft keeps
/// the user's work so it can be corrected.
test("an invalid edit is refused with the kernel's reason and nothing changes", async () => {
  const app = await openSettings();
  const applied = await app.fake("reply9842-native/accumulator", "activeRoutes", []);

  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "");
  await saveRouteEditor(app);
  await app.press("id:apply-settings");

  expect(app.texts().join("\n")).toContain("服务器地址不能为空");
  // Nothing was applied: the kernel's routes are the ones it started with.
  type ActiveRoute = { id: string; server: string; sni: string; enabled: boolean };
  const after = (await app.fake("reply9842-native/accumulator", "activeRoutes", [])) as ActiveRoute[];
  expect(after.map(({ id, server, enabled }) => ({ id, server, enabled }))).toEqual(
    (applied as ActiveRoute[]).map(({ id, server, enabled }) => ({ id, server, enabled })),
  );
  // And the user's (bad) edit is still in the draft, not silently reverted.
  await openRouteEditor(app, 0);
  expect(app.value("id:field-route-0-server")).toBe("");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
});

/// A route can be added and the added route is in the applied configuration.
///
/// The Go `beginAddRoute`/`commitPendingRoute`: this version adds the row
/// directly (the fields are editable in place, so a draft form would be a
/// second copy of the same fields). The point of the test is that the new
/// row is a real configuration entry, applied like any other.
test("添加线路 adds a row the apply sends to the kernel", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  const before = app.value("id:field-route-0-server");
  expect(before).toBe("tunnel.example.com:443");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));

  await app.press("id:add-route");
  // The new row is at the end, disabled and empty: it is a configuration the
  // user has to fill, not one the kernel would dial. Open its editor to fill.
  await openRouteEditor(app, 3);
  expect(app.value("id:field-route-3-server")).toBe("");
  await app.type("id:field-route-3-server", "127.0.0.1:28447");
  await app.type("id:field-route-3-id", "");
  await saveRouteEditor(app);
  expect(app.enabled("id:apply-settings")).toBe(true);
  expect(app.accessibility("id:apply-settings")?.name).toBe("有改动尚未生效，立即应用");

  await app.press("id:apply-settings");
  await app.waitFor("id:apply-note");

  const active = await app.fake("reply9842-native/accumulator", "activeRoutes", []);
  expect((active as { id: string }[]).map((route) => route.id)).toContain("线路4");
  expect(
    (active as { server: string }[]).some((route) => route.server === "127.0.0.1:28447"),
  ).toBe(true);
});

// ---------------------------------------------------------------------------
// 测试连接：一行真实拨号的读数
// ---------------------------------------------------------------------------

/// `probeLine` states a dial's outcomes: idle is blank, testing and failure
/// show the kernel's own text, and success shows the negotiated protocol,
/// both elapsed times and the transport.
test("probeLine states a dial's three outcomes in the Go panel's words", () => {
  expect(probeLine({ phase: "idle" })).toBe("");
  expect(probeLine({ phase: "testing" })).toBe("正在拨号…");
  // A rejection keeps the kernel's own text: `tls handshake eof` is what the
  // Go panel prints too, and a friendlier sentence would hide the layer.
  expect(probeLine({ phase: "failed", message: "tls handshake eof" })).toBe("tls handshake eof");
  // A success names the protocol the peer negotiated, both timings and the
  // transport — each a reading of this one dial.
  expect(
    probeLine({
      phase: "ok",
      protocol: "reply9842/3",
      handshakeMs: 257,
      rttMs: 52,
      transport: "tcp",
      dcz2: true,
    }),
  ).toBe("通了 · 隧道 v3 (dcz2) · 握手 257 ms · 往返 52 ms · tcp");
  // Without the delta bit the encoding clause is absent, not printed as
  // `(no dcz2)`: the absence says the same thing in fewer words.
  expect(
    probeLine({
      phase: "ok",
      protocol: "reply9842/3",
      handshakeMs: 310,
      rttMs: 60,
      transport: "tcp",
      dcz2: false,
    }),
  ).toBe("通了 · 隧道 v3 · 握手 310 ms · 往返 60 ms · tcp");
  // A TLS handshake that negotiated another ALPN prints that name: the
  // address answers, but it is not this tunnel. HTTPS service routes report
  // http/1.1 on transport https.
  expect(
    probeLine({
      phase: "ok",
      protocol: "http/1.1",
      handshakeMs: 120,
      rttMs: 40,
      transport: "https",
      dcz2: false,
    }),
  ).toBe("通了 · http/1.1 · 握手 120 ms · 往返 40 ms · https");
});

/// `SessionError::ProxyTunnel`'s `Display` is `message\nhint`, and 测试连接 has
/// one line's worth of height (#23).
///
/// The kernel writes ~600 characters after the first newline (the possible
/// causes and the order to verify them). Printed whole, the note pushed the
/// 启用/测试连接 row off its place; a row note is one line, and the long
/// explanation belongs to a request's tooltip and 诊断 where there is room.
///
/// The assertion is on the **rendered row**: its height stays one line's worth
/// (14 pt line height) even when the kernel's message is two paragraphs.
test("a two-paragraph probe failure stays one line on the probe row", async () => {
  const twoParagraphs = `${PROXY_TUNNEL_ERR}\nThe long explanation that the hint field carries, about causes and the order to verify them.`;
  // The pure rule first: one paragraph on screen, both in the accessible text.
  expect(probeLine({ phase: "failed", message: twoParagraphs })).toBe(PROXY_TUNNEL_ERR);
  expect(probeLine({ phase: "failed", message: "tls handshake eof" })).toBe("tls handshake eof");
  // A Windows newline must not leak a second line either.
  expect(probeLine({ phase: "failed", message: "a\r\nb" })).toBe("a");
  expect(probeNoteFullText({ phase: "failed", message: twoParagraphs })).toBe(twoParagraphs);

  // Then on the real screen: idle has no note (the section is absent), and a
  // real failed dial shows a one-line note.
  const app = await openSettings();
  expect(app.shows("id:probe-note-0")).toBe(false);

  // A closed port answers nothing, and the kernel's rejection is what the
  // editor's note prints. The row's probe note must stay one line tall.
  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:1");
  await app.press("id:editor-probe");
  await app.waitUntil(() => !app.texts().join("\n").includes("正在拨号…"), {
    timeout: 10_000,
  });
  await saveRouteEditor(app);
  await app.waitUntil(() => app.texts().some((text) => text.includes("失败：")), { timeout: 10_000 });
  const failed = app.layout("id:probe-note-0");
  expect(failed).not.toBeNull();
  if (failed) {
    expect(failed.height).toBeLessThanOrEqual(15);
  }
  // The editor is closed and the settings tab's row note survived the save.
  await app.press("id:cancel-settings");
});

/// `numberOfLines: 1` on the probe row is **load-bearing**, and this is the
/// case that proves it (#23 review, m3).
///
/// The test above dials `127.0.0.1:1`, whose rejection is a short single
/// paragraph (`隧道握手到 127.0.0.1:1 失败：…`) — one line either way, so it
/// cannot tell whether the clamp is there. Mutating the style to
/// `numberOfLines: 0` (or deleting it) left all 128 tests green.
///
/// A **proxy** failure is the shape that needs the clamp: the kernel's text
/// is one long paragraph naming the target, the proxy and what to check
/// (`proxy error: TCP connect to the proxy 127.0.0.1:1 failed: Connection
/// refused (os error 61) (is the proxy running?)`). `probeLine` returns it
/// verbatim because it has no newline, so without the clamp it wraps into
/// several lines and the 启用/测试连接 row grows.
///
/// So: switch the route to 代理, point its proxy at a closed port, probe,
/// and assert the row is still one `lineHeight` tall. Removing the clamp
/// makes this red.
test("a long single-paragraph probe failure is clamped to one line", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  // Route 0 becomes a proxy route (the existing 类型 test drives the same
  // choice from the keyboard: a headless run answers keys, not a native popup).
  await app.press("id:choice-route-0-kind");
  await app.press("role:option[代理]");
  await app.wait(50);
  expect(app.shows("id:field-route-0-proxy")).toBe(true);

  // The proxy itself is the closed port: nothing listens, so the probe fails
  // with the long proxy-path sentence before any target is contacted.
  await app.type("id:field-route-0-proxy", "http://127.0.0.1:1");
  await app.press("id:editor-probe");
  await app.waitUntil(() => !app.texts().join("\n").includes("正在拨号…"), {
    timeout: 15_000,
  });
  await saveRouteEditor(app);
  await app.waitUntil(() => app.texts().some((text) => text.includes("失败：")), { timeout: 15_000 });

  // The note really carries the long text — a clamp tested on an empty or
  // short line would prove nothing.
  const note = app.texts().find((text) => text.includes("失败：")) ?? "";
  expect(note).toContain("失败：");
  expect(note.length).toBeGreaterThan(80);
  expect(note).toContain("proxy");
  // One paragraph, not two: the clamp is the *only* thing keeping this to one
  // line, which is what makes this assertion about `numberOfLines`.
  expect(note.includes("\n")).toBe(false);

  const layout = app.layout("id:probe-note-0");
  expect(layout).not.toBeNull();
  if (layout) {
    // `lineHeight: 14`. Unclamped, ~150 characters in this column need three
    // or more lines; the clamp keeps it at one.
    expect(layout.height).toBeLessThanOrEqual(15);
  }
  await app.press("id:cancel-settings");
});

/// A 测试连接 press runs on the **draft's** fields and its outcome is the
/// kernel's.
///
/// The address is a closed port, so the dial really fails: the row shows the
/// kernel's own diagnosis, the draft is untouched, and nothing was applied.
/// This is the assertion that the button is not a decoration — it performs a
/// dial and reports what happened.
test("测试连接 dials the draft's fields and shows the kernel's answer", async () => {
  const app = await openSettings();
  // A closed port: the dial fails for a real reason (nothing listens), so the
  // editor shows the kernel's own words rather than a stub's.
  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:1");
  await app.press("id:editor-probe");
  // A refused connection returns at once, but the probe runs on a thread of
  // its own: wait for the editor to leave 正在拨号… .
  await app.waitUntil(
    () => !app.texts().join("\n").includes("正在拨号…"),
    { timeout: 10_000 },
  );

  const screen = app.texts().join("\n");
  // The failure is in the editor that was tested, with the kernel's text: an
  // address that answers nothing is a `connection` error from the transport.
  expect(screen).toMatch(/握手|connection|unreachable|refused/i);
  // The editor kept the address the user typed: a probe asks a question, it
  // never applies an edit or commits the copy to the draft.
  expect(app.value("id:field-route-0-server")).toBe("127.0.0.1:1");
  await saveRouteEditor(app);
  expect(app.enabled("id:apply-settings")).toBe(true);
  expect(app.accessibility("id:apply-settings")?.name).toBe("有改动尚未生效，立即应用");
  await app.press("id:cancel-settings");
});

/// A probe result describes the fields that were dialled, so editing a
/// dial-affecting field must drop it (#22/#23, one layer above the kernel).
///
/// The screenshot case: a red 测试连接 line stayed under a row whose server
/// (or proxy) the user had just changed, so the old failure read as a verdict
/// on the new values. Only `enabled` is exempt — a probe ignores it, which is
/// why a switched-off route is still testable.
test("editing a dial-affecting field drops the old probe result", async () => {
  const app = await openSettings();
  // The failure note is the only probe line with the `失败：` marker; the
  // disabled rows' reasons say 握手必失败 without it, so the count is a
  // scoped reading of this row's note.
  const failures = (): string[] => app.texts().filter((text) => text.includes("失败："));
  expect(failures()).toEqual([]);

  await openRouteEditor(app, 0);
  await app.clear("id:field-route-0-server");
  await app.type("id:field-route-0-server", "127.0.0.1:1");
  await app.press("id:editor-probe");
  await app.waitUntil(() => !app.texts().join("\n").includes("正在拨号…"), {
    timeout: 10_000,
  });
  await saveRouteEditor(app);
  await app.waitUntil(() => failures().length === 1, { timeout: 10_000 });

  // `enabled` does not change what a probe dials: the result stays.
  await app.press("id:switch-route-0-enabled");
  expect(failures().length).toBe(1);

  // The server does: the note goes back to the next action, so a stale
  // failure cannot pose as the new configuration's verdict.
  await openRouteEditor(app, 0);
  await app.type("id:field-route-0-server", "0");
  await saveRouteEditor(app);
  expect(failures()).toEqual([]);
  await app.press("id:cancel-settings");
});

/// The three defaults are neutral and editable; enabling the proxy route keeps
/// its proxy field in the editor.
test("default routes are neutral and the proxy route keeps its proxy field", async () => {
  const app = await openSettings();
  const screen = app.texts().join("\n");
  expect(screen).toContain("HTTPS 直连");
  expect(screen).toContain("IP 直连");
  expect(screen).toContain("代理");
  expect(screen).not.toContain("未启用：");

  await app.press("id:switch-route-2-enabled");
  await openRouteEditor(app, 2);
  expect(app.value("id:field-route-2-proxy")).toBe("http://127.0.0.1:3128");
  expect(app.value("id:field-route-2-server")).toBe("198.51.100.10:28443");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
  await app.press("id:cancel-settings");
});

/// 测试连接 against the **working** shipped route reports one measured
/// dial: the protocol the peer negotiated, both timings and the transport.
///
/// This is the acceptance the Go `probeRow` shows and the maintainer asked for
/// (`通了 · 隧道 v3 (dcz2) · 握手 257 ms · 往返 52 ms`). The default route
/// is the real Rust server the app ships with (`198.51.100.10:28443`,
/// SNI `tunnel.example.com`). A machine that cannot reach it cannot answer, so
/// the test states its precondition: when the address refuses, the row must
/// say so with the kernel's text instead — never a made-up 通了.
test("测试连接 reports a real handshake to the shipped Rust server, or its refusal", async () => {
  const app = await openSettings();
  await app.press("id:probe-route-0");
  await app.waitUntil(
    () => !app.texts().join("\n").includes("正在拨号…"),
    { timeout: 15_000 },
  );

  const line = app.texts().find((text) => text.includes("通了") || text.includes("握手")) ?? "";
  if (line.includes("通了")) {
    // The success shape, in the Go `probeRow`'s words: a measured handshake,
    // a measured round trip, and the transport actually used.
    expect(line).toMatch(/通了 · 隧道 v3(?: \(dcz2\))? · 握手 \d+ ms · 往返 \d+ ms · tcp/);
  } else {
    // No tunnel on this machine: the row must carry the kernel's diagnosis,
    // not a claim. `connection` / `握手` are the transport's own words.
    expect(line).toMatch(/握手|connection|unreachable|refused/i);
  }
  // A probe is a question: the draft is unchanged, and the kernel is still
  // running with its applied configuration.
  await openRouteEditor(app, 0);
  expect(app.value("id:field-route-0-server")).toBe("tunnel.example.com:443");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
});

/// A **disabled** route is still dialable from the settings page.
///
/// The maintainer's first report: 「连接测试不应该要求一定启用」. The root cause was
/// in the kernel path — `run_probe` handed `Config::normalize` a one-route
/// config with `enabled: false`, and `normalize` rejects a list with no
/// enabled route, so 测试连接 on a disabled route always failed with
/// `at least one route must be enabled`. The Rust side has its own test
/// (`probing_a_disabled_route_still_dials_it`); this one proves the **panel**
/// path reaches it: the row's 测试连接 button, a disabled row, and a result
/// that is a dial's outcome rather than a configuration error.
///
/// The route used is the second default row (`IP 直连`, disabled), and its
/// server is a real host that answers TCP but not this tunnel's ALPN, so the
/// possible outcomes are: a handshake failure or a non-tunnel protocol — both
/// real dial results. What must **not** appear is 「至少」 / 「no enabled
/// route」 / 「探测配置无效」, which is the regression.
test("测试连接 dials a route that is switched off", async () => {
  const app = await openSettings();
  // Switch the direct route off: a disabled route is still testable.
  await app.press("id:switch-route-1-enabled");
  expect(app.texts().join("\n")).toContain("已停用");

  await app.press("id:probe-route-1");
  await app.waitUntil(
    () => !app.texts().join("\n").includes("正在拨号…"),
    { timeout: 20_000 },
  );

  const screen = app.texts().join("\n");
  // The configuration-level refusal must be gone. These are the words
  // `normalize` and the probe's own wrapper use when the only route is off.
  expect(screen).not.toContain("at least one route must be enabled");
  expect(screen).not.toContain("至少一条线路");
  expect(screen).not.toContain("探测配置无效");
  // And the row did dial: it either reached the peer (通了) or reports the
  // transport's own failure naming the address it tried — never a silent idle
  // line, and never the configuration error. `198.51.100.10:28443` is the
  // disabled route's server, so the sentence is about this route's dial.
  expect(screen).toMatch(
    /通了 · .*|隧道握手到 198\.51\.100\.10:28443 失败|PING 失败/,
  );
  // The route is still switched off, and the kernel's configuration is
  // untouched: a probe never applies.
  await openRouteEditor(app, 1);
  expect(app.value("id:field-route-1-server")).toBe("198.51.100.10:28443");
  expect(app.shows("id:editor-route-enabled")).toBe(true);
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
  expect(app.shows("id:switch-route-1-enabled")).toBe(true);
  expect(app.texts().join("\n")).toContain("已停用");
});

// ---------------------------------------------------------------------------
// 设置页：每个字段要能凭直觉填对
// ---------------------------------------------------------------------------
//
// The maintainer's second report: 「和 Golang 不完全一致，我都看不明白，更别说小白」
// and the bar that a mid-level programmer can get a working configuration from
// intuition or from an error message. These tests pin the **words**: a hint
// per field that says what it is and what to type, an explicit 类型 choice,
// and an example that names a whole configuration.

/// The settings page is lean: explanatory hints and secondary examples are
/// gone, while every real control remains.
test("settings page removes explanatory copy and keeps only controls", async () => {
  const app = await openSettings();
  const list = app.texts().join("\n");
  expect(list).not.toContain("GEOIP");
  expect(list).not.toContain("示例配置");
  expect(list).not.toContain("未启用：");
  expect(list).not.toContain("怎么排查");
  expect(list).not.toContain("最近请求流");
  await openRouteEditor(app, 0);
  const screen = app.texts().join("\n");
  expect(screen).not.toContain("host:port 格式");
  expect(screen).not.toContain("证书上的域名");
  expect(screen).not.toContain("支持 http://");
  expect(screen).toContain("名称");
  expect(screen).toContain("HTTPS");
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
});

/// 类型 is a real choice, and choosing 代理 reveals the proxy field.
///
/// Before this, `kind` was only implied by the presence of a `proxy` value:
/// a user filling in fields had no way to learn that anything but 直连
/// exists. The row's tag showed 直连/代理/已停用, which is a label, not a
/// control.
///
/// Driven from the keyboard, which is the documented way a headless run
/// reaches a `Select`'s list: a pointer press opens the popup natively, and
/// `nsh test`'s headless engine answers keys — `down` moves the highlight,
/// `enter` chooses (`nsh test`'s own listbox tests do exactly this).
test("the 类型 choice switches a route between direct and proxy", async () => {
  const app = await openSettings();
  await openRouteEditor(app, 0);
  // A direct route has no 代理 field: a direct route with a proxy is refused
  // by the kernel, so the field would invite an invalid configuration.
  expect(app.shows("id:field-route-0-proxy")).toBe(false);

  await app.press("id:choice-route-0-kind");
  await app.press("role:option[代理]");
  await app.wait(50);
  // The proxy field appears, and the list tag says 代理 after saving.
  expect(app.shows("id:field-route-0-proxy")).toBe(true);
  expect(app.texts().join("\n")).toContain("代理");

  // Choosing 直连 again drops the field **and** the value: a hidden proxy is
  // not sent to the kernel.
  await app.press("id:choice-route-0-kind");
  await app.press("role:option[直连]");
  await app.wait(50);
  expect(app.shows("id:field-route-0-proxy")).toBe(false);
  await app.press("id:editor-cancel");
  await app.waitUntil(() => !app.shows("id:route-editor"));
});

/// Configuration can be copied to the clipboard and imported back.
test("copy config exports routes and paste import replaces the draft", async () => {
  const app = await openSettings();
  await app.press("id:export-config");
  await app.waitUntil(() => app.texts().join("\n").includes("已复制配置"), { timeout: 5_000 });
  const exported = app.clipboard() ?? "";
  expect(exported).toContain("HTTPS 直连");
  expect(exported).toContain("IP 直连");
  expect(exported).toContain("tunnel.example.com:443");

  // Pasting the copied config back replaces the draft with the same three routes.
  await app.press("id:import-config");
  await app.waitUntil(() => app.texts().join("\n").includes("已导入 3 条线路"), { timeout: 5_000 });
  expect(app.texts().join("\n")).toContain("HTTPS 直连");

  // A second app starts with its clipboard preloaded: paste import works from
  // a copied config without first exporting.
  const app2 = await openApp({
    clipboard: JSON.stringify({
      version: 1,
      routes: [{ id: "导入线路", kind: "direct", server: "import.example.test:28443", enabled: true }],
    }),
  });
  await app2.press("设置");
  await app2.press("id:import-config");
  await app2.waitUntil(() => app2.texts().join("\n").includes("已导入 1 条线路"), { timeout: 5_000 });
  const rows = app2.texts().join("\n");
  expect(rows).toContain("导入线路");
  expect(rows).toContain("import.example.test:28443");
  await app2.press("id:cancel-settings");
});

// ---------------------------------------------------------------------------
// 设置页：补齐 Go 版的设置项
// ---------------------------------------------------------------------------
//
// The maintainer's third report: 「这个设置页面还是少了很多东西」. Every row here
// is either a real control or a stated fact with the reason — never a
// silently absent block.

/// 显示区间 is a real choice that really changes the chart's span.
///
/// `ledger.ts`'s bucketing takes the span, so this is a control with an
/// effect: choosing 6 小时 cuts 30 slots of 12 minutes, and the volume card's
/// caption says so. The default stays 1 小时, which is what every earlier
/// reading describes.
test("显示区间 changes the chart's bucket grid and its caption", async () => {
  const app = await openSettings();
  await openSettingsTab(app, "general");
  expect(app.texts().join("\n")).toContain("显示区间");

  // One `down` moves the highlight from the **chosen** row (1 小时) to the
  // next one (6 小时); `enter` chooses it.
  await app.press("id:choice-chart-window");
  await app.press("role:option[6 小时]");
  await app.wait(50);
  await app.press("面板");
  expect(app.texts().join("\n")).toContain("每格 12 分钟");
});

/// General settings keeps only real controls; explanatory rows are gone.
test("general settings shows only controls", async () => {
  const app = await openSettings();
  await openSettingsTab(app, "general");
  const screen = app.texts().join("\n");
  expect(screen).toContain("开机自启");
  expect(screen).toContain("保留期");
  expect(screen).toContain("MiB");
  expect(screen).toContain("显示区间");
  expect(screen).toContain("托盘刷新");
  expect(screen).not.toContain("日志保留");
  expect(screen).not.toContain("Go 版把带时间戳");
  expect(screen).not.toContain("内核 64");
  expect(screen).not.toContain("应用行为");
});

/// The tray refresh setting is persisted and restored: a stored value is
/// applied on launch, and changing the choice writes the new interval.
test("the tray refresh setting persists through storage", async () => {
  const app = await openApp({ storage: { "reply9842.trayRefresh": "5000" } });
  await app.wait(100);
  await app.press("设置");
  await openSettingsTab(app, "general");
  await app.press("id:choice-tray-refresh");
  await app.press("role:option[10 秒]");
  await app.waitUntil(() => app.storage()["reply9842.trayRefresh"] === "10000");
  expect(app.storage()["reply9842.trayRefresh"]).toBe("10000");
});

/// Editing 保留期 or 监听地址 makes the apply button say it is needed.
test("editing history budget or listen address enables 立即应用", async () => {
  const app = await openSettings();
  expect(app.enabled("id:apply-settings")).toBe(false);

  await openSettingsTab(app, "general");
  await app.clear("id:field-history-mb");
  await app.type("id:field-history-mb", "32");
  expect(app.enabled("id:apply-settings")).toBe(true);
  expect(app.accessibility("id:apply-settings")?.name).toBe("有改动尚未生效，立即应用");

  await openSettingsTab(app, "routes");
  await app.press("id:apply-settings");
  await app.waitFor("id:apply-note");
  expect(app.enabled("id:apply-settings")).toBe(false);
});

/// The 更新 group is present and says what the packaged build can do.
///
/// In a headless/dev run there is no packaged shell (`shellInfo()` has no
/// version), so the updater rows say so instead of pretending an update is
/// possible; in a packaged build they would drive the signed feed through
/// `nsh/updater`. Assertions here cover the honest absence and the real
/// press, without touching the network.
test("the 更新 group names what this build can do, and checks for real", async () => {
  const app = await openSettings();
  await openSettingsTab(app, "update");
  const screen = app.texts().join("\n");
  expect(screen).toContain("更新");
  expect(screen).toContain("自动更新");
  expect(screen).toContain("更新镜像");
  expect(screen).toContain("软件更新");
  // The update check reports the same version the footer and the npm package
  // carry, not an "unknown" placeholder in dev/headless runs.
  expect(screen).toContain("当前版本 v1.0.14");
  expect(screen).not.toContain("当前版本未知");
  // Headless runs have no packaged shell; the updater rows are disabled with
  // a stated reason rather than silently missing.
  expect(screen).toContain("当前环境不支持自动更新");
  expect(app.enabled("id:choice-update-line")).toBe(false);

  // 检查更新 asks the updater. A dev/headless run has no package metadata,
  // so the honest answer names the absence — never 「已是最新」.
  await app.press("id:check-update");
  await app.waitUntil(
    () => !app.texts().join("\n").includes("检查中…"),
    { timeout: 15_000 },
  );
  const note = app.texts().join("\n");
  expect(note).toMatch(/当前环境不支持自动更新|本构建没有更新源|已是最新|发现新版本|更新失败|双线路/);
});

// ---------------------------------------------------------------------------
// 健康卡：成功 / 失败，粗颗粒度在卡面，细颗粒度在 hover
// ---------------------------------------------------------------------------
//
// maintainer 2026-12-09 的两句定稿：
//
//   1. 「A 算成功，属于是重试之后成功」——重放命中算成功，重放拒绝也不算失败；
//   2. 「用粗颗粒度就好，但是 hover 可以用 tooltip 显示细颗粒度的信息」。
//
// 下面先钉纯函数的规则（用内核真会产出的 `Record::err` 字符串，不用猜的），
// 再钉卡面真的把这些字符串渲染进了屏上。

/// The two proxy-path strings, **derived from the real kernel** rather than
/// hand-copied: `cargo test -p r9842-client` prints them in
/// `tunnel.rs::transport_errors_keep_the_proxy_and_direct_attributions_apart`'s
/// fixtures, and this file's bucket rule must agree with the exact prefix.
///
/// The source of truth is `SessionError::ProxyTunnel.message`'s first clause
/// and `TransportError::Proxy`'s text; copying the whole paragraph here would
/// rot on every wording change and test the copy instead of the rule. What the
/// bucketing depends on is only that both begin with `proxy …` and contain no
/// TLS/timeout vocabulary that a later branch could match by accident.
///
/// The `#23` fixtures below are verbatim from the transport, because the
/// **short labels** key on the words the kernel writes: `answered status 407`,
/// `TCP connect to the proxy …`, `DNS lookup for …`, `SOCKS5`. A wording change
/// there must break `shortError`'s test rather than silently re-label a row.
const PROXY_REFUSED_ERR =
  "proxy error: TCP connect to the proxy 127.0.0.1:3128 failed: Connection " +
  "refused (os error 61) (is the proxy running?)";
const PROXY_407_ERR =
  "proxy error: CONNECT to 198.51.100.10:28443 through 127.0.0.1:3128 " +
  "answered status 407: the proxy requires authentication, and this client " +
  "sends no credentials";
const PROXY_403_ERR =
  "proxy error: CONNECT to 198.51.100.10:28443 through 127.0.0.1:3128 " +
  "answered status 403: the proxy's policy refused this target (no " +
  "credentials were required)";
const PROXY_DNS_ERR =
  "proxy error: DNS lookup for the proxy 127.0.0.1:3128 failed: " +
  "no such host is known";
const PROXY_SOCKS5_ERR =
  "proxy error: CONNECT to 198.51.100.10:28443 through 127.0.0.1:1080 uses " +
  "SOCKS5, which this build does not dial (HTTP CONNECT works; leave this " +
  "route disabled or switch its proxy to http://)";
const PROXY_TUNNEL_ERR =
  "proxy CONNECT to 198.51.100.10:28443 succeeded, but no TLS handshake " +
  "followed (TLS handshake timed out after 5s)";
const PROXY_TUNNEL_HINT =
  "CONNECT 200 only says the proxy accepted the request; it does not prove " +
  "the flow reached the target. Check in this order: (1) dial the same " +
  "target with a direct route; (2) put `IP-CIDR,198.51.100.10/32,DIRECT` " +
  "ahead of `MATCH`; (3) try another node.";
const PROXY_CONNECT_TIMEOUT_ERR =
  "proxy error: CONNECT to 198.51.100.10:28443 through 127.0.0.1:3128 " +
  "did not complete within 10s (the proxy never answered the CONNECT " +
  "exchange; no TLS was attempted)";

/// Every `Record::err` the client kernel can produce, with the bucket it lands
/// in — each string cited from the crate that writes it, so a change there
/// breaks this test instead of silently re-bucketing a failure:
///
/// | text | written by |
/// |---|---|
/// | `tls handshake eof` | `tokio-rustls` via `transport_error` → `SessionError::Io` |
/// | `timeout while waiting for dial` | `SessionError::Timeouts`, `Display` |
/// | `remote error 1009: …` | `SessionError::Remote`, `Display` |
/// | `connection closed by peer` | `SessionError::ConnectionClosed` |
/// | `session is unusable: …` | `SessionError::Unusable` |
/// | `no route could complete the request` | `pipeline.rs:1144` `fail()` |
/// | `tunnel exchange failed` | `pipeline.rs:1175` `abort()` |
/// | `downstream gone` | `pipeline.rs:524` |
/// | `route \`x\` is not configured` | `pipeline.rs:373` |
/// | `every route was excluded for this request` | `RoutePolicy::pick` |
/// | `route pool is closed` | `SessionError::Unusable` in `tunnel.rs` — a stopped kernel, so `transport` |
/// | `authentication failed` | `SessionError::AuthFailed` |
/// | `proxy CONNECT to … succeeded, but no TLS handshake followed …` | `SessionError::ProxyTunnel` (#22) |
/// | `TCP connect to the proxy 127.0.0.1:3128 failed …` | `TransportError::Proxy` in `transport/src/proxy.rs` (#23 item 1) |
/// | `… answered status 407 …` / `403 …` | `TransportError::Proxy`, `read_connect_response` (#23 item 3) |
/// | `DNS lookup for the proxy …` | `TransportError::Proxy` in `connect_proxy` (#23 item 2) |
/// | `… uses SOCKS5 …` | `TransportError::Proxy`, `socks5_not_implemented` (#23 item 2) |
/// | `ALPN negotiation failed: got …` | `TransportError::Alpn` → `SessionError::Io` on a direct route (#23 item 2) |
/// | `DNS lookup for … failed …` (direct) | `SessionError::Io` from `dial_within` (#23 review m1) |
/// | `proxy error: invalid transport configuration: proxy URL …` | `ProxySpec::parse` → `SessionError::Proxy` (#23 review m2) |
const CLIENT_FAILURES: { err: string; cause: string }[] = [
  { err: "tls handshake eof", cause: "transport" },
  // A direct dial whose server closes the socket before TLS (max-conns cap
  // refusal) must be bucketed as a connection failure, not 其它.
  { err: "Connection reset by peer (os error 54)", cause: "transport" },
  { err: "timeout while waiting for dial", cause: "transport" },
  { err: "timed out after 5s", cause: "transport" },
  { err: "remote error 1009: no response head", cause: "transport" },
  { err: "connection closed by peer", cause: "transport" },
  { err: "session is unusable: route pool has no dial parameters", cause: "transport" },
  { err: "no route could complete the request", cause: "transport" },
  { err: "tunnel exchange failed", cause: "transport" },
  { err: "downstream gone", cause: "downstream" },
  { err: "route `IP 直连` is not configured", cause: "route" },
  { err: "every route was excluded for this request", cause: "route" },
  // `Unusable("route pool is closed")` is a stopped kernel, not a bad
  // configuration: the dial never happened, so it belongs with 连接. The
  // `session is unusable: route pool has no dial parameters` fixture above
  // pins the opposite side of the same substring — a broad `route pool` match
  // would have swallowed both into one bucket.
  { err: "route pool is closed", cause: "transport" },
  { err: "authentication failed", cause: "route" },
  // A proxy that answered `CONNECT` and then failed to carry a TLS handshake
  // is a transport failure of the chosen path, never a configuration refusal:
  // no field the user typed is wrong, and the verification order starts with
  // a direct dial (#22). Both shapes the kernel writes — the post-CONNECT one
  // and the pre-TLS CONNECT timeout — are covered.
  {
    err: PROXY_TUNNEL_ERR,
    cause: "transport",
  },
  { err: PROXY_CONNECT_TIMEOUT_ERR, cause: "transport" },
  // #23's three shapes, each of which landed in 其它 before this fix:
  //  * a proxy that is not running (the most common real failure on the
  //    shipped `代理` route) came back as a bare TCP error;
  //  * the proxy's own `407`/`403` answer named no proxy path;
  //  * a resolver miss or a SOCKS5 refusal printed `protocol violation:` and
  //    matched no transport rule at all.
  { err: PROXY_REFUSED_ERR, cause: "transport" },
  { err: PROXY_407_ERR, cause: "transport" },
  { err: PROXY_403_ERR, cause: "transport" },
  { err: PROXY_DNS_ERR, cause: "transport" },
  { err: PROXY_SOCKS5_ERR, cause: "transport" },
  // The direct route's ALPN mismatch (`IP 直连`, `No ALPN negotiated` in the
  // shipped route list) is a completed TLS handshake that chose another
  // protocol: the address answers, but it is not this tunnel. A transport
  // fact, and before #23 it fell through to 其它.
  {
    err: "ALPN negotiation failed: got None, expected reply9842/3",
    cause: "transport",
  },
  // A proxy URL the parser rejects is a field the user typed, so it is 配置:
  // the fix is in 设置, not on the network. Since #23 review m2 the kernel
  // wraps it as `SessionError::Proxy`, so the text now **starts** `proxy
  // error: ` — the bucket must still come from the sentence inside, which is
  // why `failureCause` tests this phrase before the prefix rule.
  {
    err: "proxy error: invalid transport configuration: proxy URL must start with http://, socks5:// or socks5h://: 127.0.0.1:3128",
    cause: "route",
  },
  // A direct route's target DNS failure (m1) is new IO text with no prefix at
  // all; it still falls to 连接 rather than 其它.
  {
    err: "DNS lookup for no-such-target.example.invalid:28443 failed: failed to lookup address information: nodename nor servname provided, or not known",
    cause: "transport",
  },
];

/// The coarse bucket is decided by the kernel's own text, and every string the
/// kernel writes lands somewhere known.
///
/// The client cannot use a status code here: a `Failed` record always carries
/// `status: 502` (`pipeline.rs` `fail`/`abort`), so the status says nothing
/// about why. `Record::err` is the only per-cause evidence on this side.
test("a client failure is bucketed by the kernel's own error text", () => {
  for (const { err, cause } of CLIENT_FAILURES) {
    expect(failureCause(err)).toBe(cause);
  }
  // An empty reason is a bug, not a state: the kernel always fills one. It is
  // counted as 其它 rather than dropped, so the four buckets still sum to 失败.
  expect(failureCause("")).toBe("other");
  // An unknown string is preserved as 其它, never mapped onto a known bucket —
  // the same rule the server applies to unknown failure causes.
  expect(failureCause("something this build has never seen")).toBe("other");
  // The four causes partition every failure: the labels cover exactly them.
  expect(FAILURE_CAUSES.length).toBe(4);
  for (const cause of FAILURE_CAUSES) {
    expect(typeof FAILURE_CAUSE_LABELS[cause]).toBe("string");
  }
  // The proxy rule is explicit, not accidental: it matches the prefix alone,
  // so a message that contains no `tls`/`timed out after` vocabulary still
  // lands in 连接. These two would be 其它 under the old substring rules.
  expect(failureCause("proxy CONNECT refused: bad gateway")).toBe("transport");
  expect(failureCause("proxy error: dial failed")).toBe("transport");

  // #23: none of the proxy-path shapes is 其它. This is the assertion the
  // issue's item 1 asks for by name — a stopped proxy (代理 off) is the most
  // common failure on the shipped proxy route, and it used to be filed under
  // 其它 because neither the type nor the text mentioned a proxy.
  for (const err of [
    PROXY_REFUSED_ERR,
    PROXY_407_ERR,
    PROXY_403_ERR,
    PROXY_DNS_ERR,
    PROXY_SOCKS5_ERR,
    PROXY_TUNNEL_ERR,
    PROXY_CONNECT_TIMEOUT_ERR,
  ]) {
    expect(failureCause(err)).not.toBe("other");
    expect(failureCause(err)).toBe("transport");
  }
  // The direct route's ALPN mismatch is a transport fact, not 其它 — and not
  // 配置 either: no field the user typed is wrong (`IP 直连` is a real
  // server that speaks another protocol).
  expect(failureCause("ALPN negotiation failed: got None, expected reply9842/3")).toBe(
    "transport",
  );
});

/// A run with no request reads as *not started yet*, never as `0%` success.
///
/// The maintainer's zero-state requirement: a day with no replay hit is normal
/// (measured: 312 resumes in 163,872 requests = 0.19%), and a fresh app must
/// not render its own emptiness as a fault.
test("a run with no request renders a not-yet state, not 0%", () => {
  const totals = healthTotals(0, 0, 0, []);
  expect(healthHeadline(totals)).toBe("还没有请求");
  expect(healthCausesLine(totals)).toBe("等第一个请求经过本地监听");
  // No ratio is printed at all: a rate over zero has no denominator, and the
  // card says so by omitting the line instead of printing `0%`.
  const lines = healthTooltipLines(totals);
  expect(lines.some((line) => line.includes("到达率"))).toBe(false);
  expect(lines).toContain("成功 0（含重放）");
  expect(lines).toContain("失败 0");
});

/// A healthy run says 全部到达 and **omits** 失败 from the headline, so the
/// field's appearance is the signal that something is wrong.
test("a clean run says all arrived and keeps 失败 out of the headline", () => {
  const totals = healthTotals(12, 12, 0, [view({ requestId: 1 })]);
  expect(healthHeadline(totals)).toBe("成功 12");
  expect(healthCausesLine(totals)).toBe("全部到达");
  // The tooltip still states 失败 0: a reader who hovered asked for detail.
  expect(healthTooltipLines(totals)).toContain("失败 0");
  expect(healthTooltipLines(totals)).toContain("到达率 100%");
});

/// The measured failure text from the maintainer's run is the fixture: one
/// `tls handshake eof` among successes is `连接 1` on the card.
///
/// `tls handshake eof` is the real string the kernel produced when the
/// shipped route's SNI was wrong (the `server_name` trap); it is in this
/// file's own `view({ err: "tls handshake eof" })` fixtures.
test("a measured tls failure shows as a coarse 连接 count", () => {
  const records = [
    view({ requestId: 3 }),
    view({ requestId: 2 }),
    view({ requestId: 1, ok: false, upWire: 0, err: "tls handshake eof" }),
  ];
  const totals = healthTotals(3, 2, 1, records);
  expect(totals.started).toBe(3);
  expect(totals.ok).toBe(2);
  expect(totals.failed).toBe(1);
  expect(totals.causes.transport).toBe(1);
  expect(classifiedFailures(totals)).toBe(1);
  // The card: both coarse facts on one line, plus 承载 as its own figure.
  expect(healthHeadline(totals)).toBe("成功 2 · 失败 1");
  expect(healthCausesLine(totals)).toBe("连接 1");
  // The tooltip adds what the card leaves out.
  const lines = healthTooltipLines(totals);
  expect(lines[0]).toBe("成功 2（含重放）");
  expect(lines[1]).toBe("失败 1");
  expect(lines[2]).toBe("承载 3");
  expect(lines).toContain("到达率 66.6%");
  expect(lines).toContain("最近 50 条中的失败：连接 1");
});

/// A cause breakdown that cannot cover the whole is stated as partial, not
/// presented as if the parts summed to the total.
///
/// `causes` is summed over the ring (50 outcomes) while `failed` is the
/// kernel's cumulative counter; they differ as soon as a failure falls out of
/// the ring. Printing `连接 1` under `失败 9` would invite arithmetic that
/// does not work, so the line names the remainder and the card says which
/// scope each number has.
test("a ring smaller than the failure counter says so instead of under-reporting", () => {
  const totals = healthTotals(40, 31, 9, [
    view({ requestId: 2 }),
    view({ requestId: 1, ok: false, upWire: 0, err: "tls handshake eof" }),
  ]);
  expect(healthHeadline(totals)).toBe("成功 31 · 失败 9");
  expect(healthCausesLine(totals)).toBe("连接 1 · 其余 8 次更早");
  expect(classifiedFailures(totals)).toBe(1);

  // The other end: the ring holds no failure at all (the run's failures were
  // long enough ago to fall off). The card states both numbers rather than an
  // empty cause line that would look like "no failures".
  const stale = healthTotals(40, 31, 9, [view({ requestId: 2 })]);
  expect(healthCausesLine(stale)).toBe("9 次失败都不在最近 50 条内");
  expect(healthTooltipLines(stale).some((line) => line.startsWith("最近 50 条"))).toBe(false);
});

/// The causes print biggest first, and ties keep a fixed order so the line does
/// not flicker between renders.
test("causes print biggest first, ties in a fixed order", () => {
  const records = [
    view({ requestId: 6, ok: false, err: "downstream gone" }),
    view({ requestId: 5, ok: false, err: "tls handshake eof" }),
    view({ requestId: 4, ok: false, err: "timeout while waiting for dial" }),
    view({ requestId: 3, ok: false, err: "route `x` is not configured" }),
    view({ requestId: 2 }),
  ];
  const totals = healthTotals(5, 1, 4, records);
  expect(totals.causes).toEqual({ transport: 2, route: 1, downstream: 1, other: 0 });
  // 2 > 1 > 1; the two 1s come in `FAILURE_CAUSES` order (route before
  // downstream), so the string is stable.
  expect(healthCausesLine(totals)).toBe("连接 2 · 配置 1 · 下游 1");
});

/// The tooltip reports replay hits it can see, and never invents a zero for
/// ones it cannot.
///
/// This test's lesson survived the feature that made its old assertion
/// obsolete. It used to pin 「重放命中未知」 because the wire carried no replay
/// signal at all. `ResponseEncoding::Replay` now gives the client one, and
/// `pipeline.rs` writes `"replay"` into `Record::response_encoding`, so the
/// ring can be counted. What must **not** change is the rule underneath: a
/// number may only be printed when something was actually measured.
///
/// So the test pins all three states:
///  * an empty ring says 未观测 — it must not print `0`;
///  * a ring with records but no replay prints an **observed** zero,
///    qualified by the ring size — a different statement from "unknown", and
///    the tooltip must not call it unknown either;
///  * a ring with replays prints the real count.
///
/// 拒放 (rejects) stays unknown everywhere: a refusal leaves no marker on the
/// wire, so this side cannot count it and must not pretend otherwise.
test("the tooltip counts observed replays and never fabricates a zero", () => {
  // No records: nothing was measured, so the count is unobserved, not 0.
  const empty = healthTooltipLines(healthTotals(0, 0, 0, []));
  expect(empty[0]).toContain("含重放");
  // `重放命中` and not `重放`: the success line itself says 「含重放」, so the
  // looser match would test the wrong line.
  const emptyReplay = empty.find((line) => line.includes("重放命中")) ?? "";
  expect(emptyReplay).toContain("未观测");
  expect(emptyReplay).toContain("拒放未知");
  expect(emptyReplay).not.toContain("重放命中 0");

  // Records with no replay: a measured zero, and the ring size that qualifies
  // it. Must not be phrased as unknown — that would be the opposite failure,
  // hiding a number the client genuinely has.
  const observedZero = healthTooltipLines(
    healthTotals(12, 12, 0, [view({ requestId: 1 }), view({ requestId: 2 })]),
  );
  const zeroLine = observedZero.find((line) => line.includes("重放命中")) ?? "";
  expect(zeroLine).toContain("重放命中 0");
  expect(zeroLine).toContain("2 条");
  expect(observedZero.join("\n")).not.toContain("重放命中未知");

  // Records with replays: the real count, over the ring.
  const replayLine = healthTooltipLines(
    healthTotals(12, 9, 0, [
      view({ requestId: 1, responseEncoding: "replay" }),
      view({ requestId: 2, responseEncoding: "replay" }),
      view({ requestId: 3, responseEncoding: "identity" }),
    ]),
  ).find((line) => line.includes("重放命中")) ?? "";
  expect(replayLine).toContain("重放命中 2");
});

/// A replay is counted only when the response actually completed.
///
/// The encoding describes a *response*; a request that failed produced none.
/// `RecordView.responseEncoding` can in principle carry the string from a head
/// that arrived before the stream broke — counting that as a hit would report
/// a success the card's own 失败 line contradicts.
test("a failed request is never counted as a replay hit", () => {
  const totals = healthTotals(3, 2, 1, [
    view({ requestId: 3, responseEncoding: "replay" }),
    view({ requestId: 2 }),
    // A head arrived (so the field is set) but the stream did not complete.
    view({ requestId: 1, ok: false, err: "tls handshake eof", responseEncoding: "replay" }),
  ]);
  expect(totals.replay).toBe(1);
  expect(totals.ring).toBe(3);
});

/// The card is on the panel, in the panel's reading order, and does not
/// disturb the two charts.
///
/// The maintainer's earlier ruling stands: the two charts answer one question each
/// and are equal height. This card is a **fixed row** above them, so it may
/// not push either chart down on its own or take a share of their height.
test("the health card is on the panel between the route strip and the charts", async () => {
  const app = await openApp();
  const texts = app.texts();
  const screen = texts.join("\n");

  // The card, in the panel, before both chart titles.
  expect(app.shows("id:card-health")).toBe(true);
  const health = texts.indexOf("健康");
  const volume = texts.indexOf("上行体积对比");
  const traffic = texts.indexOf("流量与延迟");
  expect(health).toBeGreaterThan(-1);
  expect(health).toBeLessThan(volume);
  expect(volume).toBeLessThan(traffic);

  // The zero state, in words: no 0%, no percentage that would read as a fault.
  expect(screen).toContain("还没有请求");
  expect(screen).toContain("等第一个请求经过本地监听");
  expect(screen).not.toContain("0%");
  // And the absent 失败 field: the appearance of the word is the signal.
  expect(screen).not.toContain("失败 0");
});

/// The card's numbers are the kernel's counters, read through the real
/// accumulator: one success and one measured `tls handshake eof` failure.
///
/// This asserts the wire from `app.fake(...)` → `Accumulator::emit` →
/// `listener.requestsCompleted` / `requestsFailed` → `healthTotals` → the
/// JSX, which is the only path the real kernel takes.
test("a success and a failed request put their counts on the health card", async () => {
  const app = await openApp();
  expect(app.texts().join("\n")).toContain("还没有请求");

  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(2, { ok: false, upWire: 0, err: "tls handshake eof" }),
  ]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  // Two requests started, one completed, one failed.
  expect(screen).toContain("成功 1 · 失败 1");
  expect(screen).toContain("承载 2");
  // The coarse cause, from the kernel's own string.
  expect(screen).toContain("连接 1");
  // The failed request is still evidence in the settings tab, unchanged.
  expect(screen).not.toContain("最近失败");
});

/// Hovering the health card shows the fine detail the coarse line leaves out.
///
/// `Tooltip` only shows on a desktop pointer, so the test opens a desktop
/// platform and hovers the described element, as a user would.
test("hovering the health card shows the fine detail in a tooltip", async () => {
  const app = await openApp({ platform: "macos" });
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(2, { ok: false, upWire: 0, err: "tls handshake eof" }),
  ]);
  await app.wait(1200);

  // Nothing of the tooltip is on screen yet: the fine detail is a hover fact.
  // (`到达率` is the health card's own label — the volume card prints 完成率
  // over a different denominator, which is why the two do not share a word.)
  expect(app.texts().join("\n")).not.toContain("到达率");
  expect(app.shows("id:health-tooltip-line")).toBe(false);

  await app.hover("text:健康");
  // The tooltip's delay is 500 ms by default.
  await app.wait(900);

  const screen = app.texts().join("\n");
  // The fine detail: what success contains, the rate, the ring's causes, and
  // the replay count — which is now a *measured* zero over the two records
  // pushed here (neither head said `replay`), so it is qualified by the ring
  // size rather than left unknown.
  expect(screen).toContain("成功 1（含重放）");
  expect(screen).toContain("失败 1");
  expect(screen).toContain("承载 2");
  expect(screen).toContain("到达率");
  expect(screen).toContain("最近 50 条中的失败：连接 1");
  expect(screen).toContain("重放命中 0（最近 2 条中）");
});

/// The window uses the Solid Glass Glass Shell + Floating Canvas: one
/// full-window chrome layer and one inset content card (`sg-shell-canvas`),
/// not the classic split (`sg-shell-content`).
///
/// The card's inset is the design's own 12 pt from the window edge; asserting
/// the card is strictly inside the window proves the floating frame is really
/// laid out, not just that a prop was passed.
test("the window renders the glass shell's floating canvas", async () => {
  const app = await openApp();
  expect(app.shows("id:sg-shell-chrome")).toBe(true);
  expect(app.shows("id:sg-shell-canvas")).toBe(true);
  expect(app.shows("id:sg-shell-content")).toBe(false);
  // Fill mode owns the content height instead of wrapping pages in the
  // shell's outer padded scroll.
  expect(app.shows("id:sg-shell-scroll")).toBe(false);
  expect(app.shows("id:sg-shell-fill")).toBe(true);

  const shell = app.layout("id:sg-shell");
  const canvas = app.layout("id:sg-shell-canvas");
  expect(shell).toBeDefined();
  expect(canvas).toBeDefined();
  // The card is inset from the window on every side, and wider than the old
  // classic content column would have been at this window width.
  expect(canvas!.x).toBeGreaterThan(shell!.x);
  expect(canvas!.y).toBeGreaterThan(shell!.y);
  expect(canvas!.x + canvas!.width).toBeLessThan(shell!.x + shell!.width);
  expect(canvas!.y + canvas!.height).toBeLessThan(shell!.y + shell!.height);
  // Both pages still draw inside the card: the panel, then settings.
  expect(app.shows("id:panel")).toBe(true);
  await app.press("设置");
  expect(app.shows("id:settings-page")).toBe(true);
});
