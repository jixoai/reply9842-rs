# fix-idle-conns-and-error-attribution

## Why

生产环境的 Rust 服务端在 `max_conns=32` 的连接名额被长时间空闲（TCP 建立后不再发帧）的连接占满后，新连接会在 TLS 握手前被直接关闭。客户端看到的可能是 EOF/reset，过去被显示成 `protocol violation: TLS handshake timed out after 5s`（直连）或代理侧“CONNECT 200 后无 TLS”，既掩盖了真正的服务端容量耗尽，也把传输层的超时/握手失败错误地归为协议违规。

## What Changes

- 服务端对每个已连接会话执行 `idle_timeout`（默认 120s，对齐 `docs/wire-v3.md` §9）空闲回收：在等待客户端帧（握手、空闲、响应流发送期间等待 CANCEL/PING）时按无活动超时关闭会话，释放 `max_conns` permit；服务端发送响应帧同样算活动，避免慢流被误杀。
- 客户端直连路径的 `TransportError::Timeout` 与 `TransportError::Tls` 不再包装成 `protocol violation:`，保留 `TLS handshake timed out after 5s` / `TLS handshake failed: ...` 的原始可读文本，不再错误归因代理。
- GUI 失败分类把裸 TCP reset（服务端 accept 阶段拒绝连接）归入 transport，而不是 其它。
- 测试：新增 `r9842-server/tests/idle_conns.rs` 复现“空闲连接占满 max-conns → 新连接被拒”和“PING/流式响应保持活跃”的行为；更新 tunnel 单测断言直连超时不是 protocol violation；GUI CLIENT_FAILURES 增加 reset 用例。

## Non-goals

- 不改 wire-v3 协议帧格式或 `max_conns` 上限语义。
- 不修改 Go 服务端、生产部署服务或代理配置。
- 不新增 CLI flag（使用 `ServerOptions.idle_timeout` 并在文档落脚）。