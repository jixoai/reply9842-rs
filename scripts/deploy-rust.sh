#!/usr/bin/env bash
# Deploy r9842-server (Rust wire-v3) to a host, optionally alongside another
# reply9842 service. Secrets/addresses come from the environment; nothing here
# carries a production host, certificate path, or upstream authority.
#
# Usage:
#   R9842_HOST=deploy-host ./scripts/deploy-rust.sh
#   R9842_HOST=deploy-host ./scripts/deploy-rust.sh --build-only
#   R9842_HOST=deploy-host ./scripts/deploy-rust.sh --rollback
#   SSH_BIND=<local-ip> ./scripts/deploy-rust.sh
set -euo pipefail

HOST="${R9842_HOST:-deploy-host}"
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

SERVICE="${R9842_SERVICE:-r9842-server}"
OTHER_SERVICE="${R9842_OTHER_SERVICE:-}"
OTHER_PORT="${R9842_OTHER_PORT:-28444}"
PORT="${R9842_PORT:-28443}"
HEALTH_ADDR="${R9842_HEALTH_ADDR:-127.0.0.1:8081}"
REMOTE_BIN="${R9842_REMOTE_BIN:-/opt/r9842-server/r9842-server}"
STATE_DIR="${R9842_STATE_DIR:-/var/lib/r9842-server}"
CERT_DIR="${R9842_CERT_DIR:-/opt/r9842-server}"
TARGET="${R9842_TARGET:-x86_64-unknown-linux-gnu.2.17}"
VERSION="${VERSION:-$(git describe --tags --always --dirty 2>/dev/null || echo dev)}"

UPSTREAM="${R9842_UPSTREAM:-http://127.0.0.1:8080}"
UPHOST="${R9842_UPHOST:-}"
UPHOST_FLAG=""
if [ -n "$UPHOST" ]; then
	UPHOST_FLAG="-uphost $UPHOST"
fi
CERT_SOURCE="${R9842_CERT_SOURCE:-$CERT_DIR/cert.pem}"
KEY_SOURCE="${R9842_KEY_SOURCE:-$CERT_DIR/key.pem}"
BIN_LOCAL="/tmp/r9842-server-deploy"
GZ_LOCAL="/tmp/r9842-server-deploy.gz"
PKG_DIR="/tmp/r9842-server-deploy-pkg"

# ── 回滚分支 ─────────────────────────────────────────────────────────────
# 只做一件事：把上一次部署保留的 `.prev` 换回 `$REMOTE_BIN`，重启本服务。
# 不重新编译、不重新传输、不影响其它服务、不碰数据目录（字典和幂等区与版本无关，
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
		if [ -n "$OTHER_SERVICE" ]; then
			ss -ltn | grep ':$OTHER_PORT ' >/dev/null || { echo '❌ 其它服务端口不再监听' >&2; exit 1; }
		fi
		echo '   ✓ 已回滚，其它服务仍正常'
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

echo "== 4/8 前置检查（只读：其它服务状态、新端口由本服务或无人占用）=="
"$SSH_BIN" "${SSH_OPTS[@]}" "$HOST" "
	set -eu
	other_state=none
	if [ -n "$OTHER_SERVICE" ]; then
		other_state=\$(systemctl is-active $OTHER_SERVICE 2>/dev/null || true)
		if [ \"\$other_state\" != active ]; then
			echo \"NOTE: $OTHER_SERVICE 当前是 \$other_state（$SERVICE 照常部署）\"
		fi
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
	if [ -n "$OTHER_SERVICE" ]; then
		echo \"   $OTHER_SERVICE: \$other_state\"
	fi
"

echo "== 5/8 打包（二进制 + unit；传输不设短 timeout，慢就等）=="
rm -rf "$PKG_DIR"
mkdir -p "$PKG_DIR"
cp "$BIN_LOCAL" "$PKG_DIR/r9842-server"
cat > "$PKG_DIR/$SERVICE.service" <<EOF
[Unit]
Description=reply9842 tunnel server (Rust wire-v3)
After=network-online.target

[Service]
Type=simple
ExecStart=$REMOTE_BIN \\
  -listen 0.0.0.0:$PORT \\
  -cert $CERT_DIR/cert.pem \\
  -key $CERT_DIR/key.pem \\
  -upstream $UPSTREAM \\
  $UPHOST_FLAG \\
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
	# Install the configured certificate/key into the new service's own directory.
	# When the source already is the destination (a redeploy reusing the service's
	# own files) skip the copy: GNU install rejects same-file copies.
	if [ "$CERT_SOURCE" != "$CERT_DIR/cert.pem" ]; then
		sudo install -m 0600 $CERT_SOURCE $CERT_DIR/cert.pem
	fi
	if [ "$KEY_SOURCE" != "$CERT_DIR/key.pem" ]; then
		sudo install -m 0600 $KEY_SOURCE $CERT_DIR/key.pem
	fi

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
	# Only restart this service; other services are never touched.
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

	# An optional co-hosted service must still be running: this script never touches it.
	if [ -n "$OTHER_SERVICE" ]; then
		other_state=\$(systemctl is-active $OTHER_SERVICE 2>&1 || true)
		echo \"   并行检查: $OTHER_SERVICE = \$other_state\"
		ss -ltn | grep ':$OTHER_PORT ' >/dev/null || { echo \"❌ 其它服务端口 $OTHER_PORT 不在监听了\" >&2; exit 1; }
	fi
"

echo "== 8/8 完成 =="
echo
echo "✅ 部署完成  service=$SERVICE  port=$PORT  version=$VERSION  binary_sha256=$LOCAL_SHA"
echo "   健康检查: http://${HEALTH_ADDR}/healthz（仅本机回环，未对外暴露）"
echo "   数据目录: ${STATE_DIR}（dicts / idem）"
echo "   切回原服务: 客户端指回原服务端口即可。"
