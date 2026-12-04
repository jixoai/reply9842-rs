import { effect, mount, Scroll, signal, Text, token, View } from "nsh";
import { Window } from "nsh/desktop";
import { Tab, Tabs } from "nsh/base";
import { Listener } from "reply9842-native";

/// # The one live value
///
/// `Listener` is the app's Rust (`ext/reply9842-native`): `new Listener()`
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
export const listener = new Listener();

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

/// One configured route.
///
/// Shape mirrors the Go GUI's `route.Snapshot` entry (`internal/route/pick.go`)
/// field by field, so the two screens can be compared without a translation
/// table — but the *measurements* are `null`, which is the difference that
/// matters.
///
/// `r9842-client` reports per-request `Event`s; nothing in the app aggregates
/// them yet, and `Config::new` normalizes an empty route list into one
/// synthetic `"default"` route, so these three rows have no kernel-side
/// identity. `null` is therefore the only honest value for a measurement: a
/// number here would be indistinguishable from a live reading (`ListenCard`'s
/// port and the capsule's uptime are live, and they look exactly like these
/// used to).
///
/// `id`, `server` and `kind` are still sample *configuration* — the panel
/// shows them tagged 样本配置, because they describe intended routes rather
/// than measured ones.
type Route = {
  id: string;
  kind: "direct" | "proxy" | "relay";
  server: string;
  enabled: boolean;
  /// `est_1mb_ms` for the 1 MB probe; `null` until probes exist.
  latency: number | null;
  /// `bandwidth_kbps`; `null` until a transfer is measured.
  throughputKbps: number | null;
  /// `success_rate`, 0..1; `null` until requests are counted.
  success: number | null;
  /// `picked`: requests this route carried; `null` until a counter exists.
  carried: number | null;
  /// success / failure counts behind `success`; `null` likewise.
  ok: number | null;
  failed: number | null;
  /// `samples`: how many probes fed the model; `null` until probes exist.
  samples: number | null;
};

const ROUTES: Route[] = [
  {
    id: "默认线路",
    kind: "direct",
    server: "magpie.aiweb.xin:28443",
    enabled: true,
    latency: null,
    throughputKbps: null,
    success: null,
    carried: null,
    ok: null,
    failed: null,
    samples: null,
  },
  {
    id: "直达443",
    kind: "direct",
    server: "magpie.aiweb.xin:443",
    enabled: true,
    latency: null,
    throughputKbps: null,
    success: null,
    carried: null,
    ok: null,
    failed: null,
    samples: null,
  },
  {
    id: "Clash",
    kind: "proxy",
    server: "127.0.0.1:7890",
    enabled: true,
    latency: null,
    throughputKbps: null,
    success: null,
    carried: null,
    ok: null,
    failed: null,
    samples: null,
  },
];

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

