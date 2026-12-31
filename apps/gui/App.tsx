import {
  appInfo,
  Clipboard,
  effect,
  Image,
  mount,
  platform,
  Scroll,
  setColorScheme,
  signal,
  Storage,
  Text,
  token,
  View,
  windowSize,
  untracked,
  OffscreenCanvas,
  Canvas,
} from "nsh";
import type { CanvasRenderingContext2D } from "nsh";
import { Application, Tray, Window, isAvailable } from "nsh/desktop";
import { host as nshHost } from "nsh";
import { Switch, Tooltip } from "nsh/base";
import * as updater from "nsh/updater";
import { InstallNative, Listener, TrayNative } from "reply9842-native";
import {
  AppShell,
  Button as GlassButton,
  DOCK_HEIGHT,
  DOCK_RAMP_HEIGHT,
  Icon,
  IconButton as GlassIconButton,
  Input,
  Select,
  SmallWindow,
  Tabs,
  smallWindowWindow,
  type NavItem,
  type ShellItem,
} from "./solid-glass";
import appIcon from "./assets/icon.svg";
import trayIcon from "./assets/tray.svg";
import {
  drawTrayBitmap,
  parseTrayRefreshMs,
  trayBitmapModel,
  trayMenu,
  trayTooltip,
  TRAY_REFRESH_DEFAULT_MS,
  TRAY_REFRESH_OPTIONS,
  type TrayFacts,
} from "./tray";
import {
  DEFAULT_UPDATE_SETTINGS,
  UPDATE_SETTINGS_KEY,
  initialUpdateStatus,
  isNewerVersion,
  isUpdateLine,
  parseUpdateSettings,
  serializeUpdateSettings,
  toUpdateProgress,
  updateIsBusy,
  updateLineTargets,
  updateProgressPercent,
  updateProgressText,
  updateErrorMessage,
  updateVersionLine,
  type UpdateLine,
  type UpdateProgressRaw,
  type UpdateSettings,
  type UpdateStatus,
} from "./update";
import {
  axisTicks,
  axisTickYs,
  bucketSeries,
  chartWindowMs,
  clockHM,
  clockOf,
  deltaRate,
  duration,
  emptyChartNote,
  emptyTrafficNote,
  encodingTone,
  formatBytes,
  formatMs,
  grouped,
  healthCausesLine,
  healthHeadline,
  healthTooltipLines,
  healthTotals,
  latencyHasGaps,
  latencyPeakLabel,
  latencyReadings,
  overheadBytes,
  activeRouteLine,
  pairCompactText,
  pairText,
  probeLine,
  probeNoteFullText,
  rateLabel,
  routeMixChips,
  rowVerdict,
  shortError,
  shortPath,
  slotLabel,
  slotWidthOf,
  timeAxisTicks,
  trafficGeometry,
  trafficLatencySummary,
  trafficPeak,
  trafficSummary,
  transportLabel,
  volumeGeometry,
  volumePeak,
  volumeSummaryLines,
  windowLabel,
  windowMsOf,
  CHART_WINDOWS,
  type ActiveRouteReading,
  type HealthTotals,
  type LatencyPoint,
  type ProbeState,
  type RecordView,
  type RouteMixChip,
  type TimeTick,
  type TrafficColumn,
  type VolumeBucket,
  type VolumeColumn,
  type VolumeGeometry,
} from "./ledger";

/// # What this screen is
///
/// A **structural copy of the Go panel** (`cmd/gui/view.go`), not a redesign:
/// the maintainer's words were 「做好 mygo 版本的 UX 复刻」 — the layout is the
/// reference's, and only the material (glass, hairlines, dark vibrancy) is this
/// version's own.
///
/// The panel is the Go `panelPane` (`view.go:338`) in its exact order:
///
/// ```text
/// failureLine     启动失败那一句            (only while a start failed)
/// routeMixStrip   谁在搬 —— 上行分布        (only with two or more routes)
/// ChartCard       上行体积对比              (Grow 1)
/// TrafficCard     流量与延迟                (Grow 1)
/// noticeLine      一次性操作反馈            (only right after an action)
/// ```
///
/// **There is no hero card.** The first version put 省下的字节 in a 54pt
/// number at the top; the Go panel has no such card, because "how much was
/// saved" is what the first chart's green segment *is* — the bars answer it
/// per slot, and the two summary lines under them answer it in bytes. A big
/// number above them says the same thing twice and, worse, makes the two
/// charts look like footnotes to it.
///
/// # Where the facts that used to be on this screen went
///
/// The panel is deliberately short: two questions, one chart each. Everything
/// that used to sit *around* them lives where the Go panel put it:
///
///  * **connection state / port / uptime** → the title bar's address chip and
///    the footer's state line (`titleBar`'s `hostChip` + `footer` in `view.go`)
///  * **the route table** (`高级`) → the settings tab's 连接 group
///    (`settingsPane` + `routesSection` in `view.go`/`routes_pane.go`)
///  * **the request stream** → the 请求 page: it is real
///    evidence, but it is not one of the panel's two questions, and the Go
///    panel keeps its diagnostics in 设置 rather than above the charts.
///
/// # One lifecycle, one socket
///
/// `listener` lives at module scope, once, for the app's whole life: a client
/// started inside `App` would rebind a socket on every re-render, since
/// components run again. The module's lifetime is the app's, so the kernel
/// lives exactly as long as the app does.
type Route = {
  id: string;
  kind: "direct" | "proxy" | "relay" | "service";
  server: string;
  /// TLS SNI when it differs from `server`'s host.
  serverName?: string;
  /// A proxy route's HTTP `CONNECT` proxy; `server` is the authority the proxy
  /// dials.
  proxy?: string;
  /// Skip certificate verification. Only a self-signed deployment needs it.
  insecure?: boolean;
  enabled: boolean;
};

/// The fields a 测试连接 actually dials.
///
/// Editing any of them makes a stored probe result describe values that are
/// no longer in the draft; `enabled` is deliberately absent because a probe
/// ignores it (a switched-off route is still dialable). The list lives next
/// to `Route` so a new dial-affecting field is added where it is read.
const DIAL_FIELDS: readonly (keyof Route)[] = [
  "id",
  "kind",
  "server",
  "serverName",
  "proxy",
  "insecure",
];

/// The sidebar's three destinations, for `AppShell`.
///
/// The ids are the page signal's values, so `activeId` / `onNavigate` and
/// every test that presses 「面板」/「请求」/「设置」 keep meaning the same
/// view. The request stream is its own page rather than a settings tab: it is
/// evidence a user reads continuously, not a configuration they edit.
type ShellPage = "panel" | "requests" | "settings";

const SHELL_ITEMS: readonly ShellItem[] = [
  {
    id: "panel",
    title: "面板",
    icon: "activity",
    group: "",
  },
  {
    id: "requests",
    title: "请求",
    icon: "list",
    group: "",
  },
  {
    id: "settings",
    title: "设置",
    icon: "sliders-horizontal",
    group: "",
  },
];

/// The three neutral default routes the user can edit.
///
/// 1. HTTPS direct (`service`, ALPN `http/1.1`) — the fallback direct path.
/// 2. IP direct (`direct`, reply9842/3) — a direct tunnel to the configured
///    authority.
/// 3. Proxy (`proxy`) — the tunnel through a local HTTP/SOCKS proxy.
///
/// Defaults intentionally carry no real server host, IP, SNI, or local proxy
/// port: users fill in their own endpoint or import a config.
function defaultRoutes(): Route[] {
  return [
    {
      id: "HTTPS 直连",
      kind: "service",
      server: "tunnel.example.com:443",
      enabled: true,
    },
    {
      id: "IP 直连",
      kind: "direct",
      server: "198.51.100.10:28443",
      enabled: true,
    },
    {
      id: "代理",
      kind: "proxy",
      server: "198.51.100.10:28443",
      proxy: "http://127.0.0.1:3128",
      enabled: false,
    },
  ];
}

/// The port this app listens on, fixed so a client can be pointed at it once.
///
/// `18900` is the maintainer's `r9842` CLI client and `18899` the Go GUI's; this is
/// the next free number. It is passed to the kernel rather than left to the
/// OS, so the address in the title bar's chip stays the same across a power
/// press.
const LISTEN_PORT = 18901;

/// A route's configuration in the native module's shape.
///
/// The keys are **camelCase** (`serverName`, not `server_name`): the
/// `JsObject` derive names every field as JS spells it. An earlier version
/// wrote Rust's spelling, the field was silently absent, the kernel defaulted
/// the SNI to the host part of `server` and every request failed its TLS
/// handshake — a `502` from a route that looked correctly configured.
function toSpec(route: Route) {
  return {
    id: route.id,
    kind: route.kind,
    server: route.server,
    serverName: route.serverName ?? null,
    proxy: route.proxy ?? null,
    insecure: route.insecure ?? false,
    enabled: route.enabled,
  };
}

/// The one live object: `new Listener` starts the real `r9842-client` kernel,
/// which binds the local socket on a runtime thread of its own and reports
/// what it bound. The delta layer runs **on** (see `ensure` in the native
/// module): without it every row would read `identity` and the screen's
/// headline would be a claim about a passthrough socket.
///
/// # The draft, and why the kernel is constructed once
///
/// `draftRoutes` is what the settings rows edit. The listener is constructed
/// **once, at module load**, with the defaults, and never rebuilt: a listener
/// inside `App` would rebind a socket on every render, and one rebuilt per
/// apply would drop the counters the panel exists to show. Applying an edit
/// is therefore `Listener.apply` — the kernel is restarted, not replaced —
/// which is the same shape as the Go GUI's `Runner.ApplyConfig`.
const draftRoutes = signal<Route[]>(defaultRoutes());
/// The listening address as the user types it. The kernel's own address is
/// read back through `listener.host`/`listener.port` once it runs; this is
/// the **draft** the 监听地址 row edits, which only a restart can make
/// true (the Go panel's 「监听地址需停止后才能修改」).
const DEFAULT_LISTEN = "127.0.0.1:18901";
const draftListen = signal(DEFAULT_LISTEN);

/// The default history budget, in bytes: the native module's `HISTORY_BYTES`.
/// Written here as the same number the panel's 保留期 row shows, so the two
/// cannot drift; the row edits it in MiB because that is the unit the Go
/// panel's options use. Declared before its readers, so the module-load
/// initializers below are not in a temporal dead zone.
const HISTORY_BYTES_DEFAULT = 64 * 1024 * 1024;
/// The history budget the apply sends, in MiB. The kernel's own budget is
/// read back via `listener.historyBytes`.
const DEFAULT_HISTORY_MB = Math.floor(HISTORY_BYTES_DEFAULT / (1024 * 1024));
const draftHistoryMb = signal<number>(DEFAULT_HISTORY_MB);

/// The chart's span (显示区间): the value of `CHART_WINDOWS` the two plots and
/// their summaries are cut on. This is **really** a chart parameter — the
/// panels used to hardcode one hour in `ledger.ts` — and the settings page's
/// 显示区间 row edits it. It defaults to the hour every earlier reading
/// describes, and it is saved (`Storage`) so a restart keeps the choice.
const chartWindow = signal<string>("1h");

/// Where the 显示区间 choice is kept (`Storage`, the app's own key-value store
/// that survives launches). Prefixed with the app's name so a key from another
/// app in the same store cannot collide.
const CHART_WINDOW_KEY = "reply9842.chartWindow";

/// The self-drawn tray bitmap's repaint interval. The bridge itself is still
/// read once a second for the panel; this signal only controls how often the
/// bitmap and menu are rebuilt from that latest state.
const trayRefresh = signal(TRAY_REFRESH_DEFAULT_MS);
const TRAY_REFRESH_KEY = "reply9842.trayRefresh";

/// The span `chartWindow()` names, in milliseconds. Every chart caller reads
/// this once and passes it down, so the bars, their slots, their axis and
/// their sentences are cut on one number.
function windowMs(): number {
  return chartWindowMs(chartWindow());
}

/// The configuration the kernel was last **applied** with: routes, listen
/// address and history budget.
///
/// The settings page's apply button compares the draft against this: enabled
/// (warning-tinted) means the draft differs from a real applied configuration,
/// not a flag a button sets. Seeded from the constructor's configuration, then
/// replaced by every successful apply.
const appliedRoutes = signal<string>(appliedKey(defaultRoutes()));
/// The applied route list itself, kept for 取消/放弃改动: reverting a draft
/// must restore the configuration the kernel was last applied with, never the
/// hard-coded defaults.
const appliedRouteList = signal<Route[]>(defaultRoutes());

/// The applied listen address and history budget. These are part of the same
/// dirty comparison: editing 保留期 or 监听地址 must enable 立即应用 too.
const appliedListen = signal(DEFAULT_LISTEN);
const appliedHistoryMb = signal<number>(DEFAULT_HISTORY_MB);

/// The last applied configuration is persisted here (`Storage`) so a restart
/// keeps the user's routes, listen address and retention budget. The key is
/// app-prefixed like the other preferences so another app's store cannot
/// collide.
const CONFIG_KEY = "reply9842.config";

/// One probe slot per route id, shared by the settings route list and the
/// route editor window. A probe result describes the fields it dialled, so an
/// edit of a dial-affecting field clears the slot for that route.
const routeProbes = signal<Record<string, ProbeState>>({});
/// The `route-editor` `<Window>` scene state. The editor edits a local copy of
/// one draft route; 保存 commits it, 不保存 discards it.
const routeEditorOpen = signal(false);
const routeEditorIndex = signal<number | null>(null);
const routeEditorId = signal<string | null>(null);
const routeEditorDraft = signal<Route | null>(null);
const routeEditorProbe = signal<ProbeState>({ phase: "idle" });
let routeEditorProbeSeq = 0;

/// A stable comparison key for a route list: every field the kernel acts on,
/// in a fixed order, joined per route.
///
/// A JSON string rather than a deep compare, because the draft is rebuilt on
/// every keystroke: comparing values field by field would read every route
/// on every render, and `JSON.stringify` on a ≤3-route list is cheaper and
/// exactly as exact — every field below is a string or a boolean, and the
/// order is fixed by this function, so two equal lists always produce the
/// same key.
function appliedKey(routes: Route[]): string {
  return routes
    .map((route) =>
      [
        route.id,
        route.kind,
        route.server,
        route.serverName ?? "",
        route.proxy ?? "",
        route.insecure === true ? "1" : "0",
        route.enabled ? "1" : "0",
      ].join("\u0000"),
    )
    .join("\u0001");
}

function cloneRoutes(routes: Route[]): Route[] {
  return routes.map((route) => ({ ...route }));
}

type StoredConfig = {
  version: 1;
  routes: Route[];
  listen: string;
  historyMb: number;
};

function serializeStoredConfig(routes: Route[], listen: string, historyMb: number): string {
  return JSON.stringify({ version: 1, routes, listen, historyMb } satisfies StoredConfig);
}

function parseStoredConfig(text: string): StoredConfig | null {
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch {
    return null;
  }
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  let routes: Route[];
  try {
    routes = parseRoutesFromPayload(raw);
  } catch {
    return null;
  }
  const listen = typeof obj.listen === "string" && obj.listen.trim() !== ""
    ? obj.listen.trim()
    : DEFAULT_LISTEN;
  const rawHistory = typeof obj.historyMb === "number"
    ? obj.historyMb
    : Number.parseInt(String(obj.historyMb ?? ""), 10);
  const historyMb = Number.isFinite(rawHistory) && rawHistory > 0
    ? Math.trunc(rawHistory)
    : DEFAULT_HISTORY_MB;
  return { version: 1, routes, listen, historyMb };
}

function persistStoredConfig(routes: Route[], listen: string, historyMb: number): void {
  void Storage.setItem(
    CONFIG_KEY,
    serializeStoredConfig(cloneRoutes(routes), listen, historyMb),
  ).catch(() => {});
}

/// Persists the settings draft on every edit, matching the Go GUI's
/// `routesDraft 改了 → 立刻落盘`: an edit survives a restart even before it is
/// applied, while 立即应用 still owns the kernel restart. `Storage` calls run
/// in order, so rapid typing cannot let an older snapshot overwrite a newer one.
function persistDraft(): void {
  persistStoredConfig(draftRoutes(), draftListen(), draftHistoryMb());
}

/// Whether a user apply already happened before the async restore returned:
/// a late restore must never clobber the configuration just applied.
let configAppliedOnce = false;

/// Loads the last applied configuration and installs it into the kernel.
///
/// Storage is asynchronous, so the module's first frame starts with defaults;
/// this read replaces them with the saved routes/listen/history and applies
/// them through the same `Listener.apply` path the 立即应用 button uses. An
/// unreadable or invalid stored file is ignored rather than breaking startup:
/// the defaults remain usable and can be re-applied.
async function restoreStoredConfig(): Promise<void> {
  let text: string | null = null;
  try {
    text = await Storage.getItem(CONFIG_KEY);
  } catch {
    return;
  }
  if (text === null || configAppliedOnce) return;
  const stored = parseStoredConfig(text);
  if (stored === null) return;
  // A user edit can land before the asynchronous storage read resolves. Do
  // not apply a stale stored configuration over a draft the user has already
  // started editing: the first edit marks the draft as touched, and the
  // stored config is still available in `applied*` for 取消 to restore.
  const draftTouched =
    appliedKey(draftRoutes()) !== appliedKey(defaultRoutes()) ||
    draftListen() !== DEFAULT_LISTEN ||
    draftHistoryMb() !== DEFAULT_HISTORY_MB;
  if (draftTouched) return;
  try {
    const outcome = listener.apply(
      stored.routes.map(toSpec),
      stored.listen,
      stored.historyMb * 1024 * 1024,
    );
    if (!outcome.applied) return;
  } catch {
    return;
  }
  appliedRoutes.set(appliedKey(stored.routes));
  appliedListen.set(stored.listen);
  appliedHistoryMb.set(stored.historyMb);
  appliedRouteList.set(cloneRoutes(stored.routes));
  draftRoutes.set(cloneRoutes(stored.routes));
  draftListen.set(stored.listen);
  draftHistoryMb.set(stored.historyMb);
  refresh();
}

export const listener = new Listener(defaultRoutes().map(toSpec), LISTEN_PORT);

/// # Signals, one per fact, always read inline
///
/// nsh subscribes a signal only where it is read **inside the JSX expression
/// that uses it**. A component body runs once, so
///
/// ```text
/// const live = s();        → <Text>{live.port}</Text>    // frozen forever
///                           → <Text>{s().port}</Text>      // follows
/// ```
///
/// Every call site below reads inline (`port()`, `records()`, `scale()`), and
/// `refresh()` writes them all together so one render sees one instant.
const host = signal("");
const port = signal(0);
const uptime = signal(0);
const running = signal(true);
const failures = signal(0);
const lastError = signal("");
/// The kernel's own words for the last **request** that failed, empty while
/// none has. Separate from `lastError`, which is start failures only: a dial
/// failure is not "the socket was never bound". Short by design; the long
/// explanation of a proxy path is `lastFailureHint`.
const lastFailure = signal("");
/// The long explanation behind `lastFailure`, empty when the error has none.
/// Printed by the 请求 page (a paragraph) and by the failed row's tooltip; never by
/// the 56-point error column.
const lastFailureHint = signal("");

/// The counting facts, one signal each.
///
/// `requests`/`failed` are true zeros from the start (a counter that has seen
/// nothing has counted nothing). `runUpRaw`/`runUpWire` are the two byte ends
/// of the run, read by the title bar's chip and the footer's rate; the
/// **saving** they imply is printed by the first chart's summary lines
/// (`ledger.ts`), so no second number on this screen can disagree with it.
const requests = signal(0);
const failed = signal(0);
/// Responses that arrived complete (`Listener.requestsCompleted`), the
/// health card's 成功.
///
/// Its own signal rather than `requests() - failed()`: a request still in
/// flight is in neither term, so the subtraction would report a success that
/// has not happened yet during the window between `Started` and the outcome
/// event. The kernel's own count is the fact.
const completed = signal(0);
const runUpRaw = signal(0);
const runUpWire = signal(0);
/// Cumulative **tunnel** bytes each way, for the footer's live rate.
///
/// Two cumulative counters, differenced once a second (`deltaRate`): the Go
/// panel's `sampleStats` does exactly this, and a rate is only honest as a
/// slope of cumulative bytes — never as an average over a bounded record ring.
const runDownWire = signal(0);
/// Cumulative plaintext response bytes, the other side of the tray's
/// download saving share. `downWire` alone can show a rate but not whether
/// the downlink saved bytes against the plaintext.
const runDownRaw = signal(0);
/// The previous sample of those two counters, and when it was taken.
/// Module scope like the counters: a baseline is app state, not a row's.
let rateBaseUp = 0;
let rateBaseDown = 0;
let rateBaseAt = 0;
const upRate = signal<number | null>(null);
const downRate = signal<number | null>(null);
/// The recent requests, newest first, as `ledger.ts` reads them.
const records = signal<RecordView[]>([]);
/// The kernel's own routes, as it holds them (`Listener.activeRoutes`).
///
/// The 内核配置 row reads this — the readback that proves an apply is real.
/// Written by `refresh()` (once a second) and by `apply` itself, never by a
/// field: a draft is what the user is typing, this is what the kernel would
/// dial, and the two must be able to disagree (that disagreement is 「有改动
/// 尚未生效」).
const kernelRoutes = signal<ActiveRouteReading[]>([]);

