# fix-routing-stream-tray

## Why

1. 线路选择把隧道线路的压缩后字节估算同时用于 service（HTTPS 直连）线路，service 线路的拟合样本实际按明文字节测量，导致它的估算耗时被低估、权重虚高，抢占了明显更快且未瓶颈的 IP 直连；同时线路质量样本计时包含了 delta 准备、等待连接及前面失败尝试的时间，进一步扭曲权重。
2. service（HTTPS 直连）线路实际原样经 HTTPS 转发明文 body，从不使用 dcz2/zstd，但 `Record` 可能残留选路前准备的 delta 计划字段（`delta_reused_bytes`/`request_encoding`），让请求流显示与实际不符的编码结果。
3. 请求流表格纵向滚动高度不是 full-height；`原始 → 线上` 仍显示长串精确字节；各列固定宽度，宽窗口不能自动撑开、窄窗口没有横向滚动；表头与数据行列宽在 flex 下发生错位。
4. macOS 系统托盘使用可变文本标题（`省 xxx%` + 速率），会改变状态项宽度并导致菜单栏跳动；自绘彩色 bitmap 还带黑色描边、灰色字体且丢失 9842 logo，无法跟随系统菜单栏明暗。需要自绘固定 112×22pt 模板 bitmap：左侧总体节省百分比（`99.5 %`），中间 9842 logo，右侧固定宽度实时速率 `↑ 00.00kb` / `↓ 00.00mb`；纯黑+alpha 交给 macOS template image 由系统渲染为纯白或纯黑，并提供托盘刷新频率设置。

5. 设置页的「立即应用」只更新内存中的内核配置，模型草稿、监听地址和保留期从未写入持久化存储；应用重启后所有配置退回默认值，用户编辑等于没有保存。同时「取消」把草稿与已应用状态一起重置回默认值，而不是回到最后一次应用成功的配置。
6. 请求流「变化」列使用压缩倍数（`57.7×`）表达，与设置页/面板统一使用的“下降了多少流量”百分比口径不一致。

## What Changes

- `RoutePolicy::pick_with_sizes` 按线路类型使用各自的字节域：隧道线路用压缩/delta 后的隧道估算字节，`RouteTarget::Service` 线路用明文 body 字节；每个成功样本仅计时该线路自己的尝试（service 从真正发起 HTTPS 交换起，隧道从取得连接租约后起）。
- service 分支记录 `request_encoding="identity"`、`delta_reused_bytes=0`；若切回隧道线路并成功，按最终使用的 `DeltaPlan` 重新写入准确的 `delta_reused_bytes`。
- 请求流使用固定两行布局的共享列定义 `REQUEST_COLUMNS`，表头与数据行完全共享 flex/minWidth 单元；编码徽章和响应编码单元始终占位对齐；表格纵向滚动区撑满页面，外层横向滚动在内容低于 730px 最小宽度时启用；`原始 → 线上` 改用 KB/MB 紧凑单位（`pairCompactText`）。
- macOS 托盘改为自绘模板 bitmap：`OffscreenCanvas` 绘制 112×22pt 图像（左侧总体节省百分比、中间 9842 logo、右侧两行固定宽度速率），PNG 由原生 `TrayNative.apply_bitmap` 安装为 `NSImage` 模板图，跟随系统菜单栏主题渲染为纯白或纯黑，并修正 NSH 图标加载为 18pt 方形的限制、恢复固定宽度与 `ScaleNone`；托盘事实增加下行原始/隧道字节与速率；通用设置新增「托盘刷新」（1/2/5/10 秒，持久化至 Storage）。

- 设置页每次编辑草稿（线路/监听/保留期）立即将 routes/listen/historyMb 写入 Storage（`reply9842.config`），「立即应用」成功同样落盘；启动时异步读回并通过同一 `Listener.apply` 路径恢复内核与草稿；「取消」改为恢复到最后一次已应用配置而非硬编码默认值并写回；延迟读回不覆盖用户已经开始的编辑。
- 请求流「变化」列改用流量下降百分比（如 `98.3%`），与全体界面的节省比例口径一致；`formatSaved` 同步使用百分比。

## Non-goals

- 不改变 service 线路本身的协议语义：它仍是普通 HTTPS 明文透传，不执行 reply9842 隧道编码。
- 不重新引入可变长度托盘文本标题。
- 不修改线路默认值与配置导入导出格式。
