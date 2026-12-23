# fix-kernel-proxy-failover-magpie

## Why

三件与 reply9842-rs 内核正确性直接相关的问题在 2026-12-23 的核查中暴露：

1. **代理模式**
   - 传输层只实现了明文 HTTP `CONNECT`；`https://` 被直接拒绝、`socks5://` 只解析不拨号、URL 里的 `user:pass@` 被拒绝。Go 版本三类都支持（含认证）。
   - 对本地代理实测发现：`CONNECT 200` 之后 Clash 可能把流量送进到不了目标端口的节点（本机 `154.81.12.236:28444` 经 Clash Verge 实测 CONNECT 200 后无 TLS 字节；直连同一目标成功）。当前错误归因已能提示，但用户选 `socks5://` 或带认证的代理仍不可用。
   - CLI 的 `-route` 构造出的额外线路不继承 `-server-name` / `-insecure`：按 FDE2E 模板 `default(direct 154.81.12.236:28444, serverName fde2e.aiweb.xin)` + `-route 'clash:proxy:154.81.12.236:28444|http://127.0.0.1:17890'` 启动时，proxy 线路的 SNI 会退化成 IP，证书校验必失败。
   - 客户端 `dial_within` 对 proxy 线路仍先本地解析目标；当目标域名走 Fake-IP/Clash DNS 时拿到 198.18.x.x，CONNECT 的 authority 变成不可达的假 IP（实测 `magpie.aiweb.xin` 解析为 `43.174.*`、但启用了 Fake-IP 的环境会是 198.18.*）。代理线路应把目标 `host:port` 原样交给代理远端解析。

2. **双线路与自动切换**
   - 代码层已有 service 直连兜底与去重试；但实机 2026-12-23 测试中 `154.81.12.236:28444` 的 IP 直连不稳定（TLS/TCP 超时），走 service 线路（`fde2e.aiweb.xin:443`，经 EdgeOne，HTTP 200）可用。这个场景暴露两个问题：
     - `RoutePolicy` 选择 service 后，请求第一次在主线路失败 → `observe_failure` + `excluded` → 下一次起 service 线路按 `lowest-est-after-downweight` 胜出，但主线路每次失败都会重新把一次请求拖满 5–10 秒的 dial 超时；当前没有「刚失败过的线路的冷却/快速跳过」机制，单次失败只让 penalty 1.5×，不足以让 proxy/service 立刻赢（如果 service 只有 10s 握手 + 3s 响应，而主线路 1.5× 估算仍可能低于 service）。需要验证并确保「主线路瘫痪时后续请求直接走另一条，不反复等满超时」。
     - 测试还发现：`-local-addr` 绑定物理网卡 IP 后，**启动探测**阶段 `tunnel handshake ok` 成功，但后续首个请求仍可能等满 10 秒 `dial` 预算（`timeout while waiting for dial` / `TCP connect timed out` / `TLS handshake timed out`），说明连接池创建/超时配置与非探测路径存在差异，需要定位。
   - 无真实网络的自动化只覆盖「dead 端口 → service 线路成功」和「两条 direct 线路切换」；需要新增针对「主线路已成功若干次后瘫痪 → 自动切换且后续不再等待」「主线路恢复后自动切回」的可观测 e2e 测试；以及一次真实双线路手动/脚本实测记录。

3. **Magpie 私有 9842 兼容**
   - Magpie 的「9842」不是 reply9842 的 v3 隧道协议，而是 Magpie 之间在 HTTP 层做的 RFC 9842 Dictionary-Compressed Zstandard 协商（`yetone/magpie/internal/gateway/remote_dict.go`）：请求头 `X-Magpie-Keep-Body: dcz` 提议把 body 存作字典、响应头 `X-Magpie-Kept-Body: :base64sha256:` 表示已保存；后续请求用 `X-Magpie-Keep-Body: dcz` + `Available-Dictionary: :base64sha256:` + `X-Magpie-Body-Digest: :base64sha256:` + `Content-Encoding: dcz` 发字典压缩体；`Content-Encoding: zstd` 是无字典压缩体；服务端 400 + `X-Magpie-Dictionary-Miss: 1` 表示缺字典，客户端重发全量；415 表示不认识 `dcz` 编码。
   - 该协商要求 `User-Agent` 以 `magpie/` 开头（`magpieAsks`）。Go reply9842 server/client 的透传测试已证明隧道能逐字节转发这些头和 `Content-Encoding: dcz` 的 body（`cmd/server/passthrough_test.go`）。
   - Rust reply9842-rs 当前的 service-direct 线路是普通 HTTPS HTTP/1.1 转发，会把客户端来的头原样转发到 EdgeOne 上游（仅剥离 hop-by-hop、替换 Host），因此从「本地客户端 → 服务直连 EdgeOne → 服务端 Magpie」这条路径上，Magpie 的 HTTP 级协商**可以透传**。但 Rust **客户端自身**不会以 Magpie 协议发起协商（不会生成 `X-Magpie-*` 头，也不会产生 dcz 编码的 HTTP body）；Rust 隧道的 dcz2 是 wire-v3 内层编码，与 Magpie HTTP 头不互通。
   - 需要：明确并测试「Magpie ↔ Magpie 经 Rust 隧道的直通（equivalent to Go passthrough_test）」以及「服务直连 EdgeOne 路径的直通」；并评估/实现让 Rust 客户端在面向 Magpie 上游时可选的 HTTP 级 Magpie dcz 协商（若直连或经 service 线路到 Magpie 能节省流量），至少验证没有破坏。

## What Changes

