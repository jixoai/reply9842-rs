/// # The menu bar: what this app says without its window open
///
/// This file is the **projection of the panel's facts onto macOS's menu bar**,
/// and nothing else — no components, no signals, no native calls. `App.tsx`
/// hands these values to `Tray.set`, and `App.test.tsx` asserts them, so the
/// strings a reader sees in the menu bar are the same strings a test pins.
///
/// The menu bar's job is one question, and it is **not** the panel's:
///
/// ```text
/// 面板        「省了多少」——两张图，可以慢慢读
/// 菜单栏      「它在工作吗、省了多少」——一眼，不打开窗口
/// ```
///
/// The menu bar image is **self-drawn** to a fixed 112 × 22 point template
/// bitmap: the recent window's saved-traffic percentage on the left, the 9842
/// logo in the middle, and the two fixed-width live rates stacked on the
/// right. A variable text title would change the status item's width on every
/// update and make the menu bar jump. The menu carries the run's state line
/// and the recent window's saving as **disabled** rows — they are readings,
/// not commands, and a menu item that looks pressable but does nothing is a
/// lie about what the menu can do.
///
/// # Where the bitmap's numbers come from
///
/// The saving share is computed over the **most recent 50 requests** — the
/// same bounded ring the panel's request page lists (`最近 50 条`), newest
/// first, completed requests only — rather than the listener's cumulative run
/// counters. That keeps the menu bar on the same span the reader sees in the
/// request list instead of a run-long average that outlives the rows it was
/// summed from. The rates remain live slopes of the cumulative tunnel
/// counters: a rate over a bounded ring would be a different reading.
import type { CanvasRenderingContext2D, ImageAsset } from "nsh";
import type { MenuItem } from "nsh/desktop";
import { duration, formatBytes, grouped } from "./ledger";

/// What the pointer shows when it rests on the icon: the app and the port a
/// client is pointed at, because "which port is this" is the one fact a
/// reader of the menu bar cannot otherwise get.
export const TRAY_TOOLTIP_PORT = 18901;

/// The number of recent requests the tray's saving statistic covers — the
/// same 50-record ring the panel's request page shows (the native listener's
/// `RECENT_CAPACITY`).
export const TRAY_RECENT_LIMIT = 50;

/// The tray bitmap is a macOS template image: drawn pure black with an alpha
/// mask, and tinted by AppKit to pure white on a dark menu bar or pure black
/// on a light one. No hand-drawn stroke, halo or fixed grey is needed, and the
/// colours follow the system instead of the app's own appearance setting.
export const TRAY_TEMPLATE_INK = "#000000";

/// The tray's inputs: the panel's facts, flattened to what the menu bar reads.
///
/// `uptime` and `port` are the listener's own numbers, not derived ones —
/// a menu that printed a different port from the title bar's chip would be
/// two claims about one socket.
export type TrayFacts = {
  running: boolean;
  /// A start failed and the kernel is not running (`!running && lastError`).
  failed: boolean;
  port: number;
  /// Seconds the kernel has been up (the listener's `uptime`).
  uptime: number;
  /// The footer's live uplink slope, `null` before a baseline exists.
  upPerSecond: number | null;
  /// The footer's live downlink slope, `null` before a baseline exists.
  downPerSecond: number | null;
  /// The recent requests, newest first (at most `TRAY_RECENT_LIMIT`): the
  /// ring the bitmap percentage and the menu's saving line both read.
  records: readonly TrayRecord[];
  /// Whether the system opens the app at login, as last read.
  launchAtLogin: boolean;
};

/// The fields of a record the tray's saving statistic needs.
export type TrayRecord = { ok: boolean; upRaw: number; upWire: number };

/// The saving as a share of the plaintext: `0.919` for the maintainer's measured
/// pair. `null` when there is no plaintext to compare against (nothing has
/// been sent, or the counter went backwards).
///
/// A share is **not** clamped to `[0, 1]`: a run that paid more than it sent
/// has a negative share, and the menu says `多花` rather than pretending a
/// zero.
export function runShare(upRaw: number, upWire: number): number | null {
  if (!(upRaw > 0)) return null;
  return (upRaw - upWire) / upRaw;
}

