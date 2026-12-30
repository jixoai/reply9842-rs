# transport Specification

## Purpose
传输层能力契约：HTTP/HTTPS CONNECT 与 SOCKS5/SOCKS5h 代理拨号（含认证与远端 DNS）、代理线路拒绝 QUIC，以及 gateway HTTP 级 9842 协商透传（隧道与 service 直连线路）。

## Requirements

### Requirement: 代理线路支持 HTTP/HTTPS CONNECT 与 SOCKS5（含认证）

传输层 SHALL 支持 `http://`、`https://` 与 `socks5://` / `socks5h://` 代理；代理 URL 可带 `user:pass@`（http/https 用 `Proxy-Authorization: Basic`，SOCKS5 用 RFC 1929 用户名密码）。`https://` 代理 MUST 与代理端点完成 TLS 后发送 CONNECT（默认校验证书，可通过 route 的 insecure 配置放宽）。代理只承载 TCP；QUIC 经代理 MUST 明确拒绝。

#### Scenario: HTTP CONNECT 代理端到端
- GIVEN 一个可用的本地 HTTP CONNECT 代理与目标隧道服务
- WHEN 客户端以 router 的 proxy 线路发起请求
- THEN 代理收到 CONNECT target:port，隧道建立后请求成功且记录 route 为该代理线路

#### Scenario: HTTPS 代理端到端
- GIVEN 一个 HTTPS（TLS）代理，客户端配置 `https://` 且允许自签
- WHEN 拨号
- THEN TLS 握手到代理成功后发送 CONNECT，并向目标完成 reply9842 隧道握手

#### Scenario: SOCKS5 与认证
- GIVEN SOCKS5 代理要求用户名密码或免认证
- WHEN 使用 `socks5://user:pass@host:port` 或 `socks5://host:port` 拨号
- THEN 完成 RFC1928 CONNECT 与可选 RFC1929 认证后连通目标

#### Scenario: 代理拒绝与不支持协议
- WHEN 代理返回 407/403、不转发、拒绝连接或 SOCKS5 拒绝认证
- THEN 返回带代理归因的可读错误，不显示为 protocol violation

### Requirement: 代理线路目标 authority 交给代理解析

代理线路 SHALL 把配置的目标 `host:port` 作为 authority 传给代理（远程 DNS），不得因本地 Fake-IP 解析把 CONNECT 目标改成 198.18.0.0/15 等假地址；本地解析仅在代理不支持/回退场景中使用，并保留错误归因。

#### Scenario: 域名目标经代理
- GIVEN route.server 是域名且本机系统 DNS 返回 Fake-IP
- WHEN 经 HTTP CONNECT 代理拨号
- THEN CONNECT 的 authority 为配置的域名 host:port，由代理解析

### Requirement: 双线路故障切换与恢复

客户端 SHALL 在主线路（direct/proxy 隧道）失败后自动切换到 service 直连线路并完成请求；主线路已持续失败时，后续请求 MUST NOT 被同一路线的完整 dial 超时阻塞，应直接由可用线路承载；主线路恢复（成功探测/样本）后应可重新参与竞争并在更优时切回。所有切换 MUST 在响应 head 未提交前完成，且记录 route/route_changed 事件。

#### Scenario: 主线路瘫痪后切换并持续可用
- GIVEN 配置 direct 主线路与 service 线路，主线路已成功过若干请求
- WHEN 主线路随后不可达（连接拒绝/超时）
- THEN 当前请求在 dial 失败后自动改用 service 线路成功，后续请求在 direct 冷却期直接走 service，不在死线路上反复等满超时

#### Scenario: 主线路恢复
- GIVEN 请求已在 service 线路成功
- WHEN 主线路恢复并成功一次探测/请求
- THEN 路由策略能再次选择主线路（在估计更优时），无需重启客户端

### Requirement: 客户端线路配置继承全局拨号参数

CLI `-route` 追加的线路 SHALL 继承全局 `-server-name` 与 `-insecure`（显式按 route 需要），使 `-route 'local-proxy:proxy:<ip>:28443|http://127.0.0.1:3128'` 在 `-server-name` 指定证书域名时不会因 SNI 退化为 IP 而失败；各 route 自己的字段优先。

#### Scenario: 代理线路继承 SNI
- GIVEN `-server 198.51.100.20:28443 -server-name edge.example.com -route 'local-proxy:proxy:198.51.100.20:28443|http://...'`
- WHEN 构建配置
- THEN default 与 local-proxy 两条线路的 SNI 都是 edge.example.com

### Requirement: gateway HTTP 级 9842 协商透传

隧道与 service 直连路径 SHALL 逐字节透传 gateway 的 HTTP 级 RFC 9842 字典协商头（`X-Magpie-Keep-Body`、`X-Magpie-Kept-Body`、`Available-Dictionary`、`X-Magpie-Body-Digest`、`X-Magpie-Dictionary-Miss`）、重复头与 `Content-Encoding: dcz`/`zstd` 的 body，不按 zstd/dcz2 解码、不改写 body 或状态码；响应中的 400 + `X-Magpie-Dictionary-Miss` 与多值 `X-Magpie-Kept-Body` 必须原样返回。

#### Scenario: 隧道透传 gateway 协商
- GIVEN 客户端发送带 5 个 gateway 头与伪 dcz body 的请求经隧道服务端
- WHEN 请求到达上游
- THEN 上游收到等价头、原样 body 与正确状态；400 miss 与多值响应头原样回到客户端

#### Scenario: service 线路透传 gateway 协商
- GIVEN 客户端经 service（HTTPS ALPN http/1.1）线路发送带 gateway 头/body 的请求
- WHEN 上游返回 200/400 带 gateway 响应头
- THEN 与隧道路径等价地逐字节透传

### Requirement: gateway HTTP 级客户端协商（可选）

当 Rust 客户端以 gateway 协议上游为直接目标（或经 service 线路到 gateway）且存在可用字典时，MAY 发起 RFC 9842 HTTP 级字典协商（`Keep-Body`/`Kept-Body`/`Available-Dictionary`/`Body-Digest` + `Content-Encoding: dcz`/`zstd`），并在 400 miss 时重发全量、415 时停止 dcz；实现 MUST 与 gateway `remote_dict.go` 语义一致（40 字节 dcz 头 = 8 字节 magic + SHA-256(dict)；仅 ≥16 KiB body；同 key/地址作用域）。

#### Scenario: 客户端协商启用与降级
- GIVEN 面向 gateway 上游的线路启用 HTTP 级字典协商
- WHEN 首个大 POST 获响应 `X-Magpie-Kept-Body`，后续请求共享足够内容，或上游返回 400 `X-Magpie-Dictionary-Miss`
- THEN 后续请求以 `Content-Encoding: dcz` + `Available-Dictionary` + `X-Magpie-Body-Digest` 发送缩小后的 body；miss 时自动重发全量且不损坏请求