/// One-shot feedback, exactly the Go `noticeLine` (`view.go:1382`): a message,
/// whether it went wrong, and when it stops being shown.
///
/// It appears **only** for an action whose outcome the user cannot otherwise
/// see (today: a clipboard write that failed — a successful copy says so by
/// turning the chip into 已复制). Successes do not use it: a notice on every
/// copy would nudge the two charts every time.
const notice = signal("");
const noticeErr = signal(false);
const noticeAt = signal(0);
const NOTICE_MS = 4_000;

/// Shows `message` in the notice slot, replacing whatever was there.
function showNotice(message: string, isError: boolean): void {
  notice.set(message);
  noticeErr.set(isError);
  noticeAt.set(Date.now());
}

/// Reads every fact from the bridge at one instant. Called once a second and
/// immediately after a power press.
///
/// Only `set` when the value actually changed, so a steady second does not
/// churn renders that have nothing new to show.
function refresh(): void {
  const nextHost = listener.host;
  if (host() !== nextHost) host.set(nextHost);
  const nextPort = listener.port;
  if (port() !== nextPort) port.set(nextPort);
  const nextUptime = listener.uptime;
  if (uptime() !== nextUptime) uptime.set(nextUptime);
  const nextRunning = listener.running;
  if (running() !== nextRunning) running.set(nextRunning);
  const nextFailures = listener.failures;
  if (failures() !== nextFailures) failures.set(nextFailures);
  const nextError = listener.error;
  if (lastError() !== nextError) lastError.set(nextError);
  const nextFailure = listener.lastFailure;
  if (lastFailure() !== nextFailure) lastFailure.set(nextFailure);
  const nextFailureHint = listener.lastFailureHint;
  if (lastFailureHint() !== nextFailureHint) lastFailureHint.set(nextFailureHint);

  const nextStarted = listener.requestsStarted;
  if (requests() !== nextStarted) requests.set(nextStarted);
  const nextCompleted = listener.requestsCompleted;
  if (completed() !== nextCompleted) completed.set(nextCompleted);
  const nextFailed = listener.requestsFailed;
  if (failed() !== nextFailed) failed.set(nextFailed);
  const nextRaw = listener.upRaw;
  if (runUpRaw() !== nextRaw) runUpRaw.set(nextRaw);
  const nextWire = listener.upWire;
  if (runUpWire() !== nextWire) runUpWire.set(nextWire);
  const nextDownWire = listener.downWire;
  if (runDownWire() !== nextDownWire) runDownWire.set(nextDownWire);
  const nextDownRaw = listener.downRaw;
  if (runDownRaw() !== nextDownRaw) runDownRaw.set(nextDownRaw);

  // The footer's live rate: two cumulative counters differenced across the
  // interval since the previous refresh. The baseline is replaced every time
  // — a rate is "since the last look", which is what makes it live; a
  // baseline kept for a minute would print the minute's average.
  const now = Date.now();
  if (rateBaseAt > 0) {
    const elapsed = now - rateBaseAt;
    const nextUp = deltaRate(rateBaseUp, runUpWire(), elapsed);
    if (upRate() !== nextUp) upRate.set(nextUp);
    const nextDown = deltaRate(rateBaseDown, runDownWire(), elapsed);
    if (downRate() !== nextDown) downRate.set(nextDown);
  }
  rateBaseUp = runUpWire();
  rateBaseDown = runDownWire();
  rateBaseAt = now;

  // The stream, compared by request id and size so a steady second does not
  // rebuild the list: an untouched ring leaves the same 50 ids in the same
  // order.
  const nextRecords = listener.recent();
  const current = records();
  let changed = nextRecords.length !== current.length;
  if (!changed) {
    for (let i = 0; i < nextRecords.length; i += 1) {
      const before = current[i];
      const after = nextRecords[i];
      if (
        before.requestId !== after.requestId ||
        before.upRaw !== after.upRaw ||
        before.upWire !== after.upWire ||
        before.ok !== after.ok
      ) {
        changed = true;
        break;
      }
    }
  }
  if (changed) records.set(nextRecords);

  // The kernel's configuration, compared by its fields: an apply changes it
  // and the row must follow; a steady second must not churn a render.
  const nextRoutes = listener.activeRoutes();
  const previousRoutes = kernelRoutes();
  let routesChanged = nextRoutes.length !== previousRoutes.length;
  if (!routesChanged) {
    for (let i = 0; i < nextRoutes.length; i += 1) {
      const before = previousRoutes[i];
      const after = nextRoutes[i];
      if (before.id !== after.id || before.server !== after.server) {
        routesChanged = true;
        break;
      }
    }
  }
  if (routesChanged) kernelRoutes.set(nextRoutes);
}

// Seed from the client the module started, so the first frame is already
// truthful rather than showing empty fields for a second.
refresh();

// The 显示区间 choice from the last run. It is an asynchronous read of the
// storage file, so the first frame shows the default and the answer replaces
// it. A failed read keeps the default rather than showing an error.
void Storage.getItem(CHART_WINDOW_KEY).then(
  (value) => {
    if (value !== null) chartWindow.set(value);
  },
  () => {},
);

void Storage.getItem(TRAY_REFRESH_KEY).then(
  (value) => {
    trayRefresh.set(parseTrayRefreshMs(value));
  },
  () => {},
);

// Restore the last applied routes, listen address and history budget. The
// first frame shows defaults until this resolves, then the saved configuration
// replaces them and is applied to the kernel.
void restoreStoredConfig();

// ---------------------------------------------------------------------------
// Shared primitives (kept from the previous design: same glass language)
// ---------------------------------------------------------------------------

/// The glass card every section sits in.
///
/// A translucent fill over the window's vibrancy, a hairline rim and an inset
/// top highlight: the same three primitives the Go solid-glass theme uses,
/// so the rewrite keeps the look and changes only what is on it.
function Card(props: {
  children?: unknown;
  style?: Record<string, unknown>;
  testID?: string;
}) {
  return (
    <View
      testID={props.testID}
      class="rounded-(--radius-card) border border-glass-edge bg-card"
      style={[
        {
          paddingVertical: 16,
          paddingHorizontal: 18,
          borderCurve: "continuous",
          boxShadow: [
            { x: 0, y: 1, blur: 0, color: token("glass-inner") },
            { x: 0, y: 12, blur: 28, color: token("glass-shade") },
          ],
        },
        props.style as never,
      ]}
    >
      {props.children as never}
    </View>
  );
}

/// A small caption above a figure, or standing alone as a section label.
function Caption(props: { children?: unknown; strong?: boolean }) {
  return (
    <Text
      class={props.strong ? "text-foreground" : "text-muted-foreground"}
      style={{ fontSize: 12.5, letterSpacing: 0.1, lineHeight: 17 }}
    >
      {props.children as never}
    </Text>
  );
}

/// A hairline between two facts inside one card.
function Divider(props: { style?: Record<string, unknown> }) {
  return (
    <View style={[{ height: 1, backgroundColor: token("border") }, props.style as never]} />
  );
}


/// A dot whose colour states a verdict, never a decoration.
///
/// `tone` is a named state, not a number: `ok` is the kernel running, `hit` a
/// request that reused a base, `miss` one that compressed without a base,
/// `plain` one that did not compress, `bad` a failure. A muted dot means "no
/// verdict to give" and is never read as green.
type Tone = "ok" | "hit" | "miss" | "plain" | "bad" | "none";

function toneColor(tone: Tone): string {
  switch (tone) {
    case "ok":
    case "hit":
      return token("success");
    case "miss":
      return token("warning");
    case "plain":
      return token("muted-foreground");
    case "bad":
      return token("danger");
    default:
      return token("muted-foreground");
  }
}

function Dot(props: { tone: Tone; size?: number }) {
  const size = props.size ?? 8;
  const color = toneColor(props.tone);
  const muted = props.tone === "none" || props.tone === "plain";
  return (
    <View
      class="rounded-full"
      style={{
        width: size,
        height: size,
        backgroundColor: color,
        opacity: muted ? 0.55 : 1,
        boxShadow: muted ? [] : [{ x: 0, y: 0, blur: 8, color }],
      }}
    />
  );
}

