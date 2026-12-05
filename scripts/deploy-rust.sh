#!/usr/bin/env bash
# 部署 r9842-server（Rust wire-v3）到生产主机，**与 Go 的 reply9842-server 并行**。
#
# ── 这个脚本为什么不复用 Go 的 deploy.sh ─────────────────────────────────
# Go 的 scripts/deploy.sh 里有三条踩过事故留下的铁律，本脚本原样保留：
#
#  1. **传输不设短 timeout**。2026-11-13 事故：跨境链路慢，用 `timeout 50`
#     包住了 scp，只传了 2.5MB / 9.9MB 就被杀，随后把半截文件装成 systemd
#     服务，得到 `Main process exited, code=killed, status=11/SEGV`；而 `file`
#     仍报告 ELF 完整（因为 ELF header 在前 64 字节）。本地编译本地跑都正常，
#     极具误导性。所以这里 scp 不包 timeout，慢就等。
#  2. **传输后必须比对 sha256**，不一致立即中止，绝不部署。
#  3. **部署后验证服务真的起来了**（`systemctl is-active` + 日志无 SEGV +
#     端口在监听 + banner 里 `resume` 走到 disk 路径）。
#
# 与 Go 脚本的差异，都是并行运行带来的：
#
#  * 服务名 `reply9842-rs-server`，与 Go 的 `reply9842-server` 彼此独立；
#    **本脚本从不 stop/start/restart Go 的 unit**，只读它的状态做前置检查。
#  * 端口 28444（TCP；不开 QUIC 时 UDP 无监听）。Go 占着 28443。
#  * 数据目录 `/var/lib/reply9842-rs/{dicts,idem}`，与 Go 的
#    `/var/lib/rfc9842-reply/` 完全隔离。
#  * 复用 Go 的证书 `/opt/reply9842/{cert,key}.pem`（只读拷贝到新路径，不改
#    动 Go 的目录内容）。
#  * `-idem-dir` 是**必配**：DEPLOY.md 实测，无它时唯一 body 负载下 RSS 到
#    403.3 MiB 且不收敛；有它 33.0 MiB。脚本在部署后读 banner 的
#    `resume` 行校验这一点，读不到 disk 路径就判定部署失败。
#  * 交叉编译用 `cargo zigbuild --target x86_64-unknown-linux-gnu.2.17`：
#    远程是 CentOS 7 / glibc 2.17，本机没有 x86_64-linux-gnu-gcc，直接
#    `--target x86_64-unknown-linux-gnu` 会在 cc-rs（zstd-sys）处失败；按
#    默认 target 编出的二进制在远程会 `GLIBC_2.34 not found`。
#
# 用法：
#   ./scripts/deploy-rust.sh                 # 交叉编译 + 部署到 gaubee-cloud
#   ./scripts/deploy-rust.sh --build-only    # 只编译 + 打印校验和
#   ./scripts/deploy-rust.sh --rollback      # 一条命令回滚到上一版（实测过）
#   ./scripts/deploy-rust.sh --host HOST     # 指定 ssh 别名
#   SSH_BIND=192.168.1.106 ./scripts/deploy-rust.sh
#       # 代理 TUN 全局模式会劫持 ssh/scp（kex 阶段断开）；绑到物理网卡即可
set -euo pipefail

HOST="gaubee-cloud"
BUILD_ONLY=0
ROLLBACK=0
while [ $# -gt 0 ]; do
	case "$1" in
	--build-only) BUILD_ONLY=1; shift ;;
	--rollback) ROLLBACK=1; shift ;;
	--host) HOST="${2:?--host 需要值}"; shift 2 ;;
	*) HOST="$1"; shift ;;
	esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

SSH_BIN="${SSH_BIN:-/usr/bin/ssh}"   # shell 快照里的 ssh 包装函数不可用
SSH_OPTS=(-o BatchMode=yes)
SCP_OPTS=(-o BatchMode=yes)
if [ -n "${SSH_BIND:-}" ]; then
	SSH_OPTS+=(-b "$SSH_BIND")
	SCP_OPTS+=(-o "BindAddress=${SSH_BIND}")
	echo "（绑定源地址 ${SSH_BIND}）"
fi

SERVICE=reply9842-rs-server
GO_SERVICE=reply9842-server
PORT=28444
HEALTH_ADDR="127.0.0.1:8081"
REMOTE_BIN="/opt/reply9842-rs/r9842-server"
STATE_DIR="/var/lib/reply9842-rs"
CERT_DIR="/opt/reply9842-rs"
TARGET=x86_64-unknown-linux-gnu.2.17
VERSION="${VERSION:-$(git describe --tags --always --dirty 2>/dev/null || echo dev)}"

