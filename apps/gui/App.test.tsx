import { expect, open, test } from "nsh/test";

/// # The bridge tests
///
/// `App.tsx` shows the socket the Rust kernel bound (`new Listener()` in
/// `ext/reply9842-native` → `r9842_client::spawn` → `ClientHandle::local_addr`).
/// These tests say why the number on screen cannot be a literal:
///
///  * the kernel asks the OS for an ephemeral port (`127.0.0.1:0`), so the port
///    is not knowable in advance and cannot be written down — and `18899`, the
///    demo constant this replaced, is not a value the kernel would ever pick
///    unless the OS handed it that port;
///  * each `open()` is an engine of its own, so each one starts a client of its
///    own and binds a port of its own: two apps must disagree, which no single
///    constant can do;
///  * the capsule's uptime is the kernel's own elapsed time and advances while
///    the app runs, which a constant cannot.
/// The two places the app prints the bound port, read by position so the test
/// names exactly which figure it means:
///
///  * the 监听 card prints `端口` and then the port, as the next text;
///  * the floating capsule prints `· <port>` beside its state.
///
/// Reading them separately is what makes a literal catchable: pinning either
/// one back to `18899` leaves them disagreeing.
function portsOf(texts: string[]): { card: string; capsule: string } {
  const caption = texts.findIndex((text) => text === "端口");
  return {
    card: caption >= 0 ? texts[caption + 1] ?? "" : "",
    capsule: (texts.find((text) => /^· \d{1,5}$/.test(text)) ?? "").replace(/^·\s*/, ""),
  };
}

test("the 监听 card shows the port the kernel bound, not the demo constant", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  // The card's caption and the host the kernel reports.
  expect(texts).toContain("监听");
  expect(texts).toContain("127.0.0.1");

  const { card, capsule } = portsOf(texts);
  // A real bound port: not the demo constant, not `0` (nothing bound), not
  // the "—" the card prints when a start failed.
  expect(card).toMatch(/^\d{4,5}$/);
  expect(card).not.toBe("18899");
  expect(Number(card)).toBeGreaterThan(1024);
  // The card and the capsule print the same socket: one source, two places.
  // A literal in either one would break this, which is the point.
  expect(card).toBe(capsule);
});

/// # The fixed port, and the one case where it cannot be the fixed port
///
/// The app asks the kernel for `18901` so a client can be pointed at it once.
/// A second instance of the app is a real case (the Owner's `.app` while a new
/// build starts; another dev host in the same session), so the second one
/// cannot also hold `18901`.
///
/// The test therefore asserts the **pairing** rather than the number, because
/// the number depends on what else runs on this machine:
///
///  * the port on screen is either exactly `18901` — the requested one — or
///    some other port;
///  * if and only if it is the other port, the card says why, naming `18901`.
///
/// That is the whole contract: the panel never claims a fixed address it does
/// not hold, and never hides the substitution. Asserting "always 18901" would
/// pass only on an idle machine and fail beside a running instance — the test
/// would then be reporting the environment, not the app.
test("the panel either holds 18901 or says it fell back", async () => {
  // `LISTEN_PORT` in `App.tsx`; a literal on purpose, so a change to it fails
  // this test instead of following along silently.
  const requested = "18901";
  const app = await open("./App.tsx");
  const texts = app.texts();
  const { card, capsule } = portsOf(texts);
  const screen = texts.join("\n");

  // A real bound port, and the two places that print it agree with each other
  // in either case.
  expect(card).toMatch(/^\d{4,5}$/);
  expect(capsule).toBe(card);
  expect(Number(card)).toBeGreaterThan(1024);

  if (card === requested) {
    // The requested port was free: no explanation is needed, and a caption
    // here would read as a warning on every healthy start.
    expect(screen).not.toContain("已被占用");
  } else {
    // It was taken: the card says which number, and that this instance is on
    // a temporary one. Without this the screen would claim an address a
    // client pointed at `18901` does not reach.
    expect(screen).toContain("已被占用");
    expect(screen).toContain(requested);
    expect(screen).toContain("临时端口");
  }
});

