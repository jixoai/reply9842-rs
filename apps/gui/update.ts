/// # 自动更新：纯模型（设置页与启动检查共用）
///
/// 本文件**不导入任何 nsh 模块**（没有 `nsh/updater`、没有 UI、没有原生调用）：
/// 更新源 URL、线路偏好、语义化版本比较、进度格式化与状态文案都在这里，供
/// App.tsx、运行时适配器和无头测试共用同一份规则。
///
/// ## 更新源（稳定 feed）
///
/// - 稳定清单：`https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json`
///   （固定 release tag `latest` 上的滚动 `latest.json` + `latest.json.sig`）
/// - gh-proxy 镜像：`https://gh-proxy.com/` 前缀 + 规范 URL（幂等）
/// - 版本归档（`reply9842-<appver>-macos-aarch64.tar.gz` 等）位于版本
///   release `v<Cargo 版本>`；清单里自带它们的 URL，客户端从不自行拼归档地址。
///
/// ## 版本比较
///
/// 更新的是 **GUI 应用版本**（`apps/gui/nsh.json` 的 `version`，当前 1.0.13，
/// 与 npm 包版本保持一致），不是仓库的 `v0.2.x` tag。NSH updater 拿安装包的
/// 版本与清单里的 `version` 比较；`build` 只在打包时单调递增，供人排查。

/** 发布仓库（与 `.github/workflows/release.yml` 同一个硬接缝）。 */
export const UPDATE_REPO = "jixoai/reply9842-rs";
/** 固定滚动 feed 的 release tag：只放 `latest.json` 与 `latest.json.sig`。 */
export const UPDATE_FEED_TAG = "latest";
/** 规范签名清单 URL；每次发版都用 `--clobber` 刷新。 */
export const UPDATE_MANIFEST_URL = `https://github.com/${UPDATE_REPO}/releases/download/${UPDATE_FEED_TAG}/latest.json`;
/** gh-proxy 约定：前缀 + 完整规范 URL。 */
export const UPDATE_PROXY_PREFIX = "https://gh-proxy.com";

/** 用户持久化的线路偏好。 */
export type UpdateLine = "auto" | "proxy" | "github";
/** 真正可尝试的线路。 */
export type UpdateLineId = "gh-proxy" | "github";
/** 候选清单地址（按尝试顺序）。 */
export type UpdateLineTarget = {
  id: UpdateLineId;
  label: string;
  url: string;
};

export const UPDATE_LINES: readonly { value: UpdateLine; label: string }[] = [
  { value: "auto", label: "双线路" },
  { value: "proxy", label: "gh-proxy 优先" },
  { value: "github", label: "GitHub 直连" },
];

export function isUpdateLine(value: unknown): value is UpdateLine {
  return value === "auto" || value === "proxy" || value === "github";
}

/// `https://github.com/...` -> `https://gh-proxy.com/https://github.com/...`（幂等）。
export function mirrorUpdateUrl(direct: string): string {
  const prefix = UPDATE_PROXY_PREFIX.replace(/\/+$/, "");
  if (direct.startsWith(`${prefix}/`)) return direct;
  return `${prefix}/${direct}`;
}

/// 线路偏好对应的候选顺序：只有「双线路」先试 gh-proxy 再回退直连。
export function updateLineTargets(line: UpdateLine): UpdateLineTarget[] {
  const direct: UpdateLineTarget = { id: "github", label: "GitHub 直连", url: UPDATE_MANIFEST_URL };
  const proxy: UpdateLineTarget = { id: "gh-proxy", label: "gh-proxy", url: mirrorUpdateUrl(UPDATE_MANIFEST_URL) };
  if (line === "proxy") return [proxy];
  if (line === "github") return [direct];
  return [proxy, direct];
}

export function updateLineLabel(line: UpdateLine): string {
  if (line === "proxy") return "gh-proxy 优先（仅使用 gh-proxy 线路）";
  if (line === "github") return "GitHub 直连（仅使用 GitHub 直连）";
  return "双线路（gh-proxy 优先，失败回退 GitHub 直连）";
}

// ---------------------------------------------------------------------------
// 设置持久化（Storage 键 `reply9842.update`）
// ---------------------------------------------------------------------------

