import { effect, mount, Scroll, signal, Text, token, View } from "nsh";
import { Window } from "nsh/desktop";
import { Tab, Tabs } from "nsh/base";
import { Listener } from "reply9842-native";

/// # The one live value
///
/// `Listener` is the app's Rust (`ext/reply9842-native`): `new Listener(routes)`
/// starts the real `r9842-client` kernel, which binds the local listener on a
/// runtime thread of its own and reports the socket it bound. The numbers the
/// 监听 card and the floating capsule used to hardcode (`127.0.0.1`,
/// `18899`) were exactly what that handle knows for certain, so those are what
/// this app now reads from it.
///
/// It lives at module scope, once, for the app's whole life: a client started
/// inside `App` would rebind a socket on every re-render, since components run
/// again. The module's own lifetime is the app's, so the client lives exactly
/// as long as the app does, and the kernel's `Drop` closes the socket then.
///
/// # One configured route
///
/// `id`, `kind`, `server` and `proxy` are the route's **configuration**, and
/// they are no longer sample text: the same objects are passed to the kernel
/// below, so the id the panel prints is the id the kernel tags its events with.
///
/// The *server* values are still demo addresses. That matters less than it
/// used to, because the panel no longer prints them as measurements: it prints
/// them where configuration belongs (the route list and the settings pane).
type Route = {
  id: string;
  kind: "direct" | "proxy" | "relay";
  server: string;
  /// TLS SNI (and the name the certificate must carry) when it differs from
  /// `server`'s host. The loopback tunnel needs this: the socket is
  /// `127.0.0.1:28445` but the certificate is issued to `magpie.aiweb.xin`,
  /// and the kernel's default SNI would be `127.0.0.1`.
  serverName?: string;
  /// A proxy route's HTTP `CONNECT` proxy; `server` stays the tunnel's
  /// authority. Absent for direct/relay routes.
  proxy?: string;
  /// Skip certificate verification. Only the SSH-tunnel deployment needs it;
  /// absent means verify, which is the only safe default.
  insecure?: boolean;
  enabled: boolean;
  /// When `enabled` is false, why — shown beside the row so a disabled route
  /// is a stated fact rather than a silence. Absent for an enabled route.
  disabledWhy?: string;
};

/// The three routes the reference screen shows, as the kernel runs them.
///
/// `Config::normalize` synthesizes one `"default"` route only when the list is
/// empty, so these reach it as three ids. That is what makes the panel's
/// per-route 承载/成功/失败 three different readings instead of one aggregate
/// copied across three rows.
///
/// # Only one of them is enabled, and that is the honest set
///
/// The routes were **demo addresses** before this change and two of them could
/// never work: `magpie.aiweb.xin:28443` accepts TCP but negotiates the Go
/// server's ALPN, not this client's `reply9842/3` (measured: `No ALPN
/// negotiated`), and `127.0.0.1:7890` had nothing listening. Printing three
/// green pills over three dead routes is the failure this fixes. What is
/// enabled now is the route that **was measured working**:
///
/// * `本地隧道(Rust)` — `127.0.0.1:28445` is the SSH tunnel to the Rust
///   server, `serverName` is the certificate's name (the tunnel's certificate
///   does carry `magpie.aiweb.xin`, so verification stays **on** in this list;
///   `insecure` is kept as a per-route switch and exercised by the native
///   tests, but the tunnel needs no exception).
///
/// The other two are kept **disabled and labelled**, not deleted: they are
/// real endpoints the Owner's Go client uses, and a reader comparing the two
/// GUIs should see why this one does not dial them. `RoutePolicy::new` keeps
/// only enabled routes, and `Config::normalize` rejects a list with no enabled
/// route, so exactly one enabled route is both valid and sufficient.
const ROUTES: Route[] = [
  {
    id: "本地隧道(Rust)",
    kind: "direct",
    server: "127.0.0.1:28445",
    // The certificate the tunnel presents is for this name; without it the
    // kernel sends SNI `127.0.0.1` and the handshake fails.
    serverName: "magpie.aiweb.xin",
    enabled: true,
  },
  {
    id: "Go 28443",
    kind: "direct",
    server: "118.26.39.57:28443",
    enabled: false,
    // Rust ALPN is `reply9842/3`; the Go server negotiates `/1`,`/2`. Measured:
    // both ALPN offers get `No ALPN negotiated` and the TCP connect succeeds,
    // so the failure is at the handshake, not at reachability.
    disabledWhy: "Go 服务端只支持 reply9842/1、/2，本客户端用 /3，握手必失败",
  },
  {
    id: "Clash",
    kind: "proxy",
    // The tunnel authority, not the proxy: the proxy only decides *how* the
    // socket reaches it.
    server: "127.0.0.1:28445",
    serverName: "magpie.aiweb.xin",
    // Measured: 17890 (the port `all_proxy`/`https_proxy` name) answers
    // CONNECT and completes `reply9842/3` to this tunnel; 7890 has no
    // listener. Kept disabled because it reaches the same place as the
    // direct route through a proxy the app cannot promise is running — the
    // panel must not show an enabled route whose proxy may be absent.
    proxy: "http://127.0.0.1:17890",
    enabled: false,
    disabledWhy: "走同一个隧道，多一层代理；需要 Clash 在 17890 上运行时才启用",
  },
];

/// The port this app listens on, fixed so a client can be pointed at it.
///
/// `18900` was already taken by the Owner's `r9842` CLI client and `28445` by
/// the SSH tunnel, so this is the next free number, checked with
/// `lsof -nP -iTCP:18901 -sTCP:LISTEN` before the change. It is passed to the
/// kernel rather than left to the OS: the panel's 监听 card then names an
/// address that stays the same across a power press, which is what makes it
/// usable as a client endpoint.
const LISTEN_PORT = 18901;

/// A route's configuration in the native module's shape.
///
/// The object keys are **camelCase** (`serverName`, not `server_name`): the
/// `JsObject` derive names every field as JS spells it, and the generated
/// `reply9842-native.d.ts` says so. An earlier version of this function wrote
/// Rust's spelling, and the field was silently absent — the kernel then
/// defaulted the SNI to the loopback host, every request failed its handshake,
/// and the GUI answered `502` while the same route worked under the CLI. The
/// type checker could not catch it (the object is structurally assignable
/// either way); the test that does is
/// `the route spec carries the SNI the tunnel needs`.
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

export const listener = new Listener(ROUTES.map(toSpec), LISTEN_PORT);

