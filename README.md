# reply9842-rs

Rust implementation of the reply9842 streaming acceleration tunnel.

This is an **independent implementation** with its own wire protocol
(`reply9842/3`). It is not required to interoperate with the Go `reply9842`
v1/v2 protocols.

## Why

The kernel is designed to be embedded into other projects:

- a plain, fast streaming tunnel proxy with connection pooling and routing;
- optional **AI-SSE** acceleration layers (uplink delta, resume/replay,
  downlink zstd), enabled by default but switchable off at compile time or
  runtime;
- no GUI, updater, settings-file or platform-service code in the kernel crates.

## Layout

```
crates/r9842-wire        frame/meta types, encode/decode, error codes
crates/r9842-codec       zstd framing, dcz2, BLAKE3/SHA-256 helpers
crates/r9842-transport   TCP+TLS, QUIC, ALPN, proxy dialers
crates/r9842-client      local HTTP proxy, pipeline, resume, history       (next)
crates/r9842-server      upstream forwarding, stores, spool                (later)
crates/r9842-conformance golden vectors, scripted harness                  (next)
apps/gui                 nsh desktop app (TSX + Rust extension)            (later)
```

Normative documents:

- [`docs/wire-v3.md`](docs/wire-v3.md) — byte-level protocol
- [`docs/architecture.md`](docs/architecture.md) — crates, features, state machines

## 自动更新（NSH updater）

GUI（`apps/gui`）使用 NSH 内置的签名更新器（`nsh/updater`），发版工作流自动
生成并发布签名清单。

- **稳定 feed**：`https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json`
  （gh-proxy 镜像：`https://gh-proxy.com/https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json`）。
  `latest` 是滚动 prerelease tag，只放 `latest.json` + `latest.json.sig`，每次发版用
  `--clobber` 刷新；版本归档在 `v<Cargo 版本>` release 上，清单里的 `base-url`/URL
  指向该不可变 release。
- **密钥**：`apps/gui/nsh.json` 的 `"updater": { "source": "runtime", "publicKey": "..." }`
  只含 Ed25519 公钥；私钥只存在于 GitHub Actions secret `NSH_UPDATER_KEY`
  （仓库 Settings → Secrets and variables → Actions），本地路径为仓库外的
  `~/.config/reply9842-updater/updater.secret`，绝不入库、不打印。
- **版本纪律**：`apps/gui/nsh.json` 的 `version`（semver）与 `build`（单调递增整数）
  是 GUI 应用版本（当前 `1.0.13` / build `14`），与 npm 包 `reply9842` 的版本保持一致，
  与仓库 release tag `v0.2.x` 不同。每次发布 GUI/npm 必须同时提升至少 `version`
  （并递增 `build`），否则已安装用户收不到更新；更新器按 semver 比较 `version`，
  只提供更新的版本。
- **归档命名**：`reply9842-<GUI 版本>-macos-aarch64.tar.gz`（顶层 `reply9842.app/`，
  ad-hoc 签名的 `.app`，无 AppleDouble/`.DS_Store`）与
  `reply9842-<GUI 版本>-windows-x86_64.zip`（顶层 `reply9842/`，含 exe 与 `nsh/`）。
  清单 `platforms` 键为 `macos-aarch64` / `windows-x86_64`。
- **工作流**：`.github/workflows/release.yml` 的 mac / windows-gui job 产出 8 个既有
  产物 + 2 个 updater 归档；`finalize` job 下载全部 10 个产物并复制 `install.sh` /
  `install.ps1`，用 `NSH_UPDATER_KEY` 生成 `nsh update-manifest` 的签名清单并校验
  version / 平台 / URL / sha256 / size，把 `latest.json`、`latest.json.sig`、
  `SHA256SUMS.txt`（14 行）及安装脚本随版本 release 发布，刷新 `latest` feed，
  最后把 draft 转正。

## 安装与升级

- `npx reply9842`（npm 引导器）下载 GUI 后安装到固定且不含版本号的系统路径再启动：
  macOS `/Applications/reply9842.app`，Windows
  `%LOCALAPPDATA%\Programs\reply9842\reply9842.exe`。Windows 同时注册开始菜单、
  App Paths 与“已安装的应用”卸载项；旧版本化路径安装会在 packaged 启动时自动迁移到
  固定路径并重启清理。
- 无需 Node.js：
  - macOS（Apple Silicon）：`curl -fsSL https://raw.githubusercontent.com/jixoai/reply9842-rs/main/scripts/install.sh | sh`
  - Windows（PowerShell 5.1+）：`irm https://raw.githubusercontent.com/jixoai/reply9842-rs/main/scripts/install.ps1 | iex`
  - 两个脚本也随版本 release 与 `latest` feed 发布为 `install.sh` / `install.ps1`，
    读取签名清单并校验大小/SHA-256 后安装、注册并启动。
- **客户端**：`apps/gui/update.ts` 是纯模型（feed URL、双线路 auto/proxy/github、
  semver 比较、设置 `reply9842.update` 解析/序列化、状态与错误文案）；设置页接线
  调用其中的 `updateLineTargets` / `parseUpdateSettings` / `serializeUpdateSettings` /
  `formatVersion` / `isNewerVersion` / `updateErrorMessage` / `updateStateLabel` 等，
  再通过 `nsh/updater` 的 `checkForUpdate({ url })`、`downloadUpdate`、
  `installAndRestart` 执行。

## Status

Phase 0: workspace bootstrap, wire spec, wire/codec/transport crates.
The Go implementation in `jixoai/reply9842` remains the production deployment
until the Rust client passes its conformance and soak tests.

## License

MIT
