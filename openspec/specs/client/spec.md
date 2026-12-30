# client Specification

## Purpose
客户端能力契约：代理线路拨号与 SNI、代理线路目标 authority 远端解析、双线路故障切换与恢复、客户端线路配置继承全局拨号参数，以及面向 gateway HTTP 级 9842 的协商透传与可选客户端协商。

## Requirements

### Requirement: 代理线路拨号与 SNI

客户端 SHALL 将 proxy 线路的 server authority 交给代理远端解析（不本地解析目标），并在构建 route 时保留配置的 server_name/insecure；dial 失败按代理/直连归因并触发线路降权与切换。代理不支持 QUIC 时 MUST 明确拒绝（不白等握手）。

#### Scenario: 代理线路失败归因
- GIVEN proxy 线路连接未启动的代理或 CONNECT 返回 407
- WHEN 请求拨号
- THEN 失败记录以 proxy error 开头并包含代理地址，且该线路被降权、请求可切换其他线路

### Requirement: 双线路自动切换可观测

客户端请求记录与事件 SHALL 在发生切换时记录 `route` 与 `route_changed` 事件；测试 MUST 覆盖「主线路成功→故障→service 续行→主线路恢复」的完整状态流。

#### Scenario: 切换事件
- GIVEN primary 已 proven 后被关闭
- WHEN 下一请求
- THEN 事件包含从 primary 到 service 的 route_changed， Completed 记录 route=service 且 status=200

### Requirement: 双线路容量感知动态负载均衡

客户端 `RoutePolicy` MUST 让所有健康隧道线路（`direct`/`proxy`）同时承载流量，按线路承载能力动态分配而非固定主/备；`RouteTarget::Service`（HTTPS 直连）MUST 仅作为兜底线路，在不存在可用隧道线路时才被选择：
- 每次选择以近期成功拟合的完成时间估算 `est(bytes)` 与失败惩罚 `penalty(t)` 计算权重 `1 / max(est * penalty, MIN_ESTIMATE_MS)`；拟合带宽越大/估算耗时越低的线路获得越多请求；
- 使用平滑加权轮询（smooth weighted round-robin）逐请求交错分配，长期比例贴合权重；同权重时轮转，不偏向配置首条；
- 线路近期失败时降权并在 `FAIL_COOLDOWN` 内被跳过（仍有健康线路时）；全部线路冷却时才进入 `failed-cooldown-fallback` 应急选择；冷却结束重新参与竞争，成功立即清零失败计数；
- 未证明线路按 `EXPLORE_INTERVAL` 获得有界探测机会；
- 单请求 `excluded` 列表禁止同一请求重试同一线路；
- 每次选择产出可解释 `reason`（`weighted-capacity`、`weighted-capacity-after-downweight`、`explore-unproven`、`failed-cooldown-fallback`、`service-fallback`）；纯 service 配置仍可选。

#### Scenario: 双线路按承载能力分担
- GIVEN 两条隧道线路均已 proven，线路 A 拟合带宽约为线路 B 的 3 倍
- WHEN 连续发起大量请求
- THEN 请求按约 3:1 比例分配且逐请求平滑交错，不出现一长串全走同一条。

#### Scenario: 线路异常降权
- GIVEN 两条隧道线路正常分担
- WHEN 线路 A 连续失败
- THEN 后续请求在冷却期绕开 A 走 B；冷却结束或 A 成功恢复后重新参与按权重分配。

#### Scenario: service 线路仅作兜底
- GIVEN 配置健康的 direct 隧道线路与 service 线路
- WHEN 连续请求
- THEN 所有请求均由 direct 隧道线路承载，service 线路不参与选路；direct 被排除或冷却时 service 才被选中并标注兜底原因。
