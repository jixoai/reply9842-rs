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

test("two apps bind two different ports: the number is live, not a constant", async () => {
  // Each engine gets its own `Listener`, hence its own client, hence its own
  // socket. This is the assertion a hardcoded value cannot satisfy: whatever a
  // literal said, both apps would print it.
  const first = await open("./App.tsx");
  const second = await open("./App.tsx");
  const a = portsOf(first.texts());
  const b = portsOf(second.texts());

  expect(a.card).toMatch(/^\d{4,5}$/);
  expect(b.card).toMatch(/^\d{4,5}$/);
  // The OS hands each client a port of its own, so the two engines must
  // disagree. Two different values cannot come from one constant.
  expect(a.card).not.toBe(b.card);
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
const ROUTE_IDS = ["默认线路", "直达443", "Clash"];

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
  // The probe cards have no probe model at all, and still say so.
  expect(texts).toContain("未接入探测");
  expect(texts).toContain("尚无探测数据 · 最快 / 最慢在测量后出现");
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

  // One completed request on 直达443, then one failed on 默认线路.
  await app.fake("reply9842-native/accumulator", "start", ["直达443"]);
  await app.fake("reply9842-native/accumulator", "complete", ["直达443", 16, 4096]);
  await app.fake("reply9842-native/accumulator", "start", ["默认线路"]);
  await app.fake("reply9842-native/accumulator", "fail", ["默认线路", 0, 0]);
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

  // Per-route separation: the same column, three different readings. 直达443
  // carried one and completed it; 默认线路 carried one and failed it; Clash
  // was never selected. If the three rows collapsed into one aggregate these
  // would all read alike.
  //
  // The matrix row is the occurrence of the id followed by the metric cells
  // (带宽, 成功率, 承载, 采样); the id also appears in the chip row and the
  // route list, so the locator pins the row by its `次` cell.
  const rowOf = (id: string): string[] => {
    const texts = app.texts();
    for (let i = 0; i < texts.length; i += 1) {
      if (texts[i] === id && texts[i + 3]?.endsWith(" 次")) {
        return texts.slice(i, i + 4);
      }
    }
    throw new Error(`no matrix row for ${id}`);
  };
  const rows = ROUTE_IDS.map(rowOf);
  // 带宽 stays `—` for all three: no probe model exists.
  expect(rows.map((row) => row[1])).toEqual(["—", "—", "—"]);
  // 成功率 separates them: completed / never selected / tried and failed.
  expect(rows.map((row) => row[2])).toEqual(["0%", "100%", "—"]);
  // 承载 is one selection each for the two that were tried, zero for Clash.
  expect(rows.map((row) => row[3])).toEqual(["1 次", "1 次", "0 次"]);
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
  for (const caption of ["带宽", "成功率", "承载", "采样"]) {
    const exact = texts.filter((text) => text === caption).length;
    expect(exact).toBe(1);
  }
  // With no traffic the cells are mostly dashes: 带宽 and 采样 have no model,
  // and 成功率 has no denominator. 承载 is a real zero, printed as a number —
  // a counter that has seen nothing really has counted nothing, and that is
  // different from a metric nothing measures.
  const dashes = texts.filter((text) => text === "—").length;
  expect(dashes).toBeGreaterThan(0);
  expect(texts.filter((text) => text === "0 次")).toHaveLength(3);
});

test("the tab strip switches between panel and settings", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("线路健康度");
  await app.press("设置");
  const texts = app.texts().join("\n");
  expect(texts).toContain("正在编辑");
  expect(texts).toContain("magpie.aiweb.xin:28443");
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
  const texts = app.texts().join("\n");
  // The quality set is the default: the throughput and probe-count columns.
  expect(texts).toContain("带宽");
  expect(texts).toContain("采样");
  // Switching to the traffic set replaces those columns rather than adding to
  // them, so the card never shows both scales at once.
  await app.press("流量");
  const after = app.texts().join("\n");
  expect(after).toContain("失败率");
  expect(after).not.toContain("采样");
  // Back to quality, so the assertion is about the toggle and not a one-way
  // remount.
  await app.press("质量");
  expect(app.texts().join("\n")).toContain("带宽");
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