test("the capsule uptime is the kernel's clock and advances", async () => {
  const app = await open("./App.tsx");
  // The capsule prints its facts as `· <value>`; the duration is the one
  // `mm:ss` (or `hh:mm:ss`) among them, never the port or the percentage.
  const uptimeOf = () =>
    app
      .texts()
      .map((text) => text.replace(/^·\s*/, ""))
      .find((text) => /^\d{2}:\d{2}(:\d{2})?$/.test(text));
  const before = uptimeOf();
  expect(before).toBeTruthy();
  // The kernel's uptime at open is under a second, so it reads 00:00; a value
  // frozen into the source would still read 00:00 after the wait. The effect
  // re-reads `listener.uptime` every second, so a live bridge moves on.
  await app.wait(1500);
  const after = uptimeOf();
  expect(after).toBeTruthy();
  expect(after).not.toBe(before);
});

/// The three route ids the kernel is configured with, in panel order.
///
/// One enabled (`本地隧道(Rust)`, the measured-working route) and two
/// configured-but-disabled (`Go 28443`, `Clash`). The order matters: the
/// enabled route is index 0, so it is what a fresh app selects and what the
/// kernel's `RoutePolicy` contains.
const ROUTE_IDS = ["本地隧道(Rust)", "Go 28443", "Clash"];
/// The only route the kernel may select, and therefore the only id the
/// policy's `sample` fake accepts.
const LIVE_ROUTE = "本地隧道(Rust)";
/// The disabled one the matrix still lists.
const DEAD_ROUTE = "Go 28443";

/// The demo numerals that used to be printed as if measured.
///
/// This list is the regression guard the Owner asked for: those values were
/// indistinguishable from the real port and uptime on the same screen. If any
/// of them comes back — as a literal, or as a sample record that some card
/// starts rendering again — the screen has silently regained the failure mode
/// of showing sample data as fact.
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

test("no demo numeral is on screen: only 未接入 or a live figure", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  for (const demo of DEMO_NUMERALS) {
    expect(texts).not.toContain(demo);
    // A cell could print it inside a longer string ("6082 次"), so the
    // substring check is the one that matters.
    expect(texts.join("\n")).not.toContain(demo);
  }
});

test("every unwired figure says why it is empty instead of printing a number", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  // The health card's headline states its own reason on the same line as the
  // dash, so a reader never has to guess whether `—` is a zero or an absence.
  // The counters *are* wired now, so the reason is the remaining absence:
  // no request has reached an outcome, which is why the rate has no
  // denominator. It must not be `0%` or `100%`.
  expect(texts).toContain("尚无请求结果");
  // The 1 MB card has no fit to draw yet, and says what it is waiting for —
  // **not** "probe", because no probe exists: the number, when it appears,
  // is extrapolated from completed requests.
  expect(texts).toContain("样本不足 3 条");
  expect(texts).toContain("无可用样本 · 拟合需要该线路最近 3 次请求的实测耗时与字节");
  // The captions stay, so the layout still reads as the same card rather than
  // a blank rectangle.
  for (const caption of ["线路健康度", "承载请求", "成功", "失败"]) {
    expect(texts).toContain(caption);
  }
});

/// The figures before any request: real zeros and an absent rate.
///
/// This is the distinction the whole card turns on. `承载请求 0` is a reading
/// (the kernel has started nothing), while 成功率 is **not** `0%` — a rate
/// with no denominator is unknown, and `0%` would claim every request failed.
test("before any request the counts are 0 and the rate is —, never 0%", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  const caption = texts.findIndex((text) => text === "承载请求");
  expect(caption).toBeGreaterThanOrEqual(0);
  // The three totals are true zeros, printed as numbers.
  expect(texts[caption + 1]).toBe("0");
  expect(texts[caption + 3]).toBe("0"); // 成功, past the vertical divider
  expect(texts[caption + 5]).toBe("0"); // 失败
  // The rate is an em dash with its reason, and no percentage anywhere.
  expect(texts).toContain("—");
  expect(texts.filter((text) => /^\d+(\.\d+)?%$/.test(text))).toEqual([]);
});