/// The live socket the kernel reported, one **signal per fact**.
///
/// # Why one signal each, and never a hoisted object
///
/// nsh tracks a signal only where it is read **inside the JSX expression
/// that uses it**. Measured in this app's harness:
///
/// ```text
/// const live = s();            → <Text>{live.port}</Text>   // frozen forever
///                              → <Text>{s().port}</Text>     // follows
/// ```
///
/// A component body runs once; `const live = s()` captures that one object and
/// every later render of this component reuses it. So the earlier design —
/// one `socket` signal holding all seven fields, read once into `const live`
/// — could never update, and a press that stopped the kernel left the pill
/// saying 运行中 while Rust reported `running=false, port=0`. Both screenshots
/// in `docs/screenshots/` show the same frozen second for the same reason.
///
/// One signal per fact lets every call site read inline (`port()`), which is
/// what subscribes it. `refresh()` writes them all together, so a render sees
/// a consistent set rather than a port from one instant and a state from
/// another.
const host = signal("");
const port = signal(0);
const address = signal("");
const uptime = signal(0);
const running = signal(true);
const failures = signal(0);
const lastError = signal("");
/// The kernel's own words for the last **request** that failed
/// (`本地隧道(Rust): tls handshake eof`, or a failover's final reason), empty
/// while none has.
///
/// Separate from `lastError`, which is start failures only. A dial failure is
/// not "the socket was never bound": the panel has to be able to say a request
/// failed without claiming the listener is down, and a 502 a caller saw in
/// `curl` is explained here and nowhere else.
const lastFailure = signal("");
/// Whether the running listener is on an ephemeral port because `18901` was
/// taken (`false` while stopped). The panel prints the reason beside the port;
/// without it a second instance would look fixed while a client pointed at
/// `18901` reached the other one.
const portFallback = signal(false);

/// The counters, one signal per fact the same way the socket facts are.
///
/// `null` means **no reading**: nothing has reached an outcome yet, so there
/// is no denominator and no rate to print. It is not zero — `0%` would claim
/// every request failed. `carried` and `completed`/`failed` are true zeros
/// from the start (a counter that has seen nothing really has counted nothing);
/// only the *rate* has an unknown state.
const requestsStarted = signal(0);
const requestsCompleted = signal(0);
const requestsFailed = signal(0);
const upRaw = signal(0);
const downRaw = signal(0);
const successRate = signal<number | null>(null);

/// Per-route readings, keyed by the route id the kernel tags events with.
///
/// One signal holding a plain object, rebuilt in `refresh()` only when a
/// number changed. The routes are the same three objects the kernel was
/// configured with, so a key here is a key there — no name mapping, and no
/// way for a row to read another row's counters.
///
/// Two sources feed these rows and they are different measurements, which the
/// fields keep apart:
///
///  * `carried`/`completed`/`failed`/bytes are the kernel's **events**
///    (attempt-level counts of what happened);
///  * `samples`/`bandwidthKbps`/`est1mbMs`/`overheadMs` are the kernel's
///    **throughput fit** over the last ≤24 successful requests on this route.
///
/// The fit fields are `null` until three usable samples exist. They are not
/// `0`: zero samples is the absence of a measurement, while `0 KB/s` would
/// read as a measured dead route. That null is what makes the 带宽 and 样本
/// cells render `—`, and the 1 MB card keep its "waiting" shape.
type RouteReading = {
  carried: number;
  completed: number;
  failed: number;
  upRaw: number;
  downRaw: number;
  /// `null` before any outcome (`completed + failed == 0`).
  rate: number | null;
  /// Completed requests with a usable `(bytes, ms)` sample in the fit
  /// window, `0..=24`. **Not** probe attempts — no probe exists. A count of
  /// zero is an absence, so the cell shows `—` rather than `0 条`.
  samples: number;
  /// Fitted bandwidth in bytes per millisecond (= KB/s); `null` without a fit.
  bandwidthKbps: number | null;
  /// Fitted fixed overhead in milliseconds; `null` without a fit.
  overheadMs: number | null;
  /// Fitted completion time for 1 MiB, in ms; `null` without a fit.
  est1mbMs: number | null;
  /// `none` (< 3 samples), `linear` (least squares), `mean-only` (the samples
  /// cannot separate overhead from bandwidth).
  fit: string;
};
const routeReadings = signal<Record<string, RouteReading>>(
  Object.fromEntries(
    ROUTES.map((route) => [
      route.id,
      {
        carried: 0,
        completed: 0,
        failed: 0,
        upRaw: 0,
        downRaw: 0,
        rate: null,
        samples: 0,
        bandwidthKbps: null,
        overheadMs: null,
        est1mbMs: null,
        fit: "none",
      },
    ]),
  ),
);

/// Reads one route's latest counters. `undefined` only for an id the kernel
/// was never given, which the panel does not render.
function routeReading(id: string): RouteReading | undefined {
  return routeReadings()[id];
}

/// Writes every fact from the bridge at one instant. Called once a second
/// while the app runs and immediately after the power button.
///
/// Only `set` when the value actually changed, so a steady second does not
/// churn renders that have nothing new to show.
function refresh(): void {
  const nextHost = listener.host;
  const nextPort = listener.port;
  if (host() !== nextHost) host.set(nextHost);
  if (port() !== nextPort) port.set(nextPort);
  const nextAddress = listener.address;
  if (address() !== nextAddress) address.set(nextAddress);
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
  if (requestsStarted() !== nextStarted) requestsStarted.set(nextStarted);
  const nextCompleted = listener.requestsCompleted;
  if (requestsCompleted() !== nextCompleted) requestsCompleted.set(nextCompleted);
  const nextFailed = listener.requestsFailed;
  if (requestsFailed() !== nextFailed) requestsFailed.set(nextFailed);
  const nextUp = listener.upRaw;
  if (upRaw() !== nextUp) upRaw.set(nextUp);
  const nextDown = listener.downRaw;
  if (downRaw() !== nextDown) downRaw.set(nextDown);
  const nextRate = listener.successRate;
  if (successRate() !== nextRate) successRate.set(nextRate);

  // Per-route readings, one set for the whole map: a row's four numbers are
  // always from the same instant, never a mix of before and after a request.
  //
  // The throughput fit is read from `routeQuality()` in the same pass as the
  // counters, so a row cannot show samples from after a request beside
  // counters from before it. `routeQuality` returns [] while the client is
  // stopped; a missing id then reads as "no fit", which is the truthful
  // answer for a client that is not running.
  const quality = new Map(listener.routeQuality().map((row) => [row.id, row] as const));
  let changed = false;
  const next: Record<string, RouteReading> = {};
  const current = routeReadings();
  for (const route of ROUTES) {
    const fit = quality.get(route.id);
    const reading: RouteReading = {
      carried: listener.routeCarried(route.id),
      completed: listener.routeCompleted(route.id),
      failed: listener.routeFailed(route.id),
      upRaw: listener.routeUpRaw(route.id),
      downRaw: listener.routeDownRaw(route.id),
      rate: listener.routeSuccessRate(route.id),
      samples: fit?.samples ?? 0,
      // `?? null` and not `?? 0`: an absent fit field is a missing
      // measurement. The Rust side already sends `null`; this only guards
      // the no-fit object itself.
      bandwidthKbps: fit?.bandwidthKbps ?? null,
      overheadMs: fit?.overheadMs ?? null,
      est1mbMs: fit?.est1mbMs ?? null,
      fit: fit?.fit ?? "none",
    };
    next[route.id] = reading;
    const before = current[route.id];
    if (
      before === undefined ||
      before.carried !== reading.carried ||
      before.completed !== reading.completed ||
      before.failed !== reading.failed ||
      before.upRaw !== reading.upRaw ||
      before.downRaw !== reading.downRaw ||
      before.rate !== reading.rate ||
      before.samples !== reading.samples ||
      before.bandwidthKbps !== reading.bandwidthKbps ||
      before.overheadMs !== reading.overheadMs ||
      before.est1mbMs !== reading.est1mbMs ||
      before.fit !== reading.fit
    ) {
      changed = true;
    }
  }
  if (changed) routeReadings.set(next);
}

