import { expect, open, test } from "nsh/test";
import {
  axisTicks,
  bucketLatencyMs,
  bucketSeries,
  bucketTrafficBytes,
  bucketsWithVolume,
  clockHM,
  clockOf,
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
  pairText,
  peakTrafficBucket,
  peakVolumeBucket,
  perMinute,
  plotFrame,
  plotY,
  ratioText,
  rowVerdict,
  savedBytes,
  savedShare,
  savingsHeadline,
  shortPath,
  slotSpanText,
  sumRecords,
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
} from "./ledger";

/// # What this file proves
///
/// Two things, and the second is the one that matters:
///
///  1. the panel's **arithmetic and formatting** are right on the numbers the
///     Owner measured through the Rust chain (2026-12-06);
///  2. the **screen shows those numbers** — the hero card's text is read out
///     of the rendered tree, not asserted from a helper.
///
/// (2) needs the native module's `push` fake, which writes one whole `Record`
/// into the very accumulator the kernel feeds. So the assertion is about the
/// code path a real request takes, not a second implementation written for
/// tests: `app.fake(...)` -> `Accumulator::emit` -> `listener.recent()` /
/// `listener.upRaw` -> `ledger.ts` -> the JSX.

/// The three requests the Owner measured, as the kernel's `Record` carried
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
    route: "本地隧道(Rust)",
    transport: "tcp",
    err: "",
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
    route: "本地隧道(Rust)",
    transport: "tcp",
    err: "",
    ...overrides,
  };
}

// ---------------------------------------------------------------------------
// (1) The arithmetic and the formatting, against the measured numbers
// ---------------------------------------------------------------------------

/// `formatSaved(103883, 1801)` is the exact string the Owner asked for.
///
/// This is the unit the whole screen is a view of: bytes saved, in real units,
/// with the ratio that produced them. `103,883 B` in and `1,801 B` out saved
/// `102,082 B`, which is `99.7 KB` — printed as `100 KB` at the precision a
/// headline needs.
test("formatSaved states the saving in KB and the ratio, from the measured pair", () => {
  expect(formatSaved(103_883, 1_801)).toBe("省下 100 KB (57.7×)");
  // The zstd request: a real but modest win, and its own ratio.
  expect(formatSaved(103_883, 38_244)).toBe("省下 64 KB (2.7×)");
  // The third dcz2 request.
  expect(formatSaved(112_793, 5_448)).toBe("省下 105 KB (20.7×)");
});

