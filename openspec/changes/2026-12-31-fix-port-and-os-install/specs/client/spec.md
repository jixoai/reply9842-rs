# client Specification (delta: fix-port-and-os-install)

## ADDED Requirements

### Requirement: GUI 地址显示与复制单一真值

GUI 的标题栏地址徽标、点击复制到剪贴板的 URL、设置页「实际监听」SHALL 读取同一个实时绑定地址函数；信号读取 MUST 位于 JSX 表达式内以便 nsh 订阅，不得在组件体提前提升冻结。复制文本 SHALL 与显示地址一致（`http://<shown>`），复制反馈 1.6s 后自动复位；`0.0.0.0`/通配绑定在展示与复制中规范为 `127.0.0.1`。

#### Scenario: 绑定端口变化后显示与复制一致
- GIVEN 保存的监听地址为 `127.0.0.1:0`，内核实际绑定到操作系统分配的 `6xxxx` 端口
- WHEN 渲染标题栏并点击地址徽标
- THEN 徽标显示实际 `127.0.0.1:<端口>`，剪贴板内容等于 `http://127.0.0.1:<同一端口>`。

### Requirement: 固定监听端口不得静默回退

GUI 固定监听端口（默认 `18901`）被占用时，native `Listener` SHALL 仅对 `AddrInUse` 做有限交接重试，仍不可用则启动失败并通过错误状态暴露原因；MUST NOT 自动绑定 `127.0.0.1:0` 或声称被占端口。`HttpListener::serve` 关闭时 SHALL 先释放 listening socket 再 drain 在途连接，使应用内重启/升级后固定端口可立即重用。

#### Scenario: 端口被其他进程占用
- GIVEN 另一进程监听 `127.0.0.1:18901`
- WHEN GUI 启动/重启内核
- THEN 启动失败、`port` 为 0、错误信息说明端口被占用，不出现临时端口。

#### Scenario: 关闭后立即重绑
- GIVEN 客户端在固定端口上服务且仍有一条在途连接
- WHEN 触发 shutdown
- THEN listening socket 立即释放，另一监听者可在 drain 完成前重新绑定同一端口。
