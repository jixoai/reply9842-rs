# Tasks: fix-idle-conns-and-error-attribution

- [x] 1.1 新增 `ServerOptions.idle_timeout`（默认 120s）并为服务端 `FrameReader` 增加按读活动重置的空闲读取超时
- [x] 1.2 服务端 session 的握手/空闲/响应等待均使用 idle 读取；服务端成功写帧也计入连接活跃
- [x] 1.3 新增 `crates/r9842-server/tests/idle_conns.rs`：空闲 timeout 释放 permit；PING 保持活跃；慢流响应不被误杀
- [x] 1.4 客户端 `transport_error_on`：直连 Timeout/TLS 改为透明 `SessionError::Io`，不打印 `protocol violation:`，不误归因代理
- [x] 1.5 GUI `failureCause` 将 `Connection reset by peer` 归入 transport 并补 CLIENT_FAILURES 用例
- [x] 1.6 跑 cargo fmt/clippy/workspace tests、native tests、GUI check/tests 并收口提交