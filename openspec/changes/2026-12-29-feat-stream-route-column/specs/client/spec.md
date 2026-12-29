## ADDED Requirements

### Requirement: 请求流展示每条请求的承载线路

GUI 请求流表格 SHALL 为每条记录展示最终承载的线路 id（`RecordView.route`），列为「线路」；记录未携带线路 id 时 SHALL 显示占位 `—`。

#### Scenario: 多线路请求逐行显示线路名
- GIVEN 请求流中有一条记录 route 为 `IP 直连`，另一条为 `代理`
- WHEN 打开设置 → 请求流
- THEN 表格「线路」列分别显示 `IP 直连` 与 `代理`

#### Scenario: 空线路显示占位
- GIVEN 一条记录的 route 为空字符串
- WHEN 查看请求流行
- THEN 「线路」列显示 `—`
