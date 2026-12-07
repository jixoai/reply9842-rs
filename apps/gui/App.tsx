import { effect, mount, Scroll, signal, Text, token, View, Canvas } from "nsh";
import type { CanvasRenderingContext2D } from "nsh";
import { Window } from "nsh/desktop";
import { Tab, Tabs } from "nsh/base";
import { Listener } from "reply9842-native";
import {
  axisTicks,
  axisTickYs,
  bucketsWithVolume,
  bucketLatencyMs,
  bucketSeries,
  clockOf,
  emptyChartNote,
  emptyTrafficNote,
  encodingTone,
  formatBytes,
  formatMs,
  formatRate,
  grouped,
  latencyHasGaps,
  latencyPeakLabel,
  latencyReadings,
  NO_TOTALS,
  overheadBytes,
  pairText,
  perMinute,
  plotY,
  ratioText,
  rowVerdict,
  savedShare,
  savingsHeadline,
  shortPath,
  timeAxisTicks,
  trafficBarSegments,
  trafficGeometry,
  trafficLatencySummary,
  trafficPeak,
  trafficSummary,
  volumeBarSegments,
  volumeGeometry,
  volumePeak,
  volumeSummaryWithPeak,
  type LatencyPoint,
  type RecordView,
  type TimeTick,
  type Totals,
  type TrafficColumn,
  type VolumeBucket,
  type VolumeColumn,
  type VolumeGeometry,
} from "./ledger";

/// # What this screen is about
///
/// One question, one answer, at the top: **how many bytes did the tunnel save
/// on the way out?** The attention budget goes, in order, to
///
///   1. 省下的字节 — the headline, in KB/MB/GB, at three time scales;
///   2. 现在还通吗 — one line: state, rate, uptime, port;
///   3. 最近请求流 — the evidence: one row per request, with both byte ends,
///      the ratio it achieved and the encoding that achieved it.
///
/// It used to open on three route chips, a health percentage, a 1 MB latency
/// ranking, a quality matrix and a route list — five cards of infrastructure
/// for a system with one usable route, in which `up_raw`, `up_wire` and
/// `delta_reused_bytes` (the fields that describe what this product *does*)
/// were read exactly zero times. The Owner's words: "一个资深软件工程师都用
/// 不明白，太乱了". That screen answered "which route is healthy"; this one
/// answers "what did the compression buy me".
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
/// OS, so the address in the status line stays the same across a power press.
const LISTEN_PORT = 18901;

/// The three time scales the headline offers, in the order shown.
///
///  * `run` — every request since the app started (the kernel's running
///    totals);
///  * `hour` — the last hour, summed from the record ring's own timestamps;
///  * `last` — the single most recent request (one `Record`, not a sum).
type Scale = "run" | "hour" | "last";
const SCALES: { id: Scale; label: string }[] = [
  { id: "run", label: "本次运行" },
  { id: "hour", label: "最近一小时" },
  { id: "last", label: "最近一条请求" },
];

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
/// of the run; the headline's saving is their difference, computed in
/// `ledger.ts` so the stream and the hero cannot disagree.
const requests = signal(0);
const completed = signal(0);
const failed = signal(0);
const runUpRaw = signal(0);
const runUpWire = signal(0);
const hourRequests = signal(0);
const hourUpRaw = signal(0);
const hourUpWire = signal(0);
/// The recent requests, newest first, as `ledger.ts` reads them.
const records = signal<RecordView[]>([]);