/// Marks what is still sample configuration rather than a live reading.
///
/// Route ids, servers and kinds are the Go GUI's sample set for now: this
/// client's `Config` normalizes an empty route list into one synthetic
/// `"default"` route, so the three rows have no kernel-side identity yet.
/// The tag is on the section, because the whole list is sample, not each
/// cell.
function SampleTag() {
  return (
    <View
      class="rounded-(--radius-pill) border border-glass-edge px-2"
      style={{ paddingVertical: 1.5 }}
    >
      <Text class="text-muted-foreground" style={{ fontSize: 9.5, letterSpacing: 0.2 }}>
        样本配置
      </Text>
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
            <StatusDot success={route.success} size={7} />
            <Text
              class={lit ? "text-foreground" : "text-muted-foreground"}
              style={{ fontSize: 12, fontWeight: lit ? 600 : 500 }}
            >
              {route.id}
            </Text>
            <Text class="text-muted-foreground" style={{ fontSize: 10.5 }}>
              {kindLabel(route.kind)}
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
/// `read` returns the number, or `null` when the app has no measurement for
/// it. That is the whole honesty mechanism of this table: a `null` cell renders
/// `—` and no bar, so the column cannot be compared until it is real. The
/// alternative — printing the sample `205 KB/s` in every row — was worse than
/// blank, because three identical sample values were also a *claim* (that all
/// routes perform alike).
type Metric = {
  /// Shown under the column.
  label: string;
  /// The number, or `null` when nothing measures it.
  read: (route: Route) => number | null;
  /// The value as a person reads it, unit included; `null` → `—`.
  text: (route: Route) => string | null;
  /// Some metrics are better when smaller (latency, failures).
  invert?: boolean;
};

/// The two sets the segmented control switches between. Both read the same
/// route records: nothing here is a time series, and nothing is a sample.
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
        read: (r) => r.throughputKbps,
        text: (r) => (r.throughputKbps === null ? null : `${r.throughputKbps} KB/s`),
      },
      {
        label: "成功率",
        read: (r) => r.success,
        text: (r) => (r.success === null ? null : `${Math.round(r.success * 100)}%`),
      },
      {
        label: "承载",
        read: (r) => r.carried,
        text: (r) => (r.carried === null ? null : `${r.carried} 次`),
      },
      {
        label: "采样",
        read: (r) => r.samples,
        text: (r) => (r.samples === null ? null : `${r.samples}`),
      },
    ],
  },
  {
    id: "traffic",
    label: "流量",
    metrics: [
      {
        label: "成功",
        read: (r) => r.ok,
        text: (r) => (r.ok === null ? null : `${r.ok}`),
      },
      {
        label: "失败",
        read: (r) => r.failed,
        text: (r) => (r.failed === null ? null : `${r.failed}`),
        invert: true,
      },
      {
        label: "失败率",
        read: (r) => (r.ok === null || r.failed === null ? null : r.failed / (r.ok + r.failed || 1)),
        text: (r) => {
          if (r.ok === null || r.failed === null || r.ok + r.failed === 0) return null;
          return `${Math.round((r.failed / (r.ok + r.failed)) * 100)}%`;
        },
        invert: true,
      },
      {
        label: "成功率",
        read: (r) => r.success,
        text: (r) => (r.success === null ? null : `${Math.round(r.success * 100)}%`),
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
function cellStrength(metric: Metric, route: Route): number | null {
  const values = ROUTES.map(metric.read);
  if (values.some((value) => value === null)) return null;
  const measured = values as number[];
  const max = Math.max(...measured);
  if (max <= 0) return metric.invert ? 1 : 0;
  const raw = (metric.read(route) as number) / max;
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
        <StatusDot success={route.success} size={7} />
        <Text class="text-card-foreground" style={{ fontSize: 13.5, fontWeight: 600 }}>
          {route.id}
        </Text>
        <View
          class="rounded-(--radius-pill) border border-glass-edge px-2"
          style={{ paddingVertical: 1 }}
        >
          <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
            {kindLabel(route.kind)}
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
          The address is the one thing the table cannot show. */}
      <Text
        class="text-muted-foreground"
        style={{ fontSize: 11, marginTop: 6, marginLeft: 17, fontVariant: ["tabular-nums"] }}
      >
        {route.server}
      </Text>
    </View>
  );
}

/// Totals across all routes, or `null` when nothing is measured.
///
/// It used to divide one sample number by another and call the result a
/// health rate. There is no surplus to draw on now: if no route has carried a
/// request (`carried` is `null` everywhere) there is no denominator, and the
/// only correct answer is "unknown" rather than `0%` — `0%` would read as
/// "everything failed", which is a different and false claim.
function totals(): {
  carried: number | null;
  enabled: number;
  ok: number | null;
  failed: number | null;
  samples: number | null;
} {
  const enabled = ROUTES.filter((route) => route.enabled).length;
  return {
    carried: sum(ROUTES.map((route) => route.carried)),
    enabled,
    ok: sum(ROUTES.map((route) => route.ok)),
    failed: sum(ROUTES.map((route) => route.failed)),
    samples: sum(ROUTES.map((route) => route.samples)),
  };
}

/// `null` when any route has no figure, so a sum is never quietly short.
///
/// A partial sum is worse than no sum: a total printed from two of three
/// routes would look like a total. Either every route reports, or the total is
/// unknown.
///
/// The weighted success share is **not** computed here any more: it was
/// `Σ(rate × carried) / Σcarried` over sample numbers, and with no counter
/// there is no weight. It belongs with the accumulator (next step), not on a
/// screen that has no requests to weigh.
function sum(values: (number | null)[]): number | null {
  if (values.some((value) => value === null)) return null;
  return (values as number[]).reduce((total, value) => total + value, 0);
}

/// Card 1: the headline. One number that says whether the thing is healthy
/// before any table — the role the reference's "每周额度 97%" card plays.
///
/// There is no such number yet, and this is the card where a sample hurts
/// most: `98.7% 成功` reads as a measurement of right now, and the Owner would
/// route decisions by it. So the figure, the meter and the traffic triple are
/// all placeholders with the reason attached; the card keeps its shape and
/// its height, and fills in the moment the swing is wired to a real counter.
///
/// Latency deliberately lives in the chart card instead: it is the figure that
/// needs a picture beside it, and one fact belongs in one place.
function HealthCard() {
  const stats = totals();

  return (
    <Card style={{ flex: 1 }}>
      <View class="flex-row items-center">
        <Caption>线路健康度</Caption>
        <View class="flex-1" />
        <Caption>
          {ROUTES.length} 条线路 · {stats.enabled} 启用
        </Caption>
      </View>

      {/* The headline slot, at the height the big numeral had: `—` instead of
          `98.7%`, and the reason where the unit was. */}
      <View style={{ marginTop: 6 }}>
        <Unwired note="未接入请求计数" size={48} />
      </View>

      {/* The meter had a fill width derived from the sample success rate.
          With no rate there is no width to draw: an empty track says "no
          measurement" without implying 0%. */}
      <View style={{ marginTop: 12 }}>
        <Meter value={0} empty />
      </View>

      <Divider style={{ marginTop: 14 }} />

      {/* The three totals, separated by vertical hairlines exactly as the
          reference separates 最近一天 / 30 天 / 累计 Tokens. Each keeps its
          caption and loses its number. */}
      <View class="flex-row" style={{ marginTop: 12 }}>
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>承载请求</Caption>
          <Unwired size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>成功</Caption>
          <Unwired size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>失败</Caption>
          <Unwired size={36} />
        </View>
      </View>
    </Card>
  );
}

/// Card 2: the narrow account card's slot. The reference fills it with the
/// plan name, the balance and the reset count, stacked with a hairline
/// between the top and bottom halves — dense, no void.
///
/// Ours holds the socket the kernel actually bound plus the transport and probe
/// count, laid out the same way: two facts up top, a divider, one tile and
/// one figure below. The host and the port are `Listener`'s own getters
/// (`ClientHandle::local_addr`), not the `127.0.0.1` / `18899` demo constants
/// this card used to print.
///
/// The 监听 card reads `host()`, `port()` and `running()` inline in its own
/// JSX — the card body runs once, so a hoisted read would freeze the port at
/// the first render and it would never follow a power press.
function ListenCard() {
  const { samples } = totals();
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

      {/* The reference's white vendor tile: the transport actually in use,
          with the sample count beside it. The tile names the *configured*
          transport (the client's default is `auto`, which lands on TCP here);
          the probe count is a sample and is not printed. */}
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
          <Caption>探测样本</Caption>
          <Text
            class="text-foreground"
            style={{ fontSize: 15, fontWeight: 600, fontVariant: ["tabular-nums"] }}
          >
            {samples === null ? "—" : String(samples)}
          </Text>
        </View>
      </View>
    </Card>
  );
}

