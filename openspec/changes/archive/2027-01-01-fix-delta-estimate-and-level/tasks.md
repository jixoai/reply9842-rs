# Tasks: fix-delta-estimate-and-level

- [x] 1.1 数学单测复现：旧 `DeltaPlan::estimate` 明文比例估值（300 KB）把拟合后的完成时间最优线路从隧道翻转到 HTTPS 直连，实际 1 KB dcz2 选中隧道
- [x] 1.2 修复 `DeltaPlan::estimate`：`Delta`/`Zstd` 使用实际编码 `body.len()`，`Identity` 使用明文长度
- [x] 1.3 修复 `prepare_delta`：dcz2 编码使用 `pick_delta_level`（L9 ≤8 MiB / L6 >8 MiB），不使用 `pick_body_level`（L19）
- [x] 1.4 pipeline 回归测试覆盖实际编码体积估值、dcz2 L9 与 L19 payload 区分；修正 service 溢出集成测试数学
- [x] 1.5 更新 `docs/kernel-load-balance.md` 与 `openspec/specs/client/spec.md`
- [x] 1.6 运行 codec/client/session/cli 测试与 `cargo fmt --all -- --check`