/// Where 高级 is open or collapsed, and which route it highlights. Collapsed by
/// default: the route table and the socket diagnostics are for the person
/// debugging the tunnel, not for the person reading whether it saved anything.
const advanced = signal(false);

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
  const nextCompleted = listener.requestsCompleted;
  if (completed() !== nextCompleted) completed.set(nextCompleted);
  const nextFailed = listener.requestsFailed;
  if (failed() !== nextFailed) failed.set(nextFailed);
  const nextRaw = listener.upRaw;
  if (runUpRaw() !== nextRaw) runUpRaw.set(nextRaw);
  const nextWire = listener.upWire;
  if (runUpWire() !== nextWire) runUpWire.set(nextWire);

  const nextHour = listener.lastHour;
  if (hourRequests() !== nextHour.requests) hourRequests.set(nextHour.requests);
  if (hourUpRaw() !== nextHour.upRaw) hourUpRaw.set(nextHour.upRaw);
  if (hourUpWire() !== nextHour.upWire) hourUpWire.set(nextHour.upWire);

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
function Card(props: { children?: unknown; style?: Record<string, unknown> }) {
  return (
    <View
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

/// The headline figure's number and unit: value large, unit small on the same
/// baseline. `tabular-nums` is not decoration — without it the digits change
/// width as the value updates and the whole card twitches.
function BigNumber(props: { value: string; unit?: string; size?: number }) {
  const size = props.size ?? 30;
  return (
    <View class="flex-row items-baseline" style={{ gap: 5 }}>
      <Text
        class="text-foreground"
        style={{
          fontSize: size,
          fontWeight: 600,
          letterSpacing: -0.6,
          lineHeight: size * 1.12,
          fontVariant: ["tabular-nums"],
        }}
      >
        {props.value}
      </Text>
      {props.unit ? (
        <Text
          class="text-muted-foreground"
          style={{ fontSize: Math.round(size * 0.4), lineHeight: size * 1.12 }}
        >
          {props.unit}
        </Text>
      ) : null}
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
// ① 省下的字节 — the hero
// ---------------------------------------------------------------------------

/// Splits a byte count into the figure and the unit the hero prints apart:
/// `1.7` + `MB`, `100` + `KB`, `266` + `B`.
///
/// `formatBytes` is the single source of both: the hero's unit cannot drift
/// from the stream's because it is the same function's answer cut in two.
function heroParts(bytes: number): { value: string; unit: string } {
  const text = formatBytes(bytes);
  const match = text.match(/^([\d.,]+) (B|KB|MB|GB)$/);
  if (match === null) return { value: text, unit: "" };
  return { value: match[1], unit: match[2] };
}

/// The headline card: **the whole point of the screen**.
///
/// ```text
/// 省下的字节                        本次运行 | 最近一小时 | 最近一条请求
/// 省下 1.7 MB                       减少 86%
/// 320,559 B → 45,493 B              3 条请求
/// ```
///
/// # What is a hero, and what is a caption
///
/// The byte count is the largest thing on the screen, and a percentage is
/// only a caption beside it. That ordering is deliberate: the Owner's unit is
/// bytes, and "减少 86%" can look impressive while the absolute saving is
/// trivial. The exact pair (`320,559 B → 45,493 B`) sits under the rounded
/// figure as the evidence for it — exact, unrounded, and the two numbers the
/// tunnel really moved.
///
/// # The scales, and what each one can honestly say
///
///  * `本次运行` — the kernel's running totals since this listener started.
///    Unbounded and never decaying.
///  * `最近一小时` — summed from the record ring (50 entries) by each request's
///    own start stamp. Bounded by the ring, which the card states: a client
///    busier than 50 requests an hour reports the 50 it kept.
///  * `最近一条请求` — one `Record`. A single request cannot also be averaged,
///    so the card says `1 条请求` and gives its own pair.
///
/// Before any request the card says so in words, not with a `0 B` hero: a
/// zero would claim the tunnel saved nothing when it has not yet carried
/// anything.
function SavedCard(props: { scale: () => Scale; onScale: (id: string) => void }) {
  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 10 }}>
        <Caption strong>省下的字节</Caption>
        <View class="flex-1" />
        <Segmented
          items={SCALES as { id: string; label: string }[]}
          selected={props.scale}
          onSelect={props.onScale}
          label="时间尺度"
        />
      </View>

      {(() => {
        const scale = props.scale();
        const all = records();
        const recent = all.length > 0 ? all[0] : null;
        // The three scales as totals, one shape, so the hero prints any of
        // them without a second branch.
        const totals: Totals =
          scale === "hour"
            ? { requests: hourRequests(), upRaw: hourUpRaw(), upWire: hourUpWire() }
            : scale === "last"
              ? recent === null || !recent.ok
                ? NO_TOTALS
                : { requests: 1, upRaw: recent.upRaw, upWire: recent.upWire }
              : // `completed`, not `requests`: the bytes only ever come from
                // requests that finished, so the count beside them must too.
                // A 502 counted here would make "3 条已完成请求" a lie on a
                // window whose bytes describe two.
                { requests: completed(), upRaw: runUpRaw(), upWire: runUpWire() };

        const headline = savingsHeadline(totals);
        // Nothing carried in this window: no hero, and a line that says what
        // the card is waiting for rather than a zero.
        if (headline === null) {
          return (
            <View style={{ paddingVertical: 10, gap: 4 }}>
              <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
                这个窗口里还没有请求
              </Text>
              <Text class="text-muted-foreground" style={{ fontSize: 11, lineHeight: 15 }}>
                {scale === "hour"
                  ? "最近一小时没有已完成请求；切到「本次运行」看整段运行"
                  : scale === "last"
                    ? "还没有已完成的请求；成功后这里会显示那一条的明文与隧道字节"
                    : `把客户端指向 127.0.0.1:${port() || LISTEN_PORT}，这张卡就会开始记录省下的字节`}
              </Text>
            </View>
          );
        }

        const saved = totals.upRaw - totals.upWire;
        const parts = heroParts(saved > 0 ? saved : -saved);
        const share = savedShare(totals);
        const ratio = ratioText(totals.upRaw, totals.upWire);
        const positive = saved > 0;
        return (
          <View style={{ gap: 6 }}>
            <View class="flex-row items-baseline" style={{ gap: 6 }}>
              {/* The hero's unit split: `1.7` + `MB`, both from
                  `formatBytes`, so the hero and the stream cannot disagree. */}
              <Text
                class={positive ? "text-foreground" : "text-muted-foreground"}
                style={{
                  fontSize: 54,
                  fontWeight: 600,
                  letterSpacing: -1.4,
                  lineHeight: 60,
                  fontVariant: ["tabular-nums"],
                }}
              >
                {positive ? parts.value : `+${parts.value}`}
              </Text>
              <Text
                class={positive ? "text-foreground" : "text-muted-foreground"}
                style={{ fontSize: 22, fontWeight: 500, lineHeight: 60 }}
              >
                {parts.unit}
              </Text>
              <Text class="text-muted-foreground" style={{ fontSize: 12, marginLeft: 4 }}>
                {positive ? "省下" : saved < 0 ? "多花" : "分文未省"}
              </Text>
              {share ? (
                <Text class="text-muted-foreground" style={{ fontSize: 12, marginLeft: 2 }}>
                  · {share}
                </Text>
              ) : null}
              {ratio && positive ? (
                <Text
                  class="text-muted-foreground"
                  style={{ fontSize: 12, marginLeft: 2, fontVariant: ["tabular-nums"] }}
                >
                  · {ratio}
                </Text>
              ) : null}
            </View>

            {/* The exact pair, unrounded: the evidence under the headline,
                built by the same `pairText` the stream's rows use. */}
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 12.5, fontVariant: ["tabular-nums"], letterSpacing: 0.1 }}
            >
              {pairText(totals.upRaw, totals.upWire)} · {totals.requests} 条已完成请求
            </Text>
          </View>
        );
      })()}

      {/* The honesty line: what the figure counts, and (for the hour) that the
          window is bounded by the ring rather than only by the clock. */}
      <Divider style={{ marginTop: 12 }} />
      <View style={{ marginTop: 8 }}>
        <Caption>
          {props.scale() === "run"
            ? "请求体明文 → 隧道字节 · 只计已完成请求，失败请求不计入字节"
            : props.scale() === "hour"
              ? "最近一小时 · 由最近 50 条记录的时间戳汇总，最多 50 条"
              : "最近一条已完成请求 · 该条的明文与隧道字节"}
        </Caption>
      </View>
    </Card>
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
function ChartCaption(props: { children?: unknown; testID?: string }) {
  return (
    <Text
      testID={props.testID}
      class="text-muted-foreground"
      style={{ fontSize: 11, lineHeight: 15, letterSpacing: 0.1, marginBottom: 6 }}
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
/// # What it answers
///
/// The hero above gives one number for the whole window. This card gives the
/// **shape** of that number: which two minutes carried traffic, and how much
/// of each column the tunnel avoided. The green share of a column *is* the
/// saving on that slot.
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
function VolumeCard() {
  // One instant, one bucketing: the header, the bars and the caption must
  // describe the same hour. Reading `Date.now()` in three places would let a
  // frame straddle a slot boundary and disagree with itself.
  return (
    <Card>
      {(() => {
        const now = Date.now();
        const buckets = bucketSeries(records(), now);
        const bars = bucketsWithVolume(buckets).length > 0;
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
                <Text
                  class="text-muted-foreground"
                  style={{
                    fontSize: 10.5,
                    marginTop: 4,
                    fontVariant: ["tabular-nums"],
                    letterSpacing: 0.1,
                  }}
                >
                  {volumeSummaryWithPeak(buckets, records(), now)}
                </Text>
              </>
            ) : (
              <View
                testID="volume-empty"
                style={{ minHeight: 132, alignItems: "center", justifyContent: "center" }}
              >
                <Text class="text-muted-foreground" style={{ fontSize: 11.5 }}>
                  {emptyChartNote(buckets, records(), now)}
                </Text>
              </View>
            )}
          </>
        );
      })()}
    </Card>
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
function VolumePlot(props: { buckets: VolumeBucket[] }) {
  const plotHeight = 128;
  const buckets = props.buckets;

  return (
    <View class="flex-row" style={{ gap: PLOT_GAP }}>
      {/* The three byte labels, top / half / 0, positioned at the plot's own
          scale: a label placed by layout cannot land on the scale's y. */}
      <ByteAxis ticks={axisTicks(volumePeak(buckets))} plotHeight={plotHeight} />

      <View style={{ flex: 1, height: plotHeight }}>
        <Canvas
          style={{ flex: 1 }}
          draw={(cx, size) => {
            const geometry = volumeGeometry(buckets, size.width, size.height);
            paintVolume(cx, size.width, size.height, geometry);
          }}
        />
      </View>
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
function ByteAxis(props: { ticks: string[]; plotHeight: number }) {
  // The three tick y's come from the shared frame math (`axisTickYs`), the
  // same `plotY` the canvas uses: a label placed by flex layout would land on
  // a layout y, not on the scale's y.
  const ys = axisTickYs(props.plotHeight);
  return (
    <View
      style={{ width: PLOT_AXIS_WIDTH, height: props.plotHeight, position: "relative" }}
    >
      <Each of={props.ticks} key="index">
        {(label: () => string, index: () => number) => (
          <Text
            class="text-muted-foreground"
            style={{
              position: "absolute",
              top: ys[index()] - 7,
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
/// latency peak inside the plot's top right corner — because a line's height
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
    <Card>
      {(() => {
        const now = Date.now();
        const buckets = bucketSeries(records(), now);
        const columns = buckets.filter(
          (bucket) => bucket.upWire + bucket.downWire > 0,
        ).length;
        const gaps = latencyHasGaps(buckets);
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

            <ChartCaption testID="caption-traffic">
              每格 2 分钟 · 柱高 = 隧道流量（上行+下行）· 琥珀线=平均延迟（毫秒，独立刻度）
            </ChartCaption>

            {columns > 0 ? (
              <>
                <TrafficPlot buckets={buckets} />
                <TimeAxis buckets={buckets} testID="axis-traffic" />
                <Text
                  class="text-muted-foreground"
                  style={{
                    fontSize: 10.5,
                    marginTop: 4,
                    fontVariant: ["tabular-nums"],
                    letterSpacing: 0.1,
                  }}
                >
                  {trafficSummary(buckets)}
                </Text>
                <Text
                  class="text-muted-foreground"
                  style={{
                    fontSize: 10.5,
                    marginTop: 2,
                    fontVariant: ["tabular-nums"],
                    letterSpacing: 0.1,
                  }}
                >
                  {trafficLatencySummary(buckets, gaps)}
                </Text>
              </>
            ) : (
              <View
                testID="traffic-empty"
                style={{ minHeight: 132, alignItems: "center", justifyContent: "center" }}
              >
                <Text class="text-muted-foreground" style={{ fontSize: 11.5 }}>
                  {emptyTrafficNote(records(), now)}
                </Text>
              </View>
            )}
          </>
        );
      })()}
    </Card>
  );
}

/// The traffic plot: the byte ticks in a gutter, one Canvas for the columns,
/// the latency halo and the latency line, and the latency scale printed above
/// that Canvas.
///
/// The latency label is a `View`, not canvas text: it must be readable to
/// `nsh test` and to accessibility, and it is a layout fact (top right of the
/// plot), not a computed y.
function TrafficPlot(props: { buckets: VolumeBucket[] }) {
  const plotHeight = 128;
  const buckets = props.buckets;
  const readings = latencyReadings(buckets);

  return (
    <View class="flex-row" style={{ gap: PLOT_GAP }}>
      <ByteAxis ticks={axisTicks(trafficPeak(buckets))} plotHeight={plotHeight} />

      <View style={{ flex: 1 }}>
        {/* The latency scale sits **above** the canvas, not over it. Its first
            version floated inside the plot's top right corner, which is exactly
            where a peak column's top and the peak latency vertex land — the
            plate then covered the very mark it describes (measured in the real
            screenshot: the line's highest vertex was hidden behind the label).
            A row of its own can cover nothing. */}
        <View class="flex-row items-center" style={{ height: 16 }}>
          <View class="flex-1" />
          <LatencyScale peak={readings.peak} />
        </View>
        <View style={{ height: plotHeight, position: "relative" }}>
          <Canvas
            style={{ flex: 1 }}
            draw={(cx, size) => {
              const geometry = trafficGeometry(buckets, size.width, size.height);
              paintTraffic(cx, size.width, size.height, geometry);
            }}
          />
        </View>
      </View>
    </View>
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
// ② 现在还通吗 — one line
// ---------------------------------------------------------------------------

/// `02:14:08` with hours, `14:08` without, from the kernel's own `uptime`.
///
/// Formatting, never a clock: the seconds come from the Rust side's `Instant`.
function duration(seconds: number): string {
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const rest = seconds % 60;
  if (hours > 0) return `${pad(hours)}:${pad(minutes)}:${pad(rest)}`;
  return `${pad(minutes)}:${pad(rest)}`;
}

/// The rate, as the status line reads it, from the ring.
function rateText(): string {
  return formatRate(perMinute(records(), Date.now())) ?? "—";
}

/// The status strip: state, rate, uptime, port — one row, no card of its own.
///
/// # Why this is not a card
///
/// It used to be two cards (`HealthCard` with a 100% donut and a meter;
/// `ListenCard` with the host, the port, a transport tile and the up/down
/// totals) occupying half the first screen. A system with one usable route has
/// no health percentage to compare; the two facts worth a line are "is it
/// listening" and "how fast is it going".
///
/// The rate is requests per minute over the last hour, from the ring's own
/// timestamps. It is `—` before a request completes — a rate with no
/// denominator is unknown, and `0 次/分` would claim traffic stopped.
function StatusLine() {
  return (
    <View
      class="flex-row items-center rounded-(--radius-card) border border-glass-edge bg-card"
      style={{ marginHorizontal: 18, paddingHorizontal: 14, paddingVertical: 10, gap: 8 }}
    >
      <Dot tone={running() ? "ok" : "bad"} size={7} />
      <Text class="text-foreground" style={{ fontSize: 12, fontWeight: 600 }}>
        {running() ? "运行中" : "已停止"}
      </Text>
      <Text class="text-muted-foreground" style={{ fontSize: 11.5, fontVariant: ["tabular-nums"] }}>
        · {rateText()}
      </Text>
      <Text class="text-muted-foreground" style={{ fontSize: 11.5, fontVariant: ["tabular-nums"] }}>
        · 已运行 {duration(uptime())}
      </Text>
      <Text class="text-muted-foreground" style={{ fontSize: 11.5, fontVariant: ["tabular-nums"] }}>
        · 监听 {port() ? `127.0.0.1:${port()}` : "—"}
      </Text>
      {/* The fallback is stated, not hidden: a client pointed at 18901 would
          reach the other instance. Nothing is printed when the requested port
          is the bound one — that healthy case needs no explanation. */}
      {portFallback() ? (
        <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
          （{LISTEN_PORT} 已被占用，临时端口）
        </Text>
      ) : null}
      <View class="flex-1" />
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 10.5, fontVariant: ["tabular-nums"] }}
      >
        {failed() > 0 ? `${requests()} 请求 · ${failed()} 失败` : `${requests()} 请求`}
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

/// The stream card: the column names, the rows, and the empty state that says
/// what will appear.
///
/// Scrolls inside itself (`Scroll` with a max height) so a 50-row ring does
/// not push 高级 off the window: the hero and the status stay visible while a
/// reader scrolls evidence.
function StreamCard() {
  return (
    <Card style={{ flex: 1 }}>
      <View class="flex-row items-center" style={{ marginBottom: 8 }}>
        <Caption strong>最近请求流</Caption>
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
        <Scroll style={{ maxHeight: 340, marginTop: 2 }} contentStyle={{ gap: 0 }}>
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
    </Card>
  );
}

// ---------------------------------------------------------------------------
// 高级 — collapsed, for the person debugging the tunnel
// ---------------------------------------------------------------------------

/// A small pill of text: the route's kind, or 已停用.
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

/// `直连 / 代理 / 中转`.
function kindLabel(kind: Route["kind"]): string {
  if (kind === "proxy") return "代理";
  if (kind === "relay") return "中转";
  return "直连";
}

/// How many configured routes the kernel may select.
function enabledRoutes(): number {
  return ROUTES.filter((route) => route.enabled).length;
}

/// The route table and the diagnostics: everything that used to be the first
/// screen, now behind one press.
///
/// # What moved here, and why nothing was deleted
///
/// The route list, the per-route counters and the request-failure line are
/// real facts — they just are not the question this screen opens with. A
/// single-route system does not ask a reader to choose a route, but it does
/// still have to show **which** route ran and whether it is the enabled one,
/// and a 502 still has to be explainable. So the section keeps the three
/// rows, the enabled/disabled distinction with its reasons, the SNI that makes
/// the loopback address dialable, and the kernel's own failure text.
function AdvancedCard(props: {
  open: () => boolean;
  onToggle: () => void;
  selected: () => string;
  onSelect: (id: string) => void;
}) {
  return (
    <Card>
      <View
        class="flex-row items-center"
        onPress={props.onToggle}
        role="button"
        accessibilityLabel={props.open() ? "收起高级" : "展开高级"}
        hoverStyle={{ opacity: 0.8 }}
      >
        <Caption strong>高级</Caption>
        <View style={{ marginLeft: 8 }}>
          <Caption>
            线路配置与诊断 · {ROUTES.length} 条线路 · {enabledRoutes()} 启用
          </Caption>
        </View>
        <View class="flex-1" />
        <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
          {props.open() ? "收起" : "展开"}
        </Text>
      </View>

      {props.open() ? (
        <View style={{ marginTop: 12, gap: 12 }}>
          <Divider />
          {ROUTES.map((route) => (
            <View
              style={{
                backgroundColor: props.selected() === route.id ? token("panel") : "transparent",
                borderRadius: 8,
                paddingVertical: 6,
                paddingHorizontal: 8,
                gap: 3,
              }}
              onPress={() => props.onSelect(route.id)}
              role="button"
              accessibilityLabel={`${route.id} 详情`}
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
                  style={{ fontSize: 10.5, fontVariant: ["tabular-nums"] }}
                >
                  {listener.routeCarried(route.id)} 承载 ·{" "}
                  {listener.routeCompleted(route.id)} 成功 · {listener.routeFailed(route.id)} 失败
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
                <Text
                  class="text-muted-foreground"
                  style={{ fontSize: 10.5, lineHeight: 14, marginLeft: 14 }}
                >
                  未启用：{route.disabledWhy}
                </Text>
              ) : null}
            </View>
          ))}

          <Divider />

          {/* The two failures this panel can show: a start that failed and a
              request that 502'd both used to leave the screen looking
              healthy. Start failures first (they explain an absent port); a
              request failure is not a start failure, so it has its own line. */}
          {lastError() ? (
            <Text style={{ fontSize: 10.5, lineHeight: 14, color: token("danger") }}>
              启动失败 {failures()} 次 · {lastError()}
            </Text>
          ) : null}
          {lastFailure() ? (
            <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14 }}>
              最近失败：{lastFailure()}
            </Text>
          ) : null}

          <View style={{ gap: 3 }}>
            <Caption>内核</Caption>
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 10.5, fontVariant: ["tabular-nums"], lineHeight: 14 }}
            >
              监听 {host() || "—"}:{port() ? port() : "—"} · {running() ? "运行中" : "已停止"} ·
              明文 {formatBytes(runUpRaw())} → 隧道 {formatBytes(runUpWire())}
            </Text>
            <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14 }}>
              请求体增量编码（dcz2）常开；下行 zstd 关闭，本界面只讲上行
            </Text>
          </View>
        </View>
      ) : null}
    </Card>
  );
}

// ---------------------------------------------------------------------------
// Settings — the route's configuration
// ---------------------------------------------------------------------------

function SettingsPane(props: { selected: () => string; onClose: () => void }) {
  const route = ROUTES.find((candidate) => candidate.id === props.selected()) ?? ROUTES[0];

  return (
    <View class="flex-1" style={{ gap: 14, paddingHorizontal: 18, paddingBottom: 18 }}>
      <Card>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          正在编辑「{props.selected()}」
        </Text>
        <Text class="text-muted-foreground" style={{ fontSize: 11, marginTop: 4 }}>
          要改另一条线路，先在「高级」里点它；监听地址需停止后才能修改。
        </Text>

        <View style={{ gap: 10, marginTop: 14 }}>
          {[
            { label: "名称", value: route.id },
            { label: "服务器", value: route.server },
            { label: "SNI", value: route.serverName ?? `（默认：${route.server} 的主机名）` },
            { label: "证书校验", value: route.insecure ? "关闭（insecure）" : "开启" },
            { label: "代理", value: route.proxy ?? "（无）" },
            {
              label: "类型",
              value: route.enabled ? kindLabel(route.kind) : `${kindLabel(route.kind)} · 已停用`,
            },
          ].map((field) => (
            <View style={{ gap: 4 }}>
              <Caption>{field.label}</Caption>
              <View
                class="rounded-(--radius-control) border bg-field px-3"
                style={{ borderColor: token("field-rim"), paddingVertical: 8 }}
              >
                <Text class="text-foreground" style={{ fontSize: 13 }}>
                  {field.value}
                </Text>
              </View>
            </View>
          ))}
        </View>

        {route.disabledWhy ? (
          <Text
            class="text-muted-foreground"
            style={{ fontSize: 10.5, lineHeight: 14, marginTop: 10 }}
          >
            未启用的原因：{route.disabledWhy}
          </Text>
        ) : null}

        <Divider style={{ marginTop: 16 }} />

        {/* The routes are this build's configuration, not editable fields, so
            "applying" can only mean the one thing that really happens: the
            client is restarted, re-reading the configuration and rebinding
            the same port. */}
        <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14, marginTop: 10 }}>
          「立即应用」会重启客户端并按上方配置重新监听；线路列表不是本界面的可编辑字段。
        </Text>

        <View class="flex-row" style={{ gap: 8, marginTop: 10 }}>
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
      </Card>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Panel: five blocks, top to bottom
// ---------------------------------------------------------------------------

/// The panel: ① hero, then the Go panel's two charts (①b volume, ①c traffic),
/// ② one status line, ③ the stream. Then, collapsed, 高级.
///
/// The two charts are not the "dashboard" the first rewrite removed: each is
/// one question with one measure on its own scale — "how much was saved" and
/// "is it flowing right now". The route picker, health percentage, quality
/// matrix and latency ranking are still absent.
///
/// The charts sit directly under the hero because they are the evidence for
/// its number; the status line and the stream follow, scrollable. Both charts
/// keep their own plot height (128pt, plus caption, axis and summary): the
/// whole panel is taller than 900pt, and squeezing the plots to fit one screen
/// is exactly what made the previous single chart unreadable. If the Owner's
/// window cuts something off, what scrolls is the stream — not the charts.
function Panel(props: {
  scale: () => Scale;
  onScale: (id: string) => void;
  selected: () => string;
  onSelect: (id: string) => void;
}) {
  return (
    <View style={{ gap: 14, paddingBottom: 18 }}>
      <View style={{ paddingHorizontal: 18 }}>
        <SavedCard scale={props.scale} onScale={props.onScale} />
      </View>
      <View style={{ paddingHorizontal: 18 }}>
        <VolumeCard />
      </View>
      <View style={{ paddingHorizontal: 18 }}>
        <TrafficCard />
      </View>
      <StatusLine />
      <View style={{ paddingHorizontal: 18 }}>
        <StreamCard />
        <View style={{ marginTop: 14 }}>
          <AdvancedCard
            open={advanced}
            onToggle={() => advanced.set(!advanced())}
            selected={props.selected}
            onSelect={props.onSelect}
          />
        </View>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

/// "18:09:01" for the footer, from the last refresh.
function clock(stamp: number): string {
  const date = new Date(stamp);
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

function App() {
  const tab = signal<"panel" | "settings">("panel");
  // The settings tab edits one route, so selection lives here: the panel's
  // advanced section and the settings pane must name the same route.
  const selected = signal<string>(ROUTES[0].id);
  // Which time scale the hero shows. The default is the run: it is the only
  // one that is complete (an hour can be empty while the run is not).
  const scale = signal<Scale>("run");
  // The wall clock, re-read once a second. A footer stamp that never moves
  // claims a freshness the screen does not have.
  //
  // The same interval refreshes the bridge facts (`refresh`), so the kernel's
  // uptime, its port and its counters advance together and the footer's stamp
  // and the status line can never disagree about what "now" is.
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

  return (
    // Transparent window + the system's own material behind the content is
    // what actually puts the wallpaper through the cards.
    <Window
      id="main"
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
        {/* Title bar. No system frame, so this row is the drag handle; the
            traffic lights sit in the 46 points the hidden title bar reserves. */}
        <View
          class="flex-row items-center border-b px-4"
          desktop={{ windowDrag: true }}
          style={{ height: 46, borderBottomColor: token("header-border"), gap: 12 }}
        >
          <View style={{ width: 62 }} />
          <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
            reply9842
          </Text>
          <Segmented
            items={[
              { id: "panel", label: "面板" },
              { id: "settings", label: "设置" },
            ]}
            selected={tab}
            onSelect={(id) => tab.set(id as "panel" | "settings")}
            label="视图切换"
          />

          <View class="flex-1" />

          <Text
            class="text-muted-foreground"
            style={{ fontSize: 11, fontVariant: ["tabular-nums"] }}
          >
            v0.1.0
          </Text>
          {/* The power button drives the kernel itself: `stop()` closes the
              bound socket, `start()` binds a new one. It used to flip a local
              signal while the client kept listening. */}
          <IconButton
            glyph="⏻"
            label={running() ? "停止" : "启动"}
            primary={running()}
            onPress={() => {
              if (listener.running) listener.stop();
              else listener.start();
              refresh();
              updated.set(Date.now());
            }}
          />
        </View>

        <Scroll class="flex-1" contentClass="grow" contentStyle={{ paddingTop: 14 }}>
          {tab() === "panel" ? (
            <Panel
              scale={scale}
              onScale={(id) => scale.set(id as Scale)}
              selected={selected}
              onSelect={selected.set}
            />
          ) : (
            <SettingsPane selected={selected} onClose={() => tab.set("panel")} />
          )}
        </Scroll>

        {/* Footer: freshness and the two actions. The running state lives in
            the status line, so neither fact is said twice. */}
        <View
          class="flex-row items-center border-t px-4"
          style={{ height: 44, borderTopColor: token("header-border"), gap: 8 }}
        >
          <Text class="text-muted-foreground" style={{ fontSize: 11.5 }}>
            更新于 {clock(updated())}
          </Text>
          <View class="flex-1" />
          <IconButton
            glyph="↻"
            label="刷新"
            onPress={() => {
              refresh();
              updated.set(Date.now());
            }}
            size={26}
          />
          <IconButton glyph="⚙" label="偏好设置" size={26} />
        </View>
      </View>
    </Window>
  );
}

mount(App);
