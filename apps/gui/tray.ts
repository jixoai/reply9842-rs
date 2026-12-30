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
/// The menu bar image is **self-drawn** to a fixed 88 × 22 point bitmap:
/// two rows, one per direction, each with a floored saved-traffic percentage,
/// a blue track/green foreground bar clamped to 100%, and a fixed-width live
/// rate. A variable text title would change the status item's width on every
/// update and make the menu bar jump. The menu carries the run's state line and
/// the hour's saving as **disabled** rows — they are readings, not commands,
/// and a menu item that looks pressable but does nothing is a lie about what
/// the menu can do.
///
/// # Where the bitmap's numbers come from
///
/// The savings shares are the **run's** cumulative counters (`upRaw`/`upWire`
/// and `downRaw`/`downWire` from the native listener, the same pair the
/// footer's rate is sloped from), never the 50-entry ring: the ring forgets,
/// the counters do not, and a "how much has this saved" figure that shrinks
/// when old records fall out of the ring would be a claim about the wrong
/// span. The menu's hour line is the **window** (`VOLUME_WINDOW_MS`), which is
/// a different span on purpose — "最近 1 小时" says so in its own words, so the
/// two figures cannot be read as the same one.
import type { CanvasRenderingContext2D } from "nsh";
import type { MenuItem } from "nsh/desktop";
import { VOLUME_WINDOW_MS, duration, formatBytes, grouped } from "./ledger";

/// What the pointer shows when it rests on the icon: the app and the port a
/// client is pointed at, because "which port is this" is the one fact a
/// reader of the menu bar cannot otherwise get.
export const TRAY_TOOLTIP_PORT = 18901;

/// The tray's ink: **one set, readable on either menu bar**.
///
/// This was first written as one palette per appearance, picked by
/// `colorScheme()`, and that was wrong for a reason worth recording: a menu
/// bar's appearance is not the app's. macOS tints the bar from the desktop
/// picture (this machine is in Light Mode and its menu bar is dark, 2026-12-08),
/// and `colorScheme()` reports the *app's* scheme — which `nsh.json`'s
/// `"appearance": "dark"` pins to `"dark"` forever. So the appearance the
/// palette was chosen for was a guess, and half the time the wrong one.
///
/// What is left is arithmetic: no hue can clear 4.5:1 on both a light
/// `#ededed` bar and a dark `#2b2b2b` one — the best any colour manages on
/// both at once is **3.48:1** (measured by search). These three are that
/// optimum, so the bitmap text is legible whichever bar it lands on:
///
///  * `#0a922a` green — 3.48:1 on either
///  * `#cc5a54` red   — 3.48:1 on either
///  * `#7c7c80` grey  — 3.55:1 light, 3.41:1 dark
///
/// 3.48 is below the 4.5:1 a body paragraph wants, and that is the compromise
/// colour costs here. It is acceptable because the percentage figure and the
/// menu's status line carry the state in words, so a reader who cannot
/// separate green from red still gets the fact.
export type TrayInk = {
  /// A saving: the one colour a reader should catch out of the corner of an
  /// eye.
  good: string;
  /// Money lost — the tunnel's framing made a body larger.
  bad: string;
  /// Neither: stopped, or nothing measured yet.
  idle: string;
};

export const TRAY_INK: TrayInk = { good: "#0a922a", bad: "#cc5a54", idle: "#7c7c80" };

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
  /// The run's cumulative plaintext uplink bytes.
  upRaw: number;
  /// The run's cumulative tunnel uplink bytes.
  upWire: number;
  /// The run's cumulative plaintext downlink bytes.
  downRaw: number;
  /// The run's cumulative tunnel downlink bytes.
  downWire: number;
  /// The footer's live uplink slope, `null` before a baseline exists.
  upPerSecond: number | null;
  /// The footer's live downlink slope, `null` before a baseline exists.
  downPerSecond: number | null;
  /// The recent requests, for the hour line.
  records: readonly TrayRecord[];
  /// Whether the system opens the app at login, as last read.
  launchAtLogin: boolean;
};

