# client Specification (delta: fix-service-fallback-dock)

## ADDED Requirements

### Requirement: HTTPS 直连仅作为隧道不可用时的兜底线路

客户端 `RoutePolicy` MUST 仅在不存在可用的启用隧道线路（`direct`/`proxy`/`relay`）时才选择 `RouteTarget::Service` 线路；隧道线路健康时 service 线路 MUST NOT 参与容量竞争或抢占请求。当所有隧道线路因 `excluded`、失败冷却或未启用而不可用时，service 线路 SHALL 兜底承载请求；纯 service 配置 MUST 仍可正常选择。

#### Scenario: 健康隧道线路独占流量
- GIVEN 配置一条健康的 direct 隧道线路与一条 service 线路且两者均已采样
- WHEN 连续发起多个请求
- THEN 所有请求均由 direct 隧道线路承载，service 线路不参与选路。

#### Scenario: 隧道故障时 service 兜底
- GIVEN 配置 direct 主线路与 service 兜底线路，direct 已健康运行后进入失败冷却
- WHEN 下一请求选路
- THEN 该请求由 service 线路承载并成功返回，reason 标明兜底。

#### Scenario: 纯 service 配置可用
- GIVEN 仅启用一条 service 线路
- WHEN 请求选路
- THEN service 线路被选中并完成转发。

### Requirement: 请求页全高布局避让状态栏

请求页（`contentMode="fill"`）的表格与滚动区域 SHALL 在底部为 Solid Glass 状态 dock（含其渐变区）预留空间，内容底边 MUST 位于 dock 顶边之上，不得与底部状态栏重叠；不改变无 dock 的其它 shell 行为。

#### Scenario: 请求流最后一行不与状态栏重叠
- GIVEN 请求页在 macOS 窗口中以 `contentMode="fill"` 渲染且状态 dock 显示
- WHEN 测量请求页内容/表格与状态 dock 的布局
- THEN 内容底边小于或等于 dock 顶边（`dock.y`），无重叠。
