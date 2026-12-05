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

**注意上面那条 `-listen 127.0.0.1:18899` 照抄会撞车。** 18899 被 `reply9842-multipath.app`（bundle id `dev.jixoai.reply9842`）占着，而且它当下有 5 条到 `28443` 的 `ESTABLISHED` 连接——**那是正在用的 Go 那条链路的客户端**。自查（数字会过期，这条命令不会）：

```bash
lsof -nP -iTCP:18899 -sTCP:LISTEN
lsof -nP -p "$(lsof -tiTCP:18899 -sTCP:LISTEN)" -iTCP | grep -E ':28443|:28444'
```

两条路选一条：

1. **换端口（推荐，完全不碰正在用的 app）**
   ```bash
   r9842 -server magpie.aiweb.xin:28444 -transport tcp -listen 127.0.0.1:18900
   ```
   然后把调用方（route 配置或 GUI route 的 `listen`）指向 `127.0.0.1:18900`。
   **回滚**：调用方指回 `127.0.0.1:18899`，或直接停掉 Rust 客户端——Go 的 app 一个字节都没被碰过。

2. **先停 app，复用 18899**
   ```bash
   osascript -e 'quit app "reply9842-multipath"'
   ```
   等 18899 真的空出来（`lsof -nP -iTCP:18899 -sTCP:LISTEN` 无输出）再起 Rust 客户端。
   **回滚**：`open -a reply9842-multipath`（名字可解析，等价 bundle id 是 `dev.jixoai.reply9842`；也可 `open -b dev.jixoai.reply9842`）。重开后确认 `lsof -nP -iTCP:18899 -sTCP:LISTEN` 有输出、且它的连接指向 28443——**这部分未经实测**，如果 app 没自动开始就在界面里点启动。

   **用 `quit`，别 `kill -9`。** 实测到的两个事实（`launchctl print gui/$(id -u)/<job>`）：
   - 真正持有 18899 的进程属于 LaunchServices 的 `application.dev.jixoai.reply9842.*` 作业，参数是 `-start -no-auto-update`（`immediate reason = launch job demand`）。
   - 带 `--autostart` 的 LaunchAgent `dev.jixoai.reply9842`（`~/Library/LaunchAgents/dev.jixoai.reply9842.plist`）当前是 `state = not running / runs = 1 / last exit code = 0`——它跑过一次、正常退出、**没有复活**，现在这个 app 是另外被 LaunchServices 拉起来的。

   `quit` 是相对干净的那条：它走 app 自己的优雅退出（会把在途请求收尾），不涉及 `KeepAlive` 的非 0 退出分支。`kill -9` 打的是 LaunchServices 那个 app 作业，它会不会被重新拉起**没有验证过**（`RunAtLoad` 的 agent 那一次已经用掉了）；杀掉之后用 `lsof -nP -iTCP:18899 -sTCP:LISTEN` 自查，要恢复就 `open -a`。`launchctl unload` 能永久关掉自动拉起，但 Owner 下次登录也就没有它了——不要随手做。

**不要试图让两套同时占 18899**：第二次 bind 一定 `Address already in use`。`-listen 127.0.0.1:0` 可以让内核挑空闲端口，客户端会把真实端口打到 stderr（`r9842: listening on 127.0.0.1:<port>`，`crates/r9842-cli/src/lib.rs` 的 `READY_PREFIX` 保证脚本能从这行取到端口），适合临时试。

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

## 4. 新旧版本能混着跑吗（实测，2026-12-05）

**能。客户端和服务端可以分开升级，不必成对替换。** 两个方向都在本机回环上实测过（`git archive` 出两份快照各编一个二进制，第一次请求建基线、第二次才走 dcz2）：

```
新客户端(8b9baa6) → 旧服务端(e6f66e9)
  {"status":200,"enc":"identity","up_wire":1000078}   ← 首次，建基线
  {"status":200,"enc":"dcz2","base_hit":true,"up_wire":106}   ← dcz2 通过

旧客户端(e6f66e9) → 新服务端(8b9baa6)
  {"status":200,"enc":"identity","up_wire":1000078}
  {"status":200,"enc":"dcz2","base_hit":true,"up_wire":103}
```

