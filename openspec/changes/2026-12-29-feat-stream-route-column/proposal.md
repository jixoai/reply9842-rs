# feat-stream-route-column

## Why

请求流表格已展示时间、路径、字节、变化、耗时与编码，但没有展示每条请求最终由哪条线路承载。用户配置多条线路并行时，无法从请求流判断某条请求实际走了「HTTPS 直连」「IP 直连」还是「代理」线路。

内核 `Record.route` 已包含最终尝试的线路 id，且 ACME bridge 已将其映射为 `RecordView.route` 传给 TSX；缺失的只是表格里的展示列。

## What Changes

- 请求流表格新增「线路」列，位于「时间」与「路径」之间，逐行展示 `record.route`。
- 当 `record.route` 为空时显示占位 `—`，避免出现空白单元格。
- 保留完整线路 id 作为该单元格的 `accessibilityDescription`，便于截断时悬停/读屏获取全名。
- 新增 GUI 测试覆盖：多线路记录分别显示各自线路名，空线路显示占位。

## Non-goals

- 不修改 Rust 内核或事件协议：`Record.route` 已存在。
- 不改变请求流其他列、排序或字段含义。
