# client Specification (delta: fix-delta-estimate-and-level)

## MODIFIED Requirements

### Requirement: 基于延迟与带宽的完成时间最小化线路选择

客户端 `RoutePolicy` MUST 以「最短时间完成最多请求」为目标，将所有可用线路（隧道 `direct`/`proxy`/`relay` 与 `RouteTarget::Service`）放入同一完成时间模型竞价，不得按线路类型设置固定的主/备或隧道优先层级：
- 每条线路以近期成功样本（滑动窗口 `BANDWIDTH_WINDOW` = 5 分钟，最多 `MAX_SAMPLES` 条，60 秒半衰期 recency 权重）拟合完成时间 `T_r(w) = overhead_r + w / bandwidth_r`；超过 5 分钟的样本 MUST 在选路前剔除并重拟合；
- 观测 MUST 区分连接建立、发送、等待响应头、下载阶段；带宽拟合 MUST 排除连接/握手等固定开销阶段（隧道用上行写帧+下载；service 因 hyper 将上传与响应头等待合并为 `send_time`，用该阶段+下载，且小响应 `<=4KiB` 单独计入延迟窗口；`<512B` 不进入带宽样本），避免冷连接把线路误判为低带宽或漏算 service 明文上传；
- 请求按线路实际字节域计费：隧道线路使用压缩/delta 后的隧道字节 `tunnel_bytes`，service（HTTPS 直连）使用明文 body 字节 `plaintext_bytes`；
- 隧道字节 MUST 取当前发送计划的实际编码体：`Zstd`/`Delta` 计划使用已编码 payload 的 `body.len()`，`Identity` 使用明文 body 长度；已编码计划 MUST NOT 再用明文比例（`0.2 × (plaintext − reused)`）二次估算；dcz2 编码 MUST 使用 `pick_delta_level`（≤8 MiB L9，>8 MiB L6），不得用高出力档 `pick_body_level`（≤2 MiB L19）导致并发编码 CPU/内存峰值；
- 稳健性：拟合 MUST 抵抗离群点（加权最小二乘仅当尺寸 CV≥15% 且解释方差≥25%，否则用加权中位数吞吐）并把吞吐离散度、样本稀疏度与 >60s 未更新样本计入不确定性惩罚 `(1+uncertainty)`；重复或非法 outcome MUST 被丢弃；
- 并发上限：每条线路并发 32（对齐 tunnel pool max-conns）；达到上限后 MUST 将估计槽位等待计入边际完成时间，使溢出在 pool wait 超时前发生；
- 已选中但未完成的请求按线路累计在途积压 `L_r`；每次选择按 `cost_r = penalty(t) * (1+uncertainty) * max(connect_r + overhead_r + (L_r + w_r) / bandwidth_r + slot_wait_r, MIN_ESTIMATE_MS)` 计算预测完成时间，选择 `argmin cost_r`（平局取配置顺序靠前者），并在选中时预留 `w_r`、在成功/失败/取消时释放精确 reservation token；
- 当某线路因带宽上限、在途积压或并发上限增大，使 `cost_r` 高于另一线路时，后续请求 MUST 自动溢出到另一线路（如 service 或 proxy）以获取更高聚合吞吐；service 线路在延迟与字节成本更优时同样可以被直接选择；
- 线路近期失败时降权并在 `FAIL_COOLDOWN` 内被跳过（仍有健康线路时）；全部线路冷却时才进入 `failed-cooldown-fallback` 应急选择；冷却结束重新参与竞争，成功立即清零失败计数；
- 未证明线路按 `EXPLORE_INTERVAL` 获得有界探测机会，但只有在无可用已证明线路或其预测成本优于当前最优线路时才探测；
- 单请求 `excluded` 列表禁止同一请求重试同一线路；
- 每次选择产出可解释 `reason`（`min-completion-time`、`completion-time-spillover`、`completion-time-after-downweight`、`explore-unproven`、`failed-cooldown-fallback`）；纯 service 配置仍可选。

#### Scenario: delta 实际编码体积参与竞价
- GIVEN 隧道线路已拟合（按压缩字节的实测带宽），service 线路按明文 body 已拟合，某请求 1.8 MB 明文经 dcz2 编码后 payload 仅约 1 KB
- WHEN 选路
- THEN 隧道线路使用实际编码字节 1 KB 参与 `T_r(w)`，低于 service 的完成时间而被选中；旧 `0.2 × (plaintext − reused)` 估值（约 300 KB）会让同一策略错选 service。

#### Scenario: dcz2 编码使用增量档位
- GIVEN 请求 body ≤ 8 MiB 且命中基线
- WHEN 客户端准备 delta 计划
- THEN 使用 `pick_delta_level`（L9）编码 dcz2，而不是 `pick_body_level`（L19）；编码结果可被解码且 CPU/内存峰值受控。
