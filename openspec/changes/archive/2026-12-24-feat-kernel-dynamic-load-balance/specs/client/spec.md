# client delta

### Requirement: 双线路容量感知动态负载均衡

客户端 `RoutePolicy` MUST 在每条线路可用时按线路承载能力动态分配请求，而不是固定主/备：
- 每次选择基于该线路的近期成功拟合（带宽/估算耗时）与失败惩罚计算权重；拟合带宽越高、估算耗时越小的线路获得越多请求；
- 使用平滑加权轮询（smooth weighted round-robin）逐请求交错分配，长期比例跟随权重，同权重时轮转而非偏向首条；
- 线路近期失败时降权并在冷却期跳过（仍有其它健康线路时）；冷却结束后重新参与竞争，成功立即清零失败计数；
- 未证明线路按 `EXPLORE_INTERVAL` 获得有界探测机会；
- 单次请求 `excluded` 列表仍禁止同一请求重试同一线路；
- 每次选择产出可解释 `reason`（如 `weighted-capacity`、`explore-unproven`、`failed-cooldown-fallback`）。

#### Scenario: 双线路按承载能力分担
- GIVEN 两条线路均已 proven，线路 A 拟合带宽约为线路 B 的 3 倍
- WHEN 连续发起大量请求
- THEN 请求按约 3:1 比例分配且逐请求交错，不出现一长串全走同一条。

#### Scenario: 线路异常降权
- GIVEN 两条线路正常分担
- WHEN 线路 A 连续失败
- THEN 后续请求在冷却期绕开 A 走 B；冷却结束或 A 成功恢复后重新参与按权重分配。

#### Scenario: service 线路同池
- GIVEN 配置 direct 与 service 两条线路
- WHEN 两条线路均健康
- THEN service 线路也与 direct 同池按容量分配，而不再仅在所有 direct 被排除时才启用。
