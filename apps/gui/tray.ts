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
/// That is why the title carries a **percentage** where the panel carries
/// bytes: at 11pt beside a 16pt icon there is room for `省 91.9%` and not for
/// `省下 27 KB`; and it is why the menu carries the run's state line and the
/// hour's saving as **disabled** rows — they are readings, not commands, and a
/// menu item that looks pressable but does nothing is a lie about what the
/// menu can do.
///
/// # Where the title's numbers come from
///
/// The savings share is the **run's** cumulative counters (`upRaw`/`upWire`
/// from the native listener, the same pair the footer's rate is sloped from),
/// never the 50-entry ring: the ring forgets, the counters do not, and a
/// "how much has this saved" figure that shrinks when old records fall out of
/// the ring would be a claim about the wrong span. The menu's hour line is the
/// **window** (`VOLUME_WINDOW_MS`), which is a different span on purpose —
/// "最近 1 小时" says so in its own words, so the two figures cannot be read
/// as the same one.
import type { MenuItem, TrayTitleRun } from "nsh/desktop";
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
/// optimum, so the title is legible whichever bar it lands on:
///
///  * `#0a922a` green — 3.48:1 on either
///  * `#cc5a54` red   — 3.48:1 on either
///  * `#7c7c80` grey  — 3.55:1 light, 3.41:1 dark
///
/// 3.48 is below the 4.5:1 a body paragraph wants, and that is the compromise
/// colour costs here. It is acceptable because **the colour is never the only
/// carrier of the state**: the title also says `省` / `多花` / `已停止` /
/// `启动失败` in words, so a reader who cannot separate green from red still
/// gets the fact.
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
  /// The run's cumulative plaintext bytes.
  upRaw: number;
  /// The run's cumulative tunnel bytes.
  upWire: number;
  /// The footer's live uplink slope, `null` before a baseline exists.
  upPerSecond: number | null;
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
/// has a negative share, and the title says `多花` rather than pretending a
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

/// The title's text and colour, in runs, for the state it describes.
///
/// Four states, each in its own words, because the menu bar is where a reader
/// looks when they do **not** want to read:
///
/// ```text
/// 启动失败             red     nothing is serving and a start failed
/// 已停止               grey    stopped on purpose
/// 运行中               grey    bound, but no request has arrived yet
/// 省 91.9%             green   the run's saving
/// 多花 266 B           red     the tunnel's framing cost more than it saved
/// ```
///
/// The rate run is appended **only while bytes are moving** (`↑2.4 KB/s`):
/// a permanent `↑ 0 B/s` would be noise, and the one moment the rate matters
/// is the moment it is non-zero.
export function trayTitleRuns(facts: TrayFacts): TrayTitleRun[] {
  const ink = TRAY_INK;

  if (!facts.running) {
    return facts.failed
      ? [{ text: "启动失败", color: ink.bad }]
      : [{ text: "已停止", color: ink.idle }];
  }

  const share = runShare(facts.upRaw, facts.upWire);
  if (share === null) return [{ text: "运行中", color: ink.idle }];

  const lead: TrayTitleRun =
    share > 0
      ? { text: `省 ${sharePercent(share)}`, color: ink.good }
      : share < 0
        ? { text: `多花 ${formatBytes(facts.upWire - facts.upRaw)}`, color: ink.bad }
        : { text: "省 0%", color: ink.idle };

  const rate = facts.upPerSecond;
  if (rate === null || !(rate > 0)) return [lead];
  return [lead, { text: ` · ↑${formatBytes(Math.round(rate))}/s`, color: ink.idle }];
}

/// The title flattened to one string — the tooltip's and the tests' view of
/// it. The menu bar itself draws the runs separately, each in its colour.
export function trayTitleText(facts: TrayFacts): string {
  return trayTitleRuns(facts)
    .map((run) => run.text)
    .join("");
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
/// percentage is the same `sharePercent` the title uses, so the two can never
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