/// A body that grew says so, in the direction it grew.
///
/// The tunnel's frame header is overhead on a small body: 72 bytes in, 338
/// bytes on the wire. `省下 -266 B` would be a contradiction to decode; the
/// honest text is the positive amount and the word 多花.
test("a request that grew is overhead, never a negative saving", () => {
  expect(formatSaved(72, 338)).toBe("多花 266 B");
  expect(savingsHeadline({ requests: 1, upRaw: 72, upWire: 338 })).toBe("多花 266 B");
  expect(savedBytes({ requests: 1, upRaw: 72, upWire: 338 })).toBe(-266);
  // And a request that moved nothing has no headline at all.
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

test("a ratio exists only where something actually shrank", () => {
  expect(ratioText(103_883, 1_801)).toBe("57.7×");
  expect(ratioText(103_883, 38_244)).toBe("2.7×");
  expect(ratioText(72, 338)).toBe(null);
  expect(ratioText(0, 0)).toBe(null);
  expect(ratioText(500, 500)).toBe(null);
});

test("a row's verdict names its own case", () => {
  // The hit: a ratio.
  expect(rowVerdict(103_883, 1_801, "dcz2")).toBe("57.7×");
  // The miss: also a ratio, but the row's dot and colour say zstd.
  expect(rowVerdict(103_883, 38_244, "zstd")).toBe("2.7×");
  // The overhead: the positive amount, prefixed.
  expect(rowVerdict(72, 338, "identity")).toBe("+266 B");
  // Nothing shrank and nothing grew.
  expect(rowVerdict(500, 500, "identity")).toBe("未压缩");
  expect(overheadBytes(72, 338)).toBe(266);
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

// ---------------------------------------------------------------------------
// (2) The screen: the numbers the ledger computes are on it
// ---------------------------------------------------------------------------

/// Fed one measured request, the panel's hero card shows its saving.
///
/// This is the assertion the Owner asked for: the rendered tree's text must
/// carry `省下 100 KB` and the exact pair `103,883 B → 1,801 B`. It goes
/// through the native module's `push` fake into the live accumulator, so the
/// figure is produced by the same code a real `Event::Completed` takes.
test("the hero shows a measured dcz2 request's saving", async () => {
  const app = await open("./App.tsx");
  // Before any request: no hero, and the card says what it is waiting for.
  // The check is on the headline figure, not on the bare word: the chart
  // captions below legitimately say `绿=省下`, and a substring test on `省下 `
  // would fail on a legend that explains a chart with no hero in it.
  expect(app.texts().join("\n")).toContain("这个窗口里还没有请求");
  expect(app.texts().join("\n")).not.toContain("省下 1");

  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");
  // The hero's number and its unit are separate `<Text>`s, so the pair is
  // asserted as it is on screen: `100` then `KB`, then the verb.
  expect(texts).toContain("100");
  expect(texts).toContain("KB");
  expect(screen).toContain("省下");
  // The exact pair under it, unrounded — the evidence for the headline.
  expect(screen).toContain("103,883 B → 1,801 B");
  // The ratio and the count are captions beside the byte count.
  expect(screen).toContain("57.7×");
  expect(screen).toContain("1 条已完成请求");
  // The stream's own row carries the same pair and the encoding's name.
  expect(screen).toContain("dcz2");
  // And the per-request figure the Owner gave as `formatSaved`'s example.
  expect(formatSaved(103_883, 1_801)).toBe("省下 100 KB (57.7×)");
});

/// Three measured requests: the hero's total, and the stream's three rows
/// with their three different verdicts.
///
/// This is the honesty test: a dcz2 hit, a zstd miss and the third dcz2 must
/// be **distinguishable** on one screen — not three identical-looking rows.
test("the screen keeps a hit, a miss and an overhead apart", async () => {
  const app = await open("./App.tsx");
  await app.fake("reply9842-native/accumulator", "push", [asRecord(0)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [asRecord(2)]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");
  // The hero: 320,559 → 45,493, a 269 KB saving, 86% fewer bytes.
  expect(screen).toContain("320,559 B → 45,493 B");
  expect(texts).toContain("269");
  expect(screen).toContain("3 条已完成请求");
  expect(screen).toContain("减少 86%");
  // Each row's pair, exact.
  expect(screen).toContain("103,883 B → 38,244 B");
  expect(screen).toContain("103,883 B → 1,801 B");
  expect(screen).toContain("112,793 B → 5,448 B");
  // The hit's ratio and the miss's ratio are both on screen and different.
  expect(screen).toContain("57.7×");
  expect(screen).toContain("20.7×");
  expect(screen).toContain("2.7×");
  // Every encoding name is printed as the kernel reported it.
  expect(texts.filter((text) => text === "dcz2").length).toBe(2);
  expect(texts.filter((text) => text === "zstd").length).toBe(1);
});

/// A 72 B body that enters as 338 B is `+266 B`, in the danger colour, and
/// the hero says 多花 — never a negative saving.
test("an inflated small request reads as overhead on the screen", async () => {
  const app = await open("./App.tsx");
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(0, {
      upRaw: 72,
      upWire: 338,
      requestEncoding: "identity",
      deltaReusedBytes: 0,
    }),
  ]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");
  // The row: the real pair and the positive overhead.
  expect(screen).toContain("72 B → 338 B");
  expect(screen).toContain("+266 B");
  // The hero: the same 266, in the direction it went.
  expect(screen).toContain("多花");
  expect(screen).toContain("266");
  // The regression this guards: a negative saving anywhere.
  expect(screen).not.toContain("省下 -");
  expect(texts.filter((text) => text.startsWith("省下 ")).length).toBe(0);
  // The encoding is the one that did it, printed as it came.
  expect(texts.filter((text) => text === "identity").length).toBeGreaterThan(0);
});

/// The three scales answer three different questions from the same records.
test("the scale control switches what the hero totalled", async () => {
  const app = await open("./App.tsx");
  for (const index of [0, 1, 2]) {
    await app.fake("reply9842-native/accumulator", "push", [asRecord(index)]);
  }
  await app.wait(1200);

  // 本次运行 (the default): all three.
  expect(app.texts().join("\n")).toContain("3 条已完成请求");

  // 最近一条请求: the newest record only — request 2, `112,793 → 5,448`.
  await app.press("最近一条请求");
  const last = app.texts().join("\n");
  expect(last).toContain("1 条已完成请求");
  expect(last).toContain("112,793 B → 5,448 B");

  // 最近一小时: the same three, since they all just happened, and the
  // caption says the window is the ring's.
  await app.press("最近一小时");
  const hour = app.texts().join("\n");
  expect(hour).toContain("3 条已完成请求");
  expect(hour).toContain("由最近 50 条记录的时间戳汇总");

  // Back to 本次运行, so the assertion is about the control and not a
  // one-way remount.
  await app.press("本次运行");
  expect(app.texts().join("\n")).toContain("请求体明文 → 隧道字节");
});

/// A failed request is a row with its reason and no bytes anywhere.
test("a failed request is stream evidence, not a saving", async () => {
  const app = await open("./App.tsx");
  await app.fake("reply9842-native/accumulator", "push", [asRecord(1)]);
  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { ok: false, upWire: 0, err: "tls handshake eof", status: 502 }),
  ]);
  await app.wait(1200);

  const texts = app.texts();
  const screen = texts.join("\n");
  // The failure is in the stream, with the kernel's own words.
  expect(screen).toContain("tls handshake eof");
  // The hero counts one completed request, not two, and the same bytes.
  expect(screen).toContain("1 条已完成请求");
  expect(screen).toContain("103,883 B → 1,801 B");
  // The status line counts the attempt, and says one failed.
  expect(screen).toContain("2 请求 · 1 失败");
});

/// The first screen has three blocks and no route picker, health percentage,
/// quality matrix or latency ranking.
///
/// This is the Owner's complaint as an assertion: "打开就要求做选择" and
/// "太乱了" are both about what is on the first screen before a request.
test("the first screen is the hero, one status line and the stream", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  const screen = texts.join("\n");

  // The three blocks, in order, before anything else of the section.
  const hero = texts.indexOf("省下的字节");
  const status = texts.indexOf("运行中");
  const stream = texts.indexOf("最近请求流");
  expect(hero).toBeGreaterThan(-1);
  expect(status).toBeGreaterThan(hero);
  expect(stream).toBeGreaterThan(status);

  // The route picker is gone from the top: the route ids do not appear before
  // the stream card, because they are behind 高级.
  expect(texts.slice(0, stream)).not.toContain("Go 28443");
  expect(texts.slice(0, stream)).not.toContain("Clash");
  // The removed cards' claims are gone from the whole screen: no health
  // percentage, no 1 MB ranking, no quality matrix.
  expect(screen).not.toContain("线路健康度");
  expect(screen).not.toContain("1 MB 预计耗时");
  expect(screen).not.toContain("线路质量");
  expect(texts.filter((text) => /^\d+(\.\d+)?%$/.test(text))).toEqual([]);
  expect(screen).not.toContain("KB/s");
  // And the placeholders that used to fill empty cells are gone with them:
  // the hero says in words that it has nothing yet (`这个窗口里还没有请求`),
  // the stream says so too (`还没有请求经过隧道`), and no card draws an
  // inventory of dashes to hold a shape. (The status line's `· —` for an
  // unknown rate and the stopped port's `—` are real absence states, not
  // shell placeholders, so they are expected to remain.)
  expect(screen).toContain("这个窗口里还没有请求");
  expect(screen).toContain("还没有请求经过隧道");
  expect(screen).not.toContain("未接入");
});

/// 高级 holds the route table and the diagnostics, collapsed until pressed.
test("the advanced section is collapsed and holds the route facts", async () => {
  const app = await open("./App.tsx");
  const screen = app.texts().join("\n");
  expect(screen).toContain("高级");
  expect(screen).toContain("线路配置与诊断 · 3 条线路 · 1 启用");
  expect(screen).toContain("展开");
  // Collapsed: no route row and no SNI yet.
  expect(screen).not.toContain("magpie.aiweb.xin");
  expect(app.texts()).not.toContain("Go 28443");

  await app.press("展开高级");
  const opened = app.texts();
  const openedScreen = opened.join("\n");
  expect(openedScreen).toContain("收起");
  // The three routes, each with its real configuration.
  for (const id of ["本地隧道(Rust)", "Go 28443", "Clash"]) {
    expect(openedScreen).toContain(id);
  }
  expect(openedScreen).toContain("· SNI magpie.aiweb.xin");
  // The disabled reasons are the measured facts, not placeholders.
  expect(openedScreen).toContain("Go 服务端只支持 reply9842/1、/2");
  expect(openedScreen).toContain("需要 Clash 在 17890 上运行时才启用");
  expect(openedScreen).toContain("代理 http://127.0.0.1:17890");
  // The per-route counters are attempt-level and labelled as such.
  expect(openedScreen).toContain("承载");
  expect(openedScreen).toContain("成功");
  // And the socket's own state, which the status line also carries.
  expect(openedScreen).toContain("明文");
});

/// The panel requests the port it was told to, and says so when it cannot.
///
/// The status line is the only place the port lives now, so this is the same
/// contract the old 监听 card had: the number is real, or the substitution is
/// stated.
test("the status line names the port the kernel bound or the fallback", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  const screen = texts.join("\n");
  const requested = "18901";

  // A real bound port in the status line.
  const line = texts.find((text) => text.startsWith("· 监听 127.0.0.1:"));
  expect(line).toBeDefined();
  const bound = (line as string).replace("· 监听 127.0.0.1:", "");
  expect(bound).toMatch(/^\d{4,5}$/);
  expect(Number(bound)).toBeGreaterThan(1024);
  expect(bound).not.toBe("18899");

  if (bound === requested) {
    expect(screen).not.toContain("已被占用");
  } else {
    expect(screen).toContain("已被占用");
    expect(screen).toContain(requested);
  }
});

