# client Specification

## Purpose
客户端能力契约：代理线路拨号与 SNI、代理线路目标 authority 远端解析、双线路故障切换与恢复、客户端线路配置继承全局拨号参数，以及面向 gateway HTTP 级 9842 的协商透传与可选客户端协商。

## Requirements

### Requirement: 代理线路拨号与 SNI

客户端 SHALL 将 proxy 线路的 server authority 交给代理远端解析（不本地解析目标），并在构建 route 时保留配置的 server_name/insecure；dial 失败按代理/直连归因并触发线路降权与切换。代理不支持 QUIC 时 MUST 明确拒绝（不白等握手）。

#### Scenario: 代理线路失败归因
- GIVEN proxy 线路连接未启动的代理或 CONNECT 返回 407
- WHEN 请求拨号
- THEN 失败记录以 proxy error 开头并包含代理地址，且该线路被降权、请求可切换其他线路

### Requirement: 双线路自动切换可观测

客户端请求记录与事件 SHALL 在发生切换时记录 `route` 与 `route_changed` 事件；测试 MUST 覆盖「主线路成功→故障→service 续行→主线路恢复」的完整状态流。

#### Scenario: 切换事件
- GIVEN primary 已 proven 后被关闭
- WHEN 下一请求
- THEN 事件包含从 primary 到 service 的 route_changed， Completed 记录 route=service 且 status=200

### Requirement: 基于延迟与带宽的完成时间最小化线路选择

客户端 `RoutePolicy` MUST 以「最短时间完成最多请求」为目标，将所有可用线路（隧道 `direct`/`proxy`/`relay` 与 `RouteTarget::Service`）放入同一完成时间模型竞价，不得按线路类型设置固定的主/备或隧道优先层级：
- 每条线路以近期成功样本（滑动窗口 `BANDWIDTH_WINDOW` = 5 分钟，最多 `MAX_SAMPLES` 条，60 秒半衰期 recency 权重）拟合完成时间 `T_r(w) = overhead_r + w / bandwidth_r`；超过 5 分钟的样本 MUST 在选路前剔除并重拟合；
- 观测 MUST 区分连接建立、发送、等待响应头、下载阶段；带宽拟合 MUST 排除连接/握手等固定开销阶段（隧道用上行写帧+下载；service 因 hyper 将上传与响应头等待合并为 `send_time`，用该阶段+下载，且小响应 `<=4KiB` 单独计入延迟窗口；`<512B` 不进入带宽样本），避免冷连接把线路误判为低带宽或漏算 service 明文上传；
- 稳健性：拟合 MUST 抵抗离群点（加权最小二乘仅当尺寸 CV≥15% 且解释方差≥25%，否则用加权中位数吞吐）并把吞吐离散度、样本稀疏度与 >60s 未更新样本计入不确定性惩罚 `(1+uncertainty)`；重复或非法 outcome MUST 被丢弃；
- 并发上限：每条线路并发 32（对齐 tunnel pool max-conns）；达到上限后 MUST 将估计槽位等待计入边际完成时间，使溢出在 pool wait 超时前发生；
- 请求按线路实际字节域计费：隧道线路使用压缩/delta 后的隧道字节 `tunnel_bytes`，service（HTTPS 直连）使用明文 body 字节 `plaintext_bytes`；
- 隧道字节 MUST 取当前发送计划的实际编码体：`Zstd`/`Delta` 计划使用已编码 payload 的 `body.len()`，`Identity` 使用明文 body 长度；已编码计划 MUST NOT 再用明文比例（`0.2 × (plaintext − reused)`）二次估算；dcz2 编码 MUST 使用 `pick_delta_level`（≤8 MiB L9，>8 MiB L6），不得用高出力档 `pick_body_level`（≤2 MiB L19）导致并发编码 CPU/内存峰值；
- 已选中但未完成的请求按线路累计在途积压 `L_r`；每次选择按 `cost_r = penalty(t) * (1+uncertainty) * max(connect_r + overhead_r + (L_r + w_r) / bandwidth_r + slot_wait_r, MIN_ESTIMATE_MS)` 计算预测完成时间，选择 `argmin cost_r`（平局取配置顺序靠前者），并在选中时预留 `w_r`、在成功/失败/取消时释放精确 reservation token；
- 当某线路因带宽上限、在途积压或并发上限增大，使 `cost_r` 高于另一线路时，后续请求 MUST 自动溢出到另一线路（如 service 或 proxy）以获取更高聚合吞吐；service 线路在延迟与字节成本更优时同样可以被直接选择；
- 线路近期失败时降权并在 `FAIL_COOLDOWN` 内被跳过（仍有健康线路时）；全部线路冷却时才进入 `failed-cooldown-fallback` 应急选择；冷却结束重新参与竞争，成功立即清零失败计数；
- 未证明线路按 `EXPLORE_INTERVAL` 获得有界探测机会，但只有在无可用已证明线路或其预测成本优于当前最优线路时才探测；
- 单请求 `excluded` 列表禁止同一请求重试同一线路；
- 每次选择产出可解释 `reason`（`min-completion-time`、`completion-time-spillover`、`completion-time-after-downweight`、`explore-unproven`、`failed-cooldown-fallback`）；纯 service 配置仍可选。

#### Scenario: 延迟+压缩综合优势让隧道线路优先
- GIVEN `ip-direct` 隧道线路起步延迟较高但请求压缩后仅约 20 KB，预测完成约 9 秒；`service-direct` 走明文 HTTPS 需约 2 MB，完成约 12 秒
- WHEN 选路
- THEN 选择 `ip-direct`（`min-completion-time`），因为其预测完成时间更低；不因 service 的固定兜底策略而排斥它，也不因隧道类型而强制切回。