/// A share as the menu bar prints it: `91.9%`, one decimal, **floored**.
///
/// Flooring is the honesty rule here: `Math.round` turns 99.96% into `100%`,
/// which claims a body arrived with zero bytes on the wire — impossible while
/// a frame header is written. A floored figure can only understate.
export function sharePercent(share: number): string {
  const percent = Math.floor(share * 1000) / 10;
  return `${percent}%`;
}

/// The self-drawn tray bitmap: a fixed 112 × 22 point template image.
///
/// A variable text title is deliberately not used: every update would change
/// the status item's width and make the menu bar jump. The bitmap is drawn at
/// two pixels per point and handed to `Tray.set` as a PNG blob; the macOS
/// native helper marks it as a template image and restores the fixed width
/// after NSH's own 18 point square icon loader has run.
///
/// ```text
/// 85.8 %  [9842]  ↑ 00.00kb
///                 ↓ 00.00kb
/// ```
///
/// The percentage is the upload saving over the recent 50-request window (the
/// same arithmetic the panel reports as `省下` over its 50-record ring); the
/// 9842 mark is the app logo; the right side carries the two fixed-width live
/// rates. The bitmap is pure black + alpha so macOS can tint it to the menu
/// bar's foreground colour (white or black).
export const TRAY_BITMAP_WIDTH = 112;
export const TRAY_BITMAP_HEIGHT = 22;
export const TRAY_BITMAP_FONT = "600 9px ui-monospace, Menlo, monospace";
export const TRAY_LOGO_SIZE = 18;
export const TRAY_LOGO_X = 39;
export const TRAY_LOGO_Y = 2;
const TRAY_PCT_X = 33;
const TRAY_RATE_X = 61;
const TRAY_ROW_Y = [6, 17] as const;

/// The tray's refresh interval choices, stored under `TRAY_REFRESH_KEY`.
///
/// The panel itself still polls the kernel once a second; this controls how
/// often the self-drawn bitmap and its menu are repainted. Keeping the choices
/// at whole seconds avoids asking for data the one-second bridge poll has not
/// read yet.
export const TRAY_REFRESH_OPTIONS = [
  { value: "1000", title: "1 秒", ms: 1000 },
  { value: "2000", title: "2 秒", ms: 2000 },
  { value: "5000", title: "5 秒", ms: 5000 },
  { value: "10000", title: "10 秒", ms: 10000 },
] as const;

export const TRAY_REFRESH_DEFAULT_MS = 1000;

/// A stored choice as milliseconds; unknown values keep the default.
export function parseTrayRefreshMs(value: string | null): number {
  return TRAY_REFRESH_OPTIONS.find((option) => option.value === value)?.ms ?? TRAY_REFRESH_DEFAULT_MS;
}

/// One direction's row in the self-drawn bitmap: the fixed-width live rate.
export type TrayRateRow = {
  direction: "up" | "down";
  arrow: "↑" | "↓";
  /// The live rate text, always fixed-width (`↑ 00.00kb`).
  rateText: string;
};

export type TrayBitmapModel = {
  width: number;
  height: number;
  /// The recent window's upload saving, right-aligned left of the logo:
  /// `85.8 %`, or `-- %` before any completed request has been measured.
  percentText: string;
  /// The 9842 logo's square frame in points.
  logo: { x: number; y: number; size: number };
  rows: readonly [TrayRateRow, TrayRateRow];
};

/// A fixed-width rate string: `↑ 02.40kb` / `↓ 00.00mb`.
///
/// The number field is always five characters (`00.00`–`99.99`); below 99.99
/// KiB/s the unit is `kb`, above it `mb`. `null` and non-positive rates print
/// as zero, because a live tray must not leave a blank cell.
export function formatTrayRate(bytesPerSecond: number | null, arrow: "↑" | "↓"): string {
  const rate = bytesPerSecond !== null && Number.isFinite(bytesPerSecond) && bytesPerSecond > 0
    ? bytesPerSecond
    : 0;
  let value = rate / 1024;
  let unit = "kb";
  if (value >= 100) {
    value = rate / (1024 * 1024);
    unit = "mb";
  }
  if (value > 99.99) value = 99.99;
  return `${arrow} ${value.toFixed(2).padStart(5, "0")}${unit}`;
}