test("the power button stops and restarts the kernel, and the status follows", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("运行中");

  await app.press("停止");
  expect(app.texts().join("\n")).toContain("已停止");
  // A stopped client has no port to name.
  expect(app.texts().join("\n")).toContain("监听 —");

  await app.press("启动");
  expect(app.texts().join("\n")).toContain("运行中");
  const restarted = app.texts().find((text) => text.startsWith("· 监听 127.0.0.1:"));
  expect(restarted).toBeDefined();
});

test("the status line's uptime is the kernel's clock and advances", async () => {
  const app = await open("./App.tsx");
  const uptimeOf = () => app.texts().find((text) => text.startsWith("· 已运行 ")) ?? "";
  const before = uptimeOf();
  expect(before).toMatch(/· 已运行 \d{2}:\d{2}(:\d{2})?/);
  await app.wait(1500);
  expect(uptimeOf()).not.toBe(before);
});

test("更新于 advances by itself instead of freezing at the open time", async () => {
  const app = await open("./App.tsx");
  const stampOf = () => app.texts().find((text) => text.startsWith("更新于")) ?? "";
  const before = stampOf();
  expect(before.length).toBeGreaterThan("更新于 ".length);
  await app.wait(1500);
  expect(stampOf()).not.toBe(before);
});

/// The settings tab still names the selected route and its socket's facts.
test("the tab strip switches between panel and settings", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("省下的字节");
  await app.press("设置");
  const texts = app.texts().join("\n");
  expect(texts).toContain("正在编辑");
  expect(texts).toContain("127.0.0.1:28445");
  expect(texts).toContain("magpie.aiweb.xin");
  await app.press("面板");
  expect(app.texts().join("\n")).toContain("省下的字节");
});

