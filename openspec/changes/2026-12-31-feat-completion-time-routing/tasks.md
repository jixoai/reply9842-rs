# Tasks: feat-completion-time-routing

- [x] 1.1 以统一完成时间模型替换固定 service 兜底/隧道优先选路；每条线路按字节域拟合 `overhead + bytes/bandwidth`
- [x] 1.2 为每次 pick 引入精确在途字节预留 token，并在成功/失败/取消/重试路径释放
- [x] 1.3 成功样本增加 5 分钟滑动窗口裁剪，过期后重拟合
- [x] 1.4 保留失败冷却、衰减惩罚、探索探测、excluded 与可解释 reason
- [x] 2.1 单测覆盖延迟+压缩优先、service 竞争、积压溢出、窗口过期、零字节预留
- [x] 2.2 集成测试覆盖 direct 积压时将请求溢出到 service
- [x] 2.3 更新 client/transport 规格与 `docs/kernel-load-balance.md`、`docs/kernel-proxy-failover-magpie.md`
- [x] 3.1 `cargo fmt --all -- --check`、client 118 项单测/集成、cli 49 项、clippy、workspace check 全部通过
- [x] 3.2 `nsh check` 与 `nsh test App.test.tsx`（112 项）通过；GUI 未受后端改动的界面影响
