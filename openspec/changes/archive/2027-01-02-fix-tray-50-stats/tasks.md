# Tasks: fix-tray-50-stats

- [x] 1.1 `apps/gui/tray.ts` 增加 `TRAY_RECENT_LIMIT=50`、`recentTotals`、`recentLine`；`trayBitmapModel` 按最近 50 条计算百分比；`TrayFacts` 移除累计原始字节字段与 `hourTotals`/`hourLine`
- [x] 1.2 `apps/gui/App.tsx` 移除 `runUpRaw`/`runDownRaw` 信号与 TrayFacts 对应字段，仅保留速率所需累计隧道字节
- [x] 1.3 `apps/gui/App.test.tsx` 更新托盘测试并新增 50 条窗口边界、失败记录、无请求、停止态占位回归
- [x] 1.4 同步 OpenSpec 托盘需求/场景，版本 0.2.18 / GUI 1.0.13 (build 14)
