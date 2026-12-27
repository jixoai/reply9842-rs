import { expect, test } from "nsh/test";

import {
  DEFAULT_UPDATE_SETTINGS,
  UPDATE_FEED_TAG,
  UPDATE_MANIFEST_URL,
  UPDATE_SETTINGS_KEY,
  compareVersions,
  formatUpdateBytes,
  formatVersion,
  initialUpdateStatus,
  isNewerVersion,
  mirrorUpdateUrl,
  parseUpdateSettings,
  serializeUpdateSettings,
  toUpdateProgress,
  updateErrorMessage,
  updateLineLabel,
  updateLineTargets,
  updateProgressPercent,
  updateProgressText,
  updateStateLabel,
  updateStateTone,
  updateVersionLine,
} from "./update";

/// # 这份测试守什么
///
/// `update.ts` 是设置页与启动检查共用的纯模型：没有 `nsh/updater`、没有 UI，
/// 所以这里不开窗口，只断言规则本身。每条断言都对应一个真实约束：
///
///  * 稳定 feed 的 URL 与 `nsh.json` 的 `updater.publicKey` 是一对硬接缝——
///    发版工作流把 `latest.json` 放到 `latest` tag，客户端从这里读；
///  * 「双线路」先 gh-proxy 后直连；单线路失败时不悄悄切换；
///  * 版本比较按 semver（前导 `v`、预发布、构建元数据）；
///  * 设置解析对坏数据回落默认，不抛异常；
///  * 错误码映射成可读中文，不把 `TypeError` 原样甩给用户。

test("update manifest URLs use the fixed feed tag and gh-proxy convention", () => {
  expect(UPDATE_FEED_TAG).toBe("latest");
  expect(UPDATE_MANIFEST_URL).toBe(
    "https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json",
  );
  expect(mirrorUpdateUrl(UPDATE_MANIFEST_URL)).toBe(`https://gh-proxy.com/${UPDATE_MANIFEST_URL}`);
  // Prefixing is idempotent, like the mirror convention the Go side uses.
  expect(mirrorUpdateUrl(mirrorUpdateUrl(UPDATE_MANIFEST_URL))).toBe(
    `https://gh-proxy.com/${UPDATE_MANIFEST_URL}`,
  );
  expect(updateLineTargets("auto").map((entry) => entry.id)).toEqual(["gh-proxy", "github"]);
  expect(updateLineTargets("auto")[0]?.url).toBe(`https://gh-proxy.com/${UPDATE_MANIFEST_URL}`);
  expect(updateLineTargets("auto")[1]?.url).toBe(UPDATE_MANIFEST_URL);
  expect(updateLineTargets("proxy").map((entry) => entry.id)).toEqual(["gh-proxy"]);
  expect(updateLineTargets("github").map((entry) => entry.id)).toEqual(["github"]);
  expect(updateLineLabel("auto")).toContain("gh-proxy 优先");
  expect(updateLineLabel("auto")).toContain("回退 GitHub");
  expect(updateLineLabel("proxy")).toContain("仅使用 gh-proxy");
  expect(updateLineLabel("github")).toContain("仅使用 GitHub");
});

test("semantic version comparison and formatting", () => {
  expect(compareVersions("1.0.2", "1.0.1")).toBe(1);
  expect(compareVersions("1.0.1", "1.0.2")).toBe(-1);
  expect(compareVersions("v1.2.3", "1.2.3")).toBe(0);
  expect(compareVersions("1.10.0", "1.9.9")).toBe(1);
  expect(compareVersions("1.0.1-beta.1", "1.0.1")).toBe(-1);
  expect(compareVersions("1.0.1", "1.0.1-beta.1")).toBe(1);
  expect(compareVersions("1.0.1+abc", "1.0.1")).toBe(0);
  expect(compareVersions("1.0.1-beta.2", "1.0.1-beta.10")).toBe(-1);
  expect(isNewerVersion("1.0.2", "1.0.1")).toBe(true);
  expect(isNewerVersion("1.0.1", "1.0.1")).toBe(false);
  expect(isNewerVersion("1.0.0", "1.0.1")).toBe(false);
  expect(formatVersion("1.0.1")).toBe("v1.0.1");
  expect(formatVersion("v1.0.1")).toBe("v1.0.1");
  expect(formatVersion("")).toBe("—");
});

