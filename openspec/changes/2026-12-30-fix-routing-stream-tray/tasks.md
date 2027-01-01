# Tasks: fix-routing-stream-tray

- [x] 1.1 修复 `RoutePolicy` 按字节域估算：隧道线路用隧道估算字节，service 线路用明文 body 字节；新增回归测试 `service_route_is_priced_in_its_plaintext_domain`
- [x] 1.2 线路尝试计时仅覆盖本次线路交换：service 从 `service_exchange` 开始，隧道从取得 lease 后开始
- [x] 1.3 service 记录强制 `request_encoding="identity"`、`delta_reused_bytes=0`，并在隧道最终尝试时按实际 `DeltaPlan` 回写复用字节；service 集成测试断言三项编码字段
- [x] 2.1 请求流 `原始 → 线上` 使用紧凑 KB/MB 单位（`pairCompactText`）并更新测试断言
- [x] 2.2 请求流表头与数据行共享 `REQUEST_COLUMNS` flex/minWidth 定义，编码与响应编码单元保持占位对齐
- [x] 2.3 请求页使用 fill 高度，纵向滚动区撑满内容，窄窗口横向滚动（730px 最小内容宽度），宽窗口按 flex 展开
- [x] 3.1 托盘改为自绘 112×22pt 模板 bitmap（左侧总体节省百分比 + 中间 9842 logo + 右侧两行固定宽度速率；纯黑 alpha 由系统主题着色），保留 tooltip/menu/点击行为
- [x] 3.2 托盘事实增加 `downRaw`/`downWire`/`downPerSecond`；新增原生 `TrayNative.apply_bitmap` 恢复固定宽度与图像缩放策略
- [x] 3.3 设置「通用」新增托盘刷新频率选择（1/2/5/10 秒），持久化到 Storage；切换内核时立即刷新托盘
- [x] 3.4 更新并新增 GUI 测试（109 项通过），`nsh check` 通过；Rust `cargo fmt --check`、`r9842-client` service 集成与 route 单元测试通过
- [x] 4.1 设置页「立即应用」将 routes/listen/historyMb 持久化到 Storage，启动时恢复并应用到内核与草稿；「取消」回到最后一次已应用配置
- [x] 4.2 请求流「变化」列改用流量下降百分比（如 `98.3%`）替代压缩倍数
- [x] 4.3 草稿线路/监听/保留期每次编辑立即写入 Storage（与 Go 版「草稿即落盘」一致），重启后保留未应用编辑
- [x] 4.4 新增配置持久化、草稿即时落盘、取消语义与百分比回归测试，GUI 112 项通过
- [x] 5.1 托盘 bitmap 百分比与菜单统计行改用最近 50 条记录（`recentTotals`/`recentLine`，仅 completed 计入字节，超出 50 条与失败记录不计），移除 TrayFacts 累计原始字节依赖
- [x] 5.2 更新托盘测试：最近 50 条窗口、第 51 条忽略、失败记录占位、菜单 `最近 50 条：...`、停用占位与面板 50 条记录一致；同步 OpenSpec 托盘需求场景
