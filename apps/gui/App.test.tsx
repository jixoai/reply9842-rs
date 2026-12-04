import { expect, open, test } from "nsh/test";

test("panel lists the three routes with their stats", async () => {
  const app = await open("./App.tsx");
  expect(app.texts()).toContain("默认线路");
  expect(app.texts()).toContain("直达443");
  expect(app.texts()).toContain("Clash");
  // The stat line is one text node: latency + throughput + success + carried.
  expect(app.texts().join("\n")).toContain("承载 6082 次");
});

test("switching to 设置 shows the edit fields for the selected route", async () => {
  const app = await open("./App.tsx");
  await app.press("设置");
  const texts = app.texts().join("\n");
  expect(texts).toContain("正在编辑「默认线路」");
  expect(texts).toContain("magpie.aiweb.xin:28443");
});

test("the power button toggles the footer state", async () => {
  const app = await open("./App.tsx");
  expect(app.texts().join("\n")).toContain("运行中");
  await app.press("⏻");
  expect(app.texts().join("\n")).toContain("已停止");
  await app.press("⏻");
  expect(app.texts().join("\n")).toContain("运行中");
});