/// The encoding badge: `dcz2`, `zstd` or `identity`, coloured by what it did.
///
/// The name is printed **as the kernel reported it** — not mapped to a
/// friendlier word. A reader comparing this screen with the CLI's log or the
/// server's own output has to see the same token.
function EncodingBadge(props: { encoding: string }) {
  const tone = encodingTone(props.encoding);
  const color =
    tone === "hit"
      ? token("success")
      : tone === "miss"
        ? token("warning")
        : token("muted-foreground");
  return (
    <View
      class="rounded-(--radius-pill) border px-2"
      style={{
        paddingVertical: 1,
        borderColor: token("glass-edge"),
        backgroundColor: token("panel"),
      }}
    >
      <Text
        style={{
          fontSize: 10.5,
          fontWeight: tone === "other" ? 400 : 600,
          fontVariant: ["tabular-nums"],
          color,
        }}
      >
        {props.encoding || "—"}
      </Text>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 面板的先行三行：启动失败 · 上行分布 · 一次性通知（Go panelPane 的顺序）
// ---------------------------------------------------------------------------
//
// Go 的 `panelPane`（`cmd/gui/view.go:338`）在两张图**之前**只放这三样，且都
// 是「有事才出现」：
//
//   failureLine    启动失败那一句（`view.go:364`）
//   routeMixStrip  上行分布那条线（`view.go:1803`）
//   （noticeLine 在 Go 里排在 panelPane **之后**，见 Panel() 的末尾）
//
// 为什么失败行在**图之前**：用户点完开关，视线还在右上角；失败原因要出现在
// 正文第一行，不能被两张图压到屏幕外。Go 的注释就是这么写的（「点完开关，
// 视线还在右上角，这句出现在正文第一行」）。

/// The start-failure line: only while the client is **not** running and a start
/// really failed.
///
/// The Go `failureLine` (`view.go:364`): the power button can say "not
/// running", but only this line can say why (`address already in use`,
/// `permission denied`). It sits above both charts because that is where the
/// eye already is right after pressing the switch.
function FailureLine() {
  return (
          <View
            testID="failure-line"
            class="flex-row items-center rounded-(--radius-card) border border-glass-edge bg-card"
            style={{ paddingVertical: 8, paddingHorizontal: 12, gap: 8 }}
          >
      <View
        class="rounded-full"
        style={{
          width: 8,
          height: 8,
          backgroundColor: token("danger"),
          boxShadow: [{ x: 0, y: 0, blur: 0, color: token("glass-shade") }],
        }}
      />
      <Text
        style={{ fontSize: 12, fontWeight: 600, color: token("danger"), numberOfLines: 1 }}
      >
        启动失败
      </Text>
      <Text
        class="text-muted-foreground"
        style={{ flex: 1, fontSize: 11, numberOfLines: 1 }}
        accessibilityDescription={lastError()}
      >
            {lastError()}
          </Text>
          </View>
  );
}

/// The route mix: which route carried the window's uplink, and how much.
///
/// The Go `routeMixStrip` (`view.go:1803`): **one line of text with colour
/// dots**, not a second multi-series chart. Two reasons the Go comment gives,
/// and both hold here: the charts already spend blue/green/amber on three
/// quantities (up, down, latency), so three more route colours on the same
/// axes would be soup; and what a reader asks is "who carried it, roughly how
/// much" — one sentence answers it.
///
/// Not rendered with fewer than two routes: a single 100% chip answers
/// nothing, and the panel is about saving bytes, not about validating a
/// configuration with one entry.
function RouteMixStrip() {
  return (
    <View testID="route-mix" class="flex-row items-center" style={{ paddingVertical: 2, gap: 10 }}>
      {/* 「上行分布」rather than「线路分布」: this counts **upWire** (what the
          tunnel actually sent), and a bare 分布 would be read as a share of
          requests or of both directions (the Go comment records the same
          confusion from its own visual review). */}
      <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
        上行分布
      </Text>
      {/* `of` is a JSX expression, so the read inside it is tracked: the strip
          appears the second a second route starts carrying bytes. */}
      <Each of={routeMixChips(records(), Date.now(), windowMs()) ?? []} key="index">
        {(chip: () => RouteMixChip) => (
          <View class="flex-row items-center" style={{ gap: 5 }}>
            {/* Drawn dots, not glyphs: a 7px view is the same in any font, and
                the colour comes from the theme's own route tokens so the strip
                cannot drift from anything else that names a route. */}
            <View
              style={{
                width: 7,
                height: 7,
                borderRadius: 3.5,
                backgroundColor: token(routeColor(chip().index) as never),
              }}
            />
            <Text class="text-muted-foreground" style={{ fontSize: 10, numberOfLines: 1 }}>
              {chip().label}
            </Text>
          </View>
        )}
      </Each>
    </View>
  );
}

/// The palette the route dots use, one token per index.
///
/// Deliberately away from the three colours the charts already mean (uplink
/// blue, downlink green, latency amber) — the Go `routeMixColors` chooses the
/// same way, and its warning is the same: a green dot beside a green bar reads
/// as one series. Declared in `theme.json` so there is one source for both
/// appearances.
const ROUTE_COLORS = ["route-1", "route-2", "route-3", "route-4", "route-5"] as const;

/// The token name for the `index`th route dot, wrapping after five.
function routeColor(index: number): (typeof ROUTE_COLORS)[number] {
  return ROUTE_COLORS[index % ROUTE_COLORS.length];
}

/// The notice line: one-shot feedback for an action whose outcome the reader
/// cannot otherwise see.
///
/// The Go `noticeLine` (`view.go:1382`) appears **only on failure**, and only
/// while its message is young (`NOTICE_MS`). A success has a closer witness —
/// the copy chip turns into 已复制, the power switch changes colour, a setting's
/// dropdown moves — and a notice for every success would push the charts down
/// every time someone copied an address.
function NoticeLine() {
  return (
    <Text
      testID="notice-line"
      style={{
        fontSize: 11,
        lineHeight: 15,
        color: noticeErr() ? token("danger") : token("success"),
        numberOfLines: 2,
      }}
    >
      {notice()}
    </Text>
  );
}


// ---------------------------------------------------------------------------
// ①b 两张图：上行体积对比 + 流量与延迟（Go 版的双图表）
// ---------------------------------------------------------------------------
//
// # 为什么是两张，而不是一张塞两种量纲
//
// maintainer 的决定：「沿用 mygo 版本的设计。双图表。」Go 版的 `panelPane`
// (`cmd/gui/view.go:344-345`) 把两张卡上下叠着，各自回答一个问题：
//
//   卡 1「上行体积对比」——省了多少：柱高是原始明文体积，蓝=实发、绿=省下。
//                          这是本产品的卖点。
//   卡 2「流量与延迟」  ——现在顺不顺：柱高是隧道流量（上行+下行两层），
//                          琥珀线是平均延迟。卡 1 完全看不见这些维度。
//
// 上一轮把两者塞进一张图：柱讲「省下」、线讲「延迟」，共用一套 y 轴却没有
// 第二个刻度，读者看到柱子不知道是总量还是省下量，看到线不知道它压在柱子上
// 哪一段。拆成两张之后，每张图只有一种柱、一种量纲归属，线只出现在它自己
// 那张图里。
//
// # 两张图都做了什么来「变清晰」
//
// 1. 横轴给真实时钟（`timeAxisTicks`）：起点/中点/终点三个 `HH:MM`，不是
//    「60 分前 / 现在」——后者要读者在脑子里做减法。
// 2. 标题下一行口径说明（`ChartCaption`）：一句话写清柱高是什么、颜色是什么、
//    线是什么量纲。用用户语言，不写 `up_raw`。
// 3. 延迟刻度单独标（卡 2 右上角 `延迟峰值 N ms`，画在图内），因为一张图两种
//    量纲必须各自标刻度。
// 4. 图下一行摘要点名最高柱是哪两分钟（`最高柱 14:24–14:26`），补上 hover 的
//    缺席。
//
// # 为什么是 Canvas 而不是堆叠 View
//
// 柱的两段必须是一条连续轮廓：整根画圆角再覆盖底段，接缝是形状内部的一条直
// 边，外轮廓两端仍是圆角（Go 的 `pt.Fill(..., min(2, bw/2))`）。折线要真斜线
// （`lineTo`），任何轴向对齐的 View 都给不出。几何全部算在 `ledger.ts`，所以
// 能单测。

/// A card's deck: the title line, then one sentence stating what the columns
/// and colours mean.
///
/// The maintainer's first clarity complaint was "有柱子但不知道每根代表哪段时间、
/// 柱高是总量还是省下量". The title alone cannot answer either. This caption is
/// the answer, in user language (`柱高 = 该时段上行明文体积（字节）`), and it
/// never names a field like `up_raw`: a reader should not need the kernel's
/// vocabulary to read the screen.
function ChartCaption(props: {
  children?: unknown;
  testID?: string;
  /// Only the margin is overridden: the traffic caption shares its row with
  /// the latency plate, so the row owns the gap under it.
  style?: { marginBottom?: number };
}) {
  return (
    <Text
      testID={props.testID}
      class="text-muted-foreground"
      style={{
        fontSize: 11,
        lineHeight: 15,
        letterSpacing: 0.1,
        marginBottom: 6,
        ...props.style,
      }}
    >
      {props.children as never}
    </Text>
  );
}

/// The time axis under a plot: the window's start, middle and end as real
/// clocks, at 11px.
///
/// The labels are `View`s, not canvas text, for two reasons: `nsh test` and
/// accessibility must be able to read them (a render test asserts the times
/// exist), and a canvas cannot draw text that survives a window resize without
/// re-running `draw`.
///
/// The width of the byte-tick gutter both plots reserve on their left.
///
/// One constant, not two copies: the two cards stack in one column, and if
/// their gutters differed by even a few points their columns would not line up
/// on one x — which is what makes two charts read as one instrument.
const PLOT_AXIS_WIDTH = 86;
/// The gap between that gutter and the plot.
const PLOT_GAP = 6;

/// The time axis under a plot: the window's start, middle and end as real
/// clocks, at 11px.
///
/// The labels are `View`s, not canvas text, for two reasons: `nsh test` and
/// accessibility must be able to read them (a render test asserts the times
/// exist), and a canvas cannot draw text that survives a window resize without
/// re-running `draw`.
///
/// The row is inset by the same gutter the canvas sits beside (`gutter`), so
/// the first clock starts exactly under the plot's left edge and the last ends
/// exactly under its right edge: `0%` of the remaining width is the first slot's
/// left edge, `100%` the last slot's right edge. Without the inset the clocks
/// would hang under the byte labels and no label would sit above its column.
/// `translate` with a percentage moves the middle label by its **own** width,
/// which centres it without measuring it.
function TimeAxis(props: { buckets: VolumeBucket[]; testID?: string; gutter?: number }) {
  const ticks = timeAxisTicks(props.buckets);
  return (
    <View testID={props.testID} class="flex-row" style={{ marginTop: 2 }}>
      <View style={{ width: props.gutter ?? PLOT_AXIS_WIDTH }} />
      <View style={{ flex: 1, position: "relative", height: 16 }}>
        <Each of={ticks} key="index">
          {(tick: () => TimeTick) => (
            <Text
              class="text-muted-foreground"
              style={{
                position: "absolute",
                left: tick().align === "right" ? undefined : `${tick().frac * 100}%`,
                right: tick().align === "right" ? 0 : undefined,
                translate: tick().align === "center" ? ["-50%", 0] : undefined,
                fontSize: 11,
                lineHeight: 16,
                fontVariant: ["tabular-nums"],
                letterSpacing: 0.1,
              }}
            >
              {tick().label}
            </Text>
          )}
        </Each>
      </View>
    </View>
  );
}

/// The legend swatch: a drawn rounded square in a series colour.
///
/// Drawn, not `■`: a font without the glyph renders a tofu box, while a 7×7
/// view is the same in any font. The colour is the theme's own series token,
/// the same fill the canvas paints, so the legend cannot drift from the bars.
function LegendSwatch(props: { color: string; label: string; testID?: string }) {
  return (
    <View class="flex-row items-center" style={{ gap: 4 }}>
      <View
        testID={props.testID}
        style={{
          width: 7,
          height: 7,
          borderRadius: 1.5,
          backgroundColor: props.color,
        }}
      />
      <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
        {props.label}
      </Text>
    </View>
  );
}

/// The latency key: a short line with its dark halo, not a square.
///
/// Two square keys beside one line key would read as three kinds of column.
/// The key's core thickness is the plot's own line width, so the legend shows
/// the weight a reader will look for in the plot; the halo around it is the
/// same dark understudy the plot paints, which is how "this bright line sits
/// on top of the bars" reads at legend size too.
function LegendLine(props: { label: string; testID?: string }) {
  return (
    <View class="flex-row items-center" style={{ gap: 4 }}>
      <View
        testID={props.testID}
        style={{
          width: 13,
          height: LATENCY_HALO,
          borderRadius: LATENCY_HALO / 2,
          backgroundColor: token("latency-halo"),
          alignItems: "center",
          justifyContent: "center",
        }}
      >
        <View
          style={{
            width: 13,
            height: LATENCY_WIDTH,
            borderRadius: LATENCY_WIDTH / 2,
            backgroundColor: token("latency"),
          }}
        />
      </View>
      <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
        {props.label}
      </Text>
    </View>
  );
}

/// The latency line's weight, 2pt as the Go `latencyLineWidth`.
///
/// 2.0 rather than 1.4: a 1.4 line antialiases into a faint ghost on the glass
/// card, and at 2px with round caps even a sparse line reads as a line.
const LATENCY_WIDTH = 2;
/// The line's dark understudy: 2pt wider, 1pt of ink on each side
/// (Go's `latencyHaloWidth = latencyLineWidth + 2`).
const LATENCY_HALO = LATENCY_WIDTH + 2;
/// A lone sample's dot **radius**: 3pt.
///
/// Bigger than the line (2pt) so one sample reads as a measured point, and
/// bigger than a break endpoint (2pt) so the two marks are different marks:
/// "a sample happened here" is a 6pt dot, "the line stops here" is a 4pt one.
/// Drawn with its own halo, or a single bright dot on a dark bare area reads as
/// a dust speck.
const LATENCY_DOT_RADIUS = 3;
/// A break endpoint's radius: 2pt.
///
/// Half of a lone sample's, so a dense stretch of samples and the two ends of a
/// hole cannot be confused with each other. The mark says only "no sample in the
/// slot next to this one" — it carries no reading of its own.
const LATENCY_BREAK_RADIUS = 2;

/// The volume card: one column per slot, split into sent (blue) and saved
/// (green), with real clock labels and a caption stating the measure.
///
/// # What it answers, and how
///
/// The Go `chartCard` (`view.go:446`) answers "how much was saved", and it
/// answers it **without a headline number**: the green segment of each column
/// is the saving on that slot, the column's height is the slot's plaintext
/// volume, and the two lines under the plot state the totals in bytes.
///
/// That is the whole reason there is no 省下的字节 card above this one any
/// more. A 54pt number saying `1.7 MB` is the same quantity as `省下 86%`
/// printed at the bottom of this card, and the Go panel — which the maintainer
/// asked this screen to copy — never had one. Where the number used to live:
///
///  * **`省下了多少` in absolute bytes** → the second summary line
///    (`最近 1 小时：320,559 B → 45,493 B · 省下 86.0% · 3 次请求`), which states
///    both byte ends exactly, plus the share — more than the hero said, and
///    attached to the bars that show where it came from;
///  * **how much over the whole run (not just the window)** → the first summary
///    line (`近 50 条记录 12 请求 · 节省 269 KB …`), the Go
///    `retentionStatsLine`'s job;
///  * **the 本次运行 / 最近一小时 / 最近一条切换** → dropped. The Go panel has
///    no such control: its two lines are "the retention period" and "this
///    chart's window", which is exactly the two readings that matter, and a
///    third scale on a card the reference does not have would be an invention.
///
/// # Where the numbers come from (and where they do not)
///
/// The Go panel plots `stats.Agg.Series`, a series the collector accumulates
/// server-side. This side has no such series: the only history is the 50-entry
/// `RecordView` ring, and each record carries its own `timeMs`. So the slots
/// are cut from that ring by the records' own stamps (`bucketSeries`), newest
/// last, and a slot with no record draws no column. Nothing is interpolated.
///
/// # This card has no latency line
///
/// It used to. The line belongs to the second card (the Go panel's
/// `trafficCard` owns the latency reading); drawing it here made two
/// quantities share one scale with only one set of ticks. Removing it is what
/// makes each column's height mean exactly one thing.
///
/// # Height
///
/// `flex: 1` — the Go `Grow(1)`, and the maintainer's ruling behind it
/// (`view.go:347-354`): both cards answer one question each, so neither gets
/// the leftover height. The plot fills what the card is given, and the two
/// summary lines are always printed (an empty card prints its note in the
/// plot's place and the retention line below it), so both plots stay the same
/// height and their baselines land on the same y.
function VolumeCard() {
  // One instant, one bucketing: the header, the bars and the caption must
  // describe the same span. Reading `Date.now()` in three places would let a
  // frame straddle a slot boundary and disagree with itself.
  return (
    <Card testID="card-volume" style={{ flex: 1 }}>
      {(() => {
        const now = Date.now();
        // The span the 显示区间 row picked: one read, one bucketing, so the
        // header, the bars, the axis and the captions describe the same span.
        const span = windowMs();
        const buckets = bucketSeries(records(), now, span);
        // A column exists where a slot carried plaintext volume — the same
        // predicate `bucketsWithVolume` used, inlined because this card no
        // longer imports it for one call.
        const bars = buckets.filter((bucket) => bucket.upRaw > 0).length > 0;
        const lines = volumeSummaryLines(buckets, records(), now, span);
        return (
          <>
            <View class="flex-row items-center" style={{ marginBottom: 2, gap: 8 }}>
              <Caption strong>上行体积对比</Caption>
              <View class="flex-1" />
              {/* The legend only with bars to explain: `■ 省下 ■ 实际发送` in
                  an empty card explains marks that are not there. */}
              {bars ? (
                <View class="flex-row items-center" style={{ gap: 10 }}>
                  <LegendSwatch
                    testID="legend-saved"
                    color={token("down-bar")}
                    label="省下"
                  />
                  <LegendSwatch
                    testID="legend-wire"
                    color={token("up-bar")}
                    label="实际发送"
                  />
                </View>
              ) : null}
            </View>

            {/* The deck: what the height and the two colours are. Always
                shown, empty or not — a reader arriving before the first
                request still learns what the card will show. */}
            <ChartCaption testID="caption-volume">
              每格 {slotLabel(span)} · 柱高 = 该时段上行明文体积（字节）· 绿=省下 蓝=实发
            </ChartCaption>

            {bars ? (
              <>
                <VolumePlot buckets={buckets} />
                <TimeAxis buckets={buckets} testID="axis-volume" />
              </>
            ) : (
              <View
                testID="volume-empty"
                style={{ flex: 1, minHeight: 132, alignItems: "center", justifyContent: "center" }}
              >
                <Text class="text-muted-foreground" style={{ fontSize: 11.5 }}>
                  {emptyChartNote(buckets, records(), now, span)}
                </Text>
              </View>
            )}

            {/* The two summary lines, in the Go panel's order (`view.go:490`):
                first the retention overview ("how much in total"), then this
                chart's window ("what the bars describe"). The window line is
                blank in the empty state — the note above already says what
                the card is waiting for, and `volumeSummary` would repeat it
                verbatim (its no-volume branch returns that same note). A
                blank line still occupies its height, which is what holds the
                two cards' plots level. */}
            <Summary line={lines[0]} testID="summary-retention" />
            <Summary line={bars ? lines[1] : ""} testID="summary-window" />
          </>
        );
      })()}
    </Card>
  );
}

/// One of a card's summary lines: 10.5pt, tabular figures, one line.
///
/// The Go `summaryLine` (`view.go:1123`): its comment explains why an **empty
/// string still renders a row** — a 10.5pt line occupies a line's height even
/// with no text, which is exactly what keeps the two `Grow(1)` cards' plots at
/// the same height whether or not each card has something to say. Rendering
/// `null` instead would let one card's plot grow into the other's space.
function Summary(props: { line: string; testID?: string }) {
  return (
    <Text
      testID={props.testID}
      class="text-muted-foreground"
      style={{
        fontSize: 10.5,
        lineHeight: 15,
        fontVariant: ["tabular-nums"],
        letterSpacing: 0.1,
        numberOfLines: 1,
      }}
    >
      {props.line}
    </Text>
  );
}

/// The volume plot: the byte ticks in a gutter, and one Canvas for the
/// columns and the baseline.
///
/// The gutter is a fixed width (`axisWidth`), not a measured one: the labels
/// are the peak's bytes, and a gutter that resized per frame would shift every
/// bar sideways while the numbers change.
///
/// The gutter's top label says whose scale it is (`柱高峰值 1.2 MB`). Two
/// cards print two gutters, and without the prefix they look like the same
/// axis printed twice — which is precisely the misreading the split into two
/// charts exists to prevent.
///
/// # Height: grown, not fixed
///
/// The plot used to be a fixed 128pt in both cards, which is why the cards'
/// plots matched. Now the cards themselves are `flex: 1` (the Go `Grow(1)`),
/// so the height has to come **from the card**: `flex: 1` on the plot row, and
/// the byte labels are placed from the measured height (`onLayout` →
/// `PlotHeight`). Reading the height at draw time would move the labels under
/// the reader on every frame where the number changed.
function VolumePlot(props: { buckets: VolumeBucket[] }) {
  const buckets = props.buckets;
  return (
    <PlotArea>
      {(plotHeight: () => number) => (
        <>
          {/* The three byte labels, top / half / 0, positioned at the plot's
              own scale: a label placed by layout cannot land on the scale's y. */}
          <ByteAxis ticks={axisTicks(volumePeak(buckets))} plotHeight={plotHeight} testID="byte-volume" />
          {/* No height: the canvas stretches to the row and `draw` is handed
              the real size. Only the labels need the measured number. */}
          <View testID="plot-volume" style={{ flex: 1 }}>
            <Canvas
              style={{ flex: 1 }}
              draw={(cx, size) => {
                const geometry = volumeGeometry(buckets, size.width, size.height);
                paintVolume(cx, size.width, size.height, geometry);
              }}
            />
          </View>
        </>
      )}
    </PlotArea>
  );
}

/// A plot that fills the space its card gives it.
///
/// The card is `flex: 1`, so the plot row is `flex: 1` too and the canvas
/// inside it simply stretches: the Canvas receives its own size in `draw`, so
/// **no height is handed to the canvas**. (An earlier version pinned the
/// canvas wrapper to the measured height; `onLayout`'s first report is the
/// pre-flex `minHeight`, and a value read in the component body never updates,
/// so both plots drew in the top 110pt of a 240pt row and left the rest blank.)
///
/// The measured height still has one consumer: the byte labels, which are
/// absolutely positioned at fractions of the plot's height and cannot be
/// placed by flex. It is passed as an **accessor**, not a number, and read
/// inside the labels' JSX — the only place nsh tracks a signal. The floor
/// (`PLOT_MIN_HEIGHT`) is the Go `chartMinHeight`'s reason (`view.go:499`):
/// three byte ticks need room to breathe at the smallest window.
const PLOT_MIN_HEIGHT = 110;

function PlotArea(props: { children: (plotHeight: () => number) => unknown }) {
  const measured = signal(0);
  const plotHeight = () => Math.max(PLOT_MIN_HEIGHT, measured());
  return (
    <View
      class="flex-row"
      style={{ flex: 1, minHeight: PLOT_MIN_HEIGHT, gap: PLOT_GAP }}
      onLayout={(event) => {
        const height = Math.round(event.bounds.size.height);
        if (measured() !== height) measured.set(height);
      }}
    >
      {props.children(plotHeight) as never}
    </View>
  );
}

/// The byte gutter both plots share: the three labels at the plot's own
/// y positions, in a fixed-width column.
///
/// The width is fixed (86pt), not measured: the labels are the peak's bytes,
/// and a gutter that resized per frame would shift every bar sideways while
/// the numbers change. The column is deliberately **not** part of the canvas:
/// a label placed by flex layout lands on a layout y, not on the scale's y, so
/// each label is absolutely positioned at `plotY` of its fraction — the same
/// conversion entry the columns and the line use.
///
/// The top label carries the prefix that says whose scale it is
/// (`柱高峰值 1.2 MB`). Two cards print two gutters; without the prefix they
/// look like one axis printed twice.
function ByteAxis(props: { ticks: string[]; plotHeight: () => number; testID: string }) {
  return (
    <View style={{ width: PLOT_AXIS_WIDTH, position: "relative", alignSelf: "stretch" }}>
      <Each of={props.ticks} key="index">
        {(label: () => string, index: () => number) => (
          <Text
            testID={`${props.testID}-${index()}`}
            class="text-muted-foreground"
            style={{
              position: "absolute",
              // The read is here, inside JSX: `axisTickYs` gets the row's real
              // height through the accessor each time the label renders, so
              // the labels follow a flex-grown row (and a window resize).
              top: axisTickYs(props.plotHeight())[index()] - 7,
              right: 0,
              fontSize: 9.5,
              lineHeight: 14,
              fontVariant: ["tabular-nums"],
            }}
          >
            {index() === 0 ? `柱高峰值 ${label()}` : label()}
          </Text>
        )}
      </Each>
    </View>
  );
}

/// Paints a laid-out volume plot: baseline, then the stacked columns.
///
/// The order, and why: the baseline hairline first, then every column. This
/// card draws no line (the second card owns the latency reading), so there is
/// no occlusion to manage between marks.
///
/// Each column is painted green first (the whole column, rounded) and then
/// blue over its bottom: the seam between the two is one straight edge inside
/// the shape, and the outline stays rounded at both ends.
function paintVolume(
  cx: CanvasRenderingContext2D,
  width: number,
  height: number,
  geometry: VolumeGeometry,
): void {
  cx.clearRect(0, 0, width, height);

  // Baseline: the 0 B line. One hairline, no grid.
  cx.fillStyle = token("border");
  cx.fillRect(0, geometry.base, width, 1);

  for (const column of geometry.columns) {
    paintVolumeColumn(cx, column, geometry.base);
  }
}

/// One stacked column: the saved segment rounded as the whole shape, the wire
/// segment laid over its bottom.
function paintVolumeColumn(
  cx: CanvasRenderingContext2D,
  column: VolumeColumn,
  base: number,
): void {
  if (column.saved > 0) {
    cx.fillStyle = token("down-bar");
    cx.beginPath();
    cx.roundRect(column.x, base - column.bar, column.width, column.bar, 2);
    cx.fill();
  }
  if (column.wire > 0) {
    cx.fillStyle = token("up-bar");
    cx.beginPath();
    cx.roundRect(
      column.x,
      base - column.wire,
      column.width,
      column.wire,
      Math.min(2, column.width / 2),
    );
    cx.fill();
  }
}

/// The traffic card: tunnel bytes in both directions as one stacked column,
/// and the average latency as a line on its own scale.
///
/// # What it answers that the card above cannot
///
/// The volume card answers "how much of the upload was saved". It cannot show
/// "is it flowing right now": a connection at 99.9% compression may still be
/// crawling. This card's columns are `upWire + downWire` — the tunnel's whole
/// traffic through that slot, not the plaintext — and its line is the mean
/// round trip of the requests sampled in that slot.
///
/// # Two quantities, one drawing area, two printed scales
///
/// The columns are normalised on the window's largest slot (`trafficPeak`);
/// the line on the window's worst sampled mean (`latencyPeakMs`). Both scales
/// are printed where they apply — the byte peak in the left gutter, the
/// latency peak on the caption row's right end — because a line's height
/// against an unlabelled second scale means nothing.
///
/// # The line is painted last, over a dark halo
///
/// Order: columns, then the halo, then the amber line. The halo is a solid
/// dark stroke 2pt wider than the line, so where the line crosses a column it
/// reads as a line **over** the bars rather than the column being cut in two.
/// Painting the halo and the line in two passes (all haloes, then all lines)
/// keeps a later run's halo from covering an earlier run's line end.
function TrafficCard() {
  return (
    <Card testID="card-traffic" style={{ flex: 1 }}>
      {(() => {
        const now = Date.now();
        // The same span the volume card above is cut on: both plots and both
        // captions describe one window, which is what 显示区间 sets.
        const span = windowMs();
        const buckets = bucketSeries(records(), now, span);
        const columns = buckets.filter(
          (bucket) => bucket.upWire + bucket.downWire > 0,
        ).length;
        const gaps = latencyHasGaps(buckets);
        const total = trafficSummary(buckets, span);
        // The latency scale's peak, printed on the caption row (see below).
        const readings = latencyReadings(buckets);
        return (
          <>
            <View class="flex-row items-center" style={{ marginBottom: 2, gap: 8 }}>
              <Caption strong>流量与延迟</Caption>
              <View class="flex-1" />
              {columns > 0 ? (
                <View class="flex-row items-center" style={{ gap: 10 }}>
                  <LegendSwatch testID="legend-up" color={token("up-bar")} label="上行" />
                  <LegendSwatch
                    testID="legend-down"
                    color={token("down-bar")}
                    label="下行"
                  />
                  <LegendLine testID="legend-latency" label="延迟（毫秒，右侧刻度）" />
                  {gaps ? (
                    <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
                      断点=无样本
                    </Text>
                  ) : null}
                </View>
              ) : null}
            </View>

            {/* The caption row also carries the latency scale's peak plate.
                It lives here, not in a row of its own above the plot: an extra
                row would take 16pt from this card's plot and only this card's,
                and the Go panel's `trafficPlot` keeps both plots on one
                baseline (`view.go` chartCard/trafficCard are both Grow(1) with
                the same gutter). The plate is 14pt against the caption's 15,
                so it cannot grow the row. */}
            <View class="flex-row items-center" style={{ marginBottom: 6, gap: 8 }}>
              <ChartCaption testID="caption-traffic" style={{ marginBottom: 0 }}>
                每格 {slotLabel(span)} · 柱高 = 隧道流量（上行+下行）· 琥珀线=平均延迟（毫秒，独立刻度）
              </ChartCaption>
              <View class="flex-1" />
              {columns > 0 ? <LatencyScale peak={readings.peak} /> : null}
            </View>

            {columns > 0 ? (
              <>
                <TrafficPlot buckets={buckets} />
                <TimeAxis buckets={buckets} testID="axis-traffic" />
              </>
            ) : (
              <View
                testID="traffic-empty"
                style={{ flex: 1, minHeight: 132, alignItems: "center", justifyContent: "center" }}
              >
                <Text class="text-muted-foreground" style={{ fontSize: 11.5 }}>
                  {emptyTrafficNote(records(), now, span)}
                </Text>
              </View>
            )}

            {/* The same two summary rows as the card above, so the plots stay
                level (the Go `trafficSummary` returns two lines for this very
                reason, `view.go:866`): the window's traffic, then the latency
                readings and the holes. The empty state fills the second row
                with an empty string — a rendered row with no text, which is
                what keeps the heights equal. */}
            <Summary line={total ?? ""} testID="summary-traffic" />
            <Summary
              line={columns > 0 ? trafficLatencySummary(buckets, gaps) : ""}
              testID="summary-latency"
            />
          </>
        );
      })()}
    </Card>
  );
}

/// The traffic plot: the byte ticks in a gutter and one Canvas for the columns,
/// the latency halo and the latency line.
///
/// # Shape: identical to the volume plot, on purpose
///
/// Both plots are `PlotArea` + `ByteAxis` + a canvas of exactly the measured
/// height. The two cards are `flex: 1` siblings, so identical inner structure
/// means identical plot heights and one baseline across both cards — the Go
/// `trafficPlot`'s contract (`view.go`: both plots share `chartAxisWidth`,
/// `chartAxisGap` and `plotScale`, so their columns and ticks line up). The
/// latency scale is **not** a row here: a row above this canvas would shorten
/// only this plot by its height (and put the byte ticks — which are computed
/// against the measured height — under the wrong pixels). The plate sits on
/// the caption row instead (see `TrafficCard`), where the row already exists.
function TrafficPlot(props: { buckets: VolumeBucket[] }) {
  const buckets = props.buckets;
  return (
    <PlotArea>
      {(plotHeight: () => number) => (
        <>
          <ByteAxis ticks={axisTicks(trafficPeak(buckets))} plotHeight={plotHeight} testID="byte-traffic" />
          <View testID="plot-traffic" style={{ flex: 1 }}>
            <Canvas
              style={{ flex: 1 }}
              draw={(cx, size) => {
                const geometry = trafficGeometry(buckets, size.width, size.height);
                paintTraffic(cx, size.width, size.height, geometry);
              }}
            />
          </View>
        </>
      )}
    </PlotArea>
  );
}

/// The latency scale's plate: the amber number **on a dark plate**.
///
/// The plate is the same dark ink the line's halo uses, so the two read as one
/// instrument: a bright mark on a dark understudy. It is a plate rather than
/// bare text because the label is amber on the card's translucent background,
/// where the contrast alone is marginal.
function LatencyScale(props: { peak: number | null }) {
  return (
    <View
      style={{
        paddingHorizontal: 5,
        borderRadius: 4,
        backgroundColor: token("latency-halo"),
      }}
    >
      <Text
        testID="axis-latency"
        style={{
          fontSize: 10,
          lineHeight: 14,
          fontVariant: ["tabular-nums"],
          color: token("latency"),
        }}
      >
        {latencyPeakLabel(props.peak)}
      </Text>
    </View>
  );
}

/// Paints a laid-out traffic plot.
///
/// The order, and why it cannot change:
///
///  1. the baseline hairline;
///  2. **all** columns — green (down) as the whole rounded outline, blue (up)
///     over its bottom. A column is one rounded shape painted twice, so the
///     two directions share an edge instead of stacking two rounded boxes;
///  3. the latency halo: every break endpoint's disc, every run, every lone
///     sample's disc, all in the dark understudy;
///  4. the latency line, in the same order in the amber.
///
/// Painting the columns first is what lets the line read as **over** the bars;
/// painting halo-then-line for every run in one pass each (not halo+line per
/// run) is the Go comment's point: per-run pairs let a later halo cover an
/// earlier line's end.
///
/// Break endpoints are painted **before** the segments in both passes, so a
/// segment's round cap lands on the endpoint's disc instead of beside it: the
/// disc is the same ink, so the join is invisible where they overlap and the
/// disc stands alone where the line stops.
function paintTraffic(
  cx: CanvasRenderingContext2D,
  width: number,
  height: number,
  geometry: {
    base: number;
    columns: TrafficColumn[];
    latencyRuns: LatencyPoint[][];
    latencyDots: LatencyPoint[];
    latencyBreakDots: LatencyPoint[];
  },
): void {
  cx.clearRect(0, 0, width, height);

  // Baseline: the 0 B line. One hairline, no grid.
  cx.fillStyle = token("border");
  cx.fillRect(0, geometry.base, width, 1);

  for (const column of geometry.columns) {
    paintTrafficColumn(cx, column, geometry.base);
  }

  // The latency line: a dark halo pass, then the amber pass.
  cx.lineWidth = LATENCY_HALO;
  cx.strokeStyle = token("latency-halo");
  for (const point of geometry.latencyBreakDots) {
    paintDisc(cx, point, LATENCY_BREAK_RADIUS + 1, token("latency-halo"));
  }
  for (const run of geometry.latencyRuns) strokePolyline(cx, run);
  for (const point of geometry.latencyDots) {
    paintDisc(cx, point, LATENCY_DOT_RADIUS + 1, token("latency-halo"));
  }

  cx.lineWidth = LATENCY_WIDTH;
  cx.strokeStyle = token("latency");
  for (const point of geometry.latencyBreakDots) {
    paintDisc(cx, point, LATENCY_BREAK_RADIUS, token("latency"));
  }
  for (const run of geometry.latencyRuns) strokePolyline(cx, run);
  for (const point of geometry.latencyDots) {
    paintDisc(cx, point, LATENCY_DOT_RADIUS, token("latency"));
  }
}

/// One traffic column: green (down) as the whole rounded outline, blue (up)
/// over its bottom.
///
/// The traffic card's layers are up (bottom) and down (top) — the opposite
/// order of the volume card's wire/saved, because the two cards plot
/// different quantities: "green = saved" belongs to the card above, and this
/// one's caption says so in words rather than relying on a reader noticing the
/// difference.
function paintTrafficColumn(
  cx: CanvasRenderingContext2D,
  column: TrafficColumn,
  base: number,
): void {
  if (column.down > 0) {
    cx.fillStyle = token("down-bar");
    cx.beginPath();
    cx.roundRect(column.x, base - column.bar, column.width, column.bar, 2);
    cx.fill();
  }
  if (column.up > 0) {
    cx.fillStyle = token("up-bar");
    cx.beginPath();
    cx.roundRect(
      column.x,
      base - column.up,
      column.width,
      column.up,
      Math.min(2, column.width / 2),
    );
    cx.fill();
  }
}

/// One run of latency vertices as a real polyline: `lineTo`, round caps and
/// joins, so a slanted segment stays slanted.
///
/// A run of one vertex paints nothing (`lineTo` from a point to itself draws
/// no ink); the walker returns those as `latencyDots` and they are painted as
/// discs instead.
function strokePolyline(cx: CanvasRenderingContext2D, run: LatencyPoint[]): void {
  if (run.length < 2) return;
  cx.lineCap = "round";
  cx.lineJoin = "round";
  cx.beginPath();
  cx.moveTo(run[0].x, run[0].y);
  for (let i = 1; i < run.length; i += 1) cx.lineTo(run[i].x, run[i].y);
  cx.stroke();
}

/// A filled disc of `radius` at `point`, painted in `color`.
///
/// The colour is a parameter, not read from `cx.fillStyle`: the two passes use
/// the same geometry with different inks, and a function that took the current
/// style would make the second pass's disc silently inherit the first's.
function paintDisc(
  cx: CanvasRenderingContext2D,
  point: LatencyPoint,
  radius: number,
  color: string,
): void {
  cx.fillStyle = color;
  cx.beginPath();
  cx.arc(point.x, point.y, radius, 0, Math.PI * 2);
  cx.fill();
}

// ---------------------------------------------------------------------------
// 连接状态搬去哪里：标题栏的地址徽标 + 页脚的一行（Go 的 hostChip / footer）
// ---------------------------------------------------------------------------
//
// 这一屏上原来的 `StatusLine`（一张自带玻璃底的横条：运行中 · 速率 · uptime ·
// 监听端口 · 请求数）已经删了。Go 版从来没有这条：
//
//   * 「监听什么地址、能不能点一下复制」 → `titleBar` 的 `hostChip`
//     （`view.go:212`）：默认显示 `127.0.0.1:18901`，点一下复制，
//     复制后变「已复制」1.6 秒。
//   * 「跑没跑、跑了多久、走的什么、多快」 → `footer`（`view.go:1657`）:
//     `运行中 00:12 · TCP    ↑ 12.3 KB/s · ↓ 4.4 KB/s`，状态与时长、实际传输
//     方式、实时上下行带宽。
//   * 「一共多少请求、几次失败」 → 页脚末尾，`N 请求 · M 失败`——Go 把它交给
//     图下的保留期总览（`retentionStatsLine`），这里两边都有：保留期总览在卡 1
//     里，失败计数在页脚（它不占正文高度）。
//
// 为什么删掉整条而不是改样式：一条 38px 的卡片横条，只为了重复顶栏和页脚已经
// 说过的四件事，却压在首屏最贵的位置上——这是 Go 版在 2026-11-13 就删掉的东西，
// 它的注释写得很直白（「一行 38px 的卡片只为了重复顶栏已有的信息，却占着首屏
// 最贵的位置」）。

/// `02:14:08` with hours, `14:08` without, from the kernel's own `uptime`.
///
/// The formatter itself lives in `ledger.ts` (`duration`) because the menu
/// bar's status line prints the same uptime: two implementations of one
/// figure would eventually disagree.

/// How long the copy chip says 已复制 before it goes back to the address.
///
/// The Go `copyFlashing` (`view.go:213`) holds it 1.6 seconds: long enough to
/// read, short enough that the address — the thing a reader is usually
/// looking at — is back before the next glance.
const COPIED_MS = 1600;

/// When the chip last copied, so the flash can expire on its own.
let copiedAt = 0;
const copied = signal(false);

/// The one address the UI shows and copies: the bound socket when running,
/// otherwise the next requested port.
///
/// Every consumer — title-bar chip, clipboard, settings readback — goes
/// through this function, so the displayed address and the copied URL cannot
/// disagree. The host is read from the listener too; a wildcard bind still
/// copies as `127.0.0.1`, never `0.0.0.0`.
function boundAddress(): string {
  const bound = port();
  if (bound > 0) {
    const boundHost = host();
    // A wildcard bind is not dialable; the client-facing address is loopback,
    // the same normalisation the Go `localURL` does.
    const shownHost =
      !boundHost || boundHost === "0.0.0.0" || boundHost === "::" || boundHost === "[::]"
        ? "127.0.0.1"
        : boundHost;
    return `${shownHost}:${bound}`;
  }
  const listen = listener.listenAddress || "";
  const colon = listen.lastIndexOf(":");
  const requested = colon >= 0 ? listen.slice(colon + 1) : "";
  const shown = requested !== "" && requested !== "0" ? requested : String(LISTEN_PORT);
  return `127.0.0.1:${shown}`;
}

/// `http://127.0.0.1:18901`, normalised from a wildcard bind, read live at
/// copy time. The clipboard gets exactly the address on the chip.
function localUrl(): string {
  return `http://${boundAddress()}`;
}

/// The application's real 9842 mark, shared by the main shell and the route
/// editor's compact window. `ShellBrand.logo` takes the node directly, so the
/// brand mark matches the Dock/taskbar icon instead of the legacy letter tile.
function BrandMark(props: { size: number; testID?: string }) {
  return (
    <Image
      src={appIcon}
      testID={props.testID ?? "brand-mark"}
      accessible={false}
      style={{ width: props.size, height: props.size, objectFit: "contain" }}
    />
  );
}

/// Whether the copy confirmation is still showing.
function copyFlashActive(): boolean {
  return copied() && Date.now() - copiedAt < COPIED_MS;
}

/// The address chip: what a client points at, one press to copy it.
///
/// The scheme is hidden and only the host:port is printed: the chip sits in
/// the 44pt toolbar next to the tabs, and a full URL there would eat the
/// space the port needs — but the **copy** carries the full URL, so pasting
/// it into a client works. The chip is the same 26pt glass control as the
/// power switch beside it: a Lucide copy/check icon replaces the old font
/// glyph (`⧉`/`✓`), which rendered differently across platforms.
function HostChip() {
  return (
    <View
      testID="host-chip"
      role="button"
      accessibilityLabel="复制地址"
      class="flex-row items-center"
      tooltip={
        <Tooltip
          placement="bottom"
          class="rounded-(--radius-control) border bg-popover px-2 py-1"
          style={{
            borderColor: token("popover-edge"),
            boxShadow: [{ x: 0, y: 6, blur: 18, color: token("glass-shade") }],
          }}
        >
          <Text class="text-popover-foreground" style={{ fontSize: 10.5, lineHeight: 15, numberOfLines: 1 }}>
            {`点击复制 ${localUrl()}`}
          </Text>
        </Tooltip>
      }
      style={{
        height: 26,
        flexDirection: "row",
        alignItems: "center",
        paddingHorizontal: 9,
        gap: 6,
        borderRadius: 11,
        borderCurve: "continuous",
        backgroundColor: token("glass-control"),
        backdropFilter: "blur(14px)",
        boxShadow: `inset 0 1px 0 ${token("glass-rim")}, 0 0 0 1px ${token("glass-edge")}, 0 1px 2px ${token("glass-contact")}`,
      }}
      hoverStyle={{ backgroundColor: token("glass-state") }}
      activeStyle={{ backgroundColor: token("glass-state-armed") }}
      onPress={() => {
        // Read the same live address the chip renders; a port change between
        // frames must reach the clipboard too.
        const url = localUrl();
        void Clipboard.writeText(url).then(
          (result) => {
            if (result === "failed") {
              showNotice("复制地址失败：系统剪贴板拒绝写入", true);
              return;
            }
            copiedAt = Date.now();
            copied.set(true);
            setTimeout(() => {
              copied.set(false);
            }, COPIED_MS);
          },
          () => showNotice("复制地址失败：系统剪贴板拒绝写入", true),
        );
      }}
    >
      {/* Read signals inline inside the JSX expressions that use them. A
          hoisted `const flash = copied()` / `const text = ...` in the body
          ran once and froze the chip, which is how the title bar could show
          `18901` while the click copied a different bound port. */}
      <Text
        testID="host-chip-address"
        class={copyFlashActive() ? "text-foreground" : "text-foreground"}
        style={{
          fontSize: 11,
          lineHeight: 16,
          fontWeight: "500",
          color: copyFlashActive() ? token("success") : token("foreground"),
          fontFamily: token("font-mono"),
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
        }}
      >
        {copyFlashActive() ? "已复制" : boundAddress()}
      </Text>
      <View
        testID="host-chip-icon"
        style={{ width: 12, height: 12, alignItems: "center", justifyContent: "center" }}
      >
        <Icon
          name={copyFlashActive() ? "check" : "copy"}
          size={12}
          tint={copyFlashActive() ? token("success") : token("muted-foreground")}
        />
      </View>
    </View>
  );
}

/// The footer: state and uptime, the transport actually used, the live rate.
///
/// The Go `footer` (`view.go:1657`) in one row, left to right:
///
/// ```text
/// 运行中 00:12 · TCP      ↑ 12.3 KB/s · ↓ 4.4 KB/s        v0.1.0
/// ```
///
///  * **state + uptime** — the Go `state`/`uptime` pair. Only while running:
///    `time.Since` a zero start would print `2562047 小时`, and the Go
///    comment records exactly that defect.
///  * **the transport** — the Go `effectiveTransportLabel`: the **fact** in
///    the last record (`TCP`), never the setting's intent (`自动选择传输`),
///    which stops carrying information once something ran. `—` with no
///    record: not a guess.
///  * **the live rate** — the Go `rateLabel`, and the same source: two
///    cumulative counters (`upWire`/`downWire`) differenced once a second.
///    `↑ — · ↓ —` until a baseline exists, never `0 B/s`.
///  * **requests / failures** — the count belongs on this line because it is
///    a whole-run fact, not a window reading; the window's own count is in
///    the charts' summary lines, where Go puts it.
/// `bare` is the status-bar slot of the Solid Glass shell: the shell draws the
/// separator and padding, so the footer must not draw a second one. The facts
/// (state, transport, rate, requests, version) are the same either way.
function Footer(props: { bare?: boolean }) {
  return (
    <View
      class="flex-row items-center"
      style={{
        height: props.bare ? undefined : 32,
        paddingHorizontal: props.bare ? 0 : 16,
        gap: 4,
        borderTopWidth: props.bare ? 0 : 1,
        borderTopColor: token("header-border"),
      }}
    >
      {/* All three reads are inside the JSX: a footer that computed its state
          in the component body would freeze at the frame it first rendered —
          the defect this file's own notes warn about. */}
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {`${running() ? `运行中 ${duration(uptime())}` : "未运行"} · ${transportLabel(records())}`}
      </Text>
      <Text
        testID="footer-rate"
        class="text-muted-foreground"
        style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {rateLabel(upRate(), downRate())}
      </Text>
      <View class="flex-1" />
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {failed() > 0 ? `${requests()} 请求 · ${failed()} 失败` : `${requests()} 请求`}
      </Text>
      <Text
        testID="footer-version"
        class="text-muted-foreground"
        style={{ fontSize: 9.5, fontFamily: token("font-mono"), marginLeft: 8 }}
      >
        v{currentAppVersion()}
      </Text>
    </View>
  );
}
// The request-stream columns are one layout table, shared by the header and
// every row so flex distribution and gaps give both the same cell boundaries.
// Each column has a flex weight and a min width: a wide window spreads the
// columns, a narrow one keeps the minimum and lets the horizontal Scroll above
// carry the extra width without crushing any cell.
const REQUEST_COLUMNS = {
  time: { flex: "0 0 auto", minWidth: 62 },
  route: { flex: "1 1 0", minWidth: 92 },
  path: { flex: "1.6 1 0", minWidth: 140 },
  pair: { flex: "1.2 1 0", minWidth: 110 },
  verdict: { flex: "0.7 1 0", minWidth: 62 },
  ms: { flex: "0.7 1 0", minWidth: 62 },
  encoding: { flex: "0 0 auto", minWidth: 80 },
  response: { flex: "0.5 1 0", minWidth: 44 },
} as const;


// ---------------------------------------------------------------------------
// ③ 最近请求流 — the evidence
// ---------------------------------------------------------------------------

/// One request: `时间 · 线路 · 路径 · 原始 → 线上 · 变化 · 耗时 · 编码`.
///
/// # The three kinds of row, and why the difference is visible
///
///  * **命中** (`dcz2`, a base reused): `103,883 B → 1,801 B` and `57.7×` in
///    the success colour. This is the case the tunnel exists for.
///  * **未命中** (`zstd`, compressed without a base): the same shape with a
///    smaller ratio (`2.7×`) in the warning colour — a real but modest win,
///    visibly different from a hit.
///  * **未压缩** (`identity`): `72 B → 72 B` and `未压缩` in the muted colour.
///    The two ends are the same figure because `upWire` is the `REQUEST`
///    payload, not the frame (#21) — there is no overhead to report, and the
///    row says 未压缩 rather than inventing one.
///
/// A `upWire > upRaw` pair is still rendered in the danger colour with its
/// positive amount (`+266 B`), never as "省下 -266 B": a record that carries
/// one (a future encoding, a server-side re-encode) must state the direction
/// it went.
///
/// A failure is a row too: the attempt is part of the evidence, and its
/// reason (the kernel's own words) takes the pressure column.
function RequestRow(props: { record: RecordView }) {
  const record = props.record;
  const overhead = overheadBytes(record.upRaw, record.upWire);
  const shrank = record.upRaw > record.upWire;
  const miss = encodingTone(record.requestEncoding) === "miss";
  const tone: Tone = !record.ok
    ? "bad"
    : overhead !== null
      ? "plain"
      : shrank
        ? miss
          ? "miss"
          : "hit"
        : "none";
  const verdict = record.ok ? rowVerdict(record.upRaw, record.upWire, record.requestEncoding) : "—";
  const verdictColor = !record.ok
    ? token("muted-foreground")
    : overhead !== null
      ? token("danger-text")
      : shrank
        ? miss
          ? token("warning")
          : token("success")
        : token("muted-foreground");
  return (
    <View class="flex-row items-center" style={{ gap: 8, paddingVertical: 5 }}>
      <View style={{ width: 6, flexShrink: 0 }}>
        <Dot tone={tone} size={6} />
      </View>
      <Text
        class="text-muted-foreground"
        style={{ ...REQUEST_COLUMNS.time, fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {clockOf(record.timeMs)}
      </Text>
      <Text
        testID={`record-route-${record.requestId}`}
        class="text-foreground"
        style={{
          ...REQUEST_COLUMNS.route,
          fontSize: 10.5,
          numberOfLines: 1,
        }}
        accessibilityDescription={record.route}
      >
        {record.route || "—"}
      </Text>
      <Text
        class="text-foreground"
        style={{
          ...REQUEST_COLUMNS.path,
          fontSize: 11.5,
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
        }}
        accessibilityDescription={record.path}
      >
        {shortPath(record.path)}
      </Text>
      <Text
        class="text-foreground"
        style={{ ...REQUEST_COLUMNS.pair, fontSize: 11.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {record.upRaw > 0 || record.upWire > 0
          ? pairCompactText(record.upRaw, record.upWire)
          : "—"}
      </Text>
      <Text
        style={{
          ...REQUEST_COLUMNS.verdict,
          fontSize: 11.5,
          fontWeight: 600,
          textAlign: "right",
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
          color: verdictColor,
        }}
      >
        {verdict}
      </Text>
      <Text
        testID={`record-error-${record.requestId}`}
        class="text-muted-foreground"
        style={{
          ...REQUEST_COLUMNS.ms,
          fontSize: 10.5,
          textAlign: "right",
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
        }}
        // The row's own text must fit 56 points: a kernel error can be 100+
        // characters, and printing it whole showed `proxy CO…` — a fragment
        // that names neither the line nor the fault (#22). `shortError` maps a
        // proxy failure to a label that fits; the full observation and its
        // long explanation are the tooltip, and the same text is the row's
        // accessible description.
        accessibilityDescription={
          record.ok ? "" : [record.err, record.errHint].filter((part) => part !== "").join("\n")
        }
        // A failed row's error cell is itself an accessible element, so screen
        // readers get the whole diagnosis (`accessibilityDescription`) even
        // though the visible cell can only hold a label. A completed row's
        // cell is a plain figure and stays out of the tree.
        accessible={!record.ok}
        role={record.ok ? undefined : "text"}
        tooltip={record.ok ? undefined : <ErrorHint record={record} />}
      >
        {record.ok ? formatMs(record.msTotal) : shortError(record.err) || "失败"}
      </Text>
      {/* Keep the cell present even when the badge is narrow: header and row
          must have the same children in the same flex table or their columns
          drift apart. */}
      <View style={{ ...REQUEST_COLUMNS.encoding, alignItems: "flex-start" }}>
        <EncodingBadge encoding={record.requestEncoding} />
      </View>
      {/* The response encoding is a second fact, shown only when it is not
          identity: a column of `identity` would be noise, and this screen is
          about the upload. The cell itself stays for alignment. */}
      <View style={REQUEST_COLUMNS.response}>
        {record.responseEncoding && record.responseEncoding !== "identity" ? (
          <Text class="text-muted-foreground" style={{ fontSize: 10, numberOfLines: 1 }}>
            ↓{record.responseEncoding}
          </Text>
        ) : null}
      </View>
    </View>
  );
}

/// The request stream, as the 请求 page's table.
///
/// **Not on the panel.** The Go panel has no request list (`panelPane` is
/// `view.go:338`: two charts and nothing else), and this table was the last
/// screen's third block. It is real evidence — one row per request with both
/// byte ends, the ratio and the encoding — so it is not deleted; it moves
/// into the settings tab's diagnostics, which is where the Go panel keeps
/// everything that is not one of its two questions.
///
/// It is no longer a card of its own: the settings group already is one, and
/// a card inside a card was the arrangement the Go `settingsPane` comment
/// argues against (two sets of padding and two shadows read as two panes).
///
/// Scrolls inside itself (`Scroll` with a max height) so a 50-row ring does
/// not push the diagnostics below it out of the pane.
function StreamTable(props: { fill?: boolean } = {}) {
  // Their minimum width is what keeps the columns readable on a narrow
  // window; above it every column flexes so a wide window spreads the table
  // instead of pinning every cell to a fixed width. One horizontal scroll
  // wraps the header and the rows together, so both share the same scroll
  // offset; the body scrolls vertically inside it and fills the remaining
  // height (`contentMode="fill"` gives this page a bounded height).
  const rowMinWidth = 6 + 62 + 92 + 140 + 110 + 62 + 62 + 80 + 44 + 9 * 8;
  const columns = REQUEST_COLUMNS;
  return (
    <View
      testID="stream-table"
      style={props.fill ? { flex: 1, minHeight: 0, gap: 2 } : undefined}
    >
      <Scroll
        horizontal
        testID="stream-table-scroll-x"
        style={{ width: "100%", flex: props.fill ? 1 : undefined, minHeight: props.fill ? 0 : undefined }}
        contentStyle={{ width: "100%", minWidth: rowMinWidth, height: "100%", minHeight: 0 }}
      >
        <View
          testID="stream-table-content"
          style={{ flex: 1, width: "100%", minWidth: rowMinWidth, minHeight: 0, flexDirection: "column", gap: 2 }}
        >
          {/* Column names, once, so the row shape is readable without guessing. */}
          <View class="flex-row items-center" style={{ gap: 8, paddingBottom: 5 }}>
            <View style={{ width: 6, flexShrink: 0 }} />
            <Text class="text-muted-foreground" style={{ ...columns.time, fontSize: 10, numberOfLines: 1 }}>
              时间
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.route, fontSize: 10, numberOfLines: 1 }}>
              线路
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.path, fontSize: 10, numberOfLines: 1 }}>
              路径
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.pair, fontSize: 10, numberOfLines: 1 }}>
              原始 → 线上
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.verdict, fontSize: 10, textAlign: "right", numberOfLines: 1 }}>
              变化
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.ms, fontSize: 10, textAlign: "right", numberOfLines: 1 }}>
              耗时
            </Text>
            <Text class="text-muted-foreground" style={{ ...columns.encoding, fontSize: 10, numberOfLines: 1 }}>
              编码
            </Text>
            <View style={{ ...columns.response }} />
          </View>
          <Divider />

          {records().length === 0 ? (
            <View style={{ paddingVertical: 18, gap: 4 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 12.5 }}>
                还没有请求经过隧道
              </Text>
            </View>
          ) : (
            <Scroll
              testID="stream-table-scroll-y"
              style={props.fill ? { flex: 1, minHeight: 0 } : { maxHeight: 320 }}
              contentStyle={{ gap: 0 }}
            >
              {records().map((record, index) => (
                <View
                  testID={`stream-row-${record.requestId}`}
                  style={{
                    borderBottomWidth: index === records().length - 1 ? 0 : 1,
                    borderBottomColor: token("border"),
                  }}
                >
                  {/* The record is passed by value: a row's numbers are read once,
                      where the row is built, and every field is in it already. */}
                  <RequestRow record={record} />
                </View>
              ))}
            </Scroll>
          )}
        </View>
      </Scroll>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 设置：Go 版的分组表单（连接 / 通用 / 更新）