### A. 代理传输补齐（`r9842-transport::proxy`）
- 支持 `https://` 代理（TLS 连接到代理，再做 `CONNECT`；证书校验默认启用）。
- 支持 `http://` 与 `https://` 代理的 Basic 认证（`Proxy-Authorization: Basic ...`；407 时保持清晰错误）。
- 支持 `socks5://` / `socks5h://`（RFC 1928 CONNECT，含 IPv4/IPv6/域名地址；可选 RFC 1929 用户名/密码认证）；`socks5h` 与 `socks5` 对目标均支持远端解析，沿用 authority 形式；不支持的 UDP/QUIC 仍明确拒绝。
- 代理线路拨号把配置的 `server` authority（`host:port`）交给代理/解析规则：支持远端 DNS，避免本地 Fake-IP 污染 CONNECT 目标；必要时提供本地解析回退并区分错误归因。
- 新增传输层与客户端层端到端测试：
  - 本地真实 HTTP CONNECT 代理 + 本地 TLS/FakeServer → 请求成功并记录路由；
  - 本地 SOCKS5 代理（no-auth + user/pass）→ 请求成功；
  - HTTPS 代理（TLS 自签 + `insecure`）→ 请求成功；
  - bad auth → 明确错误（407 等）；
  - 代理不可达/超时/拒绝仍保持 #22/#23 的归因与 GUI 标签。

### B. 客户端线路继承与选路
- CLI `-route` 生成的附加线路（proxy/direct/relay/service）继承全局 `-server-name` / `-insecure` / `-transport` 的合理值（proxy/direct/service 需要 SNI 与 insecure；`-server-name` 对显式不同的 server 如何使用需定义：若 `-route` 未给出自己的 SNI，则继承全局显式 `-server-name`；若未给全局 server-name，则默认 host 推导）。修正 `RouteSpec::parse` 中 `to_route()` 不带 `server_name/insecure/transport` 的问题。
- 代理线路 `dial_within`：不本地解析目标（或仅在代理不支持远端 DNS 时回退），把 `host:port` 原样送入 CONNECT/SOCKS；保留 `dns_error_for` 对本地解析回退的归因。
- 路由健康与故障切换：
  - 当主线路 dial 失败/超时，下一次请求不应再被同一条已失败线路拖满超时；评估 `RoutePolicy` 选择逻辑与「失败后立即降权/短冷却」；保证 service 线路在主线路不可用时被优先选择并可连续成功，主线路恢复后按成功样本/探测重新竞争。
  - 修复 `-local-addr` 探测成功但首个请求等满 dial 超时的问题（若为 pool create timeout 与 dial backoff 的配置矛盾则修正）。
- 新增 e2e 测试：
  - 主线路先成功多次（proven），然后注入失败（服务端关闭），下一请求在合理时间内切到 service 线路并成功；后续请求继续走 service 线路；恢复主线路后能重新切回；
  - `service` 线路作为唯一可用或 primary 失败时的端到端请求内容/响应正确性；
  - 在 loopback 用真实 `RelayServer` + 故障注入（关闭/拒绝主线路）跑通；对真实网络的验证以脚本+记录形式补在 docs/evidence（不写入 CI 网络依赖）。

### C. Magpie 9842 兼容
- 新增/扩展集成测试（Rust）：
  - 客户端 → 隧道 → 真实 `r9842-server` → 测试上游：验证 5 个 Magpie 协商头（`X-Magpie-Keep-Body`、`X-Magpie-Kept-Body`、`Available-Dictionary`、`X-Magpie-Body-Digest`、`X-Magpie-Dictionary-Miss`）、多值/重复、`Content-Encoding: dcz` + 伪 dcz body 逐字节到达上游并原样返回响应头/状态（含 400 miss、多值 `X-Magpie-Kept-Body`）。
  - 客户端 service 线（HTTPS，ALPN http/1.1）→ EdgeOne/上游透传同一组 Magpie 头与 body 的端到端测试（本地 TLS 上游假服务）。
  - 明确：Rust 隧道的 `dcz2` 是 wire-v3 编码，不与 Magpie HTTP 级 dcz 互换；两者可在同一请求链中共存（客户端上层若发 Magpie 协商，隧道层不解析 `Content-Encoding: dcz`，按不透明 body 透传；但注意 tunnel delta 的 base/history 会把 dcz body 作为 body 处理，需测试）。
- 若时间允许：为 Rust 客户端实现「面向 Magpie 上游的 HTTP 级协商」作为可选能力（feature/route 选项或自动检测 `User-Agent: magpie/`？）——先完成兼容验证与透传测试，并明确是否启用自动协商；如实现，须复用 RFC 9842 dcz 头格式（8B magic + SHA-256 dict）与 Magpie 头语义，支持 `Keep-Body`/`Kept-Body`/`Available-Dictionary`/`Body-Digest`/`Dictionary-Miss` 及 415 降级，并有本地 Magpie 协议测试向量。

### D. 验证与文档
- OpenSpec specs 增量（transport / client / server 相关 requirements）。
- 新增 docs/evidence 或 README 章节说明：代理支持的协议与认证、双线路行为与实测记录、Magpie HTTP 级协商与 Rust v3 dcz2 的区别和透传保证。
- 跑全 workspace 测试、fmt、clippy；GUI `nsh check` / `nsh test`（若改 GUI 文案/校验）；`-local-addr` 与代理已有 GUI 测试保持通过。

## Non-goals
- 不把 Rust wire-v3 隧道协议改成 Go 的 ALPN `/1` `/2` 或 Magpie 私有 `dcz` 帧格式；不实现 Magpie 应用层路由/密钥/会话逻辑（仅处理 HTTP 层字典协商透传/可选客户端协商）。
- 不改动生产 Go 端 `/opt/reply9842`、`/var/lib/rfc9842-reply`、unit，不占用 18899/18900 端口。
- 不给 Token API 模板增加 proxy 线路（产品仍用直连 + service 双线路）。