export const UPDATE_SETTINGS_KEY = "reply9842.update";

export type UpdateSettings = {
  checkOnLaunch: boolean;
  line: UpdateLine;
};

export const DEFAULT_UPDATE_SETTINGS: UpdateSettings = {
  checkOnLaunch: true,
  line: "auto",
};

/// 防御式解析：坏 JSON 或缺字段都回落到默认值。
export function parseUpdateSettings(raw: string | null | undefined): UpdateSettings {
  if (!raw) return { ...DEFAULT_UPDATE_SETTINGS };
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown> | null;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return { ...DEFAULT_UPDATE_SETTINGS };
    return {
      checkOnLaunch: typeof parsed.checkOnLaunch === "boolean" ? parsed.checkOnLaunch : DEFAULT_UPDATE_SETTINGS.checkOnLaunch,
      line: isUpdateLine(parsed.line) ? parsed.line : DEFAULT_UPDATE_SETTINGS.line,
    };
  } catch {
    return { ...DEFAULT_UPDATE_SETTINGS };
  }
}

export function serializeUpdateSettings(settings: UpdateSettings): string {
  return JSON.stringify({
    checkOnLaunch: Boolean(settings.checkOnLaunch),
    line: isUpdateLine(settings.line) ? settings.line : DEFAULT_UPDATE_SETTINGS.line,
  });
}

// ---------------------------------------------------------------------------
// 更新状态模型
// ---------------------------------------------------------------------------

export type UpdateState =
  | "idle"
  | "checking"
  | "available"
  | "up-to-date"
  | "downloading"
  | "verifying"
  | "installing"
  | "restart-required"
  | "error";

export type UpdateProgress = {
  received: number;
  total?: number;
  percent: number;
};

/// `nsh/updater` 报告的原始字节进度。
export type UpdateProgressRaw = {
  received: number;
  total?: number | null;
};

export type UpdateStatus = {
  state: UpdateState;
  current: string;
  latest: string;
  notes: string;
  canInstall: boolean;
  updateAvailable: boolean;
  url: string;
  progress: UpdateProgress | null;
  downloaded: boolean;
  installed: boolean;
  restartRequired: boolean;
  error: string;
  line: UpdateLineId | "";
  triedLines: UpdateLineId[];
  checkedAt: string | null;
};

export function initialUpdateStatus(current = ""): UpdateStatus {
  return {
    state: "idle",
    current,
    latest: "",
    notes: "",
    canInstall: false,
    updateAvailable: false,
    url: "",
    progress: null,
    downloaded: false,
    installed: false,
    restartRequired: false,
    error: "",
    line: "",
    triedLines: [],
    checkedAt: null,
  };
}

export function updateIsBusy(state: UpdateState): boolean {
  return state === "checking" || state === "downloading" || state === "verifying" || state === "installing";
}

export function toUpdateProgress(raw: UpdateProgressRaw | null | undefined): UpdateProgress {
  const received = Number.isFinite(raw?.received) && (raw?.received ?? 0) > 0 ? Math.floor(raw!.received) : 0;
  const totalValue = raw?.total;
  const total = typeof totalValue === "number" && Number.isFinite(totalValue) && totalValue > 0 ? Math.floor(totalValue) : undefined;
  const percent = total ? Math.max(0, Math.min(100, Math.round((received / total) * 100))) : 0;
  return total === undefined ? { received, percent } : { received, total, percent };
}

export function updateProgressPercent(progress: UpdateProgress | null | undefined): number {
  if (!progress) return 0;
  if (progress.total && progress.total > 0) {
    return Math.max(0, Math.min(100, Math.round((progress.received / progress.total) * 100)));
  }
  if (typeof progress.percent === "number" && Number.isFinite(progress.percent)) {
    return Math.max(0, Math.min(100, Math.round(progress.percent)));
  }
  return 0;
}

// ---------------------------------------------------------------------------
// 版本
// ---------------------------------------------------------------------------

type ParsedVersion = {
  numbers: number[];
  prerelease: string[];
  valid: boolean;
};

