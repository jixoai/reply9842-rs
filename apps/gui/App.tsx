import {
  Clipboard,
  effect,
  mount,
  Scroll,
  signal,
  Text,
  token,
  View,
  Canvas,
} from "nsh";
import type { CanvasRenderingContext2D } from "nsh";
import { Application, Tray, Window, isAvailable } from "nsh/desktop";
import { Tab, Tabs } from "nsh/base";
import { Listener } from "reply9842-native";
import trayIcon from "./assets/tray.svg";
import { trayMenu, trayTitleRuns, trayTooltip, type TrayFacts } from "./tray";
import {
  axisTicks,
  axisTickYs,
  bucketSeries,
  clockOf,
  deltaRate,
  duration,
  emptyChartNote,
  emptyTrafficNote,
  encodingTone,
  formatBytes,
  formatMs,
  latencyHasGaps,
  latencyPeakLabel,
  latencyReadings,
  overheadBytes,
  pairText,
  rateLabel,
  routeMixChips,
  rowVerdict,
  shortPath,
  timeAxisTicks,
  trafficGeometry,
  trafficLatencySummary,
  trafficPeak,
  trafficSummary,
  transportLabel,
  volumeGeometry,
  volumePeak,
  volumeSummaryLines,
  type LatencyPoint,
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
/// the Owner's words were 「做好 mygo 版本的 UX 复刻」 — the layout is the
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
///  * **the request stream** → the settings tab's 请求流 group: it is real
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
  kind: "direct" | "proxy" | "relay";
  server: string;
  /// TLS SNI when it differs from `server`'s host. The loopback tunnel needs
  /// this: the socket is `127.0.0.1:28445` but the certificate is issued to
  /// `magpie.aiweb.xin`, and the kernel's default SNI would be `127.0.0.1`.
  serverName?: string;
  /// A proxy route's HTTP `CONNECT` proxy; `server` stays the tunnel's
  /// authority.
  proxy?: string;
  /// Skip certificate verification. Only the SSH-tunnel deployment needs it.
  insecure?: boolean;
  enabled: boolean;
  /// When `enabled` is false, why — shown in 高级 so a disabled route is a
  /// stated fact rather than a silence.
  disabledWhy?: string;
};

/// The routes the kernel runs, as configuration (not as a choice to make).
///
/// Only one is enabled: `本地隧道(Rust)` is the route that was **measured
/// working**. The other two are real endpoints the Owner's Go client uses,
/// kept **disabled and labelled** rather than deleted, so a reader comparing
/// the two GUIs sees why this one does not dial them:
///
///  * `Go 28443` — the Go server negotiates `reply9842/1`,`/2` and this client
///    uses `/3`; measured: `No ALPN negotiated`.
///  * `Clash` — reaches the same tunnel through a proxy the app cannot promise
///    is running.
///
/// `RoutePolicy::new` keeps only enabled routes, and `Config::normalize`
/// rejects a list with none, so exactly one enabled route is both valid and
/// sufficient. That is why the route picker is not on the main screen: a
/// system with one usable route must not ask the user to choose one on every
/// launch.
const ROUTES: Route[] = [
  {
    id: "本地隧道(Rust)",
    kind: "direct",
    server: "127.0.0.1:28445",
    serverName: "magpie.aiweb.xin",
    enabled: true,
  },
  {
    id: "Go 28443",
    kind: "direct",
    server: "118.26.39.57:28443",
    enabled: false,
    disabledWhy: "Go 服务端只支持 reply9842/1、/2，本客户端用 /3，握手必失败",
  },
  {
    id: "Clash",
    kind: "proxy",
    server: "127.0.0.1:28445",
    serverName: "magpie.aiweb.xin",
    proxy: "http://127.0.0.1:17890",
    enabled: false,
    disabledWhy: "走同一个隧道，多一层代理；需要 Clash 在 17890 上运行时才启用",
  },
];

/// The port this app listens on, fixed so a client can be pointed at it once.
///
/// `18900` is the Owner's `r9842` CLI client and `18899` the Go GUI's; this is
/// the next free number. It is passed to the kernel rather than left to the
/// OS, so the address in the title bar's chip stays the same across a power
/// press.
const LISTEN_PORT = 18901;

