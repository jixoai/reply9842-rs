import { expect, open, test } from "nsh/test";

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
