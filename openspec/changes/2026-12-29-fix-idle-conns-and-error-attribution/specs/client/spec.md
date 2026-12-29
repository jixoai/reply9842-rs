# client delta

### Requirement: 直连传输错误不被错误表述为 protocol violation

客户端直连拨号的 TCP/TLS 超时与 TLS 握手失败 SHALL 保留传输层原始可读文本（如 `TLS handshake timed out after 5s`、`TLS handshake failed: ...`），不得被包装为 `protocol violation:`，也不得在直连路径误归因给代理。代理路径继续使用 `proxy error:` / `PROXY TUNNEL` 归因。

#### Scenario: 直连 TLS 握手超时文本
- GIVEN 直连线路连接一个接受 TCP 但不完成 TLS 的地址
- WHEN 拨号超时
- THEN 记录文本为 `TLS handshake timed out after 5s`，不含 `protocol violation`，不归因代理

#### Scenario: 服务端 max-conns 拒绝连接
- GIVEN 服务端在 accept 阶段关闭新连接（TCP reset）
- WHEN 客户端直连拨号
- THEN GUI 将 failure cause 归为 transport，而不是 其它