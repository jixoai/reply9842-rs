# server delta

### Requirement: 服务端空闲连接回收释放 max-conns 名额

服务端 SHALL 按 `docs/wire-v3.md` §9 的 idle 规则（默认 120s 无任何入站帧、且无出站响应帧活动）关闭空闲/半开连接并释放 `max_conns` permit；入站 `PING` 与服务端持续写出的响应帧都算活跃，不得误杀慢流。

#### Scenario: 空闲连接不会永久占满 max-conns
- GIVEN 服务端 `max_conns=1`，客户端完成 HELLO 后静默超过 `idle_timeout`
- WHEN 第二个客户端连接
- THEN 旧会话被关闭释放 permit，新客户端可完成 TLS 与 HELLO

#### Scenario: 活跃会话不被空闲回收
- GIVEN 客户端周期性发送 PING，或服务端持续输出慢流响应超过 `idle_timeout`
- THEN 会话保持存活并完成响应