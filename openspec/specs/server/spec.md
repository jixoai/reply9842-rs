# server Specification

## Purpose
服务端能力契约：上游转发中的 gateway HTTP 级 9842 协商头与 `Content-Encoding: dcz`/`zstd` body 逐字节保真，以及 400 + `X-Magpie-Dictionary-Miss` 的原样透传。

## Requirements

### Requirement: 上游转发的 gateway 头与 body 保真

服务端 SHALL 保留请求与响应中的重复头、gateway 协商头、query string、真实状态码，并原样转发 `Content-Encoding: dcz`/`zstd` 的请求体，不尝试解压或重编码（这些 body 对隧道是不透明字节）。上游 400 + `X-Magpie-Dictionary-Miss` MUST 原样返回客户端，不被改写成 200/502，也不得进入幂等缓存。

#### Scenario: 上游 400 miss 透传
- WHEN 上游返回 400 与 X-Magpie-Dictionary-Miss
- THEN 客户端收到 400 及原头/原 body，且该请求不进入幂等区域