/// A route's configuration in the native module's shape.
///
/// The keys are **camelCase** (`serverName`, not `server_name`): the
/// `JsObject` derive names every field as JS spells it. An earlier version
/// wrote Rust's spelling, the field was silently absent, the kernel defaulted
/// the SNI to the loopback host and every request failed its TLS handshake —
/// a `502` from a route that looked correctly configured.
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
export const listener = new Listener(ROUTES.map(toSpec), LISTEN_PORT);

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
/// failure is not "the socket was never bound".
const lastFailure = signal("");
/// Whether the running listener is on an ephemeral port because `18901` was
/// taken. The status line says so; a client pointed at `18901` would reach
/// the other instance.
const portFallback = signal(false);

/// The counting facts, one signal each.
///
/// `requests`/`failed` are true zeros from the start (a counter that has seen
/// nothing has counted nothing). `runUpRaw`/`runUpWire` are the two byte ends
/// of the run, read by the title bar's chip and the footer's rate; the
/// **saving** they imply is printed by the first chart's summary lines
/// (`ledger.ts`), so no second number on this screen can disagree with it.
const requests = signal(0);
const failed = signal(0);
const runUpRaw = signal(0);
const runUpWire = signal(0);
/// Cumulative **tunnel** bytes each way, for the footer's live rate.
///
/// Two cumulative counters, differenced once a second (`deltaRate`): the Go
/// panel's `sampleStats` does exactly this, and a rate is only honest as a
/// slope of cumulative bytes — never as an average over a bounded record ring.
const runDownWire = signal(0);
/// The previous sample of those two counters, and when it was taken.
/// Module scope like the counters: a baseline is app state, not a row's.
let rateBaseUp = 0;
let rateBaseDown = 0;
let rateBaseAt = 0;
const upRate = signal<number | null>(null);
const downRate = signal<number | null>(null);
/// The recent requests, newest first, as `ledger.ts` reads them.
const records = signal<RecordView[]>([]);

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
  const nextFallback = listener.portFallback;
  if (portFallback() !== nextFallback) portFallback.set(nextFallback);

  const nextStarted = listener.requestsStarted;
  if (requests() !== nextStarted) requests.set(nextStarted);
  const nextFailed = listener.requestsFailed;
  if (failed() !== nextFailed) failed.set(nextFailed);
  const nextRaw = listener.upRaw;
  if (runUpRaw() !== nextRaw) runUpRaw.set(nextRaw);
  const nextWire = listener.upWire;
  if (runUpWire() !== nextWire) runUpWire.set(nextWire);
  const nextDownWire = listener.downWire;
  if (runDownWire() !== nextDownWire) runDownWire.set(nextDownWire);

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
}

// Seed from the client the module started, so the first frame is already
// truthful rather than showing empty fields for a second.
refresh();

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

/// The icon button the reference app repeats: a rounded square on glass.
function IconButton(props: {
  glyph: string;
  label: string;
  onPress?: () => void;
  primary?: boolean;
  size?: number;
}) {
  const size = props.size ?? 30;
  return (
    <View
      onPress={props.onPress}
      role="button"
      accessibilityLabel={props.label}
      class={
        props.primary
          ? "items-center justify-center rounded-(--radius-control) bg-primary"
          : "items-center justify-center rounded-(--radius-control) border border-glass-control-rim bg-glass-control"
      }
      style={{ width: size, height: size }}
      hoverStyle={{ backgroundColor: token("hover") }}
      activeStyle={{ backgroundColor: token("selected") }}
    >
      <Text
        class={props.primary ? "text-primary-foreground" : "text-foreground"}
        style={{ fontSize: 12 }}
      >
        {props.glyph}
      </Text>
    </View>
  );
}