/// A request reaching an outcome must move the card from `—` to a number.
///
/// Driven through the native module's own fake, which writes into the **live**
/// accumulator the kernel feeds: the assertion is about the same code path the
/// real `Event`s go through, not a second counting implementation.
test("after events the card shows the rate and the per-route counters", async () => {
  const app = await open("./App.tsx");
  expect(app.texts()).toContain("尚无请求结果");

  // One completed request on 本地隧道(Rust), then one failed on Go 28443.
  // `fail` carries the route id only in the record, so a disabled route can
  // still be counted — a failure on a route the kernel would not dial is
  // exactly what the fake is for (it writes into the live accumulator, so the
  // attribution rules are the real ones).
  await app.fake("reply9842-native/accumulator", "start", [LIVE_ROUTE]);
  await app.fake("reply9842-native/accumulator", "complete", [LIVE_ROUTE, 16, 4096]);
  await app.fake("reply9842-native/accumulator", "start", [DEAD_ROUTE]);
  await app.fake("reply9842-native/accumulator", "fail", [DEAD_ROUTE, 0, 0]);
  // The panel re-reads the bridge on its one-second tick.
  await app.wait(1200);

  const texts = app.texts();
  // Two outcomes, one completed: the headline is a real 50%, not `—`.
  expect(texts.find((text) => /^\d+%$/.test(text))).toBe("50%");
  // Totals: two requests carried, one succeeded, one failed.
  const caption = texts.findIndex((text) => text === "承载请求");
  expect(texts[caption + 1]).toBe("2");
  expect(texts[caption + 3]).toBe("1");
  expect(texts[caption + 5]).toBe("1");

  // Per-route separation: the same column, three different readings. 本地隧道
  // carried one and completed it; Go 28443 carried one and failed it; Clash
  // was never selected. If the three rows collapsed into one aggregate these
  // would all read alike.
  //
  // The matrix row is the occurrence of the id followed by the metric cells
  // (带宽, 成功率, 承载, 样本); the id also appears in the chip row and the
  // route list, so the locator pins the row by its `次` cell.
  const rowOf = (id: string): string[] => {
    const texts = app.texts();
    for (let i = 0; i < texts.length; i += 1) {
      if (texts[i] === id && texts[i + 3]?.endsWith(" 次")) {
        return texts.slice(i, i + 5);
      }
    }
    throw new Error(`no matrix row for ${id}`);
  };
  const rows = ROUTE_IDS.map(rowOf);
  // 带宽 stays `—` for all three: a counter event carries no bytes-per-ms
  // sample, so no fit exists. (The fake's `sample` method is what feeds one —
  // a separate test below does that.)
  expect(rows.map((row) => row[1])).toEqual(["—", "—", "—"]);
  // 成功率 separates them: the live route completed its one attempt (100%),
  // the disabled one's fake event failed it (0%), and the never-selected one
  // has no denominator at all (—). A disabled route's row is still a reading,
  // not a blank: the panel lists what it was configured with.
  expect(rows.map((row) => row[2])).toEqual(["100%", "0%", "—"]);
  // 承载 is one selection each for the two that were tried, zero for Clash.
  expect(rows.map((row) => row[3])).toEqual(["1 次", "1 次", "0 次"]);
  // 样本 is a real zero for every row here, and a zero sample count is an
  // absence of measurement, so it prints `—` — never `0 条`.
  expect(rows.map((row) => row[4] ?? "—")).toEqual(["—", "—", "—"]);
});

test("panel shows the health headline and every route", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts().join("\n");
  expect(texts).toContain("线路健康度");
  expect(texts).toContain("成功");
  for (const id of ROUTE_IDS) {
    expect(texts).toContain(id);
  }
});

test("the metric table keeps its columns and fills them with dashes", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  // The columns, named once each. Latency is not among them: it has the
  // ranking card above, so it is printed once there and never twice.
  for (const caption of ["带宽", "成功率", "承载", "样本"]) {
    const exact = texts.filter((text) => text === caption).length;
    expect(exact).toBe(1);
  }
  // With no traffic the cells are mostly dashes: 带宽 and 样本 have no fit,
  // and 成功率 has no denominator. 承载 is a real zero, printed as a number.
  const dashes = texts.filter((text) => text === "—").length;
  expect(dashes).toBeGreaterThan(0);
  expect(texts.filter((text) => text === "0 次")).toHaveLength(3);
  // And no fit cell invents a number: there is no `0 KB/s` and no `0 条`
  // anywhere on a zero-sample screen.
  expect(texts.filter((text) => /KB\/s$/.test(text))).toEqual([]);
  expect(texts.filter((text) => /^\d+ 条$/.test(text))).toEqual([]);
});