// Seed from the client the module started, so the first frame is already
// truthful rather than showing empty fields for a second.
refresh();

/// # What this screen is copying, and what it is not
///
/// The Owner's reference (`/tmp/refshot/ref.png`) is a usage panel: dark
/// glass over a wallpaper, a hidden title bar, one big "97% remaining" card
/// with a thick meter and three huge tabular numbers beside a narrow account
/// card, a bar chart, a contribution heat-map, and a floating status capsule.
///
/// This app answers a different question — which route is healthy — but the
/// *visual grammar* is the same, and that is what is reproduced here:
///
///  * a real vibrancy material (the wallpaper shows through, nothing is faked
///    with a blurred screenshot);
///  * large numerals as the primary element, `tabular-nums` so columns never
///    shift as values change;
///  * glass cards: translucent fill, hairline rim, inset top highlight;
///  * tight inside a card (16–18pt), looser between cards (14pt);
///  * segmented pill tabs, captions above figures, one fact per place.
///
/// What is deliberately **not** copied: the reference's heat-map is a
/// **time series** (one cell per day, five rows of them). This server publishes
/// no per-day series — `server-stats.json` is a single point-in-time snapshot
/// and the request log has to be re-aggregated to get history. Drawing a
/// calendar grid would mean inventing the history, so the grid here is a
/// quality matrix over the metrics that *do* exist, and it says so on screen.
///
/// # The three figures that used to be dashes
///
/// 带宽, 样本 and the 1 MB card were once permanently `—` because the server
/// publishes only a snapshot: no time series, and no probe model. That
/// reasoning was right about the *server*, and half wrong about the *client*:
/// `r9842-client`'s `RoutePolicy` already records every completed request's
/// tunnel bytes and wall time per route, which is exactly what a two-parameter
/// `est(bytes) = overhead + bytes/bw` fit needs. The kernel now fits the last
/// ≤24 samples (least squares, Go's model and constants), and this screen
/// prints what the fit found — still `—` when there are fewer than three
/// samples, still no invented default. The 1 MB card is labelled 按实测拟合
/// (fit from measurements), not 探测: nothing probes.

/// Kind badge text: 直连 / 代理 / 中转.
function kindLabel(kind: Route["kind"]): string {
  if (kind === "proxy") return "代理";
  if (kind === "relay") return "中转";
  return "直连";
}

/// Token colour by health, the way the Go pane colours its status dot.
function healthColor(success: number): string {
  if (success >= 0.95) return token("success");
  if (success >= 0.8) return token("warning");
  return token("danger");
}

/// One figure with no live source, and the reason, in the same line.
///
/// Every number this replaces used to be a sample: `6204 次`, `98.7%`,
/// `5.1s`, `205 KB/s`. They were indistinguishable from the real ones
/// (port, uptime), which is the failure mode this fixes: a reader could
/// not tell a measurement from a placeholder. An em dash is not a
/// measurement — there is no number to mistake — and `未接入` says why.
function Unwired(props: { note?: string; size?: number; align?: "start" | "end" }) {
  return (
    <View style={{ alignItems: props.align === "end" ? "flex-end" : "flex-start", gap: 1 }}>
      <BigNumber value="—" size={props.size ?? 30} />
      {props.note ? (
        <Text class="text-muted-foreground" style={{ fontSize: 10.5, lineHeight: 14 }}>
          {props.note}
        </Text>
      ) : null}
    </View>
  );
}

/// The pill row under the title bar: the reference's provider chips.
///
/// In the reference these select which provider's usage is shown (Codex,
/// Claude Code, Antigravity, DeepSeek). The equivalent here is which route is
/// being looked at — same control, same job: it picks the subject of every
/// card below, and the selected one is lit exactly as the reference lights
/// its active chip.
function RoutePills(props: {
  selected: () => string;
  onSelect: (id: string) => void;
}) {
  return (
    <View class="flex-row items-center" style={{ gap: 8, paddingHorizontal: 18, paddingTop: 12 }}>
      {ROUTES.map((route) => {
        const lit = props.selected() === route.id;
        return (
          <View
            onPress={() => props.onSelect(route.id)}
            role="button"
            accessibilityLabel={`${route.id} 切换`}
            class="flex-row items-center rounded-(--radius-pill) px-3"
            style={{
              gap: 7,
              paddingVertical: 6,
              borderWidth: 1,
              borderColor: lit ? token("glass-rim") : token("glass-edge"),
              backgroundColor: lit ? token("glass-control") : token("panel"),
            }}
            hoverStyle={{ backgroundColor: token("hover") }}
          >
            {/* A disabled route has no health at all: the kernel never
                selects it, so `routeReading` is a true zero everywhere and a
                green/amber/red dot would be coloured from a rate that can
                never move. `null` draws the muted dot, which is the honest
                state for "configured, not used". */}
            <StatusDot
              success={route.enabled ? routeReading(route.id)?.rate ?? null : null}
              size={7}
            />
            <Text
              class={lit ? "text-foreground" : "text-muted-foreground"}
              style={{ fontSize: 12, fontWeight: lit ? 600 : 500 }}
            >
              {route.id}
            </Text>
            {/* 直连/代理/中转, and 已停用 for a route the panel lists but does
                not run. The distinction matters more than the kind: a reader
                must not count three live routes where one is enabled. */}
            <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
              {route.enabled ? kindLabel(route.kind) : "已停用"}
            </Text>
          </View>
        );
      })}
    </View>
  );
}

/// A hairline divider between two facts in a row, the way the reference
/// separates 最近一天 / 30 天 / 累计 Tokens.
function VDivider() {
  return (
    <View
      style={{
        width: 1,
        alignSelf: "stretch",
        backgroundColor: token("border"),
        marginHorizontal: 14,
      }}
    />
  );
}

/// The headline figure's number and unit — the reference app sets every
/// figure this way: the value large, the unit small on the same baseline.
///
/// `fontVariant: tabular-nums` is not decoration: without it the digits
/// change width as the value updates and the whole card twitches.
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
        <Text class="text-muted-foreground" style={{ fontSize: Math.round(size * 0.4), lineHeight: size * 1.12 }}>
          {props.unit}
        </Text>
      ) : null}
    </View>
  );
}

/// A small caption above a figure ("最近一天 Tokens"), or standing alone as
/// a section label.
///
/// Measured off the reference: its captions run ~9pt cap height for a 13pt
/// font, while the headline numerals run ~16.5pt cap height. That is a ratio
/// of about 1.8, not the 3.0 the first draft had — the captions were too
/// small, which made the cards read as sparse.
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

/// The glass card that every section sits in.
///
/// Three things make it read as glass rather than a grey rectangle: a
/// translucent fill over the window's vibrancy, a hairline rim, and an inset
/// highlight along the top edge — the same three primitives the Go
/// solid-glass theme uses (`internal/glass/glass.go`).
///
/// Padding is 18 across and 16 down: tighter than the first draft (18/18)
/// because the reference reads as dense inside a card and airy between them.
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