判据是 `enc=dcz2` 而不是 `delta-miss`。**注意**：服务端字典初始为空，第一次 dcz2 必然 `delta-miss`（base 不存在），**必须发两次同一个 body** 才能看到真正的编码器兼容性——别把第一次的 miss 误判成不兼容。

原因是 `8b9baa6` 只改了上行**编码器**（pledge 内容长度，让 zstd 用 single-segment），接受侧（`frame.rs` 的 `enforce_window_limit`、`zstd_stream.rs`、`wire`、`session`）两版**文件级零改动**：

```
git diff --stat e6f66e9 8b9baa6 -- crates/r9842-codec/src/frame.rs \
    crates/r9842-codec/src/zstd_stream.rs crates/r9842-codec/src/error.rs \
    crates/r9842-wire/ crates/r9842-session/
（空）
```

两版编码器实际写进帧头的窗口（用探针直接解 descriptor 得到，不是推算）：

| body | 旧版(无 pledge) | 新版(有 pledge) |
|---|---|---|
| 1 B | 非 single-segment, log 23 | single-segment, log 0 |
| 1 KiB | log 23 | log 10 |
| 1 MiB | log 23 | **log 20** |
| 8 MiB | log 23 | log 23 |
| 32 MiB | log 23 | 非 single-segment, log 23 |

接受侧上限：`min(max(23, ceil_log2(max_request_bytes)), 27)`。默认 `max_request_bytes = 32 MiB` → **log 25**，所以新版最小的 log 0 和旧版恒定的 log 23 都在限内。23 是**上界被恰好取到**的那一档（32 MiB body 正好用满），不是随手写的宽松值。

---

## 5. 现在的事实（2026-12-05 实测，`8b9baa6`）

```
$ systemctl is-active reply9842-server reply9842-rs-server
active
active

$ ss -ltnp | grep -E ':28443 |:28444 |:8081 '
LISTEN 127.0.0.1:8081  r9842-server      ← Rust healthz
LISTEN *:28444         r9842-server      ← Rust 隧道
LISTEN [::]:28443      reply9842-serve   ← Go 隧道（未动）
```

Rust 启动 banner（`-idem-dir` 生效的判据是 `resume` 那一行）：

```
idem region  6 entries, 7300 bytes at /var/lib/reply9842-rs/idem
r9842-server listening on 0.0.0.0:28444
upstream     http://127.0.0.1:3425,http://127.0.0.1:3426
uphost       magpie.aiweb.xin (Host header override)
dictionary   0 bodies, 0 bytes at /var/lib/reply9842-rs/dicts
max-conns    32
resume       64 MB of disk (spooled in the idem region)
quic         off
health       http://127.0.0.1:8081/healthz
```

`curl http://127.0.0.1:8081/healthz` → `{"status":"ok","uptime_secs":16}`

一条真实请求穿过 Rust 链路（客户端在本地，经 SSH 转发到 28444），用**错 key** 验证请求头透传：

```
POST /v1/messages  Authorization: Bearer sk-invalid-8b9baa6
→ 401 in 0.224s
{"error":{"code":null,"message":"the API key ending in baa6 is not an enabled magpie
 gateway key: it is disabled, removed or mistyped","param":null,"type":"authentication_error"}}
```

上游能报出「结尾 `baa6` 的那把 key」，说明 `Authorization` 头被原样送到了 magpie——如果隧道吞掉或改名了这个头，答案会是「no API key was sent」。换成真 key 的同一请求返回 200（见第 3 节）。

---

## 6. 重新部署 Rust 那套

在本机（`reply9842-rs` 仓库）：

```bash
./scripts/deploy-rust.sh              # 编译 + 部署 + 自校验
./scripts/deploy-rust.sh --build-only # 只编译
```

脚本会：交叉编译 `x86_64-unknown-linux-gnu.2.17`（远程 CentOS 7 / glibc 2.17，target 带 `.2.17` 是必须的）、传输不设短 timeout、传完比对 sha256、部署后检查 `is-active` + 无 SEGV + 28444 在听 + banner 的 `resume` 行是 disk + healthz 200 + **Go 仍在 28443**。任一不满足就失败退出，不会留下半套。

