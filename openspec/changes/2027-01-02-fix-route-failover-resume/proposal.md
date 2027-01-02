# fix-route-failover-resume

## Why

gaubee-m6 报告的请求完全断开（`ECONNREFUSED`、响应中途 `ECONNRESET` / `other side closed`）复现出四个 Rust 侧差异，而不是版本升级能解释的：

1. GUI 的实时 listener 一直以 `resume: Off` 启动。服务端因 replay 仍在保留响应，但客户端从不发 `RESUME_ENABLED`，响应中途断线后立刻截断，永远不会续传；生产 Rust 服务端 `resume_replays: 0`，Go 服务端同期有数百条 RESUME。
2. 本地瞬时拨号错误（`EADDRNOTAVAIL` / `EADDRINUSE` / pool wait）直接 502，即使另一条线路健康；Go `getConn` 会走遍所有线路才失败。
3. RESUME 只回原线路。香港节点的直连 IP 被墙切断后，同一台服务器的代理路径仍可能可用，但客户端在死线路上重试 3 次后失败。
4. 服务端上游响应体静默 120 秒就被 `UPSTREAM_TIMEOUT` 杀掉，而 Go 的上游预算是 10 分钟；大请求响应头也只有统一 120 秒，没有 Go 的 90 秒/180 秒分档。

## What Changes

- GUI 实时策略改为 `resume: On`，并抽出 `live_features()` 让测试锁定该策略；探针仍保持 `resume/replay: Off`。
- 本地瞬时拨号失败只把当前线路加入本次请求的 `excluded`，继续选择下一条线路；全部线路试过才失败，且不降权该线路。
- RESUME 候选顺序：记录线路 → 同 server 的其他隧道线路 → 其他隧道线路；service 线路排除。每个候选最多一次，`RESUME` miss 可继续下一候选；成功后记录最终线路并发出 `route_changed`（reason `resume-failover`）。原线路记失败、最终线路记成功样本，避免把续传字节记到已断线路上。
- 客户端 response-head/session deadline 提升到 190 秒、HTTP 外层 200 秒，覆盖服务端 180 秒大请求档位。
- 服务端上游响应头改为按请求体大小分档（<1MiB 90s，≥1MiB 180s），上游 body 静默默认改为 600s；`RESUME_INFO.upstream_error` 传递已发生的上游错误，客户端将其视为终态，不再无意义续传三次。
- 回归测试覆盖：本地瞬时拨号切线路、记录线路断开后 RESUME 切到备用线路、GUI 实时策略 resume 开启、服务端超时档位。同步规格与文档。

## Non-goals

- 不修改 wire 协议版本、帧格式或 Go 生产服务端。
- 不改变路由的完成时间竞价公式、GUI 请求表布局或托盘统计。
- 不引入 QUIC 自动选择；生产 Rust 服务端仍只开 TCP。
