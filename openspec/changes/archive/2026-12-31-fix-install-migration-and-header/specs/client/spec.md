# client Specification (delta: fix-install-migration-and-header)

## ADDED Requirements

### Requirement: 顶栏控件与真实 9842 Logo

GUI 顶栏地址 chip SHALL 与启停按钮保持相同 26pt 高度与 Solid Glass 控件材质；地址 chip MUST 使用 Lucide `copy`/`check` 图标并显示“点击复制 <url>” tooltip，复制成功后文字/图标短暂变绿并显示“已复制”；启停按钮 MUST 提供 tooltip 与稳定 testID，运行态显示停止（次按钮）且停止态显示启动（主按钮）。主 AppShell 与线路编辑 SmallWindow MUST 通过 `ShellBrand.logo` 显示应用真实 9842 图标，不得使用字母 `R` 占位块。

#### Scenario: 顶栏一致性与复制反馈
- GIVEN GUI 已打开
- WHEN 用户查看顶栏并点击地址 chip
- THEN chip 与启停按钮同高、chip 带复制图标和 tooltip；点击后显示“已复制”，随后恢复实时地址；左上角与编辑线路窗口均显示 9842 Logo。