function parseVersion(raw: string): ParsedVersion {
  let text = String(raw ?? "").trim().replace(/^v/i, "");
  const plus = text.indexOf("+");
  if (plus >= 0) text = text.slice(0, plus);
  let prerelease: string[] = [];
  const dash = text.indexOf("-");
  if (dash >= 0) {
    prerelease = text.slice(dash + 1).split(".").filter((part) => part !== "");
    text = text.slice(0, dash);
  }
  const parts = text.split(".");
  if (parts.length === 0 || !parts.every((part) => /^\d+$/.test(part))) {
    return { numbers: [], prerelease: [], valid: false };
  }
  return { numbers: parts.map((part) => Number(part)), prerelease, valid: true };
}

function comparePrerelease(a: string[], b: string[]): number {
  if (a.length === 0 && b.length === 0) return 0;
  if (a.length === 0) return 1;
  if (b.length === 0) return -1;
  const count = Math.max(a.length, b.length);
  for (let index = 0; index < count; index += 1) {
    const left = a[index];
    const right = b[index];
    if (left === undefined) return -1;
    if (right === undefined) return 1;
    const leftNumeric = /^\d+$/.test(left);
    const rightNumeric = /^\d+$/.test(right);
    if (leftNumeric && rightNumeric) {
      const diff = Number(left) - Number(right);
      if (diff !== 0) return diff < 0 ? -1 : 1;
    } else if (leftNumeric) {
      return -1;
    } else if (rightNumeric) {
      return 1;
    } else if (left !== right) {
      return left < right ? -1 : 1;
    }
  }
  return 0;
}

/// 语义化版本比较（前导 `v`、预发布与构建元数据都处理）。
export function compareVersions(a: string, b: string): number {
  const left = parseVersion(a);
  const right = parseVersion(b);
  if (!left.valid || !right.valid) {
    const sa = String(a ?? "").trim();
    const sb = String(b ?? "").trim();
    if (sa === sb) return 0;
    return sa < sb ? -1 : 1;
  }
  const count = Math.max(left.numbers.length, right.numbers.length);
  for (let index = 0; index < count; index += 1) {
    const diff = (left.numbers[index] ?? 0) - (right.numbers[index] ?? 0);
    if (diff !== 0) return diff < 0 ? -1 : 1;
  }
  return comparePrerelease(left.prerelease, right.prerelease);
}

export function isNewerVersion(latest: string, current: string): boolean {
  return compareVersions(latest, current) > 0;
}

/// 展示用紧凑版本：`1.0.2` -> `v1.0.2`，空串 -> `—`。
export function formatVersion(raw: string | null | undefined): string {
  const text = String(raw ?? "").trim();
  if (!text) return "—";
  if (/^[vV]/.test(text)) return `v${text.slice(1)}`;
  return /^\d/.test(text) ? `v${text}` : text;
}

// ---------------------------------------------------------------------------
// 文案 / 格式化
// ---------------------------------------------------------------------------

export function updateStateLabel(state: UpdateState): string {
  switch (state) {
    case "checking":
      return "正在检查";
    case "available":
      return "有新版本";
    case "up-to-date":
      return "已是最新";
    case "downloading":
      return "正在下载";
    case "verifying":
      return "正在校验";
    case "installing":
      return "正在安装";
    case "restart-required":
      return "等待重启";
    case "error":
      return "更新失败";
    default:
      return "未检查";
  }
}

export function updateStateTone(state: UpdateState): "default" | "secondary" | "outline" | "destructive" | "success" | "warning" {
  switch (state) {
    case "available":
      return "warning";
    case "up-to-date":
      return "success";
    case "restart-required":
      return "warning";
    case "error":
      return "destructive";
    case "downloading":
    case "verifying":
    case "installing":
      return "default";
    default:
      return "secondary";
  }
}

export function formatUpdateBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${Math.max(1, Math.round(bytes))} B`;
}

/// 无法自动安装时的手动下载入口。
export const UPDATE_RELEASES_PAGE = `https://github.com/${UPDATE_REPO}/releases`;
/// 当前 feed 的 release 页面（可读的手动入口）。
export const UPDATE_APP_RELEASES_PAGE = `https://github.com/${UPDATE_REPO}/releases/tag/${UPDATE_FEED_TAG}`;