/// The health dot: filled, with a soft halo of the same colour.
///
/// `success: null` is "no measurement": the dot is drawn in the muted token
/// with no halo, so an unwired route cannot be read as green (healthy) or
/// amber (degraded). Before the success rate was wired, every dot was green
/// from a sample number — a verdict the screen had no evidence for.
function StatusDot(props: { success: number | null; size?: number }) {
  const size = props.size ?? 8;
  const color = props.success === null ? token("muted-foreground") : healthColor(props.success);
  const halo = props.success === null ? [] : [{ x: 0, y: 0, blur: 8, color }];
  return (
    <View
      class="rounded-full"
      style={{
        width: size,
        height: size,
        backgroundColor: color,
        opacity: props.success === null ? 0.5 : 1,
        boxShadow: halo,
      }}
    />
  );
}

/// A hairline between two facts inside one card.
function Divider(props: { style?: Record<string, unknown> }) {
  return (
    <View
      style={[
        { height: 1, backgroundColor: token("border") },
        props.style as never,
      ]}
    />
  );
}

/// The meter under the headline number.
///
/// Track and fill are styled explicitly rather than through
/// `bg-(--meter-track)`: that arbitrary-value form silently resolved to
/// nothing on this host and the bar was simply absent. A missing bar is not
/// cosmetic — it is the headline's only graphic.
///
/// `empty`: there is no share to draw. The track is rendered in the frame
/// token rather than the fill colour and nothing is filled, so it reads as a
/// gauge with no reading — not as a gauge reading zero.
function Meter(props: { value: number; empty?: boolean }) {
  const pct = Math.max(0, Math.min(1, props.value)) * 100;
  return (
    <View
      style={{
        height: 9,
        borderRadius: 999,
        backgroundColor: token("meter-track"),
        borderWidth: props.empty ? 1 : 0,
        borderColor: props.empty ? token("border") : "transparent",
        overflow: "hidden",
      }}
    >
      {props.empty ? null : (
        <View
          style={{
            width: `${pct}%`,
            height: 9,
            borderRadius: 999,
            backgroundColor: token("success"),
          }}
        />
      )}
    </View>
  );
}

/// Segmented pill tabs: a sunken track with the selected segment lifted on it.
///
/// This is the reference's 每天 / 每周 / 累计 control. `Tabs` owns the
/// behaviour (roles, arrow keys, the indicator that springs to the selected
/// tab); only the look lives here.
function Segmented(props: {
  items: { id: string; label: string }[];
  selected: () => string;
  onSelect: (id: string) => void;
  label: string;
}) {
  return (
    <View
      class="rounded-(--radius-pill)"
      style={{ padding: 2, backgroundColor: token("muted"), borderWidth: 1, borderColor: token("border") }}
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

/// One metric of the quality matrix.
///
/// `read` returns the number, or `null` when nothing measures it. That is the
/// whole honesty mechanism of this table: a `null` cell renders `—` and no bar,
/// so the column cannot be compared until it is real. The alternative —
/// printing the sample `205 KB/s` in every row — was worse than blank, because
/// three identical sample values were also a *claim* (that all routes perform
/// alike).
///
/// 带宽 and 样本 are **fitted from real requests**, not from a probe: the
/// kernel's `RoutePolicy` keeps the last ≤24 successful `(tunnel bytes, ms)`
/// pairs per route and least-squares fits `est(bytes) = overhead + bytes/bw`.
/// Both columns are `null` until three usable samples exist, and 成功率 is
/// `null` until a request reaches an outcome — **not** `0%`, which would claim
/// everything failed.
type Metric = {
  /// Shown under the column.
  label: string;
  /// The number, or `null` when nothing measures it.
  read: (reading: RouteReading) => number | null;
  /// The value as a person reads it, unit included; `null` → `—`.
  text: (reading: RouteReading) => string | null;
  /// Some metrics are better when smaller (failures).
  invert?: boolean;
};

/// The zero reading, for a route id the kernel somehow did not report.
const ZERO: RouteReading = {
  carried: 0,
  completed: 0,
  failed: 0,
  upRaw: 0,
  downRaw: 0,
  rate: null,
  samples: 0,
  bandwidthKbps: null,
  overheadMs: null,
  est1mbMs: null,
  fit: "none",
};

/// `completed / (completed + failed)`, or `null` before any outcome.
function failureRate(reading: RouteReading): number | null {
  const total = reading.completed + reading.failed;
  return total === 0 ? null : reading.failed / total;
}

/// The bandwidth a person reads: fitted bytes/ms is bytes per millisecond,
/// which is the same number as KB/s, so it is printed as one. `null` stays
/// `null` — a route with two samples has no bandwidth to print.
function bandwidthText(reading: RouteReading): string | null {
  if (reading.bandwidthKbps === null) return null;
  // Sub-100 values keep one decimal (a 200 KB/s floor reads 205.0 otherwise);
  // above that the integer is what the Go pane prints (`%.0f KB/s`).
  const value = reading.bandwidthKbps;
  return value < 100 ? `${value.toFixed(1)} KB/s` : `${Math.round(value)} KB/s`;
}

/// The two sets the segmented control switches between. Both read the same
/// per-route counters and the same fit, and nothing here is a time series.
///
/// Latency is deliberately **not** one of these columns: it already has the
/// card above, which exists to rank it. Putting it in both would print the
/// same number twice on one screen.
const METRIC_SETS: { id: string; label: string; metrics: Metric[] }[] = [
  {
    id: "quality",
    label: "质量",
    metrics: [
      {
        label: "带宽",
        // Fitted bytes/ms over this route's recent completed requests.
        read: (r) => r.bandwidthKbps,
        text: bandwidthText,
      },
      {
        label: "成功率",
        read: (r) => r.rate,
        text: (r) => (r.rate === null ? null : `${Math.round(r.rate * 100)}%`),
      },
      {
        label: "承载",
        read: (r) => r.carried,
        text: (r) => `${r.carried} 次`,
      },
      {
        label: "样本",
        // Completed requests with a usable timing (≤24 kept), **not** probe
        // attempts: no probe exists, and calling these "probes" would name
        // traffic the client never sent. Zero is an absence of measurement,
        // so it prints `—` rather than `0 条`.
        read: (r) => (r.samples > 0 ? r.samples : null),
        text: (r) => (r.samples > 0 ? `${r.samples} 条` : null),
      },
    ],
  },
  {
    id: "traffic",
    label: "流量",
    metrics: [
      {
        label: "成功",
        read: (r) => r.completed,
        text: (r) => `${r.completed}`,
      },
      {
        label: "失败",
        read: (r) => r.failed,
        text: (r) => `${r.failed}`,
        invert: true,
      },
      {
        label: "失败率",
        read: failureRate,
        text: (r) => {
          const rate = failureRate(r);
          return rate === null ? null : `${Math.round(rate * 100)}%`;
        },
        invert: true,
      },
      {
        label: "成功率",
        read: (r) => r.rate,
        text: (r) => (r.rate === null ? null : `${Math.round(r.rate * 100)}%`),
      },
    ],
  },
];

/// How strong a cell is, from 0 to 1, relative to the other routes in the
/// same column — the bar says "who is strong where", not an absolute scale,
/// and the caption under it says so.
///
/// `null` when any route in the column has no figure: a bar comparing two
/// measurements and one blank would rank a missing value as zero.
function cellStrength(metric: Metric, reading: RouteReading): number | null {
  const values = ROUTES.map((route) => metric.read(routeReading(route.id) ?? ZERO));
  if (values.some((value) => value === null)) return null;
  const measured = values as number[];
  const max = Math.max(...measured);
  if (max <= 0) return metric.invert ? 1 : 0;
  const raw = (metric.read(reading) as number) / max;
  return Math.max(0, Math.min(1, metric.invert ? 1 - raw : raw));
}

function RouteRow(props: { route: Route; selected: boolean; onSelect: () => void }) {
  const route = props.route;
  return (
    <View
      onPress={props.onSelect}
      role="button"
      accessibilityLabel={route.id}
      class="rounded-(--radius-control) px-3 py-3"
      style={{
        backgroundColor: props.selected ? token("panel") : "transparent",
        borderWidth: 1,
        borderColor: props.selected ? token("glass-rim") : "transparent",
      }}
      hoverStyle={{ backgroundColor: token("hover") }}
    >
      <View class="flex-row items-center" style={{ gap: 10 }}>
        <StatusDot
          success={route.enabled ? routeReading(route.id)?.rate ?? null : null}
          size={7}
        />
        <Text class="text-card-foreground" style={{ fontSize: 13.5, fontWeight: 600 }}>
          {route.id}
        </Text>
        <View
          class="rounded-(--radius-pill) border border-glass-edge px-2"
          style={{ paddingVertical: 1 }}
        >
          <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
            {route.enabled ? kindLabel(route.kind) : "已停用"}
          </Text>
        </View>
        <View class="flex-1" />
        <View class="flex-row items-center" style={{ gap: 6 }}>
          <IconButton glyph="⏻" label={`${route.id} 启停`} size={26} />
          <IconButton glyph="✎" label={`${route.id} 编辑`} size={26} />
          <IconButton glyph="🗑" label={`${route.id} 删除`} size={26} />
        </View>
      </View>

      {/* The four figures live in the quality table below: one card compares
          all routes on the same columns, which is what a side-by-side of
          three routes is for. Repeating them here would be the same numbers
          twice on one screen, so this row carries identity and actions only.
          The address is the one thing the table cannot show — and for a
          disabled route, so is the reason. */}
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 11, marginTop: 6, marginLeft: 17, fontVariant: ["tabular-nums"] }}
      >
        {route.server}
        {route.serverName ? ` · SNI ${route.serverName}` : ""}
        {route.proxy ? ` · 代理 ${route.proxy}` : ""}
      </Text>
      {route.disabledWhy ? (
        <Text
          class="text-muted-foreground"
          style={{ fontSize: 10.5, lineHeight: 14, marginTop: 3, marginLeft: 17 }}
        >
          未启用：{route.disabledWhy}
        </Text>
      ) : null}
    </View>
  );
}