/// The two fields of a record the hour line needs.
export type TrayRecord = { ok: boolean; upRaw: number; upWire: number; timeMs: number };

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

/// The self-drawn tray bitmap: a fixed 88 × 22 point image with two rows.
///
/// A variable text title is deliberately not used: every update would change
/// the status item's width and make the menu bar jump. The bitmap is drawn at
/// two pixels per point and handed to `Tray.set` as a PNG blob; the macOS
/// native helper stretches the status item to this fixed width because NSH's
/// own tray icon loader fits every icon into an 18 point square.
///
/// ```text
/// 98 ▍ ↑ 02.40kb      upload:   saved share + bar + live rate
/// 42 ▍ ↓ 00.00kb      download: saved share + bar + live rate
/// ```
///
/// The bar has a blue track and a green foreground, clamped to 100%. A
/// direction with no plaintext has `--` instead of inventing `0%`.
export const TRAY_BITMAP_WIDTH = 88;
export const TRAY_BITMAP_HEIGHT = 22;
export const TRAY_BITMAP_FONT = "600 9px ui-monospace, Menlo, monospace";
export const TRAY_BAR = {
  track: "#2f6fed",
  fill: "#22c55e",
  x: 23,
  width: 4,
  height: 9,
  top: [1, 12] as const,
} as const;
const TRAY_PCT_X = 20;
const TRAY_RATE_X = 31;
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

/// One direction's row in the self-drawn bitmap.
export type TrayRowModel = {
  direction: "up" | "down";
  arrow: "↑" | "↓";
  /// The signed saving share, or `null` when that direction moved no bytes.
  share: number | null;
  /// The integer percentage printed before the bar (`--`, `00` … `100`).
  percentText: string;
  /// The green fill's fraction of the bar (clamped to `[0, 1]`).
  fraction: number;
  /// The live rate text, always fixed-width (`↑ 00.00kb`).
  rateText: string;
};

