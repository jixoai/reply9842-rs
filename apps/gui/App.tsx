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

/// The live socket the kernel bound, read through the bridge on every call:
/// `host`, `port`, `address`, `uptime`, `running` and `error` are `Listener`'s
/// own getters, never a literal in this file.
///
/// A function rather than a snapshot: uptime advances, so a value read once at
/// mount would go stale, and a failed start shows as a failure (empty
/// `host`/`port`, `error` set) instead of silently reading as the old demo
/// constant.
function bound(): {
  host: string;
  port: number;
  address: string;
  uptime: number;
  running: boolean;
  failures: number;
  error: string;
} {
  return {
    host: listener.host,
    port: listener.port,
    address: listener.address,
    uptime: listener.uptime,
    running: listener.running,
    failures: listener.failures,
    error: listener.error,
  };
}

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
/// table. **These rows are still demo values**: the per-route model (latency,
/// success, carried) has no source in this client yet, because `r9842-client`
/// reports per-request events, not per-route probes. The *socket* is no longer
/// demo: `ListenCard` reads the bound address from the Rust bridge
/// (`ext/reply9842-native`), which is the one fact the client kernel owns.
type Route = {
  id: string;
  kind: "direct" | "proxy" | "relay";
  server: string;
  enabled: boolean;
  /// `est_1mb_ms`, rendered as "5.1s" for the 1 MB probe
  latency: string;
  /// `bandwidth_kbps`, rendered as "205 KB/s"
  throughput: string;
  /// `success_rate`, 0..1
  success: number;
  /// `picked`: requests this route carried
  carried: number;
  /// success / failure counts behind `success`
  ok: number;
  failed: number;
  /// `samples`: how many probes fed the model
  samples: number;
};