test("the tab strip switches between panel and settings", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("线路健康度");
  await app.press("设置");
  const texts = app.texts().join("\n");
  expect(texts).toContain("正在编辑");
  // The settings pane names the selected (enabled) route's socket, its SNI
  // and its verification state — the three fields the kernel always had and
  // this pane never showed. The tunnel's SNI is what makes the loopback
  // address dialable, so it belongs on screen.
  expect(texts).toContain("127.0.0.1:28445");
  expect(texts).toContain("magpie.aiweb.xin");
  await app.press("面板");
  expect(app.texts().join("\n")).toContain("线路健康度");
});

test("selecting a route marks exactly one row", async () => {
  const app = await open("./App.tsx");
  await app.press("Clash");
  // The settings tab edits whatever is selected, so this is the observable
  // effect of selection without reading private state.
  await app.press("设置");
  expect(app.texts().join("\n")).toContain("正在编辑「Clash」");
});

test("the power button stops and restarts the kernel, and the port follows", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("运行中");
  const runningPort = portsOf(app.texts()).card;
  expect(runningPort).toMatch(/^\d{4,5}$/);

  // Stop: the kernel's socket is closed, so the card has no port to name and
  // the pill says stopped. This used to only flip a label while the client
  // kept listening.
  await app.press("停止");
  expect(app.texts().join("\n")).toContain("已停止");
  expect(portsOf(app.texts()).card).toBe("—");

  // Start: a new listener is bound. The OS may give a different port, which is
  // the point — the number is read, never remembered.
  await app.press("启动");
  expect(app.texts().join("\n")).toContain("运行中");
  const restartedPort = portsOf(app.texts()).card;
  expect(restartedPort).toMatch(/^\d{4,5}$/);
  // The capsule and the card agree after the press too: one source.
  expect(restartedPort).toBe(portsOf(app.texts()).capsule);
});

test("the metric segmented control switches the quality columns", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  // The quality set is the default: the fitted bandwidth and sample-count
  // columns. Both are named exactly once in the table, so a column label is
  // what these assertions pin — the 1 MB card's own caption also says
  // 样本, and a substring check over the whole screen would confuse the two.
  expect(texts.filter((text) => text === "带宽")).toHaveLength(1);
  expect(texts.filter((text) => text === "样本")).toHaveLength(1);
  // Switching to the traffic set replaces those columns rather than adding to
  // them, so the card never shows both scales at once.
  await app.press("流量");
  const after = app.texts();
  expect(after).toContain("失败率");
  expect(after.filter((text) => text === "样本")).toEqual([]);
  expect(after.filter((text) => text === "带宽")).toEqual([]);
  // Back to quality, so the assertion is about the toggle and not a one-way
  // remount.
  await app.press("质量");
  expect(app.texts().filter((text) => text === "带宽")).toHaveLength(1);
});

/// # The fitted columns
///
/// These three tests are the guard on the numbers this screen shows:
///
///  1. **zero samples → `—`, never `0`** — a route with nothing measured
///     cannot claim `0 KB/s` (a dead route) or `0 条` (a measured nothing);
///  2. **≥ 3 samples → real numbers, and the 1 MB figure moves with them** —
///     the values must come from the kernel's fit, not a constant;
///  3. **degenerate samples → finite, non-negative values** — samples of
///     nearly identical size cannot yield a slope, and the fallback must not
///     produce `Inf`, `NaN` or a negative estimate anywhere on screen.
///
/// All three feed the fake `reply9842-native/accumulator` `sample` method,
/// which records into the live `RoutePolicy` the kernel fits: the assertions
/// are about the real model, not a second counting implementation written for
/// the tests.