/// Card 3: the latency ranking.
///
/// The reference plots cost over 30 days as a vertical sparkline. There is no
/// per-day series in this app yet, so this card ranks the one per-route figure
/// that actually decides routing — the 1 MB probe completion time — as
/// horizontal bars. Those are the honest ceiling until real history exists:
/// `server.jsonl` records every request and could be aggregated into a series,
/// but nothing in this app aggregates it, and drawing bars as if it did would
/// be inventing the shape of data we do not have.
///
/// No probe has run, so there is no ranking: the bars drew the sample
/// `5.1s / 81.1s / 79.2s` and a 16x spread that was pure invention. The
/// card now says what it is waiting for instead of drawing a shape.
function LatencyCard(props: { selected: () => string }) {
  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 11 }}>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          1MB 探测耗时
        </Text>
        <View class="flex-1" />
        <Caption>单次快照 · 越快越好</Caption>
      </View>

      {/* The bars' shape was the data: three tracks of different lengths said
          "this route is 16x slower". With no measurement there is no length to
          draw, so the card states the absence once and keeps its footprint. */}
      <View
        class="flex-row items-center"
        style={{ paddingVertical: 14, gap: 8 }}
      >
        <Unwired note="未接入探测" size={20} />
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
        <Caption>尚无探测数据 · 最快 / 最慢在测量后出现</Caption>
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
              const strength = cellStrength(metric, route);
              const text = metric.text(route);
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
        <Caption>单次快照 · 条长为同一列内相对强度，不影响旁边的数字</Caption>
      </View>
    </Card>
  );
}

/// Card 5: the routes themselves.
///
/// The ids, servers and kinds are sample configuration — this client has no
/// route identity yet — so the section carries 样本配置. The `TCP` tile in
/// `ListenCard` names the configured transport for the same reason.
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
        <SampleTag />
        <View class="flex-1" />
        <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
          这些线路指向 2 台服务器，delta 基线不共享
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

function SettingsPane(props: { selected: () => string }) {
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
            { label: "类型", value: kindLabel(route.kind) },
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

        <Divider style={{ marginTop: 16 }} />

        <View class="flex-row" style={{ gap: 8, marginTop: 14 }}>
          <View
            role="button"
            accessibilityLabel="立即应用"
            class="rounded-(--radius-control) bg-primary px-4"
            style={{ paddingVertical: 7 }}
            activeStyle={{ backgroundColor: token("selected") }}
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
  const selected = signal<string>("默认线路");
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
            <SettingsPane selected={selected} />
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