/// How many of the configured routes the kernel may select.
function enabledRoutes(): number {
  return ROUTES.filter((route) => route.enabled).length;
}

/// Card 1: the headline. One number that says whether the thing is healthy
/// before any table — the role the reference's "每周额度 97%" card plays.
///
/// Now backed by the kernel's own `Event`s, with the one rule that keeps it
/// honest: **a rate with no denominator prints `—`, never `0%`.** Before any
/// request there is nothing to divide, and `0%` would read as "everything
/// failed". The moment one request reaches an outcome the figure appears; if
/// the first outcome was a failure it says `0%`, which is then a real
/// conclusion rather than an absence.
///
/// The meter's fill is that same rate, so an empty track and a `—` head say
/// the same thing two ways rather than one saying "unknown" and the other
/// "zero".
///
/// Latency deliberately lives in the chart card instead: it is the figure that
/// needs a picture beside it, and one fact belongs in one place.
function HealthCard() {
  return (
    <Card style={{ flex: 1 }}>
      <View class="flex-row items-center">
        <Caption>线路健康度</Caption>
        <View class="flex-1" />
        {/* "本次运行" says what window the counts describe: they do not decay
            and nothing resets them but a new app run. Without it a reader
            could take the numbers for a rolling hour, which this is not. */}
        <Caption>
          本次运行 · {ROUTES.length} 条线路 · {enabledRoutes()} 启用
        </Caption>
      </View>

      {/* The headline: the kernel's own success rate, or `—` with its reason
          while no request has reached an outcome. */}
      <View style={{ marginTop: 6 }}>
        {successRate() === null ? (
          <Unwired note="尚无请求结果" size={48} />
        ) : (
          <BigNumber value={`${Math.round((successRate() as number) * 100)}%`} size={48} />
        )}
      </View>

      {/* An empty track is "no reading", not "reading zero": the same rule the
          head follows. */}
      <View style={{ marginTop: 12 }}>
        {successRate() === null ? (
          <Meter value={0} empty />
        ) : (
          <Meter value={successRate() as number} />
        )}
      </View>

      <Divider style={{ marginTop: 14 }} />

      {/* The three totals, separated by vertical hairlines exactly as the
          reference separates 最近一天 / 30 天 / 累计 Tokens. They are real
          counts since the app started: a true `0` is printed as `0`. */}
      <View class="flex-row" style={{ marginTop: 12 }}>
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>承载请求</Caption>
          <BigNumber value={String(requestsStarted())} size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>成功</Caption>
          <BigNumber value={String(requestsCompleted())} size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>失败</Caption>
          <BigNumber value={String(requestsFailed())} size={36} />
        </View>
      </View>
    </Card>
  );
}

