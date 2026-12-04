import { mount, signal, Text, View } from "nsh";

/// One configured route.
///
/// Shape mirrors the Go GUI's `routeSnaps` entry so the two screens can be
/// compared field by field (`cmd/gui/routes_pane.go`).
type Route = {
  id: string;
  kind: "direct" | "proxy" | "relay";
  server: string;
  enabled: boolean;
  /// "5.1s" for a 1 MB probe
  latency: string;
  /// "205 KB/s"
  throughput: string;
  /// 0..1
  success: number;
  /// requests carried
  carried: number;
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
  },
];

/// Kind badge text: 直连 / 代理 / 中转.
function kindLabel(kind: Route["kind"]): string {
  if (kind === "proxy") return "代理";
  if (kind === "relay") return "中转";
  return "直连";
}

/// Dot colour by health, the way the Go pane colours its status dot.
function healthClass(success: number): string {
  if (success >= 0.95) return "bg-success";
  if (success >= 0.8) return "bg-warning";
  return "bg-danger";
}

function RouteRow(props: { route: Route }) {
  const route = props.route;
  return (
    <View class="flex-row items-center gap-3 rounded-(--radius-card) bg-card border border-glass-edge px-3 py-3">
      <View class={`h-2 w-2 rounded-full ${healthClass(route.success)}`} />
      <Text class="w-24 shrink-0 text-sm font-medium text-card-foreground">
        {route.id}
      </Text>
      <Text class="w-12 shrink-0 text-xs text-muted-foreground">
        {kindLabel(route.kind)}
      </Text>
      <Text class="flex-1 text-xs text-muted-foreground">
        1MB 的 {route.latency} · {route.throughput} · 成功{" "}
        {Math.round(route.success * 100)}% · 承载 {route.carried} 次
      </Text>
      <View class="flex-row gap-2">
        <View
          role="button"
          class="h-7 w-7 items-center justify-center rounded-(--radius-control) bg-glass-control"
        >
          <Text class="text-xs text-foreground">⏻</Text>
        </View>
        <View
          role="button"
          class="h-7 w-7 items-center justify-center rounded-(--radius-control) bg-glass-control"
        >
          <Text class="text-xs text-foreground">✎</Text>
        </View>
        <View
          role="button"
          class="h-7 w-7 items-center justify-center rounded-(--radius-control) bg-glass-control"
        >
          <Text class="text-xs text-foreground">🗑</Text>
        </View>
      </View>
    </View>
  );
}

function App() {
  const running = signal(true);
  const activeTab = signal<"panel" | "settings">("panel");
  const selected = signal<string>("默认线路");

  return (
    <View class="flex-1 bg-background">
      {/* Title bar: name, tab switch, listen address, power.
          The Go pane keeps start/stop on the title bar and does not repeat
          it in the panel — same choice here. */}
      <View class="flex-row items-center gap-3 border-b border-border px-4 py-3">
        <Text class="text-base font-semibold text-foreground">reply9842</Text>
        <View class="ml-2 flex-row gap-1 rounded-(--radius-control) bg-muted p-1">
          <View
            onPress={() => activeTab.set("panel")}
            role="button"
            class={
              activeTab() === "panel"
                ? "rounded-(--radius-control) bg-accent px-3 py-1"
                : "rounded-(--radius-control) px-3 py-1"
            }
          >
            <Text class="text-xs text-accent-foreground">面板</Text>
          </View>
          <View
            onPress={() => activeTab.set("settings")}
            role="button"
            class={
              activeTab() === "settings"
                ? "rounded-(--radius-control) bg-accent px-3 py-1"
                : "rounded-(--radius-control) px-3 py-1"
            }
          >
            <Text class="text-xs text-accent-foreground">设置</Text>
          </View>
        </View>
        <View class="flex-1" />
        <View class="flex-row items-center gap-2 rounded-(--radius-control) bg-field px-2 py-1">
          <Text class="text-xs text-foreground">127.0.0.1:18899</Text>
          <Text class="text-xs text-muted-foreground">⧉</Text>
        </View>
        <View
          onPress={() => running.update((v) => !v)}
          role="button"
          class={
            running()
              ? "h-8 w-8 items-center justify-center rounded-(--radius-control) bg-primary"
              : "h-8 w-8 items-center justify-center rounded-(--radius-control) bg-glass-control"
          }
        >
          <Text class="text-sm text-primary-foreground">⏻</Text>
        </View>
      </View>

      {activeTab() === "panel" ? (
        <View class="flex-1 gap-3 p-4">
          <Text class="text-xs text-muted-foreground">
            监听地址需停止后才能修改。线路修改完成点「立即应用」即可。
          </Text>

          <Text class="text-sm text-foreground">
            线路　{ROUTES.length} 条线路（{ROUTES.filter((r) => r.enabled).length} 启用）
          </Text>
          <Text class="text-xs text-muted-foreground">
            这些线路指向 2 台不同的服务器。delta
            基线不共享，跨服务器切换时会偶发一次全量重发。
          </Text>

          {ROUTES.map((route) => (
            <RouteRow route={route} />
          ))}
        </View>
      ) : (
        <View class="flex-1 gap-3 p-4">
          <Text class="text-sm text-foreground">正在编辑「{selected()}」</Text>
          <View class="gap-2">
            <Text class="text-xs text-muted-foreground">名称</Text>
            <View class="rounded-(--radius-control) bg-field px-3 py-2">
              <Text class="text-sm text-foreground">{selected()}</Text>
            </View>
            <Text class="text-xs text-muted-foreground">服务器</Text>
            <View class="rounded-(--radius-control) bg-field px-3 py-2">
              <Text class="text-sm text-foreground">
                {ROUTES.find((r) => r.id === selected())?.server ?? ""}
              </Text>
            </View>
          </View>
        </View>
      )}

      {/* Footer: uptime, transport, throughput, version. Each fact appears
          once — the Go pane follows the same rule. */}
      <View class="flex-row items-center border-t border-border px-4 py-2">
        <Text class="text-xs text-muted-foreground">
          {running() ? "运行中" : "已停止"} 21:23:59 · TCP ↑0 B/s · ↓0 B/s
        </Text>
        <View class="flex-1" />
        <Text class="text-xs text-muted-foreground">v0.1.0</Text>
      </View>
    </View>
  );
}

mount(App);
