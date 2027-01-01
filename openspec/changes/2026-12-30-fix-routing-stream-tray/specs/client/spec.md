## ADDED Requirements

### Requirement: 线路选路按线路字节域估算并仅计时本线路尝试

客户端 `RoutePolicy` SHALL 对隧道线路使用压缩/delta 后的隧道估算字节、对 service（HTTPS 直连）线路使用明文 body 字节进行容量估算与选路；每个线路成功样本耗时 SHALL 仅覆盖该线路自身尝试（service 从发起 HTTPS 交换起，隧道从取得连接租约后起），不包含 delta 准备、等待连接或先前失败线路的耗时。

#### Scenario: IP 直连不被按隧道字节估算的 service 线路虚高权重抢占
- GIVEN direct 隧道线路按隧道字节测得 100 B/ms，service 线路按明文字节测得 200 B/ms
- WHEN 两条线路均已充分采样并持续选路
- THEN service 线路按明文 200 B/ms 计算预测完成时间，不会因误用压缩后隧道估算字节而虚高抢占。

### Requirement: service 线路记录真实明文编码

service（HTTPS 直连）线路转发明文 body，不执行 dcz2/zstd 隧道编码；该线路完成的记录 SHALL 报告 `request_encoding="identity"`、`delta_reused_bytes=0`；若该线路失败后最终由隧道线路完成，SHALL 按最终使用的 `DeltaPlan` 报告真实编码与复用字节。

#### Scenario: HTTPS 直连记录不残留隧道 delta 计划
- GIVEN 请求先准备 delta 计划但由 service 线路成功转发
- WHEN 查看该请求记录
- THEN `request_encoding` 为 `identity`，`delta_reused_bytes` 为 0。

### Requirement: 请求流表格全高、弹性列宽与紧凑字节单位

GUI 请求流表格 SHALL 填满请求页剩余高度并在纵向上滚动；表头与数据行 SHALL 共享同一组 flex/minWidth 列定义，宽窗口自动伸展、内容低于最小宽度时由外层横向滚动；`原始 → 线上` SHALL 显示 KB/MB 等紧凑单位而非长串精确字节。

#### Scenario: 窄窗口横向滚动与宽窗口展开
- GIVEN 请求页有记录且窗口宽度为 720pt
- WHEN 查看请求流表格
- THEN 表格内容保持 730pt 最小宽度并可在横向滚动容器内滚动；窗口宽 1400pt 时内容展开到更大宽度。

#### Scenario: 线上字节使用紧凑单位
- GIVEN 一条记录 `upRaw=103883`、`upWire=1801`
- WHEN 查看请求块
- THEN 显示 `101 KB → 1.8 KB`。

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

### Requirement: 设置配置持久化与取消语义

GUI 设置页的每次草稿编辑（线路新增/删除/编辑/导入、监听地址、保留期）SHALL 立即将其写入 `Storage`（key `reply9842.config`），「立即应用」成功后同样落盘；应用启动 SHALL 异步读回并应用已保存配置，使重启后内核配置与设置草稿一致，未应用的编辑也 MUST 保留；读回晚于用户首次编辑时 MUST 不覆盖用户草稿；「取消」SHALL 恢复到最后一次已应用配置并写回，而不是硬编码默认值。

#### Scenario: 应用后重启保留配置
- GIVEN 用户修改线路、监听地址与保留期并点击「立即应用」
- WHEN 以同一 Storage 重新启动应用
- THEN 内核 `activeRoutes`、监听地址与保留期都恢复为保存的配置，设置草稿展示同样值。

#### Scenario: 取消恢复已应用配置
- GIVEN 用户已应用一条自定义服务器并继续编辑草稿
- WHEN 点击「取消」
- THEN 再次打开设置时草稿显示最后已应用的服务器，而不是默认值。

### Requirement: 请求流“变化”展示流量下降百分比

请求流「变化」列 SHALL 使用 `(原始 - 线上) / 原始` 的下降百分比（如 `98.3%`）表示节省，不再显示压缩倍数（如 `57.7×`）；线上大于原始时继续显示膨胀字节数，未压缩时显示 `未压缩`。

#### Scenario: 命中请求显示下降百分比
- GIVEN 一条记录 `upRaw=103883`、`upWire=1801`、编码 `dcz2`
- WHEN 查看请求流该行
- THEN 「变化」列显示 `98.3%`，不显示 `57.7×`。