/// The matrix row's four cells for `id`, located by its 承载 cell (the id
/// itself also appears in the chip row and the route list).
function matrixRow(texts: string[], id: string): string[] {
  for (let i = 0; i < texts.length; i += 1) {
    if (texts[i] === id && texts[i + 3]?.endsWith(" 次")) {
      return texts.slice(i, i + 5);
    }
  }
  throw new Error(`no matrix row for ${id}`);
}

test("zero samples render — for 带宽 and 样本, never 0", async () => {
  const app = await open("./App.tsx");
  // No sample was fed and no request completed: every fitted cell is absent.
  const texts = app.texts();
  for (const id of ROUTE_IDS) {
    const row = matrixRow(texts, id);
    expect(row[1]).toBe("—"); // 带宽
    // 样本 sits past 承载 in the quality set: [id, 带宽, 成功率, 承载, 样本].
    expect(row[4]).toBe("—");
  }
  // The specific regressions this exists for: a default of 0 in any form.
  expect(texts.join("\n")).not.toContain("0 KB/s");
  expect(texts.join("\n")).not.toContain("0 条");
  // The 1 MB card keeps its waiting shape rather than drawing a zero-length
  // bar (which would read "measured, and instant").
  expect(texts).toContain("样本不足 3 条");
});

test("three samples put real numbers in 带宽 and 样本, and the 1 MB estimate follows", async () => {
  const app = await open("./App.tsx");
  // Route 本地隧道(Rust): ms = 20 + KB / 4 at 64, 128, 256 KB.
  //  64 KB → 20 + 16  = 36 ms
  // 128 KB → 20 + 32  = 52 ms
  // 256 KB → 20 + 64  = 84 ms
  // Least squares recovers overhead 20 ms, bandwidth 4096 bytes/ms.
  for (const [kb, ms] of [
    [64, 36],
    [128, 52],
    [256, 84],
  ] as const) {
    await app.fake("reply9842-native/accumulator", "sample", [LIVE_ROUTE, kb * 1024, ms]);
  }
  // The panel re-reads the bridge on its one-second tick.
  await app.wait(1200);

  let texts = app.texts();
  const before = matrixRow(texts, LIVE_ROUTE);
  // 4096 bytes/ms is 4096 KB/s; the cell prints the fitted value.
  expect(before[1]).toBe("4096 KB/s");
  expect(before[4]).toBe("3 条");
  // The other routes have no samples and stay absent: one route's fit does
  // not leak into its neighbours.
  expect(matrixRow(texts, DEAD_ROUTE)[1]).toBe("—");
  expect(matrixRow(texts, "Clash")[1]).toBe("—");

  // The 1 MB card now draws one bar: 20 + 1024 KB / 4 = 276 ms → "276 ms".
  // The card prints milliseconds below a second and seconds above it, so the
  // extractor reads both and compares in milliseconds.
  const estimateMsOf = (screen: string[]): number | null => {
    for (const text of screen) {
      const ms = text.match(/^(\d+) ms$/);
      if (ms) return Number(ms[1]);
      const s = text.match(/^(\d+(?:\.\d+)?)s$/);
      if (s) return Number(s[1]) * 1000;
    }
    return null;
  };
  expect(estimateMsOf(texts)).toBe(276);

  // More samples on the same route, at a different slope: the 1 MB figure
  // must move. 200 KB/s flat, no overhead → 1024 KB / 200 = 5120 ms → 5.1s
  // before the window mixes with the first three; whatever the mixed fit
  // lands on, it is not the old 276 ms.
  for (const kb of [64, 128, 256] as const) {
    await app.fake("reply9842-native/accumulator", "sample", [LIVE_ROUTE, kb * 1024, kb * 5]);
  }
  await app.wait(1200);
  texts = app.texts();
  expect(matrixRow(texts, LIVE_ROUTE)[4]).toBe("6 条");
  const moved = estimateMsOf(texts);
  expect(moved).not.toBe(null);
  expect(moved).not.toBe(276);
  // Whatever it is now, it is finite and positive, not a dash.
  expect(moved as number).not.toBeLessThan(0);
});

