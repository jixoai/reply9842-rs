# Tasks: feat-completion-time-routing

- [x] 1.1 以统一完成时间模型替换固定 service 兜底/隧道优先选路；每条线路按字节域拟合 `overhead + bytes/bandwidth`
- [x] 1.2 为每次 pick 引入精确在途字节预留 token，并在成功/失败/取消/重试路径释放；重复 outcome 不重复计入样本
- [x] 1.3 成功样本拆分 connect/send/head-wait/download 阶段、小响应延迟窗口、5 分钟滑动窗口与最多 24 条样本裁剪；带宽拟合排除连接与头等待，采用 recency 权重/稳健回归或加权中位数、离散度与过期不确定性、并发上限槽位等待
- [x] 1.4 保留失败冷却、衰减惩罚、探索探测、excluded 与可解释 reason
- [x] 2.1 单测覆盖延迟+压缩优先、service 竞争、积压溢出、连接时间不计入带宽、小响应延迟保留、离群点稳健、过期降权、并发上限、窗口过期、零字节预留
- [x] 2.2 集成测试覆盖 direct 积压时将请求溢出到 service
- [x] 2.3 更新 client/transport 规格与 `docs/kernel-load-balance.md`、`docs/kernel-proxy-failover-magpie.md`
- [x] 3.1 `cargo fmt --all -- --check`、client/session/cli 测试、clippy、workspace check 通过（全量测试以最新运行结果为准）
- [x] 3.2 `nsh check` 与 `nsh test App.test.tsx`（112 项）通过；GUI 未受后端改动的界面影响
