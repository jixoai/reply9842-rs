# fix-routing-stream-tray

## Why

1. 线路选择把隧道线路的压缩后字节估算同时用于 service（HTTPS 直连）线路，service 线路的拟合样本实际按明文字节测量，导致它的估算耗时被低估、权重虚高，抢占了明显更快且未瓶颈的 IP 直连；同时线路质量样本计时包含了 delta 准备、等待连接及前面失败尝试的时间，进一步扭曲权重。
2. service（HTTPS 直连）线路实际原样经 HTTPS 转发明文 body，从不使用 dcz2/zstd，但 `Record` 可能残留选路前准备的 delta 计划字段（`delta_reused_bytes`/`request_encoding`），让请求流显示与实际不符的编码结果。
3. 请求流表格纵向滚动高度不是 full-height；`原始 → 线上` 仍显示长串精确字节；各列固定宽度，宽窗口不能自动撑开、窄窗口没有横向滚动；表头与数据行列宽在 flex 下发生错位。
4. macOS 系统托盘使用可变文本标题（`省 xxx%` + 速率），会改变状态项宽度并导致菜单栏跳动。需要自绘固定 88×22pt 两行 bitmap：上行/下行各显示节省百分比、蓝底绿前景柱（最大 100%）与固定宽度实时速率 `↑ 00.00kb` / `↓ 00.00mb`，并提供托盘刷新频率设置。

## What Changes

- `RoutePolicy::pick_with_sizes` 按线路类型使用各自的字节域：隧道线路用压缩/delta 后的隧道估算字节，`RouteTarget::Service` 线路用明文 body 字节；每个成功样本仅计时该线路自己的尝试（service 从真正发起 HTTPS 交换起，隧道从取得连接租约后起）。
- service 分支记录 `request_encoding="identity"`、`delta_reused_bytes=0`；若切回隧道线路并成功，按最终使用的 `DeltaPlan` 重新写入准确的 `delta_reused_bytes`。
- 请求流使用固定两行布局的共享列定义 `REQUEST_COLUMNS`，表头与数据行完全共享 flex/minWidth 单元；编码徽章和响应编码单元始终占位对齐；表格纵向滚动区撑满页面，外层横向滚动在内容低于 730px 最小宽度时启用；`原始 → 线上` 改用 KB/MB 紧凑单位（`pairCompactText`）。
- macOS 托盘改为自绘 bitmap：`OffscreenCanvas` 绘制 88×22pt 两行图像，PNG 交给 `Tray.set`，并由原生 `TrayNative.apply_bitmap` 修正 NSH 图标加载为 18pt 方形的限制、恢复固定宽度与 `ScaleNone`；托盘事实增加下行原始/隧道字节与速率；通用设置新增「托盘刷新」（1/2/5/10 秒，持久化至 Storage）。

## Non-goals

- 不改变 service 线路本身的协议语义：它仍是普通 HTTPS 明文透传，不执行 reply9842 隧道编码。
- 不重新引入可变长度托盘文本标题。
- 不修改线路默认值与配置导入导出格式。
