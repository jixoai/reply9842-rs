# fix-delta-estimate-and-level

## Why

1. 生产日志显示 `dcz2` 请求已把 1.8–2.4 MB 明文压到数百字节到 1 KB，但选路仍大量走 `HTTPS 直连`。数学原因在 `DeltaPlan::estimate`：它把已经编码好的 delta payload 再用 `0.2 × (plaintext − reused)` 估算隧道字节（1.8 MB 明文、300 KB 复用会得到 300 KB），而隧道线路的带宽又是按实际压缩 wire 字节拟合的，导致隧道预测完成时间被放大数百倍，service 明文线路系统性胜出。
2. 并发请求下 CPU 25%–35% 的压缩来源：`prepare_delta` 调用 `encode_dcz2(..., pick_body_level(len))`，对 ≤2 MiB 的 delta body 使用 zstd L19；Go 参考实现已实测 1.86 MB 增量 L19 为 1.51 s / ~84 MB 峰值堆，而 L9 为 0.01 s / ~24 MB。`pick_delta_level`（≤8 MiB L9，>8 MiB L6）早已定义却未被 pipeline 使用。

## What Changes

- `DeltaPlan::estimate` 改为返回实际发送的编码 payload 长度：`Zstd` 与 `Delta` 用 `body.len()`（下限 1），`Identity` 用明文 body 长度；不再把明文比例套在已编码计划上。
- `prepare_delta` 的 dcz2 编码改用 `pick_delta_level(len)`，与 Go `PickDeltaLevel` 对齐；无基线普通 zstd 仍使用 `pick_body_level`。
- 新增数学复现单测：用日志形态的隧道/服务拟合样本证明旧 300 KB 估值会翻转选择到 service，实际 1 KB 编码值选回隧道；新增 pipeline 端到端估值测试与 dcz2 编码级别（L9 vs L19 payload 逐字节）测试；同步修正 `service.rs` 溢出集成测试的字节域假设（plain policy 为 identity 全文）。
- 同步 `docs/kernel-load-balance.md` 与 `openspec/specs/client/spec.md`。

## Non-goals

- 不改变线路选择目标函数、拟合窗口、不确定性、失败降权或 service 线路能力。
- 不改变线协议或 VE 兼容格式；仍生成标准 dcz2 帧。
