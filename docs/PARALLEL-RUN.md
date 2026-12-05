# 并行运行：Go 与 Rust 两套服务端

最后更新：2026-12-05

**一句话**：Go 那套一个字节都没动，还在 28443 上跑；Rust 那套新开了 28444，两套同时在跑同一个 magpie 上游。想试就用客户端指 28444，想回就指回 28443。

---

## 1. 两套东西分别在哪

| | Go（继续服务） | Rust（新，试用） |
|---|---|---|
| 服务名 | `reply9842-server` | `reply9842-rs-server` |
| 端口 | **28443**（TLS，ALPN `reply9842/1` `/2`） | **28444**（TLS，ALPN `reply9842/3`） |
| 二进制 | `/opt/reply9842/reply9842-server` | `/opt/reply9842-rs/r9842-server` |
| 证书 | `/opt/reply9842/{cert,key}.pem` | `/opt/reply9842-rs/{cert,key}.pem`（从 Go 那份**只读复制**过来的） |
| 数据目录 | `/var/lib/rfc9842-reply/spool` | `/var/lib/reply9842-rs/`（`dicts/`、`idem/`） |
| 逐请求日志 | `/opt/reply9842-server/server.jsonl` | `/var/lib/reply9842-rs/server.jsonl` |
| 统计快照 | `/opt/reply9842-server/server-stats.json` | `/var/lib/reply9842-rs/server-stats.json` |
| 健康检查 | `127.0.0.1:8080/healthz` | `127.0.0.1:8081/healthz` |
| 上游 | `127.0.0.1:3425,3426`，`Host: magpie.aiweb.xin` | 同上，同样带 `-uphost magpie.aiweb.xin` |
| 保留区 | `-idem-mb 2048`，Go 自己的 spool | `-idem-mb 512`，`/var/lib/reply9842-rs/idem` |

两个健康检查端口都只绑在回环上，公网进不来。

常用命令（在服务器上）：

```bash
systemctl status reply9842-server reply9842-rs-server
journalctl -u reply9842-rs-server -n 30 --no-pager
curl -s http://127.0.0.1:8081/healthz
ss -ltnp | grep -E ':28443|:28444'
```

---

## 2. 怎么从 Go 切到 Rust

**两端必须一起换。** Go 的客户端说的是 `reply9842/1`、`/2`，Rust 服务端只认 `reply9842/3`，Go 客户端连不上 28444，反过来也一样。这不是配置问题，是协议没有重叠。

客户端换这一行：

```bash
# 原来（Go）
r9842 -server magpie.aiweb.xin:28443 -transport tcp -listen 127.0.0.1:18899

# 换成（Rust）
r9842 -server magpie.aiweb.xin:28444 -transport tcp -listen 127.0.0.1:18899
```

其余参数（`-delta` / `-resume` / `-downlink` / `-history-dir`）不用改，`-transport tcp` 两套都支持。

如果客户端是用 GUI（`apps/gui` 的 nsh 应用）或 route 配置启动的，改的是 route 的 `server` 字段（`host:port`）指向 28444，`transport` 填 `tcp`。

**API key 不变**：magpie 的网关 key 还是原来那把，鉴权发生在上游，隧道不参与。实测：不带 key 上游返回 401「no API key was sent」，带错 key 返回 401「key 不以启用状态存在」，带对 key 才 200——三种结果都证明请求头被原样透传到了 magpie。

**切回 Go**：把那行 `-server` 改回 `magpie.aiweb.xin:28443`，客户端换回 Go 的二进制（如果已经换了版本），完事。Go 的 unit 和它的数据目录从来没被 stop/restart/写入过，不需要任何恢复动作。

---

## 3. 已知差异（试用时要知道的）