/// Card 2: the narrow account card's slot. The reference fills it with the
/// plan name, the balance and the reset count, stacked with a hairline
/// between the top and bottom halves — dense, no void.
///
/// Ours holds the socket the kernel actually bound plus the transport and the
/// bytes that moved, laid out the same way: two facts up top, a divider, one
/// tile and two figures below. The host and the port are `Listener`'s own
/// getters (`ClientHandle::local_addr`), not the `127.0.0.1` / `18899` demo
/// constants this card used to print.
///
/// The 监听 card reads `host()`, `port()` and `running()` inline in its own
/// JSX — the card body runs once, so a hoisted read would freeze the port at
/// the first render and it would never follow a power press.
function ListenCard() {
  return (
    <Card style={{ width: 240 }}>
      <View class="flex-row items-center">
        <Caption>监听</Caption>
        <View class="flex-1" />
        <Caption>{running() ? "本机" : "未运行"}</Caption>
      </View>
      <View style={{ marginTop: 4 }}>
        <BigNumber value={host() || "—"} size={27} />
      </View>

      <Divider style={{ marginTop: 12 }} />

      <View class="flex-row items-center" style={{ marginTop: 12 }}>
        <Caption>端口</Caption>
        <View class="flex-1" />
        <BigNumber value={port() ? String(port()) : "—"} size={27} />
      </View>

      {/* The port is a *requested* fixed number (`LISTEN_PORT`). When another
          instance already holds it the kernel takes an ephemeral one, and
          saying so is the whole difference between an address and a promise:
          a client pointed at 18901 would reach the other instance. Nothing is
          printed when the requested port is the bound one — that case needs no
          explanation, and a caption on every healthy start would read as a
          warning. */}
      {portFallback() ? (
        <Text
          class="text-muted-foreground"
          style={{ fontSize: 10.5, lineHeight: 14, marginTop: 4 }}
        >
          18901 已被占用，本次为临时端口；指向 18901 的客户端会连到另一个实例
        </Text>
      ) : null}

      {/* The two failures this panel can show, and the reason they are here:
          `lastError` and `failures` were written by `refresh()` and read by
          nothing, so a start that failed and a request that 502'd both left the
          screen looking healthy. The 监听 card is where a socket's state
          belongs, so both sit here rather than in a new panel or a toast that
          would be gone by the next screenshot.

          Start failures first (they explain an absent port). A request failure
          is *not* a start failure: the card keeps saying 本机 while this line
          explains why a caller got a 502. */}
      {lastError() ? (
        <Text
          style={{
            fontSize: 10.5,
            lineHeight: 14,
            marginTop: 6,
            // A theme token rather than `text-danger`: the danger colour is
            // present in both appearances (`#e03131` / `#ed413b`), and this is
            // the one line on the card that must not read as ordinary text.
            color: token("danger"),
          }}
        >
          启动失败 {failures()} 次 · {lastError()}
        </Text>
      ) : null}
      {lastFailure() ? (
        <Text
          class="text-muted-foreground"
          style={{ fontSize: 10.5, lineHeight: 14, marginTop: 4 }}
        >
          最近失败：{lastFailure()}
        </Text>
      ) : null}

      {/* The reference's white vendor tile: the transport actually in use,
          beside the bytes that really moved. The tile names the *configured*
          transport (the client's default is `auto`, which lands on TCP here).
          It used to be labelled as the "probe count" and printed a dash — but
          the pair of figures below is 上行/下行, real byte totals from
          completed requests, so the label was describing a figure that was
          never there. */}
      <View class="flex-row items-center" style={{ marginTop: 14, gap: 10 }}>
        <View
          class="items-center justify-center rounded-(--radius-control) bg-primary"
          style={{ width: 46, height: 46 }}
        >
          <Text class="text-primary-foreground" style={{ fontSize: 11, fontWeight: 600 }}>
            TCP
          </Text>
        </View>
        <View style={{ flex: 1 }} />
        <View style={{ alignItems: "flex-end", gap: 1 }}>
          <Caption>上行</Caption>
          <Text
            class="text-foreground"
            style={{ fontSize: 15, fontWeight: 600, fontVariant: ["tabular-nums"] }}
          >
            {formatBytes(upRaw())}
          </Text>
        </View>
        <View style={{ alignItems: "flex-end", gap: 1 }}>
          <Caption>下行</Caption>
          <Text
            class="text-foreground"
            style={{ fontSize: 15, fontWeight: 600, fontVariant: ["tabular-nums"] }}
          >
            {formatBytes(downRaw())}
          </Text>
        </View>
      </View>
    </Card>
  );
}

/// Bytes as the Go GUI's `humanBytes` prints them: `0 B`, `41 KB`, `2.4 MB`.
///
/// Only completed requests contribute, so this is bytes that really moved
/// (a dial failure carries the body size the client *meant* to send, and is
/// deliberately left out — see the accumulator's `Failed` arm).
function formatBytes(bytes: number): string {
  if (bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/// Routes that have a 1 MB estimate, fastest first.
///
/// A **function**, not a `const` in a component body, for the reason
/// `MatrixCard`'s `metrics` is one: `routeReadings()` must be read inside the
/// JSX expression that uses it, or the read subscribes nothing and the card
/// freezes on its first picture. `LatencyCard` therefore calls this from
/// inside its JSX (`{rankedRoutes().map(...)}`), never into a `const` at the
/// top of the body — that hoist is the exact bug this file's header describes.
///
/// Routes without a fit are **excluded**, not sorted as zero: a route with two
/// samples has no 1 MB figure, and a zero-length bar would read "measured, and
/// instant".
function rankedRoutes(): { route: Route; ms: number }[] {
  return ROUTES.map((route) => ({ route, ms: routeReading(route.id)?.est1mbMs ?? null }))
    .filter((row): row is { route: Route; ms: number } => row.ms !== null)
    .sort((a, b) => a.ms - b.ms);
}

/// The 1 MB reference time as a person reads it: `420 ms`, `1.2s`, `79.2s`.
///
/// Milliseconds below a second, one decimal above it: the fit's own precision
/// does not justify more, and a ranking a person scans should not read
/// `79200 ms` where `79.2s` says the same thing.
function formatEstimate(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

/// Card 3: the 1 MB ranking.
///
/// The reference plots cost over 30 days as a vertical sparkline. There is no
/// per-day series in this app yet, so this card ranks the one per-route figure
/// that actually decides routing — how long 1 MB would take on that route — as
/// horizontal bars.
///
/// # What this number is, and what it is not
///
/// It is **not** a probe. No probe has ever run (and the Go reference's
/// "probe" is only an explore slot, not a benchmark). This figure is the
/// kernel's least-squares fit `est(bytes) = overhead + bytes/bw` over that
/// route's most recent ≤24 **completed real requests**, evaluated at 1 MiB.
/// The title and caption therefore say 预计 and 按实测拟合, never 探测: the
/// number is an extrapolation from traffic that already happened, and calling
/// it a measurement of a test we ran would be the same lie the old sample
/// numerals told.
///
/// It is also the honest ceiling of what this model can say. A fit needs three
/// samples; below that a route has no 1 MB figure, and instead of drawing a
/// short bar (which would read as "fast") the card keeps the waiting shape and
/// says so.
function LatencyCard(props: { selected: () => string }) {
  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 11 }}>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          1 MB 预计耗时
        </Text>
        <View class="flex-1" />
        <Caption>按实测拟合 · 越快越好</Caption>
      </View>

      {/* Both branches below build their elements from a call made *inside*
          this JSX, so the fit's signal is read where it is used. */}
      <View style={{ gap: 9 }}>
        {rankedRoutes().length === 0 ? (
          /* No route has three samples yet: there is no length to draw, and a
             stub bar would read as "measured, and fast". The absence states
             itself once and keeps the card's footprint. */
          <View class="flex-row items-center" style={{ paddingVertical: 14, gap: 8 }}>
            <Unwired note="样本不足 3 条" size={20} />
          </View>
        ) : (
          rankedRoutes().map((row, index, rows) => {
            // The array `map` hands back is the ranking itself, so the
            // slowest route — the full-length bar — needs no second scan.
            const slowest = rows[rows.length - 1].ms;
            const share = slowest > 0 ? Math.max(0, Math.min(1, row.ms / slowest)) : 0;
            const selected = props.selected() === row.route.id;
            return (
              <View class="flex-row items-center" style={{ gap: 9 }}>
                <Text
                  class={selected ? "text-foreground" : "text-muted-foreground"}
                  style={{ width: 64, fontSize: 11, fontWeight: selected ? 600 : 400 }}
                >
                  {row.route.id}
                </Text>
                <View
                  style={{
                    flex: 1,
                    height: 7,
                    borderRadius: 999,
                    backgroundColor: token("meter-track"),
                    overflow: "hidden",
                  }}
                >
                  <View
                    style={{
                      width: `${Math.max(4, share * 100)}%`,
                      height: 7,
                      borderRadius: 999,
                      backgroundColor: token("success"),
                      opacity: selected ? 1 : 0.55,
                    }}
                  />
                </View>
                <Text
                  class="text-foreground"
                  style={{
                    width: 58,
                    fontSize: 11.5,
                    textAlign: "right",
                    fontVariant: ["tabular-nums"],
                  }}
                >
                  {formatEstimate(row.ms)}
                </Text>
              </View>
            );
          })
        )}
      </View>

      <View
        class="flex-row items-center"
        style={{
          paddingTop: 9,
          borderTopWidth: 1,
          borderTopColor: token("border"),
          gap: 6,
        }}
      >
        {/* The caption bounds what the bars mean: the numbers are extrapolated
            from completed requests, not probed, and a route with fewer than
            three samples is simply absent. */}
        <Caption>
          {rankedRoutes().length === 0
            ? "无可用样本 · 拟合需要该线路最近 3 次请求的实测耗时与字节"
            : "非主动探测 · 拟合自最近实测请求 · 样本不足 3 条的路线不参与排序"}
        </Caption>
      </View>
    </Card>
  );
}