它只 `restart reply9842-rs-server`，命令里没有 Go 的 unit。

每次部署会把**当前正在跑的二进制**留一份到 `/opt/reply9842-rs/r9842-server.prev`，那是回滚目标。

### 当前版本

`27f7b89`（`binary_sha256` 前缀 `3a4e0193`），2026-12-05 22:23 部署；`.prev` 是上一版 `8b9baa6`（`98203609`）。

这一版修的是**读窗口被钉住**：`hyper` 的 `read_mem` 返回的是连接读窗口的一片视图，一个 139 B 的 SSE 帧就能钉住整块 8 KiB 窗口，且父缓冲不再是唯一所有者、每次 read 都重新分配。修法是进入保留区（`chunks`）的 chunk 必须是唯一所有者且容量恰等于长度，共享的做一次 payload 大小的 memcpy；流式缓冲不复制、立即释放。`--idem-dir off` 路径的压测从 **260.6 MB 峰值降到 30.3 MB**（稳态 21.6 MB，末段斜率 −0.12 MB/min）。

### 回滚：一条命令

```bash
./scripts/deploy-rust.sh --rollback
```

它把 `r9842-server.prev` 换回 `r9842-server` 并重启本服务，然后自校验（active / 28444 在听 / healthz 200 / Go 仍在 28443）。不重新编译、不重新传输、不碰 Go、不碰数据目录——字典和幂等区的格式标记在两版之间没有变化，换回旧二进制后仍然有效。

**这条命令实测过**（2026-12-05）：`8b9baa6`(`98203609`) → `--rollback` → `e6f66e9`(`ef13df5`) active 且 healthz 200 → 再 `deploy` 回 `8b9baa6`(`98203609`)。两个方向都验过，不是写在文档里就算数的那种回滚。

**回滚后要检查什么**：`ss -ltnp | grep 28444`、`curl -s http://127.0.0.1:8081/healthz`、`sudo journalctl -u reply9842-rs-server -n 20 --no-pager`。脚本已经自动查了前两项，但看一眼日志总没错。

---

## 7. 内存现状（别读成「已达标」）

`8b9baa6` 修的是**记账失效**：修之前无 `-idem-dir` 时保留区预算从不生效，RSS 线性涨到 403–417 MB 且不收敛（+181…+203 MB/min）。修之后**预算真的生效**，表现为有界平台：

| 配置 | 峰值 RSS | 末端斜率 |
|---|---|---|
| 修前（120 s） | 403.3 / 406.4 / 417.5 MB | +181…+203 MB/min |
| 修后（120 s） | 260.6 MB | +8.2 MB/min（t≥85 s） |
| 修后（240 s） | 299.6 MB | +0.8 MB/min（t≥200 s） |
| 修后 `--resume off`（对照） | 14.9 MB | 0 |

**这是「有界」，不是「达标」。** 64 MB 的进程目标**没有达到**，260–300 MB 与 64 MB 之间的残差来源**未定论**（进程内实测存活堆 20 MB，差额在 RSS 与存活堆之间的分配器/页保留）。详细分析见 `docs/benchmarks/rust-w4-2026-12-05.md` 的 Round 3 节。

**本部署是 `-idem-dir` 路径**（保留体落盘、只留索引），与上表 `--idem-dir off` 的压测形状不同：本次实测 30 秒小流量（含带鉴权的大响应）RSS 稳定在 **4.5 MB**，没有爬升。所以这不是「上面那个 260 MB 会出现在生产」，而是「记账修复保证了无 region 的路径也不会无界；有 region 的生产路径本身就低」。

---

## 8. 从服务器上删掉 Rust 那套（如果不想并行跑了）

```bash
sudo systemctl disable --now reply9842-rs-server
# 二进制和 unit（连同回滚副本）
sudo rm -f /opt/reply9842-rs/r9842-server /opt/reply9842-rs/r9842-server.prev \
            /etc/systemd/system/reply9842-rs-server.service
sudo systemctl daemon-reload
# 数据（字典和幂等区，删了就没有 RESUME 历史）
sudo rm -rf /var/lib/reply9842-rs
```

Go 那套不受影响。`/opt/reply9842/cert.pem` / `key.pem` 是复制出去的，原文件没动过。