1. **下行压缩：Rust 默认不发。** 服务端 `HELLO_ACK` 会声明支持下行 zstd，但客户端 `-downlink` 只有在显式 `on` 时才会要求压缩；默认 `auto` 在这一阶段等同于 `off`。Go 那边下行是常态压缩的（生产统计里 `zstd` 有 3913 条）。所以切到 Rust 以后，下行流量会变大，体感在短响应上差别不大、长响应明显。
2. **`auto` 是空操作。** `-delta` / `-resume` / `-downlink` 三个开关写 `auto` 都不会触发任何自适应逻辑（流量分类器还没做）。想要行为必须写 `on` 或 `off`。
3. **没有 `IDEMPOTENT_REPLAY`。** Go 有一个「按 idem_key 重放同一次请求」的机制，Rust 的服务端不声明这个 feature，客户端的重试只能靠 `RESUME`（从已写出的位置续传），不能重放整个请求。
4. **统计口径窄一点。** Rust 的 `server-stats.json` 只有请求数、成功/失败、delta 命中、字节数和 uptime；**没有 p50/p90、没有状态码分布**。Go 的统计里那些字段 Rust 现在不产出，要对齐得自己从 `server.jsonl` 聚合。
5. **delta 字典是空的、独立的。** Rust 的 `dicts/` 目录是空的，客户端第一次发 dcz2 会拿到 `DELTA_MISS` 然后改发全量。切过去之后头几分钟上传字节会明显高于 Go（Go 的 `base_hits` 已经 5 万多、`up_ratio 0.043`）。字典会随着请求自己长起来，但它和 Go 的字典**不共享**。
6. **同时连两套会各记各的账。** 两个服务端的幂等区互不相通，同一条请求重放只会在它打到的那一套里命中。

---

## 4. 现在的事实（2026-12-05 实测）

```
systemctl is-active reply9842-server reply9842-rs-server
active
active

ss -ltnp
LISTEN  *:28444   r9842-server        ← Rust
LISTEN  [::]:28443 reply9842-serve    ← Go
LISTEN  127.0.0.1:8081                ← Rust healthz
LISTEN  127.0.0.1:8080                ← Go healthz（原有）
```

Rust 启动 banner 里保留区那一行（`-idem-dir` 生效的判据）：

```
resume       64 MB of disk (spooled in the idem region)
```

`healthz` 返回：`{"status":"ok","uptime_secs":718}`

一条真实请求穿过 Rust 链路（客户端在本地，经 SSH 转发到 28444）：

```
POST /v1/messages  {"model":"auto/claude-sonnet-4-6","max_tokens":8,...}
→ 200 in 4.46s
{"content":[{"text":"Hey there. What are you working on?","type":"text"}],
 "model":"group/auto-claude-sonnet-4-6","usage":{"input_tokens":1,"output_tokens":10, ...}}
```

---

## 5. 重新部署 Rust 那套

在本机（`reply9842-rs` 仓库）：

```bash
./scripts/deploy-rust.sh              # 编译 + 部署 + 自校验
./scripts/deploy-rust.sh --build-only # 只编译
```

脚本会：交叉编译 `x86_64-unknown-linux-gnu.2.17`（远程 CentOS 7 / glibc 2.17，target 带 `.2.17` 是必须的）、传输不设短 timeout、传完比对 sha256、部署后检查 `is-active` + 无 SEGV + 28444 在听 + banner 的 `resume` 行是 disk + healthz 200 + **Go 仍在 28443**。任一不满足就失败退出，不会留下半套。

它只 `restart reply9842-rs-server`，命令里没有 Go 的 unit。

---

## 6. 从服务器上删掉 Rust 那套（如果不想并行跑了）

```bash
sudo systemctl disable --now reply9842-rs-server
# 二进制和 unit
sudo rm -f /opt/reply9842-rs/r9842-server /etc/systemd/system/reply9842-rs-server.service
sudo systemctl daemon-reload
# 数据（字典和幂等区，删了就没有 RESUME 历史）
sudo rm -rf /var/lib/reply9842-rs
```

Go 那套不受影响。`/opt/reply9842/cert.pem` / `key.pem` 是复制出去的，原文件没动过。
