# Tasks: fix-kernel-proxy-failover-magpie

## 0. 复现与证据
- [x] 0.1 记录代理失败根因与复现（本地代理对 198.51.100.20:28443、socks5/https 支持缺口、CLI -route SNI 继承缺口）
- [x] 0.2 记录双线路实机证据（主线路失败时 service 200；-local-addr 首请求 dial 超时）

## 1. 代理传输补齐
- [x] 1.1 `ProxySpec` 支持 `https://` 与 `user:pass@`（http/https basic、socks5 user/pass），保留拒绝非法输入
- [x] 1.2 实现 HTTPS 代理：TLS 连接到代理后 CONNECT，证书校验可配（支持 `insecure`）
- [x] 1.3 实现 SOCKS5/SOCKS5H：RFC1928 CONNECT（IPv4/IPv6/域名）+ RFC1929 认证
- [x] 1.4 代理 dial 远端解析目标（authority 原样传入），避免本地 Fake-IP；保留清晰错误归因
- [x] 1.5 传输层 + 客户端端到端测试（HTTP CONNECT、HTTPS 代理、SOCKS5 no-auth/auth、407/拒绝）
- [x] 1.6 GUI/Native 校验文案更新：允许 http/https/socks5/socks5h 与认证；更新 App.test.tsx / 原生测试

## 2. 线路继承与双线路切换
- [x] 2.1 CLI `-route` 额外线路继承 `-server-name` / `-insecure`（按 kind 合理规则）
- [x] 2.2 修复/验证 `-local-addr` 首请求等满 dial 超时（pool timeout 与 dial budget 协调）
- [x] 2.3 RoutePolicy 失败后快速切换：主线路故障时后续请求不再反复等满超时；主线路恢复可切回
- [x] 2.4 双线路 e2e：主线路 proven → 故障 → 切 service 成功 → 持续走 service；恢复后切回
- [x] 2.5 真实/准真实脚本验证并保存证据（不把外部网络依赖放进 CI 单测）

## 3. gateway 9842 兼容
- [x] 3.1 Rust 隧道全链路 passthrough 测试（5 个 X-gateway 头、重复头、Content-Encoding dcz、伪 dcz body、400 miss 响应、多值响应头）
- [x] 3.2 service 线路（HTTPS）gateway 头/body 透传测试
- [x] 3.3 验证/明确 Rust 客户端不发起 gateway HTTP 级协商（与 Go 参考一致，由本地 gateway 作为 Remote gateway 发起），内核逐字节透传协商头与 dcz body；实机验证 CDN edge 服务线协商可用
- [x] 3.4 文档说明 v3 dcz2 与 gateway HTTP dcz 的边界与兼容结论

## 4. 收口
- [x] 4.1 更新 OpenSpec specs 增量并 validate
- [x] 4.2 `cargo test --workspace --all-features`、fmt、clippy、GUI nsh check/test 全绿
- [x] 4.3 汇总证据与未决项（见 docs/kernel-proxy-failover-dictionary.md）
