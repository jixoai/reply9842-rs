# feat-completion-time-routing

## Why

固定「HTTPS 直连仅作兜底」的策略只是在表面上压住请求流里的明文大包，并没有回答核心问题：如何在最短时间内完成最多请求。线路是否应优先由 `overhead_ms + bytes / bandwidth` 的实际完成时间决定，而不是由线路类型决定。IP 直连即使起步延迟较高，只要其压缩后字节数远小于 HTTPS 明文的 2 MB，综合预测完成时间就可以更低；当它在途积压或 5 分钟窗口拟合带宽触顶时，后续请求应自然溢出到 proxy/service 等线路以突破单线带宽上限。

## What Changes

- 将 `RoutePolicy` 改为统一完成时间最小化模型：所有可用线路（direct/proxy/relay/service）使用同一公式竞价，不再按类型设置主/备或兜底层级。每条线路按实际字节域计费（隧道压缩字节 vs service 明文字节），按 `cost = penalty * (overhead + (inflight + bytes) / bandwidth)` 选择 `argmin`。
- 每个 `pick` 为其所选线路预留请求字节（返回 `reservation_id`），成功、失败、取消或重试路径以精确 token 释放；在途积压 `L_r` 使饱和线路边际完成时间升高，后续请求自然溢出到另一线路（reason `completion-time-spillover`）。
- 成功样本按 5 分钟滑动窗口（`BANDWIDTH_WINDOW`）与 `MAX_SAMPLES` 上限裁剪并重新拟合；过期带宽不再压低当前饱和线路的代价。
- 保留失败冷却、时间衰减惩罚、探索探测、`excluded` 重试保护与可解释 `reason`，但 reason 改为 `min-completion-time` / `completion-time-spillover` / `completion-time-after-downweight` / `explore-unproven` / `failed-cooldown-fallback`。
- 更新规格、文档与测试：延迟+压缩使隧道优先、service 预测更优时被选中、积压触发溢出、5 分钟窗口过期，以及真实客户端到 service 的溢出集成测试。

## Non-goals

- 不改变 `RouteTarget::Service` 的 HTTPS 明文转发协议语义与记录编码字段。
- 不引入机器学习的黑盒模型或随机调度；保持确定性、可解释与可复现。
- 不调整 UI 请求表布局与托盘自绘 bitmap（同一分支已有前序提交）。