/// The overall saving as the fixed-position percentage left of the logo.
///
/// The share is floored to one decimal so 99.96% cannot become 100.0% (the
/// wire figure always carries some bytes); a negative share (wire > raw) is
/// clamped to `0.0 %` because the tray shows how much was saved, not a
/// negative saving. With no plaintext yet the cell says `-- %`.
export function formatTrayPercent(raw: number, wire: number): string {
  const share = runShare(raw, wire);
  if (share === null) return "-- %";
  const clamped = Math.max(0, Math.min(1, share));
  return `${(Math.floor(clamped * 1000) / 10).toFixed(1)} %`;
}

/// The text and logo frame values the tray bitmap draws from one set of facts.
export function trayBitmapModel(facts: TrayFacts): TrayBitmapModel {
  const active = facts.running;
  const totals = active
    ? recentTotals(facts.records)
    : { requests: 0, upRaw: 0, upWire: 0 };
  return {
    width: TRAY_BITMAP_WIDTH,
    height: TRAY_BITMAP_HEIGHT,
    percentText: formatTrayPercent(totals.upRaw, totals.upWire),
    logo: { x: TRAY_LOGO_X, y: TRAY_LOGO_Y, size: TRAY_LOGO_SIZE },
    rows: [
      {
        direction: "up",
        arrow: "↑",
        rateText: formatTrayRate(active ? facts.upPerSecond : null, "↑"),
      },
      {
        direction: "down",
        arrow: "↓",
        rateText: formatTrayRate(active ? facts.downPerSecond : null, "↓"),
      },
    ],
  };
}

/// The model flattened to one readable line for tests and tooltips — the
/// bitmap itself is drawn, never set as a native text title.
export function trayBitmapText(facts: TrayFacts): string {
  const model = trayBitmapModel(facts);
  return `${model.percentText} 9842\n${model.rows.map((row) => row.rateText).join("\n")}`;
}

/// Paints a tray bitmap model into an offscreen 2D context.
///
/// Every mark is pure black with alpha (`TRAY_TEMPLATE_INK`): the macOS
/// helper marks the PNG as a template image, so AppKit renders it in the
/// menu bar's foreground colour — white on a dark bar, black on a light one.
/// No stroke halo or fixed grey is drawn; those were the visual defects that
/// ignored the system appearance. The 9842 SVG logo is composited between the
/// percentage and the two rate rows.
export function drawTrayBitmap(
  ctx: CanvasRenderingContext2D,
  model: TrayBitmapModel,
  logo: string | ImageAsset,
): void {
  ctx.clearRect(0, 0, model.width, model.height);
  ctx.fillStyle = TRAY_TEMPLATE_INK;
  ctx.font = TRAY_BITMAP_FONT;
  ctx.textBaseline = "middle";

  ctx.textAlign = "right";
  ctx.fillText(model.percentText, TRAY_PCT_X, model.height / 2);

  ctx.drawImage(logo, model.logo.x, model.logo.y, model.logo.size, model.logo.size);

  ctx.textAlign = "left";
  for (let index = 0; index < model.rows.length; index += 1) {
    ctx.fillText(model.rows[index].rateText, TRAY_RATE_X, TRAY_ROW_Y[index]);
  }
}

/// The tooltip: the app, and the port a client points at.
///
/// The port falls back to the fixed one, exactly as the title bar's chip does:
/// an empty tooltip mid-restart would read as "no address".
export function trayTooltip(facts: TrayFacts): string {
  const port = facts.port > 0 ? facts.port : TRAY_TOOLTIP_PORT;
  return `reply9842 · 127.0.0.1:${port}`;
}