#### Scenario: 带宽瓶颈触发溢出
- GIVEN 两条线路都已拟合且首条线路在 5 分钟窗口内的带宽/预测完成时间更优
- WHEN 该线路的在途积压或带宽上限把下一条请求的预测完成时间抬高到超过另一条线路
- THEN 下一条请求溢出到另一条线路（reason 为 `completion-time-spillover`），聚合吞吐不被单线带宽上限封顶。

#### Scenario: service 线路按预测完成时间竞争
- GIVEN service 按明文 body 字节拟合，隧道线路按压缩字节拟合
- WHEN service 的预测完成时间更低（例如低延迟 HTTPS 或隧道线路饱和）
- THEN service 可被选中；当隧道线路更优时则选择隧道线路，二者按同一公式比较。

#### Scenario: 线路异常降权与恢复
- GIVEN 两条线路正常参与完成时间竞价
- WHEN 线路 A 连续失败
- THEN 后续请求在冷却期绕开 A 走 B；冷却结束或 A 成功恢复后重新参与按预测完成时间竞价。

#### Scenario: delta 实际编码体积参与竞价
- GIVEN 隧道线路已拟合（按压缩字节的实测带宽），service 线路按明文 body 已拟合，某请求 1.8 MB 明文经 dcz2 编码后 payload 仅约 1 KB
- WHEN 选路
- THEN 隧道线路使用实际编码字节 1 KB 参与 `T_r(w)`，低于 service 的完成时间而被选中；旧 `0.2 × (plaintext − reused)` 估值（约 300 KB）会让同一策略错选 service。

#### Scenario: dcz2 编码使用增量档位
- GIVEN 请求 body ≤ 8 MiB 且命中基线
- WHEN 客户端准备 delta 计划
- THEN 使用 `pick_delta_level`（L9）编码 dcz2，而不是 `pick_body_level`（L19）；编码结果可被解码且 CPU/内存峰值受控。

#### Scenario: 5 分钟带宽窗口
- GIVEN 某线路已有 5 分钟前的成功样本且旧带宽更高
- WHEN 当前时间超过 `BANDWIDTH_WINDOW`
- THEN 旧样本被剔除，线路按剩余样本重拟合或回退到配置先验，不会用过期带宽长期压价。

### Requirement: 顶栏控件与真实 9842 Logo

GUI 顶栏地址 chip SHALL 与启停按钮保持相同 26pt 高度与 Solid Glass 控件材质；地址 chip MUST 使用 Lucide `copy`/`check` 图标并显示“点击复制 <url>” tooltip，复制成功后文字/图标短暂变绿并显示“已复制”；启停按钮 MUST 提供 tooltip 与稳定 testID，运行态显示停止（次按钮）且停止态显示启动（主按钮）。主 AppShell 与线路编辑 SmallWindow MUST 通过 `ShellBrand.logo` 显示应用真实 9842 图标，不得使用字母 `R` 占位块。

#### Scenario: 顶栏一致性与复制反馈
- GIVEN GUI 已打开
- WHEN 用户查看顶栏并点击地址 chip
- THEN chip 与启停按钮同高、chip 带复制图标和 tooltip；点击后显示“已复制”，随后恢复实时地址；左上角与编辑线路窗口均显示 9842 Logo。

### Requirement: 自绘固定尺寸托盘 bitmap 与刷新频率设置

macOS 系统托盘 SHALL 使用自绘 112×22pt 模板 bitmap：左侧显示**最近 50 条请求**窗口内已完成请求的上传节省百分比（如 `85.8 %`），中间显示 9842 logo，右侧两行显示固定宽度实时速率（`↑ 00.00kb` / `↓ 00.00mb`）；该百分比与菜单统计行 MUST 读取同一份最近 50 条记录（与请求页 `最近 50 条` 一致，失败记录不计字节，无已完成请求显示 `-- %` / `无请求`），不得使用运行期全局累计字节做节省统计；位图 SHALL 以纯黑+alpha 绘制并标记为 macOS template image，由系统菜单栏明暗渲染为纯白或纯黑，不得使用手绘描边或固定灰字；状态项宽度固定不随数值跳动；设置页「通用」SHALL 提供托盘刷新频率选择并持久化。

#### Scenario: 托盘模板 bitmap 取最近 50 条
- GIVEN 最近 50 条记录中已完成请求的上行原始合计 320559 B/线上合计 45493 B，上下行速率无基线
- WHEN 生成托盘 bitmap 模型与菜单统计行
- THEN 百分比文本为 `85.8 %`，菜单统计行显示 `最近 50 条：省 269 KB（85.8%）`，两行文本为 `↑ 00.00kb` 与 `↓ 00.00kb`，宽高为 112×22，绘制只用纯黑 alpha 且包含 9842 logo。

#### Scenario: 忽略 50 条窗口之外的旧记录
- GIVEN 最近 50 条完成记录均为 90% 节省，第 51 条旧记录为未压缩大包
- WHEN 计算托盘百分比与菜单统计行
- THEN 只统计最近 50 条（`90.0 %` / `最近 50 条：省 ...（90%）`），第 51 条不参与；失败记录不计字节但占用 50 条窗口位置。

#### Scenario: 修改托盘刷新频率
- GIVEN 打开设置 → 通用
- WHEN 选择「10 秒」
- THEN Storage 中 `reply9842.trayRefresh` 写入 `10000`