const ROUTES: Route[] = [
  {
    id: "默认线路",
    kind: "direct",
    server: "magpie.aiweb.xin:28443",
    enabled: true,
    latency: "5.1s",
    throughput: "205 KB/s",
    success: 0.99,
    carried: 6082,
    ok: 6021,
    failed: 61,
    samples: 120,
  },
  {
    id: "直达443",
    kind: "direct",
    server: "magpie.aiweb.xin:443",
    enabled: true,
    latency: "81.1s",
    throughput: "205 KB/s",
    success: 0.77,
    carried: 31,
    ok: 24,
    failed: 7,
    samples: 40,
  },
  {
    id: "Clash",
    kind: "proxy",
    server: "127.0.0.1:7890",
    enabled: true,
    latency: "79.2s",
    throughput: "205 KB/s",
    success: 0.88,
    carried: 91,
    ok: 80,
    failed: 11,
    samples: 60,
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
function StatusDot(props: { success: number; size?: number }) {
  const size = props.size ?? 8;
  const color = healthColor(props.success);
  return (
    <View
      class="rounded-full"
      style={{
        width: size,
        height: size,
        backgroundColor: color,
        boxShadow: [{ x: 0, y: 0, blur: 8, color }],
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
function Meter(props: { value: number }) {
  const pct = Math.max(0, Math.min(1, props.value)) * 100;
  return (
    <View
      style={{
        height: 9,
        borderRadius: 999,
        backgroundColor: token("meter-track"),
        overflow: "hidden",
      }}
    >
      <View
        style={{
          width: `${pct}%`,
          height: 9,
          borderRadius: 999,
          backgroundColor: token("success"),
        }}
      />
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

/// A horizontal bar row: a label, a track, a bar and the value.
///
/// The reference draws a *vertical* sparkline because it plots ~30 days.
/// This screen has three routes, so vertical bars leave two slabs floating in
/// a wide card, and a 16x spread between 5.1s and 81.1s makes the fast one a
/// nub. Horizontal bars put the label and the number next to the bar, which
/// is what a three-item comparison needs.
///
/// Width is **strictly proportional to the value** (`value / max`), with a
/// `floor` that only guarantees the smallest bar stays visible. It deliberately
/// does not rescale to min..max: a 5.1s route and a 79.2s route differ by 16x
/// and the bars must show that, not compress it to "nearly equal". The
/// magnitude is also printed beside each bar, so nothing rests on the bar
/// alone.
///
/// These are **one value per route, from a single snapshot** — not a time
/// series. The card's caption says so.
function BarList(props: {
  rows: { id: string; value: number; text: string }[];
  unit: string;
  selected: string;
  /// The least share of the track any bar gets (0..1), so the smallest one
  /// is still visible.
  floor?: number;
}) {
  const max = Math.max(1, ...props.rows.map((row) => row.value));
  const floor = props.floor ?? 0.04;
  const width = (value: number) => Math.max(floor, value / max) * 100;

  return (
    <View style={{ gap: 7 }}>
      {props.rows.map((row) => {
        const lit = row.id === props.selected;
        return (
          <View class="flex-row items-center" style={{ gap: 8 }}>
            <Text
              class={lit ? "text-foreground" : "text-muted-foreground"}
              style={{ width: 62, fontSize: 11, fontWeight: lit ? 600 : 400 }}
            >
              {row.id}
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
                  width: `${width(row.value)}%`,
                  height: 7,
                  borderRadius: 999,
                  backgroundColor: lit ? token("foreground") : token("muted-foreground"),
                  opacity: lit ? 0.9 : 0.45,
                }}
              />
            </View>
            <View class="flex-row items-baseline" style={{ width: 52, justifyContent: "flex-end", gap: 3 }}>
              <Text
                class="text-foreground"
                style={{ fontSize: 13, fontWeight: 600, fontVariant: ["tabular-nums"] }}
              >
                {row.text}
              </Text>
              <Text class="text-muted-foreground" style={{ fontSize: 10 }}>
                {props.unit}
              </Text>
            </View>
          </View>
        );
      })}
    </View>
  );
}

/// One metric of the quality matrix.
///
/// `text` prints the value in its own unit, so the table shows the fact and
/// the bar only carries the comparison. A single `pick` would force every
/// column into one arbitrary unit and make the printed numbers unreadable.
type Metric = {
  /// Shown under the column.
  label: string;
  pick: (route: Route) => number;
  /// The value as a person reads it, unit included.
  text: (route: Route) => string;
  /// Some metrics are better when smaller (latency, failures).
  invert?: boolean;
};

/// The two sets the segmented control switches between. Both are read from
/// the same route snapshot: nothing here is a time series.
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
        pick: (r) => parseFloat(r.throughput),
        text: (r) => r.throughput,
      },
      {
        label: "成功率",
        pick: (r) => r.success,
        text: (r) => `${Math.round(r.success * 100)}%`,
      },
      {
        label: "承载",
        pick: (r) => r.carried,
        text: (r) => `${r.carried} 次`,
      },
      {
        label: "采样",
        pick: (r) => r.samples,
        text: (r) => `${r.samples}`,
      },
    ],
  },
  {
    id: "traffic",
    label: "流量",
    metrics: [
      {
        label: "成功",
        pick: (r) => r.ok,
        text: (r) => `${r.ok}`,
      },
      {
        label: "失败",
        pick: (r) => r.failed,
        text: (r) => `${r.failed}`,
        invert: true,
      },
      {
        label: "失败率",
        pick: (r) => (r.ok + r.failed > 0 ? r.failed / (r.ok + r.failed) : 0),
        text: (r) =>
          `${r.ok + r.failed > 0 ? Math.round((r.failed / (r.ok + r.failed)) * 100) : 0}%`,
        invert: true,
      },
      {
        label: "成功率",
        pick: (r) => r.success,
        text: (r) => `${Math.round(r.success * 100)}%`,
      },
    ],
  },
];

/// How strong a cell is, from 0 to 1, relative to the other routes in the
/// same column — the bar says "who is strong where", not an absolute scale,
/// and the caption under it says so.
function cellStrength(metric: Metric, route: Route): number {
  const values = ROUTES.map(metric.pick);
  const max = Math.max(...values);
  if (max <= 0) return metric.invert ? 1 : 0;
  const raw = metric.pick(route) / max;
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

/// Totals across all routes. The success share is weighted by what each route
/// actually carried — an unweighted average would let the route with 31
/// requests speak as loudly as the one with 6,082.
function totals() {
  const carried = ROUTES.reduce((sum, route) => sum + route.carried, 0);
  const okShare =
    ROUTES.reduce((sum, route) => sum + route.success * route.carried, 0) / carried;
  const enabled = ROUTES.filter((route) => route.enabled).length;
  const ok = ROUTES.reduce((sum, route) => sum + route.ok, 0);
  const failed = ROUTES.reduce((sum, route) => sum + route.failed, 0);
  const samples = ROUTES.reduce((sum, route) => sum + route.samples, 0);
  return { carried, okShare, enabled, ok, failed, samples };
}

/// Card 1: the headline. One number that says whether the thing is healthy
/// before any table — the role the reference's "每周额度 97%" card plays.
///
/// The three totals underneath are the traffic triple (carried / succeeded /
/// failed). Latency deliberately lives in the chart card instead: it is the
/// figure that needs a picture beside it, and one fact belongs in one place.
function HealthCard() {
  const { carried, okShare, enabled, ok, failed } = totals();

  return (
    <Card style={{ flex: 1 }}>
      <View class="flex-row items-center">
        <Caption>线路健康度</Caption>
        <View class="flex-1" />
        <Caption>
          {ROUTES.length} 条线路 · {enabled} 启用
        </Caption>
      </View>
      <View style={{ marginTop: 6 }}>
        <BigNumber value={`${(okShare * 100).toFixed(1)}%`} unit="成功" size={48} />
      </View>

      <View style={{ marginTop: 12 }}>
        <Meter value={okShare} />
      </View>

      <Divider style={{ marginTop: 14 }} />

      {/* The three totals, separated by vertical hairlines exactly as the
          reference separates 最近一天 / 30 天 / 累计 Tokens. */}
      <View class="flex-row" style={{ marginTop: 12 }}>
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>承载请求</Caption>
          <BigNumber value={String(carried)} unit="次" size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>成功</Caption>
          <BigNumber value={String(ok)} unit="次" size={36} />
        </View>
        <VDivider />
        <View style={{ flex: 1, gap: 2 }}>
          <Caption>失败</Caption>
          <BigNumber value={String(failed)} unit="次" size={36} />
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
function ListenCard() {
  const { samples } = totals();
  const live = bound();
  return (
    <Card style={{ width: 240 }}>
      <View class="flex-row items-center">
        <Caption>监听</Caption>
        <View class="flex-1" />
        <Caption>{live.running ? "本机" : "未运行"}</Caption>
      </View>
      <View style={{ marginTop: 4 }}>
        <BigNumber value={live.host || "—"} size={27} />
      </View>

      <Divider style={{ marginTop: 12 }} />

      <View class="flex-row items-center" style={{ marginTop: 12 }}>
        <Caption>端口</Caption>
        <View class="flex-1" />
        <BigNumber value={live.port ? String(live.port) : "—"} size={27} />
      </View>

      {/* The reference's white vendor tile: the transport actually in use,
          with the sample count beside it. */}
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
            {samples}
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
function LatencyCard(props: { selected: () => string }) {
  const fastest = ROUTES.reduce((a, b) =>
    parseFloat(a.latency) <= parseFloat(b.latency) ? a : b,
  );
  const slowest = ROUTES.reduce((a, b) =>
    parseFloat(a.latency) >= parseFloat(b.latency) ? a : b,
  );
  const spread = parseFloat(slowest.latency) / Math.max(0.1, parseFloat(fastest.latency));

  return (
    <Card>
      <View class="flex-row items-center" style={{ marginBottom: 11 }}>
        <Text class="text-foreground" style={{ fontSize: 13, fontWeight: 600 }}>
          1MB 探测耗时
        </Text>
        <View class="flex-1" />
        <Caption>单次快照 · 越快越好</Caption>
      </View>

      <BarList
        rows={ROUTES.map((route) => ({
          id: route.id,
          value: parseFloat(route.latency),
          text: route.latency.replace("s", ""),
        }))}
        unit="s"
        selected={props.selected()}
        floor={0.05}
      />

      <View
        class="flex-row items-center"
        style={{
          marginTop: 11,
          paddingTop: 9,
          borderTopWidth: 1,
          borderTopColor: token("border"),
          gap: 6,
        }}
      >
        <Caption>最快 {fastest.id}</Caption>
        <View class="flex-1" />
        <Caption>
          慢 {spread.toFixed(0)} 倍 · {slowest.id}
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
              const strength = cellStrength(metric, route);
              return (
                <View style={{ flex: 1, gap: 3 }}>
                  <Text
                    class="text-foreground"
                    style={{ fontSize: 12.5, fontWeight: 600, fontVariant: ["tabular-nums"] }}
                  >
                    {metric.text(route)}
                  </Text>
                  <View
                    style={{
                      height: 4,
                      borderRadius: 999,
                      backgroundColor: token("meter-track"),
                      overflow: "hidden",
                    }}
                  >
                    <View
                      style={{
                        width: `${Math.max(4, strength * 100)}%`,
                        height: 4,
                        borderRadius: 999,
                        backgroundColor: token("success"),
                        opacity: 0.4 + 0.5 * strength,
                      }}
                    />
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
  const running = signal(true);
  const tab = signal<"panel" | "settings">("panel");
  // Selection lives here, not in the tabs: the settings tab edits the route
  // the panel selected, so both need the same signal.
  const selected = signal<string>("默认线路");
  const metricSet = signal<string>("quality");
  const updated = signal<number>(Date.now());
  // The kernel's uptime, re-read once a second. The value itself is
  // `listener.uptime` (Rust); this signal only says "look again", because a
  // getter behind the bridge is not reactive on its own. The interval is
  // cleared by the effect's cleanup when the component goes away, so a
  // remount does not stack timers.
  const uptime = signal(bound().uptime);
  effect(() => {
    const timer = setInterval(() => uptime.set(bound().uptime), 1000);
    return () => clearInterval(timer);
  });

  const { okShare } = totals();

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
          <IconButton
            glyph="⏻"
            label={running() ? "停止" : "启动"}
            primary={running()}
            onPress={() => running.update((value) => !value)}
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
            instead, so neither fact is said twice. */}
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
            <StatusDot success={running() ? okShare : 0.5} size={7} />
            <Text class="text-foreground" style={{ fontSize: 11.5, fontWeight: 600 }}>
              {running() ? "运行中" : "已停止"}
            </Text>
            <Text class="text-muted-foreground" style={{ fontSize: 11 }}>
              · {bound().port || "—"}
            </Text>
            {/* The kernel's own uptime, the way the Go footer adds
                `humanDuration` to the state line — and the one figure here
                that visibly advances, so the bridge can be seen working
                rather than argued to work from a still picture. */}
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 11, fontVariant: ["tabular-nums"] }}
            >
              · {duration(uptime())}
            </Text>
            <Text
              class="text-muted-foreground"
              style={{ fontSize: 11, fontVariant: ["tabular-nums"] }}
            >
              · {(okShare * 100).toFixed(1)}%
            </Text>
          </View>
        </View>
      </View>
    </Window>
  );
}

mount(App);
