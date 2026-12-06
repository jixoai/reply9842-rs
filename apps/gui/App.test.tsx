import { expect, open, test } from "nsh/test";
import {
  clockOf,
  encodingTone,
  formatBytes,
  formatMs,
  formatRate,
  formatSaved,
  grouped,
  lastTotals,
  overheadBytes,
  pairText,
  perMinute,
  ratioText,
  rowVerdict,
  savedBytes,
  savedShare,
  savingsHeadline,
  shortPath,
  sumRecords,
  type RecordView,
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
  expect(app.texts().join("\n")).toContain("这个窗口里还没有请求");
  expect(app.texts().join("\n")).not.toContain("省下 ");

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