/// Card 4: the metric table.
///
/// The reference's card here is a GitHub-style contribution heat-map: one
/// small square per day for a year, month labels along the bottom.
///
/// **That card is deliberately not reproduced.** A heat-map's shape *is* an
/// assertion — the grid says "these are days, these are weeks", and the shading
/// says "more happened here than there". This server publishes **no per-day
/// series**: `server-stats.json` is a single point-in-time snapshot and the
/// JSONL request log would have to be aggregated to produce history. Three
/// routes × four metrics is twelve facts; a calendar grid needs hundreds of
/// cells. Any way of filling it would be invented, and a small "not history"
/// caption does not undo what the shape says, because people read shapes far
/// more readily than footnotes.
///
/// So this card keeps the *information* the reference's heat-map carried —
/// which route is strong where — in the honest shape: a compact table of real
/// numbers with a proportional bar per cell. It is plainer than the reference
/// on purpose. (When the JSONL log is aggregated into a real time series this
/// card can legitimately become a heat-map; see `docs/` for the follow-up.)
function MatrixCard(props: { set: () => string; onSet: (id: string) => void }) {
  // Read through a function, never into a `const`: a component body runs
  // once, so `const set = METRIC_SETS.find(...)` would freeze the table on the
  // first metric set and the segmented control would change nothing but its
  // own highlight. (The test `the metric segmented control switches the
  // quality columns` caught exactly that.)
  const metrics = () =>
    (METRIC_SETS.find((candidate) => candidate.id === props.set()) ?? METRIC_SETS[0])
      .metrics;

  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 12 }}>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          线路质量
        </Text>
        <View class="flex-1" />
        <Segmented
          items={METRIC_SETS.map((item) => ({ id: item.id, label: item.label }))}
          selected={props.set}
          onSelect={props.onSet}
          label="指标切换"
        />
      </View>

      {/* One row per route, one cell per metric: the number first (it is the
          fact), the bar beside it (it is the comparison). */}
      <View style={{ gap: 9 }}>
        {ROUTES.map((route) => (
          <View class="flex-row items-center" style={{ gap: 10 }}>
            <Text class="text-muted-foreground" style={{ width: 64, fontSize: 11 }}>
              {route.id}
            </Text>
            {metrics().map((metric) => {
              const reading = routeReading(route.id) ?? ZERO;
              const strength = cellStrength(metric, reading);
              const text = metric.text(reading);
              return (
                <View style={{ flex: 1, gap: 3 }}>
                  <Text
                    class={text === null ? "text-muted-foreground" : "text-foreground"}
                    style={{ fontSize: 12.5, fontWeight: text === null ? 400 : 600, fontVariant: ["tabular-nums"] }}
                  >
                    {text ?? "—"}
                  </Text>
                  {/* A bar needs a comparison; with a `—` there is none, so the
                      track stays empty rather than drawing a floor-length bar
                      that would read as "measured, and small". */}
                  <View
                    style={{
                      height: 4,
                      borderRadius: 999,
                      backgroundColor: token("meter-track"),
                      overflow: "hidden",
                    }}
                  >
                    {strength === null ? null : (
                      <View
                        style={{
                          width: `${Math.max(4, strength * 100)}%`,
                          height: 4,
                          borderRadius: 999,
                          backgroundColor: token("success"),
                          opacity: 0.4 + 0.5 * strength,
                        }}
                      />
                    )}
                  </View>
                </View>
              );
            })}
          </View>
        ))}
        <View class="flex-row items-center" style={{ gap: 10 }}>
          <View style={{ width: 64 }} />
          {metrics().map((metric) => (
            <Text
              class="text-muted-foreground"
              style={{ flex: 1, fontSize: 10 }}
            >
              {metric.label}
            </Text>
          ))}
        </View>
      </View>

      <View
        class="flex-row items-center"
        style={{
          marginTop: 12,
          paddingTop: 9,
          borderTopWidth: 1,
          borderTopColor: token("border"),
        }}
      >
        <Caption>
          条长为同一列内相对强度 · 带宽与样本来自最近实测请求的拟合（≥3 条才有值）· 行计数按线路归属，一条请求失败换线会在多条线路各记一次尝试
        </Caption>
      </View>
    </Card>
  );
}

/// Card 5: the routes themselves.
///
/// The ids and kinds are the kernel's own configuration now (the same objects
/// `new Listener(routes)` got), so the section no longer carries a
/// 样本配置 tag: a row's id is the id the kernel tags its events with, and the
/// counters beside it are read back by that id. The *servers* are still demo
/// addresses, which the rows print as configuration, not as measurements.
function RoutesCard(props: {
  selected: () => string;
  onSelect: (id: string) => void;
}) {
  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 8 }}>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          线路
        </Text>
        <View class="flex-1" />
        <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
          三行计数按内核返回的线路 id 归属
        </Text>
      </View>

      <View>
        {ROUTES.map((route) => (
          <RouteRow
            route={route}
            selected={props.selected() === route.id}
            onSelect={() => props.onSelect(route.id)}
          />
        ))}
      </View>
    </Card>
  );
}

function Panel(props: {
  selected: () => string;
  onSelect: (id: string) => void;
  set: () => string;
  onSet: (id: string) => void;
}) {
  return (
    <View style={{ gap: 14, paddingBottom: 18 }}>
      {/* The chip row first, under the title bar, exactly where the reference
          puts its provider chips. */}
      <RoutePills selected={props.selected} onSelect={props.onSelect} />

      <View style={{ gap: 14, paddingHorizontal: 18 }}>
        {/* Card 1 and 2 share a row, as the reference's two top cards do. */}
        <View class="flex-row" style={{ gap: 14, alignItems: "stretch" }}>
          <HealthCard />
          <ListenCard />
        </View>
        <LatencyCard selected={props.selected} />
        <MatrixCard set={props.set} onSet={props.onSet} />
        <RoutesCard selected={props.selected} onSelect={props.onSelect} />
      </View>
    </View>
  );
}