// ---------------------------------------------------------------------------
//
// Go 的 `settingsPane`（`view.go:1414`）是**一张卡、几组分**，不是每项一张卡：
//
//   连接    监听地址 / 线路 / 立即应用
//   通用    开机自启 / 保留期 / 显示区间
//   更新    版本 / 自动更新 / 更新镜像 / 软件更新
//
// 「分组靠组标题 + 组间加高留白，不靠第二张卡」——Go 的注释解释了理由：两张卡
// 各自的圆角、内边距与卡间距会吃掉约 40px，正好把最后一行顶出可视区；而组标题
// 只是一行 11px 文字。线路表就在「连接」组里，一眼看得见；它只有几行。
//
// 请求流是独立的左侧「请求」页面：它是持续阅读的证据表（一行一条请求、两端
// 字节、比值、编码），不属于需要编辑再应用的设置表单。

/// A small pill of text: a route's kind, or 已停用.
///
/// The Go `routesSection` prints the same two facts as tags on the route's
/// row; a tag rather than a sentence keeps the row's right edge free for the
/// counters.
function Tag(props: { text: string }) {
  return (
    <View
      class="rounded-(--radius-pill) border border-glass-edge px-2"
      style={{ paddingVertical: 1, backgroundColor: token("panel") }}
    >
      <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
        {props.text}
      </Text>
    </View>
  );
}

