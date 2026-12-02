#!/usr/bin/env python3
"""Deterministic SSE upstream for tunnel benchmarks.

Emits `text/event-stream` with a configurable token rate so the tunnel is
measured instead of model latency. `--rate 0` returns a single small JSON body
(W1).
"""

import argparse
import json
import os
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    rate = 3000
    down_kb = 64

    def log_message(self, *_args):
        pass  # keep the log file small under load

    def do_POST(self):  # noqa: N802
        length = int(self.headers.get("Content-Length") or 0)
        _ = self.rfile.read(length)
        if self.rate <= 0:
            body = json.dumps({"ok": True, "echo": length}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        # 用 Content-Length 而不是 chunked：python 的 http.server 手写 chunk
        # 边界在无缓冲写时容易错位（实测 urllib 报 "invalid literal for int()"）。
        # 固定长度 + 逐段 write/flush 对隧道压测语义等价（仍是增量流式）。
        self.send_header("Content-Length", str(self.down_kb * 1024))
        self.end_headers()

        total_bytes = self.down_kb * 1024
        chunk = max(64, (self.rate // 20) * 4)
        sent = 0
        event_id = 0
        try:
            while sent < total_bytes:
                event_id += 1
                payload = json.dumps(
                    {"id": event_id, "choices": [{"delta": {"content": "x" * (chunk // 8)}}]}
                ).encode()
                frame = b"id: %d\ndata: %s\n\n" % (event_id, payload)
                # 最后一段截到 Content-Length，保证客户端读到的字节数精确。
                if sent + len(frame) > total_bytes:
                    frame = frame[: total_bytes - sent]
                self.wfile.write(frame)
                self.wfile.flush()
                sent += len(frame)
                if self.rate > 0:
                    time.sleep(len(frame) / 4 / self.rate)
        except (BrokenPipeError, ConnectionResetError):
            pass


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rate", type=int, default=3000, help="tokens/s per stream; 0 = single JSON")
    ap.add_argument("--down-kb", type=int, default=64)
    ap.add_argument("--port-file", required=True)
    args = ap.parse_args()

    Handler.rate = args.rate
    Handler.down_kb = args.down_kb

    # 绑定一次就用这个端口：旧实现先 bind 再 close 再重建，两步之间端口可能
    # 被别的进程抢走，服务端随后连过来就是 connection refused（实测踩过）。
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    with open(args.port_file, "w", encoding="utf-8") as f:
        f.write(str(port))
    server.serve_forever()


if __name__ == "__main__":
    main()