/// Picking a route in 高级 is what the settings tab edits.
///
/// The route picker moved out of the first screen, not out of the app: the
/// selection still has to reach the pane that configures it.
test("selecting a route in 高级 is what the settings tab edits", async () => {
  const app = await open("./App.tsx");
  await app.press("展开高级");
  await app.press("Clash 详情");
  await app.press("设置");
  expect(app.texts().join("\n")).toContain("正在编辑「Clash」");
});

/// The spec's keys are JS's spelling, and the kernel must receive them.
///
/// The regression this exists for: `toSpec` once wrote `server_name` where the
/// `JsObject` derive expects `serverName`, so the SNI was silently absent, the
/// kernel defaulted it to the loopback host, and every request failed its TLS
/// handshake. No screen assertion can catch that; this reads the kernel's own
/// answer.
test("the route spec carries the SNI the tunnel needs", async () => {
  const app = await open("./App.tsx");
  const routes = (await app.fake("reply9842-native/accumulator", "routes", [])) as {
    id: string;
    server: string;
    sni: string;
    insecure: boolean;
    enabled: boolean;
    proxy: string | null;
  }[];
  expect(routes).toHaveLength(3);
  const live = routes.find((route) => route.id === "本地隧道(Rust)");
  expect(live?.server).toBe("127.0.0.1:28445");
  expect(live?.sni).toBe("magpie.aiweb.xin");
  expect(live?.insecure).toBe(false);
  expect(live?.enabled).toBe(true);
  expect(live?.proxy).toBe(null);
  const clash = routes.find((route) => route.id === "Clash");
  expect(clash?.proxy).toBe("http://127.0.0.1:17890");
  expect(clash?.enabled).toBe(false);
});

