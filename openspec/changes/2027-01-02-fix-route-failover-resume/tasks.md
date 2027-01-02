# Tasks: fix-route-failover-resume

- [x] 1.1 复现并锁定 GUI `resume: Off`：抽出 `live_features()`，实时 listener 改为 `resume: On`，探针策略保持不变；新增无网络策略断言
- [x] 1.2 客户端本地瞬时拨号失败改为排除当前线路并继续下一线路；新增 `EADDRNOTAVAIL` → 健康线路回归
- [x] 1.3 客户端 RESUME 候选扩展到其他隧道线路（记录线路优先、同 server 优先、service 排除），覆盖 miss/非可恢复错误/成功路径的 route 与计费
- [x] 1.4 新增「记录线路断开后 RESUME 切备用线路」本地复现测试（一次性 TCP relay 断开直连路径）
- [x] 1.5 服务端上游响应头按 90s/180s 分档、上游 body 静默 600s；`RESUME_INFO.upstream_error` 传递失败并让客户端终态退出
- [x] 1.6 更新 `docs/wire-v3.md`、`docs/phase1-contracts.md`、client/session/tunnel/event 注释与 OpenSpec client/server 规格
- [x] 2.1 `cargo test -p r9842-client --test resume --test e2e --test pool` 通过（37 项）
- [x] 2.2 `cargo test -p r9842-client --lib` 通过（130 项）
- [x] 2.3 `cargo test -p r9842-server --lib options::` 与 `--test resume_disk` 通过（9 + 5 项）
- [x] 2.4 `cargo fmt --all -- --check`、`cargo clippy -p r9842-client -p r9842-server --all-targets`、GUI native `cargo test`（39 项）通过；`nsh check` 被本机 nsh 0.10.1 与 `nsh-core` 0.11.1 的版本门挡住，本次未改 TS，native 测试已覆盖策略
- [ ] 3.1 版本与发布（0.2.19 / GUI 1.0.14）按 Owner 决定执行