/// Segmented pill tabs: a sunken track with the selected segment lifted.
///
/// `Tabs` owns the behaviour (roles, arrow keys, the indicator); only the look
/// lives here.
function Segmented(props: {
  items: { id: string; label: string }[];
  selected: () => string;
  onSelect: (id: string) => void;
  label: string;
}) {
  return (
    <View
      class="rounded-(--radius-pill)"
      style={{
        padding: 2,
        backgroundColor: token("muted"),
        borderWidth: 1,
        borderColor: token("border"),
      }}
    >
      <Tabs
        orientation="horizontal"
        accessibilityLabel={props.label}
        class="flex-row"
        indicatorStyle={{
          top: 2,
          bottom: 2,
          borderRadius: 999,
          backgroundColor: token("selected"),
        }}
      >
        {props.items.map((item) => (
          <Tab
            selected={props.selected() === item.id}
            onPress={() => props.onSelect(item.id)}
            style={{ paddingHorizontal: 11, paddingVertical: 4 }}
          >
            <Text
              class={props.selected() === item.id ? "text-foreground" : "text-muted-foreground"}
              style={{ fontSize: 11.5, fontWeight: props.selected() === item.id ? 600 : 400 }}
            >
              {item.label}
            </Text>
          </Tab>
        ))}
      </Tabs>
    </View>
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
      <Each of={routeMixChips(records(), Date.now()) ?? []} key="index">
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
// Owner 的决定：「沿用 mygo 版本的设计。双图表。」Go 版的 `panelPane`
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
/// The Owner's first clarity complaint was "有柱子但不知道每根代表哪段时间、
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
/// printed at the bottom of this card, and the Go panel — which the Owner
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
/// `flex: 1` — the Go `Grow(1)`, and the Owner's ruling behind it
/// (`view.go:347-354`): both cards answer one question each, so neither gets
/// the leftover height. The plot fills what the card is given, and the two
/// summary lines are always printed (an empty card prints its note in the
/// plot's place and the retention line below it), so both plots stay the same
/// height and their baselines land on the same y.
function VolumeCard() {
  // One instant, one bucketing: the header, the bars and the caption must
  // describe the same hour. Reading `Date.now()` in three places would let a
  // frame straddle a slot boundary and disagree with itself.
  return (
    <Card testID="card-volume" style={{ flex: 1 }}>
      {(() => {
        const now = Date.now();
        const buckets = bucketSeries(records(), now);
        // A column exists where a slot carried plaintext volume — the same
        // predicate `bucketsWithVolume` used, inlined because this card no
        // longer imports it for one call.
        const bars = buckets.filter((bucket) => bucket.upRaw > 0).length > 0;
        const lines = volumeSummaryLines(buckets, records(), now);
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
              每格 2 分钟 · 柱高 = 该时段上行明文体积（字节）· 绿=省下 蓝=实发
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
                  {emptyChartNote(buckets, records(), now)}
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
        const buckets = bucketSeries(records(), now);
        const columns = buckets.filter(
          (bucket) => bucket.upWire + bucket.downWire > 0,
        ).length;
        const gaps = latencyHasGaps(buckets);
        const total = trafficSummary(buckets);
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
                每格 2 分钟 · 柱高 = 隧道流量（上行+下行）· 琥珀线=平均延迟（毫秒，独立刻度）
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
                  {emptyTrafficNote(records(), now)}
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

/// `http://127.0.0.1:18901`, normalised from a wildcard bind.
///
/// The Go `localURL` (`main.go:859`): a client that has to be pointed at a
/// URL should be handed a dialable one, and `0.0.0.0` is not. Not running →
/// the requested port, because the address is where the client *will* reach
/// this app once the switch is on, and an empty chip mid-restart would read
/// as "no address".
function localUrl(): string {
  const bound = port();
  return `http://127.0.0.1:${bound > 0 ? bound : LISTEN_PORT}`;
}

/// The address chip: what a client points at, one press to copy it.
///
/// The Go `hostChip` (`view.go:212`) contract, kept:
///
/// ```text
/// 默认   地址（等宽数字）+ 复制图标
/// 悬停   底色抬亮一档（整块都是可点区域）
/// 点击   复制完整 URL，文字变「已复制」、图标变对勾，1.6 秒后复原
/// ```
///
/// The scheme is hidden and only the host:port is printed (Go does the same):
/// the chip sits in a 48pt bar next to the tabs, and a full URL there would
/// eat the space the port needs — but the **copy** carries the full URL, so
/// pasting it into a client works.
///
/// The icon is drawn as a glyph rather than an asset: this app has no SVG
/// pipeline, and `⧉`/`✓` are the two the Go panel's `iconCopy`/`iconCheck`
/// draw. A toast is not used for failure — the Go panel's `noticeLine` is,
/// and that is where a clipboard refusal goes (`showNotice`).
function HostChip() {
  const flash = copied() && Date.now() - copiedAt < COPIED_MS;
  const text = flash ? "已复制" : `127.0.0.1:${port() > 0 ? port() : LISTEN_PORT}`;
  return (
    <View
      testID="host-chip"
      role="button"
      accessibilityLabel="复制地址"
      class="flex-row items-center rounded-(--radius-control) border border-glass-edge bg-panel"
      style={{ height: 22, paddingHorizontal: 7, gap: 5 }}
      hoverStyle={{ backgroundColor: token("hover") }}
      activeStyle={{ backgroundColor: token("selected") }}
      onPress={() => {
        void Clipboard.writeText(localUrl()).then(
          (result) => {
            if (result === "failed") {
              showNotice("复制地址失败：系统剪贴板拒绝写入", true);
              return;
            }
            copiedAt = Date.now();
            copied.set(true);
          },
          () => showNotice("复制地址失败：系统剪贴板拒绝写入", true),
        );
      }}
    >
      <Text
        class={flash ? "text-foreground" : "text-muted-foreground"}
        style={{
          fontSize: 10,
          fontFamily: token("font-mono"),
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
        }}
      >
        {text}
      </Text>
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 10, color: flash ? token("success") : undefined }}
      >
        {flash ? "✓" : "⧉"}
      </Text>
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
function Footer() {
  return (
    <View
      class="flex-row items-center border-t"
      style={{ height: 32, paddingHorizontal: 16, gap: 4, borderTopColor: token("header-border") }}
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
        class="text-muted-foreground"
        style={{ fontSize: 9.5, fontFamily: token("font-mono"), marginLeft: 8 }}
      >
        v0.1.0
      </Text>
    </View>
  );
}

// ---------------------------------------------------------------------------
// ③ 最近请求流 — the evidence
// ---------------------------------------------------------------------------

/// One request: `时间 · 路径 · 原始 → 线上 · 变化 · 耗时 · 编码`.
///
/// # The three kinds of row, and why the difference is visible
///
///  * **命中** (`dcz2`, a base reused): `103,883 B → 1,801 B` and `57.7×` in
///    the success colour. This is the case the tunnel exists for.
///  * **未命中** (`zstd`, compressed without a base): the same shape with a
///    smaller ratio (`2.7×`) in the warning colour — a real but modest win,
///    visibly different from a hit.
///  * **膨胀** (`identity` and a small body): `72 B → 338 B` with `+266 B` in
///    the danger colour. The frame header cost more than the body, and the
///    row says so in the direction it happened — never "省下 -266 B".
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
      <View style={{ width: 6 }}>
        <Dot tone={tone} size={6} />
      </View>
      <Text
        class="text-muted-foreground"
        style={{ width: 62, fontSize: 10.5, fontVariant: ["tabular-nums"] }}
      >
        {clockOf(record.timeMs)}
      </Text>
      <Text
        class="text-foreground"
        style={{
          width: 118,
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
        style={{ width: 150, fontSize: 11.5, fontVariant: ["tabular-nums"] }}
      >
        {record.upRaw > 0 || record.upWire > 0 ? pairText(record.upRaw, record.upWire) : "—"}
      </Text>
      <Text
        style={{
          width: 62,
          fontSize: 11.5,
          fontWeight: 600,
          textAlign: "right",
          fontVariant: ["tabular-nums"],
          color: verdictColor,
        }}
      >
        {verdict}
      </Text>
      <Text
        class="text-muted-foreground"
        style={{
          width: 56,
          fontSize: 10.5,
          textAlign: "right",
          fontVariant: ["tabular-nums"],
          numberOfLines: 1,
        }}
      >
        {record.ok ? formatMs(record.msTotal) : record.err || "失败"}
      </Text>
      <EncodingBadge encoding={record.requestEncoding} />
      {/* The response encoding is a second fact, shown only when it is not
          identity: a column of `identity` would be noise, and this screen is
          about the upload. */}
      {record.responseEncoding && record.responseEncoding !== "identity" ? (
        <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
          ↓{record.responseEncoding}
        </Text>
      ) : null}
    </View>
  );
}

/// The request stream, as the 请求流 group of the settings card.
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
function StreamTable() {
  return (
    <View testID="stream-table">
      <View class="flex-row items-center" style={{ marginBottom: 6 }}>
        <Text class="text-foreground" style={{ fontSize: 11.5, fontWeight: 600 }}>
          最近请求流
        </Text>
        <View class="flex-1" />
        <Caption>{records().length > 0 ? `最近 ${records().length} 条` : "尚无请求"}</Caption>
      </View>

      {/* Column names, once, so the row shape is readable without guessing. */}
      <View class="flex-row items-center" style={{ gap: 8, paddingBottom: 5 }}>
        <View style={{ width: 6 }} />
        <Text class="text-muted-foreground" style={{ width: 62, fontSize: 10 }}>
          时间
        </Text>
        <Text class="text-muted-foreground" style={{ width: 118, fontSize: 10 }}>
          路径
        </Text>
        <Text class="text-muted-foreground" style={{ width: 150, fontSize: 10 }}>
          原始 → 线上
        </Text>
        <Text class="text-muted-foreground" style={{ width: 62, fontSize: 10, textAlign: "right" }}>
          变化
        </Text>
        <Text class="text-muted-foreground" style={{ width: 56, fontSize: 10, textAlign: "right" }}>
          耗时
        </Text>
        <Text class="text-muted-foreground" style={{ width: 44, fontSize: 10 }}>
          编码
        </Text>
      </View>
      <Divider />

      {records().length === 0 ? (
        <View style={{ paddingVertical: 18, gap: 4 }}>
          <Text class="text-muted-foreground" style={{ fontSize: 12.5 }}>
            还没有请求经过隧道
          </Text>
          <Text class="text-muted-foreground" style={{ fontSize: 11, lineHeight: 15 }}>
            每一条都会显示原始字节、线上字节和它实际用的编码
          </Text>
        </View>
      ) : (
        <Scroll style={{ maxHeight: 320, marginTop: 2 }} contentStyle={{ gap: 0 }}>
          {records().map((record, index) => (
            <View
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

      {/* The legend, in the colours the rows use. Without it "dcz2" and a
          green dot are vocabulary the reader must already own; with it the
          screen teaches its own three cases. */}
      <Divider style={{ marginTop: 10 }} />
      <View class="flex-row items-center" style={{ marginTop: 8, gap: 12, flexWrap: "wrap" }}>
        <View class="flex-row items-center" style={{ gap: 5 }}>
          <Dot tone="hit" size={6} />
          <Caption>dcz2 命中 · 复用基线</Caption>
        </View>
        <View class="flex-row items-center" style={{ gap: 5 }}>
          <Dot tone="miss" size={6} />
          <Caption>zstd 未命中 · 无基线</Caption>
        </View>
        <View class="flex-row items-center" style={{ gap: 5 }}>
          <Dot tone="plain" size={6} />
          <Caption>identity · 帧头可能变大</Caption>
        </View>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 设置：Go 版的分组表单（连接 / 请求流）
// ---------------------------------------------------------------------------
//
// Go 的 `settingsPane`（`view.go:1414`）是**一张卡、几组分**，不是每项一张卡：
//
//   连接    监听地址 / 线路
//   其他    开机自启 / 日志保留 / 显示区间 / 自动更新 / 更新镜像 / 软件更新
//
// 「分组靠组标题 + 组间加高留白，不靠第二张卡」——Go 的注释解释了理由：两张卡
// 各自的圆角、内边距与卡间距会吃掉约 40px，正好把最后一行顶出可视区；而组标题
// 只是一行 11px 文字。这里照做，分组是：
//
//   连接      监听地址（只读事实）/ 线路（点一行选中它）/ 立即应用
//   请求流    最近请求流（原来在主屏的那张卡，见下）
//   诊断      内核与失败原因（原来是「高级」卡的内容）
//
// # 为什么请求流搬到这里
//
// Go 版**没有**请求流。它是本版自己加的证据表（一行一条请求、两端的字节、
// 比值、编码）。删掉它就是丢信息，所以它搬进设置页而不是消失：这是「诊断」
// 类内容，Go 版把诊断都放在设置页（`routesSection`、保留期、更新行）。
// 主屏因此只剩 Owner 要求的两张图，与 Go 版一致。
//
// 「展开高级」不再需要：线路表就在「连接」组里，一眼看得见；它只有三行。

/// A settings group's title: 11px, semibold, one line, with the Go `groupTitle`
/// spacing (a first group gets less room above).
function GroupTitle(props: { text: string; first?: boolean }) {
  return (
    <Text
      class="text-foreground"
      style={{
        fontSize: 11,
        fontWeight: 600,
        letterSpacing: 0.8,
        lineHeight: 15,
        paddingTop: props.first ? 4 : 14,
        paddingBottom: 4,
      }}
    >
      {props.text}
    </Text>
  );
}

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

/// `直连 / 代理 / 中转`, the three kinds the Go GUI configures.
function kindLabel(kind: Route["kind"]): string {
  if (kind === "proxy") return "代理";
  if (kind === "relay") return "中转";
  return "直连";
}

/// A settings row: a fixed-width label, then a value (or control) that fills.
///
/// The Go `configField`/`timeRow` shape (`view.go:1561`): the label column is
/// 84pt so every row's value starts on one x — which is what makes a group of
/// rows read as a table rather than as a paragraph.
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

/// The settings tab: one card, grouped the way the Go `settingsPane` groups.
///
/// Every value here is a real reading of the running configuration, never a
/// placeholder: the bound address, each configured route with its counters and
/// the reason a disabled route is disabled, the kernel's own last failure, and
/// the request stream. Nothing is editable in this build except the two
/// actions the Go panel also offers — 立即应用 (restart with the same
/// configuration) and 取消 (back to the panel).
function SettingsPane(props: {
  selected: () => string;
  onSelect: (id: string) => void;
  onClose: () => void;
}) {
  return (
    <Scroll class="flex-1" contentStyle={{ paddingHorizontal: 16, paddingBottom: 16 }}>
      <Card>
        <GroupTitle text="连接" first />
        <SettingRow
          testID="setting-listen"
          label="监听地址"
          value={`${host() || "127.0.0.1"}:${port() > 0 ? port() : LISTEN_PORT}`}
        />
        {/* The fallback is stated, not hidden: a client pointed at 18901 would
            reach the other instance. Nothing is printed when the requested port
            is the bound one — that healthy case needs no explanation. */}
        {portFallback() ? (
          <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, paddingBottom: 4 }}>
            {LISTEN_PORT} 已被占用，本实例在临时端口；指向上面这个地址才对。
          </Text>
        ) : null}
        <SettingRow
          label="运行状态"
          value={`${running() ? "运行中" : "已停止"} · 已运行 ${duration(uptime())}`}
        />
        <Divider style={{ marginVertical: 4 }} />

        {/* The route table: the Go `routesSection` (`routes_pane.go:29`), as
            rows in the 连接 group. A press selects the route the 立即应用
            button will restart with; the counters are the kernel's own. */}
        {ROUTES.map((route) => (
          <View
            testID={`route-${route.id}`}
            onPress={() => props.onSelect(route.id)}
            role="button"
            accessibilityLabel={`${route.id} 详情`}
            style={{
              backgroundColor: props.selected() === route.id ? token("panel") : "transparent",
              borderRadius: 8,
              paddingVertical: 6,
              paddingHorizontal: 8,
              gap: 3,
            }}
            hoverStyle={{ backgroundColor: token("hover") }}
          >
            <View class="flex-row items-center" style={{ gap: 8 }}>
              <Dot tone={route.enabled ? "ok" : "none"} size={6} />
              <Text class="text-card-foreground" style={{ fontSize: 12.5, fontWeight: 600 }}>
                {route.id}
              </Text>
              <Tag text={route.enabled ? kindLabel(route.kind) : "已停用"} />
              <View class="flex-1" />
              {/* Per-route counters, read by the id the kernel tags its
                  events with. Attempt-level: a failover counts one attempt
                  on each route it tried. */}
              <Text
                class="text-muted-foreground"
                style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], numberOfLines: 1 }}
              >
                {listener.routeCarried(route.id)} 承载 · {listener.routeCompleted(route.id)} 成功 ·{" "}
                {listener.routeFailed(route.id)} 失败
              </Text>
            </View>
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], marginLeft: 14 }}
            >
              {route.server}
              {route.serverName ? ` · SNI ${route.serverName}` : ""}
              {route.proxy ? ` · 代理 ${route.proxy}` : ""}
            </Text>
            {route.disabledWhy ? (
              <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, marginLeft: 14 }}>
                未启用：{route.disabledWhy}
              </Text>
            ) : null}
          </View>
        ))}

        <Divider style={{ marginVertical: 4 }} />

        {/* The routes are this build's configuration, not editable fields, so
            "applying" can only mean the one thing that really happens: the
            client is restarted, re-reading the configuration and rebinding
            the same port. */}
        <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, paddingBottom: 6 }}>
          「立即应用」会重启客户端并按上方配置重新监听；线路列表不是本界面的可编辑字段。
        </Text>
        <View class="flex-row" style={{ gap: 8, paddingBottom: 4 }}>
          <View
            role="button"
            accessibilityLabel="立即应用"
            class="rounded-(--radius-control) bg-primary px-4"
            style={{ paddingVertical: 7 }}
            activeStyle={{ backgroundColor: token("selected") }}
            onPress={() => {
              // Stop and start in one press: the kernel runs on its own
              // thread, so this blocks only for the rebind.
              listener.stop();
              listener.start();
              refresh();
            }}
          >
            <Text class="text-primary-foreground" style={{ fontSize: 12, fontWeight: 600 }}>
              立即应用
            </Text>
          </View>
          <View
            role="button"
            accessibilityLabel="取消"
            class="rounded-(--radius-control) border border-glass-control-rim bg-glass-control px-4"
            style={{ paddingVertical: 7 }}
            hoverStyle={{ backgroundColor: token("hover") }}
            onPress={() => props.onClose()}
          >
            <Text class="text-foreground" style={{ fontSize: 12 }}>
              取消
            </Text>
          </View>
        </View>

        <GroupTitle text="诊断" />
        {/* The two failures this panel can show: a start that failed and a
            request that 502'd both used to leave the screen looking healthy.
            Start failures first (they explain an absent port); a request
            failure is not a start failure, so it has its own line. */}
        {lastError() ? (
          <Text style={{ fontSize: 10.5, lineHeight: 14, color: token("danger"), paddingBottom: 3 }}>
            启动失败 {failures()} 次 · {lastError()}
          </Text>
        ) : null}
        {lastFailure() ? (
          <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, paddingBottom: 3 }}>
            最近失败：{lastFailure()}
          </Text>
        ) : null}
        <Text
          class="text-muted-foreground"
          style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], lineHeight: 14 }}
        >
          明文 {formatBytes(runUpRaw())} → 隧道 {formatBytes(runUpWire())} · 下行隧道{" "}
          {formatBytes(runDownWire())}
        </Text>
        <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14 }}>
          请求体增量编码（dcz2）常开；下行 zstd 关闭，本界面只讲上行
        </Text>

        <GroupTitle text="请求流" />
        <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, paddingBottom: 6 }}>
          这一区是证据表：一行一条请求，两端字节、比值与它实际用的编码。Go 版面板没有这张表，
          它在主屏会让两张图变成它的脚注，所以搬到这里。
        </Text>
        <StreamTable />
      </Card>
    </Scroll>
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
/// VolumeCard       卡 1 上行体积对比          （flex 1）
/// TrafficCard      卡 2 流量与延迟            （flex 1）
/// noticeLine       一次性操作反馈             （仅刚操作失败时出现）
/// ```
///
/// # Height: two equal cards
///
/// Both cards are `flex: 1`, the Go `Grow(1)` pair, and the Owner's ruling of
/// 2026-11-14 is the whole reason (`view.go:347-354`):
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
/// asymmetry the Owner's note rejects.
function Panel() {
  return (
    <View
      testID="panel"
      style={{ flex: 1, paddingHorizontal: 16, paddingTop: 16, paddingBottom: 14, gap: 10 }}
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
      <If when={routeMixChips(records(), Date.now()) !== null}>
        <RouteMixStrip />
      </If>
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
/// 设置       分组表单（连接 / 诊断 / 请求流）
/// footer     运行态 · 传输 · 实时带宽 …… 请求数 · 版本号
/// ```
function App() {
  const tab = signal<"panel" | "settings">("panel");
  // The settings tab edits one route, so selection lives here: the route rows
  // in 设置 and the settings pane must name the same route.
  const selected = signal<string>(ROUTES[0].id);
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
  const launchAtLogin = signal(false);
  effect(() => {
    if (!isAvailable) return;
    let live = true;
    void Application.launchAtLogin().then(
      (on) => {
        if (live) launchAtLogin.set(on);
      },
      () => {
        // Not an error to show: a view that cannot launch at login simply has
        // no login item, which is what the unchecked box says.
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

  // The tray itself. An `effect` is what makes the title follow the data:
  // the API reads the signals this callback reads, so a new `port()`, `upRaw()`
  // or `running()` re-runs it and re-sets the tray — no timer of our own.
  //
  // The reads below are inline for the same reason the panel's are: a
  // `const facts = ...` built once would freeze at the first frame.
  effect(() => {
    if (!isAvailable) return;

    const facts: TrayFacts = {
      running: running(),
      failed: !running() && lastError() !== "",
      port: port(),
      uptime: uptime(),
      upRaw: runUpRaw(),
      upWire: runUpWire(),
      upPerSecond: upRate(),
      records: records(),
      launchAtLogin: launchAtLogin(),
    };

    Tray.set({
      icon: trayIcon,
      tooltip: trayTooltip(facts),
      title: trayTitleRuns(facts),
      menu: trayMenu(facts, {
        open: openPanel,
        toggle: toggleKernel,
        setLaunchAtLogin: (enabled) => {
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
      }),
      // Left click opens the window: the macOS habit, and the one that makes
      // the icon useful without a second gesture.
      onClick: openPanel,
    });
  });

  // The OS asking the app to show itself: a Dock or Finder click, or a later
  // launch, while no window is open. With `quitMode: "explicit"` that state
  // is reachable (close the window, keep the icon in the menu bar), so this
  // listener is what makes the traffic lights meaningful again. Registered
  // in an `effect` so it goes with the component, and `openPanel` is the
  // same path the tray's click takes.
  effect(() => {
    if (!isAvailable) return;
    return Application.on("reopen", () => openPanel());
  });

  return (
    // Transparent window + the system's own material behind the content is
    // what actually puts the wallpaper through the cards.
    <Window
      id="main"
      open={windowOpen()}
      onOpenChange={(event) => windowOpen.set(event.open)}
      defaultSize={{ width: 860, height: 900 }}
      minSize={{ width: 640, height: 560 }}
      titleBar={{ style: "hidden", height: 46 }}
      transparent
      backdrop="window"
    >
      <View
        class="flex-1"
        style={{ position: "relative", backgroundColor: token("background") }}
        macos={{
          backdrop: { material: "underWindowBackground", blending: "behindWindow" },
        }}
      >
        {/* Title bar, the Go `titleBar` (`view.go:128`): brand, the tab strip,
            then the address chip and the run switch on the right. No system
            frame, so this row is the drag handle; the traffic lights sit in
            the 46 points the hidden title bar reserves. */}
        <View
          class="flex-row items-center border-b"
          desktop={{ windowDrag: true }}
          style={{
            height: 46,
            // 78 = the 16pt content inset the Go `titleBar` uses plus the 62pt
            // the hidden title bar reserves for the traffic lights. With 62
            // alone the green light landed on the brand's first glyph.
            paddingLeft: 78,
            paddingRight: 14,
            borderBottomColor: token("header-border"),
            gap: 8,
          }}
        >
          <Text class="text-foreground" style={{ fontSize: 12.5, fontWeight: 600 }}>
            reply9842
          </Text>

          <View class="flex-1" />

          <Segmented
            items={[
              { id: "panel", label: "面板" },
              { id: "settings", label: "设置" },
            ]}
            selected={tab}
            onSelect={(id) => tab.set(id as "panel" | "settings")}
            label="视图切换"
          />
          {/* The Go `hostChip` (`view.go:212`) sits beside the tabs, and the
              `runToggle` (`view.go:277`) to its right — the same order, so a
              reader comparing the two GUIs finds the same three controls in
              the same corner. */}
          <HostChip />
          <IconButton
            glyph={running() ? "■" : "▶"}
            label={running() ? "停止" : "启动"}
            primary={running()}
            size={26}
            onPress={toggleKernel}
          />
        </View>

        {tab() === "panel" ? (
          <Panel />
        ) : (
          <SettingsPane selected={selected} onSelect={selected.set} onClose={() => tab.set("panel")} />
        )}

        <Footer />
      </View>
    </Window>
  );
}

mount(App);