BIN_LOCAL="/tmp/r9842-server-deploy"
GZ_LOCAL="/tmp/r9842-server-deploy.gz"
PKG_DIR="/tmp/r9842-server-deploy-pkg"

# ── 回滚分支 ─────────────────────────────────────────────────────────────
# 只做一件事：把上一次部署保留的 `.prev` 换回 `$REMOTE_BIN`，重启本服务。
# 不重新编译、不重新传输、不碰 Go、不碰数据目录（字典和幂等区与版本无关，
# 换回旧二进制后它们仍然有效：spill 的格式标记在两版之间没有变化）。
#
# 这条分支是实测过的（2026-12-05：8b9baa6 → e6f66e9 → 8b9baa6 双向切换），
# 不是写在文档里就算数的那种回滚。
if [ "$ROLLBACK" = "1" ]; then
	echo "== 回滚 $SERVICE 到上一版二进制（$REMOTE_BIN.prev）=="
	"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
		set -eu
		if [ ! -f $REMOTE_BIN.prev ]; then
			echo '❌ 没有 $REMOTE_BIN.prev 可回滚（这台机器还没用本脚本部署过第二版）' >&2
			exit 1
		fi
		echo \"   回滚目标 sha256: \$(sha256sum $REMOTE_BIN.prev | cut -d' ' -f1)\"
		echo \"   当前版本 sha256: \$(sha256sum $REMOTE_BIN | cut -d' ' -f1)\"
		sudo install -m 0755 -o root -g root $REMOTE_BIN.prev $REMOTE_BIN
		sudo systemctl restart $SERVICE
	" || exit 1
	sleep 3
	"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
		set -eu
		state=\$(systemctl is-active $SERVICE 2>&1 || true)
		echo \"   systemctl: \$state\"
		[ \"\$state\" = active ] || { sudo journalctl -u $SERVICE -n 40 --no-pager >&2; exit 1; }
		ss -ltnp | grep ':$PORT ' || { echo '❌ 回滚后没有监听 $PORT' >&2; exit 1; }
		resume_line=\$(sudo journalctl -u $SERVICE --since '2 min ago' --no-pager 2>/dev/null | grep -m1 'resume ' || true)
		echo \"   resume 行: \$resume_line\"
		code=\$(curl -s -o /dev/null -w '%{http_code}' http://$HEALTH_ADDR/healthz || true)
		echo \"   healthz: \$code\"
		[ \"\$code\" = 200 ] || exit 1
		echo \"   现在跑的 sha256: \$(sha256sum $REMOTE_BIN | cut -d' ' -f1)\"
		ss -ltn | grep ':28443 ' >/dev/null || { echo '❌ Go 的 28443 不在监听了' >&2; exit 1; }
		echo '   ✓ 已回滚，Go 仍在 28443'
	"
	echo
	echo "✅ 回滚完成  service=$SERVICE  port=$PORT"
	exit 0
fi

echo "== 1/8 交叉编译 linux/amd64 (glibc 2.17, version=$VERSION) =="
if ! command -v cargo-zigbuild >/dev/null 2>&1; then
	echo "❌ 缺少 cargo-zigbuild。本机没有 x86_64-linux-gnu-gcc，直接 --target 会失败。" >&2
	echo "   brew install cargo-zigbuild" >&2
	exit 1
fi
if ! rustup target list --installed | grep -qx "x86_64-unknown-linux-gnu"; then
	echo "❌ 未安装 x86_64-unknown-linux-gnu target。" >&2
	echo "   rustup target add x86_64-unknown-linux-gnu" >&2
	exit 1
fi
cargo zigbuild --release -p r9842-server -p r9842-cli --target "$TARGET"
cp "target/x86_64-unknown-linux-gnu/release/r9842-server" "$BIN_LOCAL"
LOCAL_SIZE=$(stat -f%z "$BIN_LOCAL" 2>/dev/null || stat -c%s "$BIN_LOCAL")
LOCAL_SHA=$(shasum -a 256 "$BIN_LOCAL" 2>/dev/null | cut -d' ' -f1 || sha256sum "$BIN_LOCAL" | cut -d' ' -f1)
echo "   大小: $LOCAL_SIZE"
echo "   sha256: $LOCAL_SHA"

echo "== 2/8 本地格式自检（跨架构产物在本机跑不了）=="
file "$BIN_LOCAL" | sed 's/^/   /'

if [ "$BUILD_ONLY" = "1" ]; then
	echo "== --build-only，结束 =="
	exit 0
fi

echo "== 3/8 压缩（gzip -9，跨境链路省体积）=="
gzip -9 -c "$BIN_LOCAL" > "$GZ_LOCAL"
GZ_SHA=$(shasum -a 256 "$GZ_LOCAL" 2>/dev/null | cut -d' ' -f1 || sha256sum "$GZ_LOCAL" | cut -d' ' -f1)
GZ_SIZE=$(stat -f%z "$GZ_LOCAL" 2>/dev/null || stat -c%s "$GZ_LOCAL")
echo "   $GZ_SIZE 字节, sha256: $GZ_SHA"

echo "== 4/8 前置检查（只读：Go 仍在服务、新端口由本服务或无人占用）=="
"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
	set -eu
	go_state=\$(systemctl is-active $GO_SERVICE 2>/dev/null || true)
	if [ \"\$go_state\" != active ]; then
		echo \"NOTE: $GO_SERVICE 当前是 \$go_state（$SERVICE 照常部署，但它此时不承载流量）\"
	fi
	if ss -ltn | grep -q ':$PORT '; then
		# 允许「上一版就是本服务」的重部署：restart 会先停掉它再绑端口。
		# 占端口的若是别的进程，则必须拒绝——那说明端口规划冲突。
		# CentOS 7 的 systemctl 没有 --value：从 `MainPID=1234` 里切出来。
		own_pid=\$(systemctl show -p MainPID $SERVICE 2>/dev/null | sed 's/^MainPID=//' || echo 0)
		[ -n \"\$own_pid\" ] || own_pid=0
		port_ok=0
		if [ \"\${own_pid:-0}\" -gt 0 ]; then
			if ss -ltnp 2>/dev/null | grep ':$PORT ' | grep -q \"pid=\$own_pid\"; then
				port_ok=1
			fi
		fi
		if [ \"\$port_ok\" -ne 1 ]; then
			echo 'ERROR: $PORT 被其它进程占用，拒绝部署（端口规划冲突）' >&2
			ss -ltnp | grep ':$PORT ' >&2 || true
			exit 1
		fi
		echo \"   $PORT 由现有 $SERVICE 占用，将执行 restart\"
	else
		echo \"   $PORT 空闲\"
	fi
	echo \"   Go $GO_SERVICE: \$go_state\"
"

echo "== 5/8 打包（二进制 + unit；传输不设短 timeout，慢就等）=="
rm -rf "$PKG_DIR"
mkdir -p "$PKG_DIR"
cp "$BIN_LOCAL" "$PKG_DIR/r9842-server"
cat > "$PKG_DIR/$SERVICE.service" <<EOF
[Unit]
Description=reply9842 tunnel server (Rust wire-v3, parallel to the Go one)
After=network-online.target

[Service]
Type=simple
ExecStart=$REMOTE_BIN \\
  -listen 0.0.0.0:$PORT \\
  -cert $CERT_DIR/cert.pem \\
  -key $CERT_DIR/key.pem \\
  -upstream http://127.0.0.1:3425,http://127.0.0.1:3426 \\
  -uphost magpie.aiweb.xin \\
  -health-addr $HEALTH_ADDR \\
  -dict-dir $STATE_DIR/dicts \\
  -dict-mb 256 \\
  -idem-dir $STATE_DIR/idem \\
  -idem-mb 512 \\
  -max-conns 32 \\
  -log $STATE_DIR/server.jsonl \\
  -stats $STATE_DIR/server-stats.json
TimeoutStopSec=30
Restart=on-failure
RestartSec=5
User=root

[Install]
WantedBy=multi-user.target
EOF
tar -C "$PKG_DIR" -czf "$GZ_LOCAL" .
PKG_SHA=$(shasum -a 256 "$GZ_LOCAL" 2>/dev/null | cut -d' ' -f1 || sha256sum "$GZ_LOCAL" | cut -d' ' -f1)
PKG_SIZE=$(stat -f%z "$GZ_LOCAL" 2>/dev/null || stat -c%s "$GZ_LOCAL")
echo "   包 $PKG_SIZE 字节, sha256: $PKG_SHA"

scp "${SCP_OPTS[@]}" "$GZ_LOCAL" "$HOST:/tmp/r9842-rs-deploy.tgz"

echo "== 6/8 远端解包 + 校验 sha256（不一致立即中止）=="
REMOTE_SHA=$("$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "sha256sum /tmp/r9842-rs-deploy.tgz | cut -d' ' -f1")
echo "   远端: $REMOTE_SHA"
if [ "$REMOTE_SHA" != "$PKG_SHA" ]; then
	echo "❌ 传输损坏：远端 sha256 与本地不一致，拒绝部署" >&2
	echo "   本地 $PKG_SHA" >&2
	echo "   远端 $REMOTE_SHA" >&2
	exit 1
fi
echo "   ✓ 校验通过"

"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
	set -eu
	rm -rf /tmp/r9842-rs-deploy
	mkdir -p /tmp/r9842-rs-deploy
	tar -C /tmp/r9842-rs-deploy -xzf /tmp/r9842-rs-deploy.tgz
	# 二进制本身的 sha256 再核一遍：包对了不代表包里的文件对
	echo '$LOCAL_SHA  /tmp/r9842-rs-deploy/r9842-server' | sha256sum -c --status
	echo '   ✓ 二进制 sha256 一致'

	sudo install -d -m 0755 $CERT_DIR
	sudo install -d -m 0755 $STATE_DIR $STATE_DIR/dicts $STATE_DIR/idem
	# 复用 Go 的证书：只读拷贝，Go 的 /opt/reply9842 一个字节都不动
	sudo install -m 0600 /opt/reply9842/cert.pem $CERT_DIR/cert.pem
	sudo install -m 0600 /opt/reply9842/key.pem $CERT_DIR/key.pem

	# Keep the previous binary as the rollback target. One slot is enough: a
	# rollback restores what was serving immediately before this deploy, which
	# is the only version an operator can reason about at 3 a.m. Overwriting it
	# on every deploy is correct — the second-newest is not a useful fallback
	# once this deploy has proven itself.
	if [ -f $REMOTE_BIN ]; then
		sudo cp -p $REMOTE_BIN $REMOTE_BIN.prev
	fi
	sudo install -m 0755 -o root -g root /tmp/r9842-rs-deploy/r9842-server $REMOTE_BIN
	sudo install -m 0644 /tmp/r9842-rs-deploy/$SERVICE.service /etc/systemd/system/$SERVICE.service

	sudo systemctl daemon-reload
	sudo systemctl enable $SERVICE >/dev/null 2>&1 || true
	# 只重启本服务；Go 的 unit 不在此命令中
	sudo systemctl restart $SERVICE
"

echo "== 7/8 验证：active + 端口 + banner 的 resume 行 + healthz =="
sleep 3
"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
	set -eu
	state=\$(systemctl is-active $SERVICE 2>&1 || true)
	echo \"   systemctl: \$state\"
	if [ \"\$state\" != active ]; then
		echo '❌ 服务未 active，最近日志：' >&2
		sudo journalctl -u $SERVICE -n 40 --no-pager >&2 || true
		exit 1
	fi
	sleep 2
	n=\$(sudo journalctl -u $SERVICE --since '2 min ago' --no-pager 2>/dev/null | grep -c 'SEGV' || true)
	if [ \"\$n\" -gt 0 ]; then
		echo \"❌ 检测到 \$n 次 SEGV\" >&2
		sudo journalctl -u $SERVICE -n 40 --no-pager >&2 || true
		exit 1
	fi
	echo '   ✓ 无 SEGV'

	ss -ltnp | grep ':$PORT ' || { echo \"❌ 没有监听 $PORT\" >&2; exit 1; }
	ss -lutnp | grep ':$PORT ' || echo '   （UDP 未监听：本部署未开 -quic）'

	# banner 的 resume 行是 -idem-dir 生效的判据
	resume_line=\$(sudo journalctl -u $SERVICE --since '2 min ago' --no-pager 2>/dev/null | grep -m1 'resume ' || true)
	echo \"   resume 行: \$resume_line\"
	case \"\$resume_line\" in
	*'disk (spooled in the idem region)'*) echo '   ✓ -idem-dir 生效' ;;
	*)
		echo '❌ resume 行不是 disk 路径——-idem-dir 未生效，按 DEPLOY.md 这会让 RSS 不收敛' >&2
		sudo journalctl -u $SERVICE -n 40 --no-pager >&2 || true
		exit 1
		;;
	esac

	code=\$(curl -s -o /tmp/health-body -w '%{http_code}' http://$HEALTH_ADDR/healthz || true)
	echo \"   healthz: \$code \$(cat /tmp/health-body 2>/dev/null || true)\"
	if [ \"\$code\" != 200 ]; then
		echo '❌ healthz 不是 200' >&2
		exit 1
	fi

	# Go 必须还在：本脚本从不碰它，这里只是把事实写进日志
	go_state=\$(systemctl is-active $GO_SERVICE 2>&1 || true)
	echo \"   并行检查: Go $GO_SERVICE = \$go_state\"
	ss -ltn | grep ':28443 ' >/dev/null || { echo '❌ Go 的 28443 不在监听了' >&2; exit 1; }
"

echo "== 8/8 完成 =="
echo
echo "✅ 部署完成  service=$SERVICE  port=$PORT  version=$VERSION  binary_sha256=$LOCAL_SHA"
echo "   健康检查: http://${HEALTH_ADDR}/healthz（仅本机回环，未对外暴露）"
echo "   数据目录: ${STATE_DIR}（dicts / idem；与 Go 的 /var/lib/rfc9842-reply 隔离）"
echo "   切回 Go: 客户端指回 28443 即可，Go 的 unit 与数据一个字节都没动。"
