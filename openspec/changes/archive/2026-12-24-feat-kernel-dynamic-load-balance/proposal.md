# feat-kernel-dynamic-load-balance

## Why

双线路（IP 直连 + service 直连）目前只做主/备切换：service 线路只有在所有直连线路被排除时才被选中，无法在两条都可用的线路上按承载能力分担流量，也无法把慢线路的异常自然避开。

maintainer 2026-12-24 要求：双路同时工作，哪条线路能承载的数据多就自动多分配；线路异常也要纳入算法；算法必须符合人类直觉。

## What Changes

- 在 `RoutePolicy` 实现「容量感知的平滑加权调度 + 异常降权」：
  - 每次 `pick` 为可用线路按实时拟合带宽/带权估计与失败惩罚计算调度权重；
  - 使用平滑加权轮询（smooth weighted round-robin）在请求之间交错分配，长期比例贴合容量，小样本也按顺序轮转，不出现「连续抽中同一条」的抖动；
  - 线路拟合带宽差异越大，分配比例越偏向高带宽线路；
  - 未探测线路仍按 `EXPLORE_INTERVAL` 有界探测，避免新线饿死；
  - 新近失败线路进入 `FAIL_COOLDOWN` 时被跳过（仍有健康线路时），冷却结束或全失败时回到加权池；失败惩罚 `FAIL_HALF_LIFE` 衰减；
  - 单请求失败后 `excluded` 仍阻止同请求重复选同线路。
- service 直连线路从「仅兜底」改为与直连线路同池竞争；`RouteTarget::Service` 仍保留自有 HTTPS 转发路径。
- `Choice` 新增/沿用可解释 reason（`weighted-capacity` / `explore-unproven` / `failed-cooldown-fallback` 等），事件仍产出 `route_changed` 与 route。
- 调整并新增单测与集成测试：容量比例分配、异常线路自动降权/冷却、恢复、小样本轮转、单请求排除、service 与直连同池。
- 文档/规格更新：`docs/kernel-load-balance.md`、`openspec/specs/client/spec.md`；保留旧 `fix-kernel-proxy-failover-magpie` 归档不变。

## Non-goals

- 不改变 wire-v3 协议、代理传输实现、Magpie HTTP 透传；
- 不做跨请求跨进程全局负载均衡（仅在单客户端策略内）；
- 不引入随机选择（保持可复现、可解释）。
