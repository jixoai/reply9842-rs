# Tasks: feat-kernel-dynamic-load-balance

- [x] 1.1 设计容量权重与平滑加权轮询算法（`weight = capacity / penalized_est`，平滑分配，保持确定性）
- [x] 1.2 实现 `RoutePolicy` 同池调度（service 与 direct/proxy 同池；保留冷却/排除/未探测探测）
- [x] 1.3 保证失败惩罚、冷却、恢复与 `snapshots` 兼容
- [x] 1.4 单测：容量比例、平滑轮转、异常降权、冷却恢复、排除、服务同池、探索
- [x] 1.5 集成测试：双活线路按比例分配请求与异常切换（loopback）
- [x] 1.6 更新 docs/openspec 规格，跑 fmt/clippy/test