/// The four route kinds the GUI configures.
function kindLabel(kind: Route["kind"]): string {
  if (kind === "proxy") return "代理";
  if (kind === "relay") return "中转";
  if (kind === "service") return "HTTPS";
  return "直连";
}

/// The 类型 dropdown's items: the three kinds the Go GUI configures
/// (`route.Kinds`), with the same Chinese labels (`route.KindLabels`).
///
/// A table rather than three inline literals, so the dropdown and `kindLabel`
/// cannot name a kind differently — the row's tag and the dropdown's choice
/// have to say the same word about the same route.
const KIND_ITEMS: { value: string; title: string }[] = [
  { value: "service", title: "HTTPS" },
  { value: "direct", title: "直连" },
  { value: "proxy", title: "代理" },
  { value: "relay", title: "中转" },
];

/// The settings page's three sections. Grouping used to be one long card; the
/// floating canvas already gives the page its card, so the sections live as
/// tabs and only the active one is mounted.
type SettingsSection = "routes" | "general" | "update";
const SETTINGS_TABS: readonly NavItem[] = [
  { id: "routes", label: "连接", icon: "activity", testID: "settings-tab-routes" },
  { id: "general", label: "通用", icon: "sliders-horizontal", testID: "settings-tab-general" },
  { id: "update", label: "更新", icon: "refresh-cw", testID: "settings-tab-update" },
];

/// A settings row: a fixed-width label, then a value (or control) that fills.
///
/// The Go `configField`/`timeRow` shape (`view.go:1561`): the label column is
/// 84pt so every row's value starts on one x — which is what makes a group of
/// rows read as a table rather than as a paragraph.
///
/// `value` is for a **read-only fact** (the bound address, the run state);
/// an editable row passes `children` and gets no `value`, so a caller cannot
/// put a text where a field belongs and mistake one for the other.
function SettingRow(props: {
  label: string;
  value?: string;
  children?: unknown;
  testID?: string;
}) {
  return (
    <View
      testID={props.testID}
      class="flex-row items-center"
      style={{ paddingVertical: 6, gap: 12 }}
    >
      <View style={{ width: 84 }}>
        <Text class="text-muted-foreground" style={{ fontSize: 11, numberOfLines: 1 }}>
          {props.label}
        </Text>
      </View>
      {props.value !== undefined ? (
        <Text
          class="text-foreground"
          style={{ flex: 1, fontSize: 11.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
        >
          {props.value}
        </Text>
      ) : null}
      {props.children as never}
    </View>
  );
}

/// A text field on the glass: a real `<Input>`, not a `<Text>` in a box.
///
/// The look is the theme's own field material (`field`, `field-rim`,
/// `field-edge`) — the same three the Go `glass.ConfigField` uses — and the
/// behaviour is `nsh/base`'s `<Input>`: typing, selection, the caret, IME
/// composition. A row that looks editable and is not is the defect this
/// replaces, so the control is the native one and its `value` is always the
/// signal a keystroke writes.
///
/// `onChange` reports every edit; callers write it into the draft and the
/// apply sends it. The placeholder is the example value, never the current
/// one: a placeholder that repeats the value reads as a value that cannot be
/// changed.
function Field(props: {
  value: string;
  placeholder?: string;
  testID?: string;
  label: string;
  readonly?: boolean;
  onChange: (value: string) => void;
  onSubmit?: () => void;
}) {
  // The Solid Glass kit's Input owns the field material (fill, rim, focus edge)
  // and the native input behaviour; the row only sizes it inside the grid.
  return (
    <Input
      testID={props.testID}
      accessibilityLabel={props.label}
      value={props.value}
      placeholder={props.placeholder}
      readonly={props.readonly ?? false}
      onChange={(value) => props.onChange(value)}
      onSubmit={(text) => (props.onSubmit ? props.onSubmit() : undefined)}
      size="sm"
      style={{ flex: 1, height: 30 }}
    />
  );
}

/// A `Select` on the glass, for a setting with a fixed set of values.
///
/// The Go `timeRow`'s control: a dropdown whose **labels** are the real values
/// (`15 分钟`), while the value it reports is a stable key (`15m`) — the key is
/// what a saved preference holds, so a label can be reworded without
/// orphaning what the user picked.
///
/// # Why the trigger is drawn here
///
/// With no `trigger`, a desktop `Select` draws the chosen title only in a
/// terminal (`▾` is printed there); on AppKit it renders no content at all —
/// measured: the row drew an empty field-shaped rectangle, which reads as a
/// broken control, not as a choice. Giving the trigger explicitly is the
/// documented way to style it anyway (`SelectProps.trigger`: "What opens the
/// list when pressed: the app's element"). The `Select` still owns the role,
/// the keyboard, the value and the popup; this view is only its face.
///
/// # Why `value` is an accessor
///
/// A component body runs **once**, so `const current = props.items.find(…)`
/// at the top would freeze the trigger's text at the frame the row was made:
/// a choice would write the signal and the field would keep showing the old
/// one — the exact defect the route rows' inline reads exist to avoid. `value`
/// is therefore read inside the trigger's own JSX expression, where `nsh`
/// subscribes, and the title is resolved there too.
function Choice(props: {
  value: () => string;
  items: { value: string; title: string }[];
  label: string;
  testID?: string;
  disabled?: boolean;
  onChange: (value: string) => void;
}) {
  return (
    <View style={{ flex: 1 }}>
      <Select
        testID={props.testID}
        accessibilityLabel={props.label}
        items={props.items.map((item) => ({ value: item.value, title: item.title }))}
        value={props.value()}
        disabled={props.disabled ?? false}
        size="sm"
        onChange={(value) => {
          if (value !== null) props.onChange(value);
        }}
      />
    </View>
  );
}

/// An on/off switch with the Go `stateSwitch`'s shape: a track and a thumb,
/// the thumb's **position** stating the state.
///
/// The Go panel's comment is the reason position is not optional: a
/// brightness-only difference reads as "disabled", not as "off", and two
/// switches side by side then disagree with what they say. `nsh/base`'s
/// `<Switch>` owns the role, the keyboard and the accessibility value; the
/// classes below are the app's own look, including `checked:translate-x-4`
/// — the movement that makes the state visible.
function Toggle(props: {
  checked: boolean;
  label: string;
  testID?: string;
  disabled?: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <Switch
      testID={props.testID}
      checked={props.checked}
      disabled={props.disabled ?? false}
      accessibilityLabel={props.label}
      onChange={(event) => props.onChange(event.checked)}
      trackClass="w-9 h-5 rounded-full bg-muted-foreground/40 checked:bg-success"
      thumbClass="w-4 h-4 rounded-full bg-white checked:translate-x-4"
      trackStyle={{ width: 36, height: 20, borderRadius: 10 }}
      thumbStyle={{ width: 16, height: 16, borderRadius: 8, margin: 2 }}
    />
  );
}

/// One route's compact row on the 连接 tab: state, address summary, counters
/// and the quick actions. Field editing lives in its own `SmallWindow`
/// (`RouteEditor`), so the list stays scannable and the edit form is a real
/// compact window instead of another block stacked inside the settings page.
///
/// # Why every read is inline
///
/// A component body runs **once**. `const current = route()` at the top of
/// this row would read the accessor at the frame the row was made and freeze
/// every field at that value. So `route()`, `index()` and `probe()` are read
/// **inside** the JSX expressions that use them, where `nsh` subscribes.
function RouteRow(props: {
  route: () => Route;
  index: () => number;
  selected: () => string;
  onSelect: (id: string) => void;
  onEdit: (index: number, patch: Partial<Route>) => void;
  onEditOpen: (index: number) => void;
  onProbe: (route: Route) => void;
  probe: () => ProbeState;
  onDelete: () => void;
}) {
  return (
    <View
      testID={`route-${props.route().id}`}
      role="button"
      accessibilityLabel={`${props.route().id} 编辑`}
      onPress={() => props.onSelect(props.route().id)}
      style={{
        backgroundColor: props.selected() === props.route().id ? token("panel") : "transparent",
        borderRadius: 10,
        paddingVertical: 8,
        paddingHorizontal: 8,
        gap: 4,
      }}
      hoverStyle={{ backgroundColor: token("hover") }}
    >
      <View class="flex-row items-center" style={{ gap: 8 }}>
        <Dot tone={props.route().enabled ? "ok" : "none"} size={6} />
        <Text class="text-foreground" style={{ fontSize: 12, fontWeight: 600, numberOfLines: 1 }}>
          {props.route().id}
        </Text>
        <Tag text={props.route().enabled ? kindLabel(props.route().kind) : "已停用"} />
        <View class="flex-1" />
        {/* Per-route counters, read by the id the kernel tags its events
            with. Attempt-level: a failover counts one attempt on each route
            it tried. */}
        <Text
          class="text-muted-foreground"
          style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
        >
          {listener.routeCarried(props.route().id)} 承载 ·{" "}
          {listener.routeCompleted(props.route().id)} 成功 ·{" "}
          {listener.routeFailed(props.route().id)} 失败
        </Text>
      </View>
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 10.5, lineHeight: 15, fontVariant: ["tabular-nums"], numberOfLines: 2 }}
      >
        {props.route().server}
        {props.route().serverName ? ` · SNI ${props.route().serverName}` : ""}
        {props.route().proxy ? ` · 代理 ${props.route().proxy}` : ""}
      </Text>
      <View class="flex-row items-center" style={{ gap: 8, paddingTop: 2 }}>
        <Toggle
          testID={`switch-route-${props.index()}-enabled`}
          label="启用这条线路"
          checked={props.route().enabled}
          onChange={(checked) => props.onEdit(props.index(), { enabled: checked })}
        />
        <View class="flex-1" />
        <GlassButton
          testID={`edit-route-${props.index()}`}
          label="编辑"
          icon="pencil"
          size="sm"
          variant="secondary"
          onPress={() => {
            props.onSelect(props.route().id);
            props.onEditOpen(props.index());
          }}
        />
        <GlassButton
          testID={`probe-route-${props.index()}`}
          label={props.probe().phase === "testing" ? "测试中…" : "测试连接"}
          size="sm"
          variant="secondary"
          onPress={() => props.onProbe(props.route())}
        />
        <GlassButton
          testID={`delete-route-${props.index()}`}
          label="删除"
          size="sm"
          variant="destructive"
          onPress={() => props.onDelete()}
        />
      </View>
      <If when={probeLine(props.probe()) !== ""}>
        <Text
          testID={`probe-note-${props.index()}`}
          style={{
            fontSize: 10,
            lineHeight: 14,
            numberOfLines: 1,
            color:
              props.probe().phase === "ok"
                ? token("success")
                : props.probe().phase === "failed"
                  ? token("danger")
                  : token("muted-foreground"),
          }}
          accessibilityDescription={probeNoteFullText(props.probe())}
        >
          {probeLine(props.probe())}
        </Text>
      </If>
    </View>
  );
}

/// The node editor: a compact native-material window (`SmallWindow`) hosted by
/// the `route-editor` `<Window>`. It edits a local copy of one route; 保存
/// commits it into the settings draft, 不保存 discards it, and 测试连接 dials
/// the local copy without touching the kernel.
function RouteEditor(props: {
  index: () => number;
  route: () => Route;
  probe: () => ProbeState;
  windowBackdrop?: "blur" | "window";
  onEdit: (patch: Partial<Route>) => void;
  onProbe: () => void;
  onCancel: () => void;
  onSave: () => void;
}) {
  return (
    <SmallWindow
      variant="bottom"
      testID="route-editor"
      title="编辑线路"
      windowBackdrop={props.windowBackdrop}
      brand={{ name: "reply9842", logo: <BrandMark size={18} testID="route-editor-brand-mark" /> }}
      footer={
        <>
          <GlassButton
            testID="editor-probe"
            label={props.probe().phase === "testing" ? "测试中…" : "测试连接"}
            variant="secondary"
            size="sm"
            disabled={props.probe().phase === "testing"}
            onPress={() => props.onProbe()}
          />
          <View style={{ flex: 1 }} />
          <GlassButton testID="editor-cancel" label="不保存" variant="ghost" size="sm" onPress={() => props.onCancel()} />
          <GlassButton
            testID="editor-save"
            label="保存"
            variant="primary"
            size="sm"
            disabled={props.probe().phase === "testing"}
            onPress={() => props.onSave()}
          />
        </>
      }
    >
      <Scroll style={{ flex: 1, minHeight: 0 }} contentStyle={{ gap: 2 }}>
        <SettingRow label="名称">
          <Field
            testID={`field-route-${props.index()}-id`}
            label="线路名称"
            value={props.route().id}
            placeholder="线路名称"
            onChange={(value) => props.onEdit({ id: value })}
          />
        </SettingRow>
        <SettingRow label="类型">
          <Choice
            testID={`choice-route-${props.index()}-kind`}
            label="线路类型"
            value={() => props.route().kind}
            items={KIND_ITEMS}
            onChange={(value) =>
              props.onEdit({
                kind: value as Route["kind"],
                proxy: value === "proxy" ? props.route().proxy : undefined,
              })
            }
          />
        </SettingRow>
        <SettingRow label="服务器">
          <Field
            testID={`field-route-${props.index()}-server`}
            label="服务器地址"
            value={props.route().server}
            placeholder="host:port"
            onChange={(value) => props.onEdit({ server: value })}
          />
        </SettingRow>
        <SettingRow label="SNI">
          <Field
            testID={`field-route-${props.index()}-sni`}
            label="证书域名"
            value={props.route().serverName ?? ""}
            placeholder="host.example.com"
            onChange={(value) => props.onEdit({ serverName: value === "" ? undefined : value })}
          />
        </SettingRow>
        <If when={props.route().kind === "proxy"}>
          <SettingRow label="代理">
            <Field
              testID={`field-route-${props.index()}-proxy`}
              label="代理地址"
              value={props.route().proxy ?? ""}
              placeholder="http://127.0.0.1:3128"
              onChange={(value) => props.onEdit({ proxy: value === "" ? undefined : value })}
            />
          </SettingRow>
        </If>
        <SettingRow label="启用">
          <Toggle
            testID="editor-route-enabled"
            label="启用这条线路"
            checked={props.route().enabled}
            onChange={(checked) => props.onEdit({ enabled: checked })}
          />
        </SettingRow>
        <If when={probeLine(props.probe()) !== ""}>
          <Text
            testID="editor-probe-note"
            style={{
              fontSize: 10.5,
              lineHeight: 14,
              color:
                props.probe().phase === "ok"
                  ? token("success")
                  : props.probe().phase === "failed"
                    ? token("danger")
                    : token("muted-foreground"),
            }}
            accessibilityDescription={probeNoteFullText(props.probe())}
          >
            {probeLine(props.probe())}
          </Text>
        </If>
      </Scroll>
    </SmallWindow>
  );
}

