# fix-service-fallback-dock — Tasks

- [x] 1.1 `RoutePolicy` 将 `RouteTarget::Service` 作为兜底线路：只要存在可用（未排除、未冷却或已 proven）的隧道线路就不选 service；纯 service 配置仍可选。
- [x] 1.2 保留容量感知调度/冷却/探索逻辑于隧道线路；service 兜底选择产出可解释 reason。
- [x] 1.3 调整/新增 route 单测与 service 集成测试：service 不与健康 direct 争抢、主线路故障/冷却时兜底、纯 service 可用。
- [x] 2.1 请求页在水平 `contentMode="fill"` 下为底部状态 dock 预留高度，表格/滚动区不覆盖状态栏。
- [x] 2.2 增加 GUI 布局回归测试：请求页（或填充页）内容底边不越过状态 dock 顶边。
- [x] 3.1 运行 Rust 相关测试、`nsh check`、GUI 测试并更新 OpenSpec 规格/归档。

## 审查门禁

- [x] A 安全：无凭据/权限面/生产服务改动；未触碰共享脏检出。
- [x] B 功能：相关 Rust 单测与 service 集成测试全绿；GUI 测试全绿。
- [x] C 视觉：请求页底部不再与状态栏重叠，宽/窄窗口布局不回退。