/// The most recent 50 completed requests, summed — the tray's saving
/// statistic, shared by the bitmap percentage and the menu's line.
///
/// `records` is newest-first (the native ring's order); slicing to
/// [`TRAY_RECENT_LIMIT`] keeps the window explicit even when a caller passes a
/// longer list. Failed records are skipped entirely: a failed request moved no
/// bytes (the same rule `sumRecords` follows), and counting it would let an
/// attempt with a planned body inflate the saving. No completed request prints
/// `无请求` rather than a `0 B` that looks like a measurement.
export function recentTotals(records: readonly TrayRecord[]): {
  requests: number;
  upRaw: number;
  upWire: number;
} {
  let requests = 0;
  let upRaw = 0;
  let upWire = 0;
  for (const record of records.slice(0, TRAY_RECENT_LIMIT)) {
    if (!record.ok) continue;
    requests += 1;
    upRaw += record.upRaw;
    upWire += record.upWire;
  }
  return { requests, upRaw, upWire };
}

/// The menu's statistics line: `最近 50 条：省 27 KB（91.9%）`.
///
/// The label names the 50-record window, the same span the bitmap percentage
/// and the request page use. Three cases, each named: no requests, a saving,
/// an overhead. The percentage is the same `sharePercent` the bitmap uses, so
/// the two can never disagree about the same arithmetic.
export function recentLine(records: readonly TrayRecord[]): string {
  const label = `最近 ${TRAY_RECENT_LIMIT} 条`;
  const totals = recentTotals(records);
  if (totals.requests === 0) return `${label}：无请求`;
  const saved = totals.upRaw - totals.upWire;
  if (!(totals.upRaw > 0)) return `${label}：${totals.requests} 次请求，未计体积`;
  const share = runShare(totals.upRaw, totals.upWire);
  if (saved > 0) {
    return `${label}：省 ${formatBytes(saved)}（${sharePercent(share as number)}）`;
  }
  if (saved < 0) return `${label}：多花 ${formatBytes(-saved)}`;
  return `${label}：${grouped(totals.upRaw)} B 分文未省`;
}

/// The menu's state line: `运行中 · 18901 · 已运行 01:54`, or the stopped
/// form. Uptime is only printed while running: `time.Since` a zero start is
/// not a duration, and the Go panel's own comment records that defect.
export function statusLine(facts: TrayFacts): string {
  const port = facts.port > 0 ? facts.port : TRAY_TOOLTIP_PORT;
  if (!facts.running) {
    return facts.failed ? `启动失败 · ${port}` : `已停止 · ${port}`;
  }
  return `运行中 · ${port} · 已运行 ${duration(facts.uptime)}`;
}

/// The commands the menu's pressable rows run, injected by `App.tsx`.
///
/// Injected rather than imported so this file stays pure: a test calls the
/// menu's own `onSelect` and asserts the handler fired, which is the only way
/// to prove the rows are not decoration.
export type TrayHandlers = {
  /// Show and focus the panel's window.
  open: () => void;
  /// Stop the kernel if it runs, start it if it does not.
  toggle: () => void;
  /// Write the system's login item.
  setLaunchAtLogin: (enabled: boolean) => void;
  /// End the app.
  quit: () => void;
};

/// The menu, top to bottom:
///
/// ```text
/// 打开面板
/// ─────────────
/// 运行中 · 18901 · 已运行 01:54        (a reading, disabled)
/// 最近 50 条：省 27 KB（91.9%）        (a reading, disabled)
/// ─────────────
/// 停止 / 启动
/// 开机启动                              (checkable)
/// ─────────────
/// 退出
/// ```
///
/// Order is the macOS convention this app follows: **the thing you came for**
/// first (open the window), then what it is doing, then the two switches, then
/// the exit. The readings sit between separators so a pressable row is never
/// adjacent to one that is not.
export function trayMenu(facts: TrayFacts, handlers: TrayHandlers): MenuItem[] {
  const items: MenuItem[] = [
    { label: "打开面板", onSelect: handlers.open },
    { type: "separator" },
    { label: statusLine(facts), disabled: true },
    { label: recentLine(facts.records), disabled: true },
    { type: "separator" },
    { label: facts.running ? "停止" : "启动", onSelect: handlers.toggle },
    {
      label: "开机启动",
      checked: facts.launchAtLogin,
      onSelect: () => handlers.setLaunchAtLogin(!facts.launchAtLogin),
    },
    { type: "separator" },
    { label: "退出", onSelect: handlers.quit },
  ];
  return items;
}