/// A failed request's reason is on screen, and it is not a start failure.
test("a failed request shows its route and the kernel's own reason", async () => {
  const app = await open("./App.tsx");
  await app.press("展开高级");
  expect(app.texts().join("\n")).not.toContain("最近失败");

  await app.fake("reply9842-native/accumulator", "push", [
    asRecord(1, { ok: false, upWire: 0, err: "tls handshake eof" }),
  ]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  expect(screen).toContain("最近失败");
  expect(screen).toContain("tls handshake eof");
  // Still listening: no 启动失败 line appears.
  expect(screen).not.toContain("启动失败");
});

// ---------------------------------------------------------------------------
// The demo numerals must not come back
// ---------------------------------------------------------------------------

/// The values that used to be printed as if measured.
///
/// This list is the regression guard the Owner asked for on the previous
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
  const app = await open("./App.tsx");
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
  expect(emptyChartNote(empty, [], now)).toBe("等待第一个请求经过本地代理");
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
  const app = await open("./App.tsx");
  const texts = app.texts();
  const screen = texts.join("\n");
  expect(screen).toContain("上行体积对比");
  expect(screen).toContain("等待第一个请求经过本地代理");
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
  const app = await open("./App.tsx");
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
  expect(screen).not.toContain("等待第一个请求经过本地代理");
});

/// A body that grew on the wire is still a column, and its column has no green
/// segment to show — the honest reading, since nothing was saved.
test("an inflated body draws a column with no saved segment", async () => {
  const app = await open("./App.tsx");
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
  const app = await open("./App.tsx");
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
/// is what the Owner's "延迟线看不清" complaint was about: a line with no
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
/// The Owner's second clarity point: "断点处不清楚是断了还是数据为 0". A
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
  expect(emptyTrafficNote([], now)).toBe("等待第一个请求经过本地代理");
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
  const app = await open("./App.tsx");
  const texts = app.texts();
  const screen = texts.join("\n");

  // The two titles, in reading order: the volume card, then the traffic card.
  const volume = texts.indexOf("上行体积对比");
  const traffic = texts.indexOf("流量与延迟");
  expect(volume).toBeGreaterThan(-1);
  expect(traffic).toBeGreaterThan(volume);
  // Both title lines precede the status line and the stream.
  expect(texts.indexOf("运行中")).toBeGreaterThan(traffic);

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
  const app = await open("./App.tsx");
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