test("samples of the same size never produce Inf, NaN or a negative estimate", async () => {
  const app = await open("./App.tsx");
  // Six samples all at 64 KB: no variance in size, so no slope can be fitted.
  // The kernel falls back to mean throughput with zero overhead; anything
  // that rendered the slope directly would divide by ~0 and print Inf/NaN.
  //
  // The route must be the *policy's* route, not any row on screen: the fake
  // records into the live `RoutePolicy`, which holds only enabled routes. A
  // disabled row has no fit even when a sample is offered, which is the
  // correct limit of this model — the kernel never measures it.
  for (const ms of [40, 42, 44, 46, 48, 50] as const) {
    await app.fake("reply9842-native/accumulator", "sample", [LIVE_ROUTE, 64 * 1024, ms]);
  }
  await app.wait(1200);

  const texts = app.texts();
  const row = matrixRow(texts, LIVE_ROUTE);
  // The disabled rows stay absent beside a fitted one: one route's samples
  // never leak into a route the kernel is not measuring.
  expect(matrixRow(texts, DEAD_ROUTE)[1]).toBe("—");
  // Mean of 64 KB in 40..50 ms ≈ 1310 bytes/ms; whatever the exact figure,
  // it must be a finite positive bandwidth.
  expect(row[1]).toMatch(/\d+ KB\/s$/);
  expect(row[1]).not.toContain("Infinity");
  expect(row[1]).not.toContain("NaN");
  expect(row[4]).toBe("6 条");
  // No cell anywhere on screen is an infinity, a NaN, or negative.
  const screen = texts.join("\n");
  expect(screen).not.toContain("Infinity");
  expect(screen).not.toContain("NaN");
  expect(texts.filter((text) => /^-\d/.test(text))).toEqual([]);
  // The 1 MB figure is finite too: 1024 KB / ~1.3 KB per ms ≈ 800 ms.
  const estimate = texts.find((text) => /^\d+ ms$/.test(text) || /^\d+(\.\d+)?s$/.test(text)) ?? "";
  expect(estimate).not.toBe("");
  // Either form, the value is positive and bounded: no infinity, no zero bar.
  const value = estimate.endsWith("s") && !estimate.endsWith(" ms")
    ? Number(estimate.replace("s", "")) * 1000
    : Number(estimate.replace(" ms", ""));
  expect(value).toBeGreaterThan(0);
  expect(value).toBeLessThan(60_000);
});

/// # What a disabled route looks like, and why it is on screen at all
///
/// Only one route is enabled. The other two are kept because they are real
/// endpoints the Owner's Go client uses, and a reader comparing the two GUIs
/// should see why this one does not dial them — but a disabled row must never
/// be mistaken for a live one. Three assertions:
///
///  1. the panel counts what it runs (`1 启用`), not how many rows it draws;
///  2. each disabled row is labelled 已停用 and carries its reason;
///  3. the enabled row shows the SNI that makes its loopback address dialable.
test("the panel counts only the enabled route and labels the disabled ones", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  const screen = texts.join("\n");

  // The headline says one of three routes is enabled. The arithmetic is over
  // `route.enabled`, so a row that is drawn but never selected cannot be
  // counted as live.
  expect(texts).toContain("本次运行 · 3 条线路 · 1 启用");

  // Both disabled rows say so, in the pill and the list.
  const disabledMarks = texts.filter((text) => text === "已停用").length;
  expect(disabledMarks).toBeGreaterThanOrEqual(4);

  // The reasons are the measured facts, not placeholders: the Go server's
  // ALPN set and the proxy port that exists.
  expect(screen).toContain("Go 服务端只支持 reply9842/1、/2");
  expect(screen).toContain("需要 Clash 在 17890 上运行时才启用");
  // The proxy is 17890 — the port `all_proxy`/`https_proxy` name and the one
  // that answers CONNECT. The dead `7890` must not appear as a port of its
  // own (it is a substring of 17890, so the check is for the URL, not the
  // digits).
  expect(screen).toContain("代理 http://127.0.0.1:17890");
  expect(screen).not.toContain("127.0.0.1:7890");

  // The enabled route's row carries the SNI the kernel needs; without it the
  // panel would name a loopback socket and nothing about how it is dialed.
  expect(screen).toContain("· SNI magpie.aiweb.xin");
});