/// Opens the `route-editor` window on a copy of draft route `index`.
function openRouteEditor(index: number): void {
  const route = draftRoutes()[index];
  if (!route) return;
  routeEditorProbeSeq += 1;
  routeEditorDraft.set({ ...route });
  routeEditorIndex.set(index);
  routeEditorId.set(route.id);
  routeEditorProbe.set({ phase: "idle" });
  routeEditorOpen.set(true);
}

function closeRouteEditor(): void {
  routeEditorProbeSeq += 1;
  routeEditorOpen.set(false);
  routeEditorIndex.set(null);
  routeEditorId.set(null);
  routeEditorDraft.set(null);
  routeEditorProbe.set({ phase: "idle" });
}

function editRouteEditor(patch: Partial<Route>): void {
  const before = routeEditorDraft();
  if (!before) return;
  routeEditorDraft.set({ ...before, ...patch });
  if (DIAL_FIELDS.some((field) => field in patch)) {
    routeEditorProbeSeq += 1;
    routeEditorProbe.set({ phase: "idle" });
  }
}

function probeRouteEditor(): void {
  const route = routeEditorDraft();
  if (!route || routeEditorProbe().phase === "testing") return;
  const seq = ++routeEditorProbeSeq;
  routeEditorProbe.set({ phase: "testing" });
  void listener.probe(toSpec(route)).then(
    (report) => {
      if (seq !== routeEditorProbeSeq || !routeEditorOpen()) return;
      routeEditorProbe.set({
        phase: "ok",
        protocol: report.protocol,
        handshakeMs: report.handshakeMs,
        rttMs: report.rttMs,
        transport: report.transport,
        dcz2: report.dcz2,
      });
    },
    (error: unknown) => {
      if (seq !== routeEditorProbeSeq || !routeEditorOpen()) return;
      const message = error instanceof Error ? error.message : String(error);
      routeEditorProbe.set({ phase: "failed", message });
    },
  );
}

/// Commits the editor's copy into the draft routes and closes the window. A
/// dial-affecting change drops the old probe result for the old and new ids,
/// as editing the row directly used to.
function saveRouteEditor(): void {
  const index = routeEditorIndex();
  const edited = routeEditorDraft();
  if (index === null || !edited) return;
  if (routeEditorProbe().phase === "testing") return;
  const routes = draftRoutes();
  // Address the route by the id captured when the editor opened; the index is
  // only a fallback. A modal editor should make the list fixed, but a signal
  // or async edit could still have changed either list, and committing onto
  // the wrong route is worse than not committing.
  const originalId = routeEditorId();
  const located = routes.findIndex((route) => route.id === originalId);
  const at = located >= 0 ? located : index;
  const before = routes[at];
  if (!before || (originalId !== null && before.id !== originalId)) {
    closeRouteEditor();
    return;
  }
  draftRoutes.set(routes.map((route, i) => (i === at ? { ...edited } : route)));
  persistDraft();
  const dialChanged = DIAL_FIELDS.some((field) => before[field] !== edited[field]);
  const probe = routeEditorProbe();
  const next = { ...routeProbes() };
  if (dialChanged) {
    delete next[before.id];
    if (edited.id !== before.id) delete next[edited.id];
  }
  // The editor's probe describes the copy being saved; carry a live result
  // back to the list row so it stays visible after the window closes.
  if (probe.phase === "ok" || probe.phase === "failed") next[edited.id] = probe;
  routeProbes.set(next);
  closeRouteEditor();
}

/// The settings tab: five sections on the floating canvas card, with no nested
/// card of its own (the canvas card is already the page surface).
///
/// # What is editable, and what is not
///
/// 连接:
///  * **监听地址** — a real input. The kernel reads it at `spawn`, so it
///    takes effect on the next start; the row says so, the same words the
///    Go panel uses.
///  * **运行状态 / 实际监听 / 内核配置** — read-only facts (the Go `running()`
///    plus the kernel's own applied routes).
///  * **每条线路** — a compact row with 启用 / 编辑 / 测试连接 / 删除. Field
///    editing (名称 / 类型 / 服务器 / SNI / 代理 / 启用) lives in the dedicated
///    `route-editor` window: a `SmallWindow` (`bottom` variant) in its own
///    native `dialog` window, editing a local copy that 保存 commits into the
///    draft and 不保存 discards.
///  * **立即应用 / 取消** — the page-level footer: apply validates the draft,
///    replaces the kernel's configuration and restarts it; 取消 discards the
///    draft and goes back to the panel.
///
/// 通用:
///  * **开机自启** — a real switch over the OS login item
///    (`Application.setLaunchAtLogin`), read back after every write.
///  * **保留期** — a real input, in MiB, applied to the kernel's delta
///    history budget.
///  * **日志保留** — a stated fact, not a control: this kernel evicts history
///    by bytes (the row above) and the request ring holds 50 entries; there
///    is no time-based retention to set.
///  * **显示区间** — a real choice. `ledger.ts`'s bucketing takes the span:
///    the bars, the axis, both captions and both summaries are cut on it.
///
/// 更新:
///  * **版本信息** — the built app version (`nsh.json` `version`, kept equal to
///    the npm package version), shown even in development/headless runs.
///  * **自动更新 / 更新镜像** — the signed NSH updater feed; disabled with the
///    reason in dev/web runs where no packaged shell exists.
///  * **软件更新** — a real 检查更新 press that asks `nsh/updater`, and the
///    status line beside it.
///
/// 请求: the per-request evidence table and the latest request failure.
///
/// Whether the OS opens the app at login, as the system last said.
///
/// Module-level, like every other fact this screen reads: the settings tab's
/// 开机自启 switch and the tray's checkbox are two views of one login item,
/// and two signals would let them disagree after one write. It starts
/// `false` and is corrected asynchronously (`App`'s effect), because on
/// macOS the first read can resolve `false` while the user waits for Login
/// Items approval.
const launchAtLogin = signal(false);
/// Whether the platform reported a login item at all (`null` until the first
/// read). A headless run and a platform without login items report `false`,
/// and the settings row says so in words instead of offering a switch that
/// would do nothing — the Go `autoStartRow`'s 当前平台不支持 branch.
const loginItemAvailable = signal<boolean | null>(null);

/// What the app says about version and updates: whether this build can
/// replace itself, what the last check found, and the user's update prefs.
///
/// The Rust GUI ships with an NSH updater config (`apps/gui/nsh.json` has
/// `"updater": { "source": "runtime", "publicKey": ... }`), so a packaged
/// build can read the signed feed (`latest.json` + `latest.json.sig`) and
/// replace itself. `nsh/updater` is driven through a small adapter so headless
/// tests can inject a fake without touching the host.
/// Development runs have no packaged shell version; keep this in sync with
/// `apps/gui/nsh.json` `"version"` (the same version the npm launcher carries)
/// so the footer and the 更新 group do not read a stale tag.
const GUI_VERSION_FALLBACK = "1.0.11";
/// The version this build was compiled as (`nsh.json` `"version"`), readable
/// in development/headless runs where `nsh/updater`'s `shellInfo()` has no
/// packaged version.
function builtAppVersion(): string {
  try {
    const version = appInfo().version;
    if (typeof version === "string" && version.trim() !== "") return version.trim();
  } catch {
    // Outside a mounted nsh app: fall through to the shipped constant.
  }
  return GUI_VERSION_FALLBACK;
}
const shellVersion = signal("");
/// Whether `nsh/updater` reports a packaged build (`shellInfo().version` is
/// set). `null` until the first read; `false` in development/web runs, where
/// there is no update source.
const updaterPresent = signal<boolean | null>(null);
const updateSettings = signal<UpdateSettings>({ ...DEFAULT_UPDATE_SETTINGS });
const updateStatus = signal<UpdateStatus>(initialUpdateStatus(""));
let updateCheckSeq = 0;
let updateActionBusy = false;
let autoCheckDone = false;
let updateSettingsLoaded = false;

function currentAppVersion(): string {
  return shellVersion() || builtAppVersion();
}

/// Persists the update prefs (`reply9842.update`) defensively: a failed write
/// keeps the previous in-memory choice rather than surfacing an error.
function persistUpdateSettings(next: UpdateSettings): void {
  updateSettings.set(next);
  void Storage.setItem(UPDATE_SETTINGS_KEY, serializeUpdateSettings(next)).catch(() => {});
}

function loadUpdateSettingsOnce(): Promise<void> {
  if (updateSettingsLoaded) return Promise.resolve();
  return Storage.getItem(UPDATE_SETTINGS_KEY).then(
    (raw) => {
      updateSettings.set(parseUpdateSettings(raw));
      updateSettingsLoaded = true;
    },
    () => {
      updateSettingsLoaded = true;
    },
  );
}

/// The adapter shape `update.ts` defines; production wraps `nsh/updater`.
function runtimeUpdater() {
  return {
    available: async (): Promise<boolean> => {
      try {
        const info = updater.shellInfo();
        return Boolean(info && info.version);
      } catch {
        return false;
      }
    },
    shellInfo: async () => {
      try {
        return updater.shellInfo();
      } catch {
        return null;
      }
    },
    checkForUpdate: (options: { url: string; locale?: string | null }) =>
      updater.checkForUpdate({ url: options.url, locale: options.locale ?? "zh-CN" }),
    downloadUpdate: (onProgress?: (progress: UpdateProgressRaw) => void) =>
      updater.downloadUpdate((progress) => onProgress?.(progress)),
    installAndRestart: () => updater.installAndRestart(),
  };
}

/// A test can supply its own updater through `host.params` (nsh test's
/// embedding host), so headless runs never hit the real network feed.
function activeUpdater() {
  const injected = (nshHost.params as { updater?: ReturnType<typeof runtimeUpdater> } | undefined)?.updater;
  return injected ?? runtimeUpdater();
}

/// Reflects the installed package metadata and the persisted update prefs.
/// Both are asynchronous reads of things outside the app, so the first frame
/// shows the default and the answers replace it.
void Promise.resolve()
  .then(() => loadUpdateSettingsOnce())
  .then(() => activeUpdater().shellInfo())
  .then(
    (info) => {
      const version = info && typeof info.version === "string" ? info.version : "";
      if (version) shellVersion.set(version);
      updaterPresent.set(Boolean(version));
      const current = version || builtAppVersion();
      updateStatus.set({ ...initialUpdateStatus(current), current });
    },
    () => {
      shellVersion.set("");
      updaterPresent.set(false);
    },
  );

/// Asks the signed update feed whether a newer build exists.
///
/// 「双线路」 tries gh-proxy first and falls back to GitHub direct; a single
/// line never silently switches (so a failed proxy line is the answer the
/// user asked for). When the feed says nothing new, the state is `up-to-date`
/// — never a fake `available`. On a dev/web build without `nsh.json` updater
/// config the honest answer is an error sentence naming the absence.
async function runUpdateCheck(): Promise<void> {
  if (updateActionBusy || updateIsBusy(updateStatus().state)) return;
  await loadUpdateSettingsOnce();
  const seq = ++updateCheckSeq;
  const current = currentAppVersion();
  updateActionBusy = true;
  updateStatus.set({ ...initialUpdateStatus(current), state: "checking", current });
  const adapter = activeUpdater();
  try {
    if (updaterPresent() === false) {
      updateStatus.update((now) => ({
        ...now,
        state: "error",
        error: "当前环境不支持自动更新",
      }));
      return;
    }
    if (!(await adapter.available())) {
      updateStatus.update((now) => ({
        ...now,
        state: "error",
        error: "当前环境不支持自动更新",
      }));
      return;
    }
    const targets = updateLineTargets(updateSettings().line);
    const failures: string[] = [];
    for (const target of targets) {
      if (seq !== updateCheckSeq) return;
      try {
        const update = await adapter.checkForUpdate({ url: target.url, locale: "zh-CN" });
        if (seq !== updateCheckSeq) return;
        const checkedAt = String(Date.now());
        if (!update || !isNewerVersion(update.version, current)) {
          updateStatus.set({
            ...initialUpdateStatus(current),
            state: "up-to-date",
            current,
            latest: update?.version ?? current,
            canInstall: Boolean(update?.canInstall),
            url: update?.url ?? "",
            line: target.id,
            triedLines: [target.id],
            checkedAt,
          });
          return;
        }
        updateStatus.set({
          ...initialUpdateStatus(current),
          state: "available",
          current,
          latest: update.version,
          notes: update.notes ?? "",
          canInstall: update.canInstall,
          updateAvailable: true,
          url: update.url,
          line: target.id,
          triedLines: [target.id],
          checkedAt,
        });
        return;
      } catch (error) {
        if (seq !== updateCheckSeq) return;
        failures.push(`${target.label}：${updateErrorMessage(error)}`);
        if (updateSettings().line !== "auto") break;
      }
    }
    if (seq !== updateCheckSeq) return;
    updateStatus.set({
      ...initialUpdateStatus(current),
      state: "error",
      current,
      error: failures.length > 1 ? `双线路均失败：${failures.join("；")}` : failures[0] ?? "更新检查失败，请稍后重试",
    });
  } finally {
    updateActionBusy = false;
  }
}

async function applyUpdate(): Promise<void> {
  const status = updateStatus();
  if (updateActionBusy || !status.updateAvailable) return;
  if (!status.canInstall) {
    updateStatus.update((now) => ({ ...now, state: "error", error: "当前平台不支持自动安装" }));
    return;
  }
  updateActionBusy = true;
  const adapter = activeUpdater();
  const seq = ++updateCheckSeq;
  try {
    updateStatus.update((now) => ({ ...now, state: "downloading", progress: { received: 0, percent: 0 }, error: "" }));
    await adapter.downloadUpdate((progress) => {
      if (seq !== updateCheckSeq) return;
      updateStatus.update((now) => ({ ...now, state: "downloading", progress: toUpdateProgress(progress) }));
    });
    if (seq !== updateCheckSeq) return;
    updateStatus.update((now) => ({ ...now, state: "installing", error: "" }));
    await adapter.installAndRestart();
    if (seq !== updateCheckSeq) return;
    updateStatus.update((now) => ({ ...now, state: "restart-required", installed: true, restartRequired: true }));
  } catch (error) {
    if (seq !== updateCheckSeq) return;
    updateStatus.update((now) => ({ ...now, state: "error", error: updateErrorMessage(error) }));
  } finally {
    updateActionBusy = false;
  }
}

/// 启动后后台检查一次更新（`启动时检查更新` 打开时）。只做一次，失败也不弹窗：
/// 检查结果留在设置页的状态行。
function maybeAutoCheckUpdate(): void {
  if (autoCheckDone) return;
  autoCheckDone = true;
  void loadUpdateSettingsOnce().then(() => {
    if (!updateSettings().checkOnLaunch) return;
    if (updaterPresent() !== true) return;
    void runUpdateCheck();
  });
}

function changeUpdateLine(value: string): void {
  if (!isUpdateLine(value) || updateSettings().line === value) return;
  persistUpdateSettings({ ...updateSettings(), line: value });
  if (updaterPresent() === true && !updateActionBusy && !updateIsBusy(updateStatus().state)) {
    void runUpdateCheck();
  }
}

function changeCheckOnLaunch(checked: boolean): void {
  persistUpdateSettings({ ...updateSettings(), checkOnLaunch: checked });
  if (checked && updaterPresent() === true && !updateActionBusy && !updateIsBusy(updateStatus().state)) {
    void runUpdateCheck();
  }
}

type ConfigPayload = {
  version: 1;
  routes: Route[];
};

function serializeRouteConfig(routes: Route[]): string {
  return JSON.stringify({ version: 1, routes } satisfies ConfigPayload, null, 2);
}

function parseRouteConfig(text: string): Route[] {
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch {
    throw new Error("配置不是有效 JSON");
  }
  return parseRoutesFromPayload(raw);
}

function parseRoutesFromPayload(raw: unknown): Route[] {
  const list = Array.isArray(raw)
    ? raw
    : raw && typeof raw === "object" && Array.isArray((raw as { routes?: unknown }).routes)
      ? (raw as { routes: unknown[] }).routes
      : null;
  if (!list || list.length === 0) throw new Error("配置缺少 routes");
  const routes: Route[] = [];
  const ids = new Set<string>();
  for (const item of list) {
    if (!item || typeof item !== "object") throw new Error("线路格式无效");
    const obj = item as Record<string, unknown>;
    const id = typeof obj.id === "string" ? obj.id.trim() : "";
    const kind = obj.kind;
    if (!id) throw new Error("线路名称不能为空");
    if (ids.has(id)) throw new Error(`线路名称重复：${id}`);
    if (kind !== "service" && kind !== "direct" && kind !== "proxy" && kind !== "relay") {
      throw new Error(`线路类型无效：${String(kind)}`);
    }
    const server = typeof obj.server === "string" ? obj.server.trim() : "";
    const serverName = typeof obj.serverName === "string" && obj.serverName.trim() !== ""
      ? obj.serverName.trim() : undefined;
    const proxy = typeof obj.proxy === "string" && obj.proxy.trim() !== ""
      ? obj.proxy.trim() : undefined;
    if (kind === "proxy" && !proxy) throw new Error(`「${id}」缺少代理地址`);
    ids.add(id);
    routes.push({
      id,
      kind,
      server,
      ...(serverName ? { serverName } : {}),
      ...(proxy ? { proxy } : {}),
      ...(obj.insecure === true ? { insecure: true } : {}),
      enabled: obj.enabled !== false,
    });
  }
  if (!routes.some((route) => route.enabled)) throw new Error("至少启用一条线路");
  return routes;
}

/// The 请求 page: the request stream as its own destination, with the latest
/// request failure above it. Failures belong with the rows they refer to; a
/// separate 诊断 tab mixed start failures, request failures and byte totals
/// that were already visible elsewhere.
function RequestsPage() {
  return (
    <View
      testID="requests-page"
      style={{
        flex: 1,
        minHeight: 0,
        paddingHorizontal: 16,
        paddingTop: 16,
        paddingBottom: 16,
        gap: 10,
      }}
    >
      <View class="flex-row items-baseline" style={{ gap: 8 }}>
        <Text class="text-foreground" style={{ fontSize: 14, fontWeight: 600 }}>
          请求
        </Text>
        <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
          最近 50 条
        </Text>
      </View>
      <If when={lastFailure() !== "" || lastFailureHint() !== ""}>
        <View testID="requests-failures" style={{ gap: 3 }}>
          <If when={lastFailure() !== ""}>
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 10.5, lineHeight: 14 }}
            >
              最近失败：{lastFailure()}
            </Text>
          </If>
          <If when={lastFailureHint() !== ""}>
            <Text
              testID="last-failure-hint"
              class="text-muted-foreground"
              style={{ fontSize: 10.5, lineHeight: 14 }}
            >
              {lastFailureHint()}
            </Text>
          </If>
        </View>
      </If>
      <StreamTable fill />
    </View>
  );
}

