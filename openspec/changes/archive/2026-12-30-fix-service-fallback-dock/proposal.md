# fix-service-fallback-dock

## Why

1. `HTTPS 直连`（`RouteTarget::Service`）实际是普通 HTTPS 明文转发，不执行 reply9842 隧道编码，也不节省流量。它最初是作为 IP 直连的兜底线路引入的，但后续容量同池调度的改动让它与隧道线路竞争并抢占正常请求：请求流里大量出现 `HTTPS 直连`、`identity`、`未压缩`、耗时 9–12s 的记录，同时 `tls handshake eof` 失败持续发生。用户明确质疑「为什么还要去使用 HTTPS 直连」。
2. 请求页 `contentMode="fill"` 的表格铺满整个内容区，但 Solid Glass 的 `StatusDock` 是 34pt 绝对定位浮层（另有 16pt 渐变），页面没有为底部 dock 预留高度，导致最后一行与页脚状态栏重叠。

## What Changes

- 客户端 `RoutePolicy` 仅在不存在可用的启用隧道线路（`direct`/`proxy`/`relay`）时才选择 `RouteTarget::Service`；隧道线路健康时 service 线路不参与容量竞争、不探索性探测；所有隧道线路被 `excluded`、失败冷却或禁用时才由 service 线路兜底。纯 service 配置仍可工作。
- 同池容量调度、失败冷却、`excluded` 与可解释 `reason` 保留给隧道线路；service 兜底选择产出明确 reason（如 `service-fallback` / `service-fallback-cooldown`）。
- 请求页及使用 `contentMode="fill"` 的页面在底部为 shell 的状态 dock 预留空间（`DOCK_HEIGHT + DOCK_RAMP_HEIGHT` 或等价布局约束），避免请求流最后一行与底部状态栏重叠；不改变无 dock 的其它 shell 行为。通过 shell 的布局能力/常量而不是复制魔法数字。
- 增加回归测试：service 不与健康隧道线路争抢、主隧道失败后 service 兜底、纯 service 可用；请求页表格底部落在状态栏之上。

## Non-goals

- 不删除 `RouteTarget::Service` 或改变其明文 HTTPS 转发协议语义。
- 不修改默认线路数量和配置导入导出格式；不引入可变长度托盘标题。