export function updateVersionLine(status: UpdateStatus | null, fallbackCurrent = ""): string {
  const current = status?.current || fallbackCurrent || "—";
  if (!status?.latest || status.latest === current) return `当前版本 ${formatVersion(current)}`;
  return `当前 ${formatVersion(current)} → 最新 ${formatVersion(status.latest)}`;
}

export function updateProgressText(status: UpdateStatus): string {
  switch (status.state) {
    case "checking":
      return "正在读取更新清单…";
    case "downloading": {
      const progress = status.progress;
      if (progress?.total) {
        return `已下载 ${formatUpdateBytes(progress.received)} / ${formatUpdateBytes(progress.total)}（${updateProgressPercent(progress)}%）`;
      }
      if (progress && progress.received > 0) return `已下载 ${formatUpdateBytes(progress.received)}`;
      return "正在下载更新包…";
    }
    case "verifying":
      return "正在校验安装包…";
    case "installing":
      return "正在安装并重启应用…";
    case "restart-required":
      return "安装完成，请重启应用完成更新";
    default:
      return "";
  }
}

/// 原生 / 网络 / 签名失败 -> 可读的中文状态文案。
export function updateErrorMessage(error: unknown): string {
  const record = error && typeof error === "object" ? (error as { code?: unknown; message?: unknown }) : null;
  const code = typeof record?.code === "string" ? record.code : "";
  const raw =
    error instanceof Error
      ? error.message
      : typeof error === "string"
        ? error
        : typeof record?.message === "string"
          ? record.message
          : String(error ?? "");
  const text = raw.trim();
  if (code === "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM" || /FEATURE_UNAVAILABLE_ON_PLATFORM/i.test(text)) {
    return "当前平台不支持在线更新，请手动下载安装包";
  }
  if (code === "ERR_ACCESS_DENIED" || /ERR_ACCESS_DENIED|not granted/i.test(text)) {
    return "网络访问未获授权，无法检查更新";
  }
  if (/not signed|missing signature|未签名/i.test(text)) return "更新清单缺少签名，已拒绝更新";
  if (/signature|publicKey|签名/i.test(text)) return "更新清单签名校验失败，已拒绝更新";
  const http = text.match(/HTTP\s+(\d{3})/i);
  if (http) {
    const status = http[1];
    if (status === "404") return "更新清单不存在（HTTP 404），可能尚未发布新版本";
    if (status.startsWith("5")) return `更新服务器暂时不可用（HTTP ${status}）`;
    if (status === "403" || status === "429") return `更新请求被限制（HTTP ${status}），请稍后重试`;
    return `更新请求失败（HTTP ${status}）`;
  }
  if (/timed? ?out|timeout|stalled|network|unreachable|connection|fetch failed|dns|ENOTFOUND/i.test(text)) {
    return "网络连接失败，请检查网络或切换更新线路";
  }
  if (/no update source|updater\.source|updater\.publicKey/i.test(text)) {
    return "更新未正确配置，请重新安装正式版本";
  }
  if (/manifest/i.test(text)) return `更新清单无效：${text}`;
  if (/download/i.test(text)) return `下载更新失败：${text}`;
  return text || "更新失败，请稍后重试";
}

// ---------------------------------------------------------------------------
// 运行时适配器契约（由 App.tsx 的 nsh/updater 包装与测试替身实现）
// ---------------------------------------------------------------------------

export type NshAppUpdateInfo = {
  version: string;
  notes?: string | null;
  url: string;
  canInstall: boolean;
  shell: boolean;
};

export type NshShellInfo = {
  version?: string | null;
  build?: number | null;
  nshVersion: string;
  packages: boolean;
};

export type UpdateCheckOptions = {
  url: string;
  locale?: string | null;
};

/// App 消费的更新器接口；生产实现包装 `nsh/updater`，测试注入假实现。
export interface UpdaterAdapter {
  available(): Promise<boolean>;
  shellInfo(): Promise<NshShellInfo | null>;
  checkForUpdate(options: UpdateCheckOptions): Promise<NshAppUpdateInfo | null>;
  downloadUpdate(onProgress?: (progress: UpdateProgressRaw) => void): Promise<void>;
  installAndRestart(): Promise<void>;
}
