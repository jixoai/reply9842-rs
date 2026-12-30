# feat-completion-time-routing

## Why

固定「HTTPS 直连仅作兜底」的策略只是在表面上压住请求流里的明文大包，并没有回答核心问题：如何在最短时间内完成最多请求。线路是否应优先由 `overhead_ms + bytes / bandwidth` 的实际完成时间决定，而不是由线路类型决定。IP 直连即使起步延迟较高，只要其压缩后字节数远小于 HTTPS 明文的 2 MB，综合预测完成时间就可以更低；当它在途积压或 5 分钟窗口拟合带宽触顶时，后续请求应自然溢出到 proxy/service 等线路以突破单线带宽上限。

## What Changes

- 将 `RoutePolicy` 改为统一完成时间最小化模型：所有可用线路（direct/proxy/relay/service）使用同一公式竞价，不再按类型设置主/备或兜底层级。每条线路按实际字节域计费（隧道压缩字节 vs service 明文字节），按 `cost = penalty * (overhead + (inflight + bytes) / bandwidth)` 选择 `argmin`。
- 把线路观察拆成连接建立、请求发送、等待响应头、下载四阶段（`Record` 增加 `ms_connect/ms_send/ms_head_wait/ms_download`，`ResponseReader` 暴露写帧与 waiting-head 时间，`ServiceExchange` 暴露 connect/send 时间）；带宽拟合并只使用真实 payload 传输阶段，小响应单独进入延迟窗口，避免冷连接、上游思考或上传阶段污染带宽估计。
- 稳健拟合：5 分钟窗口 + 最多 24 条样本，60 秒半衰期 recency 权重；仅当样本尺寸 CV ≥ 15% 且线性回归解释 ≥ 25% 方差时用加权最小二乘，否则退化为加权中位数吞吐（service 用下载字节，隧道用上下行 wire 字节）；用吞吐离散度、样本稀疏度和样本过期（>60s）形成 `(1 + uncertainty)` 惩罚，避免单点离群、旧数据或先验值误导选路。
- 并发上限：每条线路最多 32 个并发（对齐 tunnel pool 的 max-conns），达到上限后把估计槽位等待计入边际完成时间，溢出逻辑可提前分流而不是等到 pool wait 超时；同时保留精确 `reservation_id` 令牌并在成功/失败/取消/重试路径释放。
- 在途积压 `L_r` 使饱和线路边际完成时间升高，后续请求自然溢出到另一线路（reason `completion-time-spillover`）；失败冷却、时间衰减惩罚、探索探测、`excluded` 重试保护与可解释 reason 保留。
- 更新规格、文档与测试：延迟+压缩使隧道优先、service 预测更优时被选中、积压/并发上限触发溢出、连接时间不计入带宽、小响应延迟保留、离群点稳健、过期数据降权、5 分钟窗口过期，以及真实客户端到 service 的溢出集成测试。

## Non-goals

- 不改变 `RouteTarget::Service` 的 HTTPS 明文转发协议语义与记录编码字段。
- 不引入机器学习的黑盒模型或随机调度；保持确定性、可解释与可复现。
- 不调整 UI 请求表布局与托盘自绘 bitmap（同一分支已有前序提交）。
