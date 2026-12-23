# client Specification

## Purpose
客户端能力契约：代理线路拨号与 SNI、代理线路目标 authority 远端解析、双线路故障切换与恢复、客户端线路配置继承全局拨号参数，以及面向 Magpie HTTP 级 9842 的协商透传与可选客户端协商。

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