function SettingsPane(props: {
  selected: () => string;
  onSelect: (id: string) => void;
  onClose: () => void;
}) {
  const applyNote = signal("");
  const applyNoteErr = signal(false);
  const section = signal<SettingsSection>("routes");

  /// The draft's routes, replaced immutably so a signal's equality check sees
  /// a change. Every edit goes through here: one write path, one shape.
  ///
  /// A probe result describes the fields it dialled. Editing the kind, server,
  /// SNI, proxy or verification leaves the old result on screen as if it were
  /// about the new values, so those fields clear the stored probe. Only
  /// `enabled` is exempt: it does not change what a probe dials.
  function edit(index: number, patch: Partial<Route>): void {
    const routes = draftRoutes();
    const before = routes[index];
    if (!before) return;
    draftRoutes.set(
      routes.map((route, at) => (at === index ? { ...route, ...patch } : route)),
    );
    persistDraft();
    if (DIAL_FIELDS.some((field) => field in patch)) {
      const next = { ...routeProbes() };
      delete next[before.id];
      if (patch.id !== undefined) delete next[patch.id];
      routeProbes.set(next);
    }
  }

  /// Runs one 测试连接 for `route`, as the Go `testEditingRoute` does: the
  /// **draft's** fields, not the applied ones, because the user is asking
  /// "does this edit work". The promise's rejection is the kernel's message.
  function runProbe(route: Route): void {
    const id = route.id;
    routeProbes.set({ ...routeProbes(), [id]: { phase: "testing" } });
    void listener.probe(toSpec(route)).then(
      (report) => {
        routeProbes.set({
          ...routeProbes(),
          [id]: {
            phase: "ok",
            protocol: report.protocol,
            handshakeMs: report.handshakeMs,
            rttMs: report.rttMs,
            transport: report.transport,
            dcz2: report.dcz2,
          },
        });
      },
      (error: unknown) => {
        const message = error instanceof Error ? error.message : String(error);
        routeProbes.set({ ...routeProbes(), [id]: { phase: "failed", message } });
      },
    );
  }

  async function exportRoutesConfig(): Promise<void> {
    const payload = serializeRouteConfig(draftRoutes());
    try {
      const outcome = await Clipboard.writeText(payload);
      if (outcome === "failed") throw new Error("系统剪贴板不可用");
      applyNote.set("已复制配置");
      applyNoteErr.set(false);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      applyNote.set(`复制失败：${message}`);
      applyNoteErr.set(true);
    }
  }

  async function importRoutesConfig(): Promise<void> {
    try {
      const text = await Clipboard.readText();
      if (!text.trim()) throw new Error("剪贴板为空");
      const imported = parseRouteConfig(text);
      draftRoutes.set(imported);
      persistDraft();
      routeProbes.set({});
      applyNote.set(`已导入 ${imported.length} 条线路，点「立即应用」生效`);
      applyNoteErr.set(false);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      applyNote.set(`导入失败：${message}`);
      applyNoteErr.set(true);
    }
  }

  /// The real 立即应用: validate, replace the kernel's configuration, restart
  /// it, and report what happened.
  ///
  /// The draft is what is applied — not the rows, not the defaults — and the
  /// readback (`listener.activeRoutes`, `listener.listenAddress`) is what the
  /// panel prints afterwards. The dirty flag clears only when the apply
  /// succeeded, so a refused edit keeps its 「有改动尚未生效」 line and the
  /// user can fix it.
  ///
  /// # Why the call is wrapped
  ///
  /// `apply`'s `Result` becomes an **exception** across the bridge
  /// (`Err(String)` throws), not a returned value: a refused edit would
  /// otherwise escape the press handler and abort the frame. Catching it puts
  /// the kernel's own sentence in the notice, which is the Go
  /// `applyRoutes`'s `setNotice("线路配置有误，未应用：…")` — the same words,
  /// on the same line, with the draft still editable.
  function apply(): void {
    const routes = draftRoutes();
    let outcome: { applied: boolean; restarted: boolean; error: string };
    try {
      outcome = listener.apply(
        routes.map(toSpec),
        draftListen(),
        draftHistoryMb() * 1024 * 1024,
      );
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      applyNote.set(`配置有误，未应用：${message}`);
      applyNoteErr.set(true);
      refresh();
      return;
    }
    if (!outcome.applied) {
      applyNote.set(
        outcome.error !== ""
          ? `应用失败：${outcome.error}`
          : "应用失败：内核没有接受这份配置",
      );
      applyNoteErr.set(true);
      refresh();
      return;
    }
    appliedRoutes.set(appliedKey(routes));
    appliedListen.set(draftListen());
    appliedHistoryMb.set(draftHistoryMb());
    appliedRouteList.set(cloneRoutes(routes));
    configAppliedOnce = true;
    persistStoredConfig(routes, draftListen(), draftHistoryMb());
    applyNote.set(outcome.restarted ? "已应用新配置（隧道已重启）" : "已应用，下次启动生效");
    applyNoteErr.set(false);
    // The readback is read **now**, not on the next one-second poll: the row
    // under the button has to show the new configuration the press produced.
    refresh();
  }

  function discardAndClose(): void {
    // Discard only the draft: restore the configuration the kernel was last
    // applied with. Resetting to hard-coded defaults would silently make the
    // visible draft disagree with the running kernel after the user had
    // applied a custom configuration.
    draftRoutes.set(cloneRoutes(appliedRouteList()));
    draftListen.set(appliedListen());
    draftHistoryMb.set(appliedHistoryMb());
    persistDraft();
    routeProbes.set({});
    applyNote.set("");
    applyNoteErr.set(false);
    closeRouteEditor();
    props.onClose();
  }

  // `AppShell` (padded content mode) already owns the outer Scroll; a
  // second `flex: 1` Scroll inside an unbounded page column collapsed to zero
  // height under nsh 0.11, leaving the whole Settings page blank on macOS.
  // The floating canvas card is the page surface already, so the page draws
  // no card of its own: tabs split the sections and each tab owns its own
  // grouped rows.
  const tabBody = (id: SettingsSection) => (
    <If when={section() === id}>
      <View testID={`settings-section-${id}`} style={{ gap: 2 }}>
        <If when={id === "routes"}>
          {/* 监听地址: editable, but the kernel holds its socket — the row
              says 「需重启生效」 and the apply restarts when it runs. */}
          <SettingRow testID="setting-listen" label="监听地址">
            <Field
              testID="field-listen"
              label="监听地址"
              value={draftListen()}
              placeholder="127.0.0.1:18901"
              onChange={(value) => {
                draftListen.set(value);
                persistDraft();
              }}
              onSubmit={() => apply()}
            />
          </SettingRow>

          <SettingRow
            testID="setting-run"
            label="运行状态"
            value={`${running() ? "运行中" : "已停止"} · 已运行 ${duration(uptime())}`}
          />
          <SettingRow
            testID="setting-bound"
            label="实际监听"
            value={
              port() > 0
                ? boundAddress()
                : `未运行（下次启动用 ${draftListen()}）`
            }
          />
          <SettingRow testID="setting-active" label="内核配置">
            <Text
              class="text-foreground"
              style={{ flex: 1, fontSize: 11, fontVariant: ["tabular-nums"], numberOfLines: 3 }}
            >
              {activeRouteLine(kernelRoutes())}
            </Text>
          </SettingRow>
          <Divider style={{ marginVertical: 8 }} />

          {/* The route list: compact rows; field editing opens the dedicated
              `route-editor` SmallWindow. Each row reads its accessors inline,
              so draft changes re-render the row that owns them. */}
          <Each of={draftRoutes()} key="index">
            {(route, index) => (
              <RouteRow
                route={route}
                index={index}
                selected={props.selected}
                onSelect={props.onSelect}
                onEdit={edit}
                onEditOpen={(at) => openRouteEditor(at)}
                onProbe={runProbe}
                probe={() => routeProbes()[route().id] ?? { phase: "idle" as const }}
                onDelete={() => {
                  if (draftRoutes().length <= 1) {
                    applyNote.set("至少保留一条线路（没有线路就连不上了）");
                    applyNoteErr.set(true);
                    return;
                  }
                  draftRoutes.set(draftRoutes().filter((_, row) => row !== index()));
                  persistDraft();
                }}
              />
            )}
          </Each>
          <View class="flex-row" style={{ paddingVertical: 6, gap: 6, flexWrap: "wrap" }}>
            <GlassButton
              testID="add-route"
              label="添加线路"
              icon="plus"
              size="sm"
              variant="secondary"
              onPress={() => {
                draftRoutes.set([
                  ...draftRoutes(),
                  {
                    id: `线路${draftRoutes().length + 1}`,
                    kind: "direct",
                    server: "",
                    enabled: false,
                  },
                ]);
                persistDraft();
              }}
            />
            <GlassButton
              testID="export-config"
              label="复制配置"
              size="sm"
              variant="secondary"
              onPress={() => void exportRoutesConfig()}
            />
            <GlassButton
              testID="import-config"
              label="粘贴导入"
              size="sm"
              variant="secondary"
              onPress={() => void importRoutesConfig()}
            />
          </View>
        </If>

        <If when={id === "general"}>
          <SettingRow label="开机自启">
            {loginItemAvailable() === false ? (
              <Text class="text-muted-foreground" style={{ fontSize: 11, flex: 1 }}>
                当前平台不支持登录项
              </Text>
            ) : (
              <>
                <Toggle
                  testID="switch-launch-at-login"
                  label="开机自启"
                  checked={launchAtLogin()}
                  onChange={(checked) => {
                    launchAtLogin.set(checked);
                    if (!isAvailable) return;
                    const reread = (): void => {
                      void Application.launchAtLogin().then(
                        (on) => launchAtLogin.set(on),
                        () => {},
                      );
                    };
                    void Application.setLaunchAtLogin(checked).then(reread, reread);
                  }}
                />
              </>
            )}
          </SettingRow>
          <Divider style={{ marginVertical: 8 }} />
          <SettingRow label="保留期">
            <View class="flex-row items-center" style={{ flex: 1, gap: 6 }}>
              <Field
                testID="field-history-mb"
                label="保留期（MiB）"
                value={String(draftHistoryMb())}
                placeholder="64"
                onChange={(value) => {
                  const parsed = Number.parseInt(value, 10);
                  if (Number.isFinite(parsed) && parsed > 0) {
                    draftHistoryMb.set(parsed);
                    persistDraft();
                  }
                }}
              />
              <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
                MiB
              </Text>
            </View>
          </SettingRow>
          <Divider style={{ marginVertical: 8 }} />
          <SettingRow label="显示区间">
            <Choice
              testID="choice-chart-window"
              label="显示区间"
              value={chartWindow}
              items={CHART_WINDOWS.map((window) => ({
                value: window.value,
                title: window.title,
              }))}
              onChange={(value) => {
                chartWindow.set(value);
                void Storage.setItem(CHART_WINDOW_KEY, value).catch(() => {});
              }}
            />
          </SettingRow>
          <Divider style={{ marginVertical: 8 }} />
          <SettingRow label="托盘刷新">
            <Choice
              testID="choice-tray-refresh"
              label="托盘刷新"
              value={() => String(trayRefresh())}
              items={TRAY_REFRESH_OPTIONS.map((option) => ({
                value: option.value,
                title: option.title,
              }))}
              onChange={(value) => {
                trayRefresh.set(parseTrayRefreshMs(value));
                void Storage.setItem(TRAY_REFRESH_KEY, value).catch(() => {});
              }}
            />
          </SettingRow>
        </If>

        <If when={id === "update"}>
          <SettingRow testID="setting-update-version" label="版本信息">
            <Text
              testID="update-version"
              class="text-foreground"
              style={{ flex: 1, fontSize: 11.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
            >
              {updateVersionLine(updateStatus(), currentAppVersion())}
            </Text>
          </SettingRow>
          <Divider style={{ marginVertical: 8 }} />
          <SettingRow label="自动更新">
            <Toggle
              testID="switch-auto-update"
              label="自动更新"
              checked={updateSettings().checkOnLaunch}
              disabled={updaterPresent() !== true}
              onChange={(checked) => changeCheckOnLaunch(checked)}
            />
            <Text
              testID="note-auto-update"
              class="text-muted-foreground"
              style={{ flex: 1, fontSize: 10.5, lineHeight: 14 }}
            >
              {updaterPresent() === false ? "当前环境不支持自动更新" : ""}
            </Text>
          </SettingRow>
          <SettingRow label="更新镜像">
            <Choice
              testID="choice-update-line"
              label="更新镜像"
              value={() => updateSettings().line}
              items={[
                { value: "auto", title: "自动" },
                { value: "proxy", title: "gh-proxy 优先" },
                { value: "github", title: "GitHub 直连" },
              ]}
              disabled={updaterPresent() !== true}
              onChange={(value) => changeUpdateLine(value)}
            />
          </SettingRow>
          <SettingRow label="软件更新">
            <View class="flex-row items-center" style={{ gap: 8 }}>
              <View
                role="button"
                accessibilityLabel="检查更新"
                testID="check-update"
                class="rounded-(--radius-control) border border-glass-control-rim bg-glass-control px-3"
                style={{ paddingVertical: 4 }}
                hoverStyle={{ backgroundColor: token("hover") }}
                activeStyle={{ backgroundColor: token("selected") }}
                onPress={() => void runUpdateCheck()}
              >
                <Text class="text-foreground" style={{ fontSize: 11 }}>
                  {updateStatus().state === "checking" ? "检查中…" : "检查更新"}
                </Text>
              </View>
              <If when={updateStatus().updateAvailable && updateStatus().canInstall}>
                <View
                  role="button"
                  accessibilityLabel="下载并安装"
                  testID="apply-update"
                  class="rounded-(--radius-control) border border-glass-control-rim bg-glass-control px-3"
                  style={{ paddingVertical: 4 }}
                  hoverStyle={{ backgroundColor: token("hover") }}
                  activeStyle={{ backgroundColor: token("selected") }}
                  onPress={() => void applyUpdate()}
                >
                  <Text class="text-foreground" style={{ fontSize: 11 }}>
                    {updateStatus().state === "downloading"
                      ? `下载中 ${updateProgressPercent(updateStatus().progress)}%`
                      : updateStatus().state === "installing"
                        ? "安装中…"
                        : "下载并安装"}
                  </Text>
                </View>
              </If>
            </View>
            <Text
              testID="note-update"
              style={{
                flex: 1,
                fontSize: 10.5,
                lineHeight: 14,
                color: updateStatus().state === "error" ? token("danger") : token("muted-foreground"),
              }}
            >
              {updateStatus().state === "error"
                ? updateStatus().error
                : updateProgressText(updateStatus()) ||
                  updateVersionLine(updateStatus(), currentAppVersion())}
            </Text>
          </SettingRow>
        </If>

      </View>
    </If>
  );

  return (
    <Scroll
      testID="settings-page"
      style={{ flex: 1, minHeight: 0 }}
      contentStyle={{ paddingHorizontal: 16, paddingTop: 16, paddingBottom: 16, gap: 10 }}
    >
      <View class="flex-row items-center" style={{ gap: 10, flexWrap: "wrap" }}>
        <Tabs
          testID="settings-tabs"
          items={SETTINGS_TABS}
          value={section()}
          onChange={(id) => section.set(id as SettingsSection)}
          accessibilityLabel="设置分组"
        />
        <View class="flex-1" />
        {applyNote() ? (
          <Text
            testID="apply-note"
            style={{
              fontSize: 10.5,
              lineHeight: 14,
              color: applyNoteErr() ? token("danger") : token("success"),
            }}
          >
            {applyNote()}
          </Text>
        ) : null}
      </View>
      {tabBody("routes")}
      {tabBody("general")}
      {tabBody("update")}
      <Divider style={{ marginVertical: 4 }} />
      <View class="flex-row items-center" style={{ gap: 8, paddingBottom: 4 }}>
        <GlassButton
          testID="apply-settings"
          label={dirty() ? "有改动 · 立即应用" : "立即应用"}
          accessibilityLabel={dirty() ? "有改动尚未生效，立即应用" : "立即应用"}
          variant={dirty() ? "primary" : "secondary"}
          size="sm"
          disabled={!dirty()}
          style={
            dirty()
              ? {
                  backgroundColor: `color-mix(in oklab, ${token("warning")} 18%, transparent)`,
                  boxShadow: `inset 0 1px 0 color-mix(in oklab, ${token("warning")} 34%, transparent), inset 0 0 0 1px color-mix(in oklab, ${token("warning")} 30%, transparent)`,
                }
              : undefined
          }
          onPress={() => apply()}
        />
        <GlassButton
          testID="cancel-settings"
          label="取消"
          variant="secondary"
          size="sm"
          onPress={() => discardAndClose()}
        />
      </View>
    </Scroll>
  );
}

/// Whether the draft differs from the configuration the kernel was applied
/// with, as the Go `routesDirty` decides it: a comparison of two real
/// configurations, not a flag a button sets.
function dirty(): boolean {
  return (
    appliedKey(draftRoutes()) !== appliedRoutes() ||
    draftListen() !== appliedListen() ||
    draftHistoryMb() !== appliedHistoryMb()
  );
}

// ---------------------------------------------------------------------------
// 健康卡：成功 / 失败，粗颗粒度在卡面，细颗粒度在 hover
// ---------------------------------------------------------------------------

/// The health card's numbers, read from the four signals the panel already
/// keeps.
///
/// A function, not a `const`: calling it inside a JSX expression is an inline
/// read, so the card follows a new request the second `refresh()` writes the
/// counters — the same reason `routeMixChips(...)` is called inside `Each of`.
/// A hoisted `const totals = ...` would freeze the card at the frame it first
/// rendered, which is exactly the defect this file's notes warn about.
function healthNow(): HealthTotals {
  return healthTotals(requests(), completed(), failed(), records());
}

/// The health card: did the tunnel get the requests through, and if not, why.
///
/// # Why it is not one of the two charts
///
/// The maintainer's two charts answer 「省了多少」 (volume) and 「现在顺不顺」
/// (traffic + latency) — one question each, equal heights, and the ruling of
/// 2026-11-14 is that neither may take the leftover height. This card answers
/// a **third** question, 「有没有失败」, which neither chart can: a 502 that
/// came back *completed* draws a perfectly normal column upstairs, because the
/// volume chart plots what a request carried, not whether its answer was good.
/// So the card is a compact, non-`flex` row: it adds a question without
/// competing with the two charts' height contract, which is why the
/// equal-height test still has exactly two `flex: 1` cards.
///
/// # Its numbers, and where each comes from
///
/// ```text
/// 承载     listener.requestsStarted    one per request, failovers included
/// 成功     listener.requestsCompleted  complete responses; replay hits are inside
/// 失败     listener.requestsFailed     no complete response arrived
/// 连接 N…  Record::err on the ring      coarse cause, from the kernel's own text
/// ```
///
/// Both are **the run's** counters (they never decay; only a new app run starts
/// them at zero), which is what makes the card a statement about this app's
/// life rather than about the last 50 rows. The cause breakdown *is* about the
/// last 50, and `healthCausesLine` says so in words when that matters.
///
/// # Why a replay hit needs no special case
///
/// The maintainer's ruling: 「A 算成功，属于是重试之后成功」. A replay hit is a
/// complete response that arrived, so it is already `Completed` and already
/// inside 成功 — there is nothing to add to the headline. What the client now
/// *can* do is count them: `ResponseEncoding::Replay` gives every replayed
/// head a distinct encoding, `pipeline.rs` records it as `"replay"`, and the
/// native bridge forwards the string, so the tooltip reports the hits it saw
/// over the ring. It still does not pretend: a replay **reject** leaves no
/// marker on the wire, so that count stays unknown, and an empty ring reports
/// 未观测 rather than `0`.
///
/// # The zero state
///
/// A run with no request yet prints 还没有请求 and the sentence 「等第一个
/// 请求经过本地监听」: a card that has not started counting, not a card
/// reporting `0%` success. A run where nothing failed prints 全部到达 and
/// **omits** 失败 from the headline, so the field's appearance is the signal.
function HealthCard() {
  return (
    <View
      testID="card-health"
      class="flex-row items-center rounded-(--radius-card) border border-glass-edge bg-card"
      style={{ paddingVertical: 9, paddingHorizontal: 14, gap: 10 }}
    >
      {/* The dot is the state, in the same tones the request rows use (`Dot`):
          success while nothing failed, danger while something has, muted
          before any outcome — a grey dot is "not judged yet", never a green
          one for a run that has proven nothing.

          The tooltip hangs on this left group rather than on one number: the
          maintainer asked for fine detail on hover, and a reader who wants it
          should not have to hit a 7pt dot to get it. */}
      <View
        class="flex-row items-center"
        style={{ gap: 7 }}
        tooltip={<HealthTooltip />}
      >
        <Dot
          tone={failed() > 0 ? "bad" : completed() > 0 ? "ok" : "none"}
          size={7}
        />
        <Text class="text-foreground" style={{ fontSize: 11.5, fontWeight: 600 }}>
          健康
        </Text>
      </View>

      {/* The headline. `承载` is its own labelled figure because it is the
          denominator that makes 成功/失败 mean anything — and because
          `N + M` may be less than it while a request is in flight. */}
      <Text
        testID="health-headline"
        class="text-foreground"
        style={{ fontSize: 11.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {healthHeadline(healthNow())}
      </Text>
      <Text
        testID="health-carried"
        class="text-muted-foreground"
        style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
      >
        {`承载 ${grouped(healthNow().started)}`}
      </Text>

      <View class="flex-1" />

      {/* The coarse causes, or the healthy sentence. In the danger text
          colour only when there are failures to explain; 全部到达 stays
          muted, so a healthy card is quiet. */}
      <Text
        testID="health-causes"
        style={{
          fontSize: 10.5,
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
          color: failed() > 0 ? token("danger-text") : token("muted-foreground"),
        }}
      >
        {healthCausesLine(healthNow())}
      </Text>
    </View>
  );
}

/// The health card's tooltip: the fine detail the card's coarse line leaves out.
///
/// One line per fact, tabular figures, the popover material — the surface a
/// menu uses, so it reads as a tooltip and not as a second card.
///
/// # Why it reads the signals instead of taking a `HealthTotals` prop
///
/// `tooltip={<HealthTooltip/>}` is built once, when the card is: a prop would
/// freeze the bubble at the numbers the app had at mount (all zeros). So the
/// bubble computes `healthNow()` inside its own JSX, exactly as the card does,
/// and the reads stay inline.
///
/// The lines themselves come from `healthTooltipLines` (`ledger.ts`), where the
/// rules live (到达率 only with an outcome; replay counts unknown rather than
/// zero). This component only lays them out, so the tooltip and a pure test
/// assert the same strings.
function HealthTooltip() {
  return (
    <Tooltip
      placement="top"
      class="rounded-(--radius-control) border bg-popover px-3 py-2"
      style={{
        borderColor: token("popover-edge"),
        boxShadow: [{ x: 0, y: 10, blur: 26, color: token("glass-shade") }],
        maxWidth: 300,
      }}
    >
      <View style={{ gap: 2 }}>
        {/* `of` is a JSX expression, so the reads inside it are tracked: the
            bubble's lines follow the counters while it is open. */}
        <Each of={healthTooltipLines(healthNow())} key="index">
          {(line: () => string) => (
            <Text
              testID="health-tooltip-line"
              class="text-popover-foreground"
              style={{
                fontSize: 10.5,
                lineHeight: 15,
                fontVariant: ["tabular-nums"],
                numberOfLines: 2,
              }}
            >
              {line()}
            </Text>
          )}
        </Each>
      </View>
    </Tooltip>
  );
}

/// The full diagnosis behind a failed row's short text, shown on hover.
///
/// The row's error column is 56 points wide and one line high, so it prints
/// the observation only (`proxy CONNECT to … succeeded, but no TLS handshake
/// followed`). The paragraph that lists the possible causes and the order to
/// verify them is `RecordView.errHint`; a tooltip is where a reader asks for
/// it, and a tooltip that rewrote the text would be a second diagnosis. This
/// prints both parts verbatim.
function ErrorHint(props: { record: RecordView }) {
  return (
    <Tooltip
      placement="top"
      class="rounded-(--radius-control) border bg-popover px-3 py-2"
      style={{
        borderColor: token("popover-edge"),
        boxShadow: [{ x: 0, y: 10, blur: 26, color: token("glass-shade") }],
        maxWidth: 360,
      }}
    >
      <View style={{ gap: 3 }}>
        <Text
          testID="error-hint-line"
          class="text-popover-foreground"
          style={{ fontSize: 10.5, lineHeight: 15, numberOfLines: 3 }}
        >
          {props.record.err}
        </Text>
        {props.record.errHint ? (
          <Text
            testID="error-hint-long"
            class="text-popover-foreground"
            style={{ fontSize: 10.5, lineHeight: 15, numberOfLines: 14 }}
          >
            {props.record.errHint}
          </Text>
        ) : null}
      </View>
    </Tooltip>
  );
}

// ---------------------------------------------------------------------------
// 面板：Go 版 `panelPane` 的五行（`cmd/gui/view.go:338`）
// ---------------------------------------------------------------------------

/// The panel, in the Go `panelPane` order and with its height contract:
///
/// ```text
/// failureLine      启动失败一句话            （仅失败时出现）
/// routeMixStrip    上行分布                  （仅多线路时出现）
/// HealthCard       健康                      （定高一行，不吃剩余高度）
/// VolumeCard       卡 1 上行体积对比          （flex 1）
/// TrafficCard      卡 2 流量与延迟            （flex 1）
/// noticeLine       一次性操作反馈             （仅刚操作失败时出现）
/// ```
///
/// # Height: two equal cards, and a fixed row that leaves them alone
///
/// Both chart cards are `flex: 1`, the Go `Grow(1)` pair, and the maintainer's
/// ruling of 2026-11-14 is the whole reason (`view.go:347-354`):
///
/// > 上一版是「主图 grow + 副图定高 156」，实测 228 vs 154，双序列图信息更多
/// > 却矮 74px……两图各自回答一个问题……没有哪张该独占剩余空间。等高之后两图
/// > 柱底、刻度在同一屏直接对齐。
///
/// So the panel is **not** scrolled: the two cards take the window's remaining
/// height and grow together when the window grows. That is why the panel tab
/// uses a plain `View` (the Go `ui.Column(c).Grow(1)`) rather than the `Scroll`
/// the settings tab uses — a scrolling panel would let one card's bottom sit
/// below the fold while the other's fills the viewport, which is exactly the
/// asymmetry the maintainer's note rejects.
///
/// `HealthCard` is a **fixed-height** row above that pair, not a third
/// `flex: 1`: the two charts' ruling is about *them*, and a third card asking
/// for a share would change their 228-vs-154 relationship into 228-vs-154-vs-
/// something. A one-line card costs both plots the same ~34pt and leaves them
/// equal, which is what the equal-height test measures.
function Panel() {
  return (
    <View
      testID="panel"
      style={{
        flex: 1,
        minHeight: 0,
        paddingHorizontal: 16,
        paddingTop: 16,
        paddingBottom: 14,
        gap: 10,
      }}
    >
      {/* `If` (a global, like `Each`) renders nothing at all when the
          condition is false — not an empty row. That matters here: the panel
          is a `gap: 10` column, so a mounted-but-empty wrapper would still
          buy a 10pt gap between the two cards. `when` is a JSX attribute, so
          each condition is tracked and the row appears/disappears with its
          fact. */}
      <If when={!running() && lastError() !== ""}>
        <FailureLine />
      </If>
      <If when={routeMixChips(records(), Date.now(), windowMs()) !== null}>
        <RouteMixStrip />
      </If>
      <HealthCard />
      <VolumeCard />
      <TrafficCard />
      <If when={notice() !== "" && Date.now() - noticeAt() <= NOTICE_MS}>
        <NoticeLine />
      </If>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

/// The window: title bar (brand, tabs, address chip, power), the two tabs, the
/// footer.
///
/// The three regions are the Go `view()`'s (`view.go:41`) and the content of
/// each is the Go one's too:
///
/// ```text
/// titleBar   品牌标 + 应用名 + [面板｜设置] + 地址徽标 + 启停开关
/// 面板       两张图（等高、吃满剩余高度）
/// 设置       分组表单（连接 / 通用 / 更新）
/// footer     运行态 · 传输 · 实时带宽 …… 请求数 · 版本号
/// ```
/// Redraws and publishes the tray.
///
/// `Tray.set` always receives the same SVG asset as its icon so NSH's loader
/// does not re-fit a new image into its 18 pt square on every tick. The
/// self-drawn PNG is installed directly by `TrayNative.applyBitmap`, which
/// also marks the NSImage as a macOS template so AppKit tints the whole
/// bitmap white or black to match the menu bar.
async function setTrayBitmap(
  facts: TrayFacts,
  handlers: Parameters<typeof trayMenu>[1],
): Promise<void> {
  const menu = trayMenu(facts, handlers);
  const tooltip = trayTooltip(facts);
  Tray.set({
    icon: trayIcon,
    tooltip,
    menu,
    onClick: handlers.open,
  });

  const model = trayBitmapModel(facts);
  try {
    const canvas = new OffscreenCanvas(model.width, model.height);
    const context = canvas.getContext("2d");
    drawTrayBitmap(context, model, trayIcon);
    const blob = await canvas.convertToBlob({ type: "image/png", scale: 2 });
    const png = new Uint8Array(await blob.arrayBuffer());
    TrayNative.applyBitmap(model.width, model.height, png);
  } catch {
    // Headless test runs and non-desktop hosts cannot render an offscreen
    // canvas. The panel still works; there is simply no tray bitmap to show.
  }
}

/// One-time install maintenance for packaged builds.
///
/// Old launchers installed the GUI under a versioned cache path
/// (`.../rs/<version>/gui`); the NSH updater then updates that path in place,
/// so the versioned location survived every upgrade. On launch, a packaged
/// build outside the fixed OS path copies itself to the fixed path, registers
/// the OS application, and restarts from there once this process exits. A
/// build already at the fixed path refreshes its registration and removes
/// stale versioned copies. Development/test runs (`nsh run`/`nsh test`) have
/// `appInfo().development === true` and never touch the filesystem.
let installMaintenanceDone = false;
function ensureFixedInstall(): void {
  if (installMaintenanceDone) return;
  installMaintenanceDone = true;
  try {
    if (appInfo().development) return;
    if (InstallNative.needsMigration()) {
      let relaunched = false;
      try {
        relaunched = InstallNative.migrateAndRelaunch();
      } catch (error) {
        showNotice(
          `迁移到系统应用目录失败：${error instanceof Error ? error.message : String(error)}`,
          true,
        );
        return;
      }
      if (relaunched) Application.quit();
      return;
    }
    InstallNative.maintain();
  } catch {
    // Registration is best-effort: never keep the app from starting.
  }
}

function App() {
  ensureFixedInstall();
  const tab = signal<ShellPage>("panel");
  // The settings tab edits one route, so selection lives here: the route rows
  // in 设置 and the settings pane must name the same route. The default is the
  // draft's first id rather than a constant, because a route can be renamed —
  // and `selected` is only a highlight, never what the kernel runs.
  const selected = signal<string>(draftRoutes()[0]?.id ?? "");
  // The clock the footer's uptime and the notice's expiry both read. One
  // interval drives everything the screen shows as "live": the bridge facts
  // (`refresh`), the rate baseline, and this stamp.
  //
  // Note the reads below are inline (`port()`, `running()`), never hoisted
  // into a `const`: that hoist is exactly what froze the screen before.
  const updated = signal(Date.now());
  effect(() => {
    const timer = setInterval(() => {
      refresh();
      updated.set(Date.now());
    }, 1000);
    return () => clearInterval(timer);
  });
  // The tray repaint clock. It is separate from the panel's one-second poll
  // so the settings' 托盘刷新 interval really controls the menu bar bitmap
  // without changing how often the window's own facts update.
  const trayTick = signal(Date.now());
  effect(() => {
    const period = trayRefresh();
    const timer = setInterval(() => trayTick.set(Date.now()), period);
    return () => clearInterval(timer);
  });
  // One background update check per launch when the pref is on; the updater
  // adapter is only read once the packaged metadata settled.
  effect(() => {
    maybeAutoCheckUpdate();
  });

  // ---------------------------------------------------------------------
  // The menu bar (the tray)
  // ---------------------------------------------------------------------

  // Whether the panel's window is open. **Controlled** (`<Window open>`), not
  // left to the component's own default: with `quitMode: "explicit"` the user
  // can close the window and keep the menu bar's icon, and this signal is
  // then the only thing that can open it again. A closed window leaves
  // `Window.get("main")` null — its ref goes with it — so `show()` alone
  // cannot bring it back; setting this to true is what re-creates it.
  const windowOpen = signal(true);

  /// Shows and focuses the panel's window — the tray's left click and its
  /// 打开面板 row, and the macOS `reopen` event (a Dock or Finder click while
  /// no window is open, which is a real state once the quit mode is
  /// `explicit`).
  ///
  /// Two paths, because a closed window is a different thing from a hidden
  /// one: an open window is `show()`+`focus()`ed through its ref (restoring it
  /// from the Dock), while a closed one is re-created by setting `windowOpen`
  /// — `Window.get` returns null once the ref is gone, which is exactly when
  /// the signal matters.
  function openPanel(): void {
    if (!windowOpen()) {
      windowOpen.set(true);
      return;
    }
    const main = Window.get("main");
    if (main === null) return;
    main.show();
    main.focus();
  }

  /// Stops the kernel if it runs, starts it if it does not — the title bar's
  /// power button and the tray's 停止/启动 row, one implementation.
  ///
  /// `refresh()` and `updated.set` run immediately after: the button used to
  /// update them by hand, and a tray press deserves the same immediate
  /// feedback rather than waiting up to a second for the poll.
  function toggleKernel(): void {
    if (listener.running) listener.stop();
    else listener.start();
    refresh();
    updated.set(Date.now());
    trayTick.set(Date.now());
  }

  // Whether the system opens the app at login, as the system last said. Read
  // once at start (and again after the user flips it), never polled: the
  // system's own settings window is the truth, and asking every second would
  // be a login-item read per second for a value nobody changed.
  //
  // It starts `false` and is corrected asynchronously. That is honest: on
  // macOS the first read can resolve `false` while the user waits for Login
  // Items approval (`launchAtLogin()`'s own note), so the menu shows an
  // unchecked box until the system says otherwise, rather than promising a
  // setting this app has not read.
  //
  // The signal is **module-level** (`launchAtLogin`, above): the settings
  // tab's 开机自启 switch and the tray's checkbox must show one system fact,
  // and two signals would let them disagree after one write.
  effect(() => {
    if (!isAvailable) return;
    let live = true;
    void Application.launchAtLogin().then(
      (on) => {
        if (!live) return;
        launchAtLogin.set(on);
        loginItemAvailable.set(true);
      },
      () => {
        // Not an error to show: a view that cannot launch at login simply has
        // no login item, which is what the unchecked box says. The settings
        // row says so in words rather than showing a switch that does nothing.
        if (live) loginItemAvailable.set(false);
      },
    );
    return () => {
      live = false;
    };
  });

  // Closing the last window must not quit the app: the icon in the menu bar
  // is the app while no window is open. `explicit` is what says so — the
  // default `platform` quits on Windows and Linux — and this app has one
  // lifecycle on all three.
  //
  // Its own effect, not a line in the tray's: that one runs every second, and
  // a setting that never changes deserves one call. (The docs' ordering is
  // what makes it safe: the quit mode is decided when the window closes, and
  // effects have run long before a user can press a close button.)
  effect(() => {
    if (!isAvailable) return;
    Application.setQuitMode("explicit");
  });

  // The tray itself. An `effect` is what makes the tray follow the data:
  // `trayTick()` is the only tracked read, so the bitmap and menu repaint at
  // the configured 托盘刷新 interval while the panel keeps its own clock.
  //
  // The menu bar's template image is self-drawn with `OffscreenCanvas` and
  // installed by `TrayNative.applyBitmap`. The macOS helper marks it as a
  // template (system-tinted white or black) and restores the fixed 112 × 22
  // status item frame after NSH's 18 pt icon loader has run.
  effect(() => {
    if (!isAvailable) return;
    trayTick();

    const facts: TrayFacts = untracked(() => ({
      running: running(),
      failed: !running() && lastError() !== "",
      port: port(),
      uptime: uptime(),
      upRaw: runUpRaw(),
      upWire: runUpWire(),
      downRaw: runDownRaw(),
      downWire: runDownWire(),
      upPerSecond: upRate(),
      downPerSecond: downRate(),
      records: records(),
      launchAtLogin: launchAtLogin(),
    }));

    const handlers = {
      open: openPanel,
      toggle: toggleKernel,
      setLaunchAtLogin: (enabled: boolean) => {
        // Optimistic, then re-read: the checkbox follows the write at once
        // (no second of a stale mark), and the system's answer replaces it
        // as soon as it comes — including when the write was refused
        // (`ERR_ACCESS_DENIED`, a login item the user must approve).
        const reread = (): void => {
          void Application.launchAtLogin().then(launchAtLogin.set, () => {});
        };
        launchAtLogin.set(enabled);
        void Application.setLaunchAtLogin(enabled).then(reread, reread);
      },
      quit: () => Application.quit(),
    };

    void setTrayBitmap(facts, handlers);
  });

  // The OS asking the app to show itself: a Dock or Finder click, or a later
  // launch, while no window is open. With `quitMode: "explicit"` that state
  // is reachable (close the window, keep the icon in the menu bar), so this
  // listener is what makes the traffic lights meaningful again. Registered
  // in an `effect` so it goes with the component, and `openPanel` is the
  // same path the tray's click takes.
  effect(() => {
    if (!isAvailable) return;
    const offReopen = Application.on("reopen", () => openPanel());
    // With nsh.json `singleInstance`, Windows/Linux hand a later launch to
    // this process; show the panel so the second launch behaves like opening
    // the app instead of silently starting a second listener.
    const offSecond = Application.on("secondInstance", () => openPanel());
    return () => {
      offReopen();
      offSecond();
    };
  });

  // The Windows desktop window is the opaque, framed Mica path; everywhere
  // else the nsh.json launch defaults (transparent window, hidden title bar)
  // apply. Kept identical to the Solid Glass demo: on Windows the native
  // caption controls only render when the window is opaque, and Mica paints
  // behind the whole client area so the shell draws only its 40% token wash
  // (no per-view host blur).
  const windowsMica = platform.desktop && platform.os === "windows" && platform.idiom !== "terminal";

  // The node editor's `SmallWindow` (bottom variant) rides a compact separate
  // window. The nsh.json window defaults apply to the first window only, so
  // the secondary window spells out the same material as the main window:
  // transparent on macOS, opaque Mica on Windows.
  const editorWindow = smallWindowWindow({
    variant: "bottom",
    windowBackdrop: windowsMica ? "window" : undefined,
  });

  return (
    <>
      {/* Transparent window + the system's own material behind the content is
          what actually puts the wallpaper through the cards on macOS; Windows
          overrides the launch defaults with an opaque Mica window instead. */}
      <Window
        id="main"
        open={windowOpen()}
        onOpenChange={(event) => windowOpen.set(event.open)}
        defaultSize={{ width: 1040, height: 900 }}
        minSize={{ width: 720, height: 560 }}
        titleBar={{ style: "hidden", height: 44 }}
        transparent={windowsMica ? false : undefined}
        backdrop={windowsMica ? "window" : undefined}
      >
        {/* The Glass Shell + Floating Canvas from the Solid Glass layer
            (`AppShell`): one full-window chrome layer (top bar + rail) and one
            floating content card inset 12 pt, carrying the page scroll and the
            status dock. The rail carries the two destinations, the toolbar
            carries the address chip and the power switch, and the status dock
            is the footer's facts. */}
        <AppShell
          floatingCanvas
          contentMode="fill"
          windowBackdrop={platform.os === "windows" ? "window" : undefined}
          items={SHELL_ITEMS}
          activeId={tab()}
          onNavigate={(id) =>
            tab.set(id === "settings" || id === "requests" ? id : "panel")
          }
          brand={{ name: "reply9842", logo: <BrandMark size={24} testID="brand-mark" /> }}
          // The panel is a dark, measurement-first screen (the Go panel's
          // material); a light/dark toggle in the chrome would offer an
          // appearance this app has never shipped or tested.
          appearanceToggle={false}
          headerActions={
            <View class="flex-row items-center" style={{ gap: 8 }}>
              <HostChip />
              <GlassIconButton
                testID="kernel-toggle"
                icon={running() ? "square" : "play"}
                accessibilityLabel={running() ? "停止" : "启动"}
                tooltip={running() ? "停止本地隧道" : "启动本地隧道"}
                variant={running() ? "secondary" : "primary"}
                size="sm"
                onPress={toggleKernel}
              />
            </View>
          }
          statusLeft={<Footer bare />}
        >
          {/* The shell's fill mode hands the page the whole card height, while
              the 34 pt status dock and its 16 pt fade are an absolute overlay
              at the bottom. Reserve that band here so no page's last row (the
              request stream in particular) renders underneath the dock. */}
          <View
            testID="app-pages"
            style={{ flex: 1, minHeight: 0, paddingBottom: DOCK_HEIGHT + DOCK_RAMP_HEIGHT }}
          >
            <If when={tab() === "panel"}>
              <Panel />
            </If>
            <If when={tab() === "requests"}>
              <RequestsPage />
            </If>
            <If when={tab() === "settings"}>
              <SettingsPane selected={selected} onSelect={selected.set} onClose={() => tab.set("panel")} />
            </If>
          </View>
        </AppShell>
      </Window>
      {/* The route/node editor: `SmallWindow` (`bottom` variant: opaque face
          inset 4 pt + exposed bottom action band) in its own compact window.
          It edits a local copy; 保存 commits it into the settings draft. */}
      <Window
        id="route-editor"
        kind="dialog"
        parent="main"
        modal
        open={routeEditorOpen()}
        onOpenChange={(event) => {
          if (!event.open) closeRouteEditor();
        }}
        defaultSize={{ width: 460, height: 660 }}
        minSize={{ width: 400, height: 480 }}
        title="编辑线路"
        transparent={windowsMica ? false : true}
        backdrop={windowsMica ? "window" : undefined}
        {...editorWindow}
      >
        <RouteEditor
          index={() => routeEditorIndex() ?? 0}
          route={() => routeEditorDraft() ?? defaultRoutes()[0]!}
          probe={routeEditorProbe}
          windowBackdrop={windowsMica ? "window" : undefined}
          onEdit={editRouteEditor}
          onProbe={probeRouteEditor}
          onCancel={closeRouteEditor}
          onSave={saveRouteEditor}
        />
      </Window>
    </>
  );
}

// The panel is a dark instrument: the Go panel's material, and the only
// appearance this app has designed and tested. `nsh.json` already asks for
// dark, but the shell follows `colorScheme()`, which starts from the
// system — on a light Mac the chrome came up light around dark chart cards.
setColorScheme("dark");
mount(App);
