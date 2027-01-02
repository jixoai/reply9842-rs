# client Specification (delta: fix-route-failover-resume)

## ADDED Requirements

### Requirement: 本地瞬时拨号失败必须尝试其他线路

客户端在一次请求的拨号阶段遇到本地瞬时资源错误（`EADDRNOTAVAIL`、`EADDRINUSE`、pool wait 超时）时 MUST 只把当前线路加入本次请求的 `excluded`，继续选择其他未尝试线路；MUST NOT 在仍有未尝试线路时直接返回 502，也 MUST NOT 因这类错误降权该线路。

#### Scenario: 源地址不可用但备用线路健康
- GIVEN 线路 A 绑定一个未分配的本机源地址（`EADDRNOTAVAIL`），线路 B 健康
- WHEN 请求首先选中 A
- THEN 请求继续选择 B 并成功完成；A 的失败计数保持 0，`record.route` 为 B

### Requirement: RESUME 必须能回退到其他隧道线路

响应 head 已提交后发生可恢复断线时，客户端 MUST 先尝试记录线路，再按「同 server 的其他隧道线路 → 其他隧道线路」顺序尝试，直到 `MAX_RESUME_ATTEMPTS` 用尽；service 线路 MUST NOT 作为 RESUME 候选。记录线路仍健康时 MUST 优先继续它。

每个候选线路在一次请求内最多尝试一次；`RESUME` 返回 miss 时可继续下一候选，所有候选 miss 后才报 `ResumeMiss`。切换候选 MUST 发出 `RouteChanged`（reason `resume-failover`），最终成功 MUST 将 `record.route` 设为实际完成线路；原记录线路记一次失败，最终线路记成功样本。

#### Scenario: 记录线路被切断，备用路径可用
- GIVEN 初始响应经线路 A 返回部分字节后连接被切断，且 A 的后续拨号失败
- WHEN 客户端执行 RESUME
- THEN 第 1 次尝试 A 失败，第 2 次尝试线路 B 并从下游已写偏移继续，响应完整结束；事件包含 `resume-failover` 的 `RouteChanged` 与 attempt=2 的 `Resumed`

#### Scenario: 记录线路仍健康
- GIVEN 响应在线路 A 中断，但 A 仍可重新拨号
- WHEN 客户端执行 RESUME
- THEN 只使用 A，不漂移到其他线路

### Requirement: GUI 实时客户端必须请求 RESUME

GUI 实时 listener 的 `FeaturePolicy` MUST 为 `resume: On`（并保持 `delta: On`、`replay: On`、`downlink_zstd: Off`）；一次性线路探测策略保持 `resume: Off`、`replay: Off`。GUI SHALL 通过单一 `live_features()` 定义启动策略，测试 MUST 断言该策略。

#### Scenario: 实时启动请求保留与续传
- GIVEN GUI 启动实时 listener
- WHEN 检查其 feature policy
- THEN `resume` 为 `On`，服务端协商到 RESUME 后请求带 `RESUME_ENABLED`

### Requirement: 大请求响应头等待必须覆盖服务端分档

客户端 session 响应头 deadline MUST 不低于服务端大请求档位（180 秒）；HTTP 外层 pre-body deadline MUST 覆盖该 session 等待与拨号。当前实现分别为 190 秒和 200 秒。

#### Scenario: 大上下文等待首帧
- GIVEN 请求体 ≥ 1 MiB，服务端使用 180 秒响应头档位
- WHEN 上游在 150 秒后才产生响应头
- THEN 客户端仍等待并接收响应，不因 120/130 秒本地 deadline 提前断开

## MODIFIED Requirements

### Requirement: 双线路自动切换与恢复
客户端请求记录与事件 SHALL 在发生切换时记录 `route` 与 `route_changed` 事件；除 pre-head 选路切换外，响应 head 后的 RESUME 跨线路回退同样 SHALL 记录最终 `route`（见 RESUME 要求）。测试 MUST 覆盖「主线路成功→故障→备用线路续行→完整响应」的状态流。