export type TrayBitmapModel = {
  width: number;
  height: number;
  rows: readonly [TrayRowModel, TrayRowModel];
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

function trayRowModel(
  direction: "up" | "down",
  arrow: "↑" | "↓",
  raw: number,
  wire: number,
  rate: number | null,
): TrayRowModel {
  const share = runShare(raw, wire);
  const clamped = share === null ? 0 : Math.max(0, Math.min(1, share));
  return {
    direction,
    arrow,
    share,
    percentText: share === null ? "--" : String(Math.floor(clamped * 100)).padStart(2, "0"),
    fraction: clamped,
    rateText: formatTrayRate(rate, arrow),
  };
}

/// The text and bar values the tray bitmap draws from one set of facts.
export function trayBitmapModel(facts: TrayFacts): TrayBitmapModel {
  const active = facts.running;
  return {
    width: TRAY_BITMAP_WIDTH,
    height: TRAY_BITMAP_HEIGHT,
    rows: [
      trayRowModel(
        "up",
        "↑",
        active ? facts.upRaw : 0,
        active ? facts.upWire : 0,
        active ? facts.upPerSecond : null,
      ),
      trayRowModel(
        "down",
        "↓",
        active ? facts.downRaw : 0,
        active ? facts.downWire : 0,
        active ? facts.downPerSecond : null,
      ),
    ],
  };
}

/// The model flattened to the text a reader would see — used by tests and
/// tooltips, never by a native text title.
export function trayBitmapText(facts: TrayFacts): string {
  return trayBitmapModel(facts)
    .rows.map((row) => `${row.percentText} ▍ ${row.rateText}`)
    .join("\n");
}

/// Paints a tray bitmap model into an offscreen 2D context.
///
/// The percentage and rate text use a dark halo plus the same contrast-tested
/// ink as the text labels, so one bitmap stays legible on light and dark menu
/// bars. The bar is always the full blue track; the green foreground is filled
/// from the bottom by `fraction`.
export function drawTrayBitmap(ctx: CanvasRenderingContext2D, model: TrayBitmapModel): void {
  ctx.clearRect(0, 0, model.width, model.height);
  ctx.font = TRAY_BITMAP_FONT;
  ctx.textBaseline = "middle";
  ctx.lineWidth = 2;
  ctx.strokeStyle = "rgba(0,0,0,0.55)";
  for (let index = 0; index < model.rows.length; index += 1) {
    const row = model.rows[index];
    const y = TRAY_ROW_Y[index];
    const barTop = TRAY_BAR.top[index];

    ctx.textAlign = "right";
    ctx.strokeText(row.percentText, TRAY_PCT_X, y);
    ctx.fillStyle =
      row.share !== null && row.share > 0
        ? TRAY_INK.good
        : row.share !== null && row.share < 0
          ? TRAY_INK.bad
          : TRAY_INK.idle;
    ctx.fillText(row.percentText, TRAY_PCT_X, y);

    ctx.fillStyle = TRAY_BAR.track;
    ctx.fillRect(TRAY_BAR.x, barTop, TRAY_BAR.width, TRAY_BAR.height);
    if (row.fraction > 0) {
      const height = row.fraction * TRAY_BAR.height;
      ctx.fillStyle = TRAY_BAR.fill;
      ctx.fillRect(TRAY_BAR.x, barTop + TRAY_BAR.height - height, TRAY_BAR.width, height);
    }

    ctx.textAlign = "left";
    ctx.strokeText(row.rateText, TRAY_RATE_X, y);
    ctx.fillStyle = TRAY_INK.idle;
    ctx.fillText(row.rateText, TRAY_RATE_X, y);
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

/// The last hour's completed requests, summed — the menu's second reading.
///
/// Failed records are skipped entirely: a failed request moved no bytes (the
/// same rule `sumRecords` follows), and counting it as an attempt would make
/// the line's `N 次请求` disagree with the bytes beside it. An hour with no
/// completed request prints `无请求` rather than a `0 B` that looks like a
/// measurement.
export function hourTotals(records: readonly TrayRecord[], now: number): {
  requests: number;
  upRaw: number;
  upWire: number;
} {
  const start = now - VOLUME_WINDOW_MS;
  let requests = 0;
  let upRaw = 0;
  let upWire = 0;
  for (const record of records) {
    if (!record.ok) continue;
    if (!(record.timeMs >= start) || record.timeMs > now) continue;
    requests += 1;
    upRaw += record.upRaw;
    upWire += record.upWire;
  }
  return { requests, upRaw, upWire };
}

/// The menu's hour line: `最近 1 小时：省 27 KB（91.9%）`.
///
/// Three cases, each named: no requests, a saving, an overhead. The
/// percentage is the same `sharePercent` the bitmap uses, so the two can never
/// disagree about the same arithmetic.
export function hourLine(records: readonly TrayRecord[], now: number): string {
  const totals = hourTotals(records, now);
  if (totals.requests === 0) return "最近 1 小时：无请求";
  const saved = totals.upRaw - totals.upWire;
  if (!(totals.upRaw > 0)) return `最近 1 小时：${totals.requests} 次请求，未计体积`;
  const share = runShare(totals.upRaw, totals.upWire);
  if (saved > 0) {
    return `最近 1 小时：省 ${formatBytes(saved)}（${sharePercent(share as number)}）`;
  }
  if (saved < 0) return `最近 1 小时：多花 ${formatBytes(-saved)}`;
  return `最近 1 小时：${grouped(totals.upRaw)} B 分文未省`;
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
/// 最近 1 小时：省 27 KB（91.9%）      (a reading, disabled)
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
    { label: hourLine(facts.records, Date.now()), disabled: true },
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