test("update settings persist defensively and round-trip", () => {
  expect(UPDATE_SETTINGS_KEY).toBe("reply9842.update");
  expect(parseUpdateSettings(null)).toEqual(DEFAULT_UPDATE_SETTINGS);
  expect(parseUpdateSettings("not json")).toEqual(DEFAULT_UPDATE_SETTINGS);
  expect(parseUpdateSettings("[]")).toEqual(DEFAULT_UPDATE_SETTINGS);
  expect(parseUpdateSettings(JSON.stringify({ checkOnLaunch: false, line: "github" }))).toEqual({
    checkOnLaunch: false,
    line: "github",
  });
  expect(parseUpdateSettings(JSON.stringify({ line: "bogus", checkOnLaunch: "no" }))).toEqual(
    DEFAULT_UPDATE_SETTINGS,
  );
  const custom = { checkOnLaunch: false, line: "proxy" as const };
  expect(parseUpdateSettings(serializeUpdateSettings(custom))).toEqual(custom);
  expect(serializeUpdateSettings({ ...DEFAULT_UPDATE_SETTINGS, line: "nope" as never })).toBe(
    JSON.stringify(DEFAULT_UPDATE_SETTINGS),
  );
});

test("update labels, progress and readable error mapping", () => {
  expect(updateStateLabel("idle")).toBe("未检查");
  expect(updateStateLabel("checking")).toBe("正在检查");
  expect(updateStateLabel("available")).toBe("有新版本");
  expect(updateStateLabel("up-to-date")).toBe("已是最新");
  expect(updateStateLabel("downloading")).toBe("正在下载");
  expect(updateStateLabel("verifying")).toBe("正在校验");
  expect(updateStateLabel("installing")).toBe("正在安装");
  expect(updateStateLabel("restart-required")).toBe("等待重启");
  expect(updateStateLabel("error")).toBe("更新失败");
  expect(updateStateTone("available")).toBe("warning");
  expect(updateStateTone("up-to-date")).toBe("success");
  expect(updateStateTone("error")).toBe("destructive");
  expect(toUpdateProgress({ received: 512, total: 1024 })).toEqual({ received: 512, total: 1024, percent: 50 });
  expect(toUpdateProgress({ received: 512 })).toEqual({ received: 512, percent: 0 });
  expect(toUpdateProgress({ received: Number.NaN, total: null })).toEqual({ received: 0, percent: 0 });
  expect(updateProgressPercent({ received: 1, total: 3, percent: 0 })).toBe(33);
  expect(formatUpdateBytes(0)).toBe("0 B");
  expect(formatUpdateBytes(2048)).toBe("2 KB");
  expect(formatUpdateBytes(5 * 1024 * 1024)).toBe("5.0 MB");
  const status = {
    ...initialUpdateStatus("1.0.1"),
    state: "available" as const,
    latest: "1.0.2",
    progress: { received: 512, total: 1024, percent: 50 },
  };
  expect(updateVersionLine(status, "1.0.1")).toBe("当前 v1.0.1 → 最新 v1.0.2");
  expect(updateVersionLine({ ...status, latest: "1.0.1" }, "1.0.1")).toBe("当前版本 v1.0.1");
  expect(updateProgressText({ ...status, state: "downloading" })).toContain("512 B / 1 KB");
  expect(updateProgressText({ ...status, state: "verifying" })).toContain("校验");
  expect(updateProgressText({ ...status, state: "installing" })).toContain("重启");
  expect(updateErrorMessage(new Error("update manifest: the signature does not match the app's publicKey"))).toBe(
    "更新清单签名校验失败，已拒绝更新",
  );
  expect(updateErrorMessage(new Error("the manifest is not signed"))).toBe("更新清单缺少签名，已拒绝更新");
  expect(updateErrorMessage(new Error("https://example.com/latest.json: HTTP 404"))).toBe(
    "更新清单不存在（HTTP 404），可能尚未发布新版本",
  );
  expect(updateErrorMessage(new Error("HTTP 503 unavailable"))).toBe("更新服务器暂时不可用（HTTP 503）");
  expect(updateErrorMessage(new Error("network unreachable"))).toBe("网络连接失败，请检查网络或切换更新线路");
  expect(updateErrorMessage(new Error("no update source: pass a manifest URL for a runtime feed"))).toBe(
    "更新未正确配置，请重新安装正式版本",
  );
  const denied = new Error("capabilities.network does not grant github.com");
  (denied as Error & { code?: string }).code = "ERR_ACCESS_DENIED";
  expect(updateErrorMessage(denied)).toBe("网络访问未获授权，无法检查更新");
});
