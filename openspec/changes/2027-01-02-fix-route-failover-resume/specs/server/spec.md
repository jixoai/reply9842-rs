# server Specification (delta: fix-route-failover-resume)

## ADDED Requirements

### Requirement: 上游响应头与响应体超时必须对齐 Go 语义

服务端等待上游响应头 MUST 按请求体大小分档：小于 1 MiB 为 90 秒，大于等于 1 MiB 为 180 秒（`head_timeout` 作为程序化上限，默认 180 秒）。读取上游响应体时 MUST 允许最长 600 秒无数据，而不是 120 秒；后者会把仍在思考的 LLM/SSE 流误判为死连接。

#### Scenario: 大请求获得长档位
- GIVEN 请求体恰好 1 MiB
- WHEN 计算上游响应头 deadline
- THEN 使用 180 秒档位；1 MiB - 1 字节使用 90 秒档位

#### Scenario: 上游静默两分钟不判死
- GIVEN 上游已发送响应头，随后 150 秒没有新帧
- WHEN 服务端读取响应体
- THEN 连接保持，等待后续数据，不发送 `UPSTREAM_TIMEOUT`

### Requirement: RESUME_INFO 必须携带已发生的上游错误

若保留条目已因上游失败而终止，`RESUME_INFO.upstream_error` MUST 携带该失败文本，而不是固定空串；客户端据此判断续传无法产生更多字节并终态退出。

#### Scenario: 上游已失败后的续传
- GIVEN 上游在响应体中失败，保留条目的 buffer 记录了错误
- WHEN 客户端发送 `RESUME`
- THEN `RESUME_INFO.upstream_error` 非空，客户端只报告一次失败而不再重试三次