/// # The start error and the request error are two facts
///
/// `lastError`/`failures` were written every second and read by nothing, so a
/// start that failed and a request that 502'd both left the card looking
/// healthy. The request failure has its own line, because a dial failure is
/// not "the socket never bound" — this asserts both that the line appears and
/// that it does not masquerade as a start failure.
test("a failed request shows its route and the kernel's own reason", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).not.toContain("最近失败");

  await app.fake("reply9842-native/accumulator", "start", [LIVE_ROUTE]);
  await app.fake("reply9842-native/accumulator", "fail", [LIVE_ROUTE, 0, 0]);
  await app.wait(1200);

  const screen = app.texts().join("\n");
  // The message is `route: err`; the fake's `Record::err` is empty, so this
  // is the route-named failure with its (empty) reason — the important part is
  // that the line exists and names the route.
  expect(screen).toContain("最近失败");
  expect(screen).toContain(`${LIVE_ROUTE}`);
  // Still listening: the card keeps saying 本机, and no 启动失败 line appears.
  expect(screen).toContain("本机");
  expect(screen).not.toContain("启动失败");
});

/// # The spec's keys are JS's spelling, and the kernel must receive them
///
/// The regression this exists for: `toSpec` wrote `server_name` where the
/// `JsObject` derive expects `serverName`, so the SNI was silently absent,
/// the kernel defaulted it to the loopback host, and every request failed its
/// TLS handshake — a `502` from a GUI whose route looked correctly configured.
/// The type checker cannot see it (the object is assignable either way), and
/// no screen assertion can: the panel prints the *configured* `serverName`, not
/// what the kernel got. So this reads the kernel's own answer.
test("the route spec carries the SNI the tunnel needs", async () => {
  const app = await open("./App.tsx");
  // What the kernel was actually configured with, read from the native
  // module's test recorder (the same `RouteConfig`s the kernel runs).
  const routes = (await app.fake("reply9842-native/accumulator", "routes", [])) as {
    id: string;
    server: string;
    sni: string;
    insecure: boolean;
    enabled: boolean;
    proxy: string | null;
  }[];
  expect(routes).toHaveLength(3);

  const live = routes.find((route) => route.id === LIVE_ROUTE);
  expect(live).toBeDefined();
  // The SNI is the certificate's name, not the loopback host in `server`.
  // A key spelled `server_name` leaves `serverName` absent, and this reads
  // `127.0.0.1` — the exact failure the GUI shipped with.
  expect(live?.server).toBe("127.0.0.1:28445");
  expect(live?.sni).toBe("magpie.aiweb.xin");
  expect(live?.insecure).toBe(false);
  expect(live?.enabled).toBe(true);
  expect(live?.proxy).toBe(null);

  // The disabled routes reached the kernel too, with their own facts: the
  // proxy URL that really exists (17890) and no SNI of its own to invent.
  const clash = routes.find((route) => route.id === "Clash");
  expect(clash?.proxy).toBe("http://127.0.0.1:17890");
  expect(clash?.enabled).toBe(false);
  expect(routes.find((route) => route.id === DEAD_ROUTE)?.enabled).toBe(false);
});

test("the chip row selects the route every card reports on", async () => {
  const app = await open("./App.tsx");
  // The chip is labelled apart from the list row so a press says which one it
  // means; both select the same route.
  await app.press("Clash 切换");
  await app.press("设置");
  expect(app.texts().join("\n")).toContain("正在编辑「Clash」");
});

test("更新于 advances by itself instead of freezing at the open time", async () => {
  const app = await open("./App.tsx");
  const stampOf = () =>
    app.texts().find((text) => text.startsWith("更新于")) ?? "";
  const before = stampOf();
  expect(before.length).toBeGreaterThan("更新于 ".length);
  // No press, no refresh: just time passing. The two screenshots the Owner
  // compared both read `04:30:32` precisely because nothing ever set this
  // signal again; the shared one-second tick sets it now.
  await app.wait(1500);
  const after = stampOf();
  expect(after).toBeTruthy();
  expect(after).not.toBe(before);
});
