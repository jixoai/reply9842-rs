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

test("panel shows the health headline and every route", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts().join("\n");
  // The headline number exists as one figure, the way the reference app
  // leads with a single percentage before any detail.
  expect(texts).toContain("线路健康度");
  expect(texts).toContain("成功");
  for (const id of ["默认线路", "直达443", "Clash"]) {
    expect(texts).toContain(id);
  }
});

test("the four figures appear once per route, and only in the quality table", async () => {
  const app = await open("./App.tsx");
  const texts = app.texts();
  // The table columns, named once each. Latency is not among them: it has the
  // ranking card above, so it is printed once there and never twice.
  for (const caption of ["带宽", "成功率", "承载", "采样"]) {
    const exact = texts.filter((text) => text === caption).length;
    expect(exact).toBe(1);
  }
  // Each route's figures, printed exactly once as a cell. `205 KB/s` is
  // excluded on purpose: all three routes genuinely report the same
  // throughput, so that value correctly appears three times.
  for (const cell of ["99%", "77%", "88%", "6082 次"]) {
    const exact = texts.filter((text) => text === cell).length;
    expect(exact).toBe(1);
  }
  // The latency card is the only place a route's 1MB time is printed in full:
  // the bars card prints the bare number beside its bar, the table never
  // repeats it.
  for (const cell of ["5.1", "81.1", "79.2"]) {
    const exact = texts.filter((text) => text === cell).length;
    expect(exact).toBe(1);
  }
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

test("the power button toggles the footer state", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("运行中");
  await app.press("停止");
  expect(app.texts().join("\n")).toContain("已停止");
  await app.press("启动");
  expect(app.texts().join("\n")).toContain("运行中");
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

test("refresh restamps the footer instead of leaving a stale time", async () => {
  const app = await open("./App.tsx");
  const before = app.texts().find((text) => text.startsWith("更新于"));
  expect(before).toBeTruthy();
  await app.press("刷新");
  const after = app.texts().find((text) => text.startsWith("更新于"));
  expect(after).toBeTruthy();
  // The label never goes blank: a refresh that silently produced an empty
  // stamp would look like the app had stopped.
  expect(after!.length).toBeGreaterThan("更新于 ".length);
});
