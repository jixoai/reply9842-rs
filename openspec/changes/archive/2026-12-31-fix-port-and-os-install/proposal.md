# fix-port-and-os-install

## Why

1. 用户报告 macOS 升级重启后端口未用上 `18901`，顶部仍显示 `127.0.0.1:18901`，点击复制却得到 `http://127.0.0.1:6xxxx`。根因有两层：`HostChip` 在组件体里把 `port()` 与 `copied()` 提成局部变量，nsh 只在 JSX 表达式内订阅信号，导致显示冻结在首帧；而 native `Listener::ensure()` 在固定端口被占用时重试约 300ms 后静默改绑 `127.0.0.1:0`，底层端口与显示、复制分叉。此外 `HttpListener::serve` 在关闭时先 drain 后才释放监听 socket，会放大重启/升级时旧进程占着 18901 的窗口。
2. `npx reply9842` 目前按版本缓存路径 `<cacheRoot>/rs/<version>/gui/...` 直接启动 GUI。macOS Launch Services 将不同 `.app` 路径视为不同应用，升级可能同时留下旧进程占着 `18901`，且 NSH 自动更新器只会原地替换其已安装的应用路径；Windows 也需要把 GUI 安装为固定路径的系统应用并注册，才能稳定升级与从开始菜单/运行启动。

## What Changes

- GUI 顶部地址徽标、复制 URL 与设置页「实际监听」共用单一 `boundAddress()` 真值，且所有信号读取放在 JSX 表达式内，跟随实际绑定地址更新；复制后 1.6s 自动复位。修复后显示与剪贴板不可能再分叉。
- 固定端口成为硬契约：native `Listener::ensure()` 对 `AddrInUse` 做约 2s 的交接重试（仅地址占用才重试），仍被占用则启动失败并给出可见错误，不再静默 `listen(0)`；移除 `port_fallback` 语义。`HttpListener::serve` 在进入 drain 前先释放 listening socket，使重启/应用内 apply 可立即重新绑定 18901。
- npm 启动器把下载解压后的 GUI 安装到固定且不含版本号的系统应用路径：macOS `/Applications/reply9842.app`（原地替换 `Contents`，保留 `.app` 目录身份，旧版不降级）；Windows `%LOCALAPPDATA%\Programs\reply9842\reply9842.exe`（注册开始菜单快捷方式与 `HKCU\...\App Paths\reply9842.exe`），随后启动已安装副本；下载缓存仍按版本隔离。
- 版本同步：rs `0.2.13→0.2.14`、GUI `1.0.8→1.0.9`（build 10）、npm `1.0.7→1.0.9`（RS 兜底 `0.2.14`，与 GUI 1.0.9 同步）。
- 增加回归测试：chip/clipboard 同源随真实端口变化；固定端口被占失败、不再 fallback；关闭先释放端口；npm 固定路径安装、升级原地替换、Windows 注册、dry-run。

## Non-goals

- 不改变 GUI 端口默认值 `18901` 或向后端暴露的 CLI 行为。
- 不移除版本化下载缓存；仅安装路径/启动路径无意版本段。
- 不改动 Go 生产服务、systemd 或受保护目录。