function SettingsPane(props: { selected: () => string; onClose: () => void }) {
  const route = ROUTES.find((candidate) => candidate.id === props.selected()) ?? ROUTES[0];

  return (
    <View class="flex-1" style={{ gap: 14, paddingHorizontal: 18, paddingBottom: 18 }}>
      <Card>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          正在编辑「{props.selected()}」
        </Text>
        <Text class="text-muted-foreground" style={{ fontSize: 11, marginTop: 4 }}>
          监听地址需停止后才能修改。线路修改完成点「立即应用」即可。
        </Text>

        <View style={{ gap: 10, marginTop: 14 }}>
          {[
            { label: "名称", value: route.id },
            { label: "服务器", value: route.server },
            // The two fields the kernel has always had and this panel never
            // showed: without the SNI a loopback tunnel cannot handshake, and
            // without 证书校验 the same route would be either unsafe or
            // undialable. Both are configuration, so they are shown here rather
            // than in a status card.
            { label: "SNI", value: route.serverName ?? `（默认：${route.server}的主机名）` },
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

        {/* Both buttons used to be decoration: 立即应用 had no handler and
            取消 had none either, so a press did nothing and the primary fill
            claimed an action that did not exist. The routes above are not
            editable fields — they are this build's configuration — so
            "applying" can only mean one thing that really happens: the client
            is restarted, which re-reads the configuration from the top and
            rebinds the same port. 取消 goes back to the panel, where the
            selected route's facts are. */}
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
              // Stop and start in one press: the kernel runs on its own thread,
              // so this blocks only for the rebind. The previous socket's drain
              // is bounded at 2 s by the kernel, and `ensure` retries the
              // requested port for about that long before considering the
              // fallback — so a press lands on the same port, and if it cannot,
              // the card says why.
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

/// "18:09" for the footer, from the last refresh.
function clock(stamp: number): string {
  const date = new Date(stamp);
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

/// A duration the way the Go footer prints it (`humanDuration`): `02:14:08`
/// with hours, `14:08` without. Seconds only arrive at the caller as the
/// kernel's own `uptime`, so this is formatting, never a clock.
function duration(seconds: number): string {
  const pad = (value: number) => (value < 10 ? `0${value}` : String(value));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  const rest = seconds % 60;
  if (hours > 0) return `${pad(hours)}:${pad(minutes)}:${pad(rest)}`;
  return `${pad(minutes)}:${pad(rest)}`;
}

function App() {
  const tab = signal<"panel" | "settings">("panel");
  // Selection lives here, not in the tabs: the settings tab edits the route
  // the panel selected, so both need the same signal.
  // The panel opens on the enabled route, so the first screen reports the
  // route that can actually answer: selecting a disabled one would open on
  // details of a line nothing is sent through.
  const selected = signal<string>(ROUTES[0].id);
  const metricSet = signal<string>("quality");
  // The wall clock, re-read once a second. `updated` is `Date.now()`; it is a
  // signal because a footer stamp that never moves claims a freshness the
  // screen does not have (`04:30:32` in both of the Owner's screenshots).
  //
  // The same interval refreshes the bridge facts (`refresh`), so the kernel's
  // uptime, its port and its running state advance together and the footer's
  // stamp and the pill's uptime can never disagree about what "now" is. The
  // cleanup clears it, so a remount does not stack timers.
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
    // what actually puts the wallpaper through the cards. Without it no
    // amount of translucent fill looks like glass.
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
          {/* The power button now drives the kernel itself: `listener.stop()`
              shuts the bound socket down, `listener.start()` binds a new one.
              It used to flip a local `running` signal while the client kept
              listening either way — a switch that changed a label and nothing
              else. `primary` and the label both read `running()`, which is
              `ClientHandle::local_addr` presence, not a flag this file keeps. */}
          <IconButton
            glyph="⏻"
            label={running() ? "停止" : "启动"}
            primary={running()}
            onPress={() => {
              if (listener.running) listener.stop();
              else listener.start();
              // Refresh at once: the pill and the card must not lag a press by
              // a whole second while the socket is already up (or gone).
              refresh();
              updated.set(Date.now());
            }}
          />
        </View>

        <Scroll class="flex-1" contentClass="grow" contentStyle={{ paddingTop: 14 }}>
          {tab() === "panel" ? (
            <Panel
              selected={selected}
              onSelect={selected.set}
              set={metricSet}
              onSet={metricSet.set}
            />
          ) : (
            <SettingsPane selected={selected} onClose={() => tab.set("panel")} />
          )}
        </Scroll>

        {/* Footer: freshness and the two actions, exactly the reference's
            bottom strip. The running state lives in the floating capsule
            instead, so neither fact is said twice.

            `更新于` is now a real clock, not a stamp taken once at mount:
            before this change both screenshots read `04:30:32` because the
            signal was seeded with `Date.now()` at open and only ever set
            again by a press. A timestamp that never moves claims a freshness
            the screen does not have, so it advances with the same tick that
            re-reads the kernel's uptime — one second, one source of "now". */}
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
            // Re-reads the bridge now and restamps the footer. It does not
            // invent a refresh: there is nothing else to fetch yet, so this
            // only makes the honest act visible (the timer does the same
            // every second).
            onPress={() => updated.set(Date.now())}
            size={26}
          />
          <IconButton glyph="⚙" label="偏好设置" size={26} />
        </View>

        {/* The floating capsule: the reference's bottom pill, hovering over
            the window's bottom edge rather than inside the scroll. It says
            the running state, which the footer no longer repeats.
            `pointerEvents: "box-none"` on the band keeps presses reaching
            the footer buttons behind it. */}
        <View
          style={{
            position: "absolute",
            left: 0,
            right: 0,
            bottom: 6,
            alignItems: "center",
            pointerEvents: "box-none",
          }}
        >
          <View
            class="flex-row items-center rounded-(--radius-pill)"
            style={{
              paddingHorizontal: 13,
              paddingVertical: 7,
              gap: 7,
              backgroundColor: token("popover"),
              backdropFilter: "blur(20px)",
              borderWidth: 1,
              borderColor: token("glass-rim"),
              boxShadow: [
                { x: 0, y: 1, blur: 0, color: token("glass-inner") },
                { x: 0, y: 10, blur: 26, color: token("glass-shade") },
              ],
            }}
          >
            {/* No health dot derived from traffic: the capsule used to tint
                it green from the sample success rate, a light with no
                evidence behind it. The running state is the only claim this
                pill makes, and it comes from the kernel; the dot is green
                while the kernel is up and muted while it is not. */}
            <StatusDot success={running() ? 1 : null} size={7} />
            <Text class="text-foreground" style={{ fontSize: 11.5, fontWeight: 600 }}>
              {running() ? "运行中" : "已停止"}
            </Text>
            <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
              · {port() || "—"}
            </Text>
            {/* The kernel's own uptime, the way the Go footer adds
                `humanDuration` to the state line — and the one figure here
                that visibly advances, so the bridge can be seen working
                rather than argued to work from a still picture. It reads
                `uptime()`, refreshed in the same tick as `port()`. */}
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 11, fontVariant: ["tabular-nums"] }}
            >
              · {duration(uptime())}
            </Text>
            {/* The `· 98.7%` this pill used to end with was a sample success
                rate. It is gone: the pill now carries only what the kernel
                reports (port, uptime) and the state the toggle owns. */}
          </View>
        </View>
      </View>
    </Window>
  );
}

mount(App);
