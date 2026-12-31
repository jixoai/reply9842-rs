# fix-port-and-os-install — Tasks

- [x] 1.1 `HostChip` 改为 JSX 内联读信号并复用 `boundAddress()`；复制 URL 与设置「实际监听」同源，复制 1.6s 后自动复位。
- [x] 1.2 native `Listener::ensure()` 移除 `:0` 静默回退与 `port_fallback`；仅在 `AddrInUse` 时重试约 2s，仍占用则失败并给出可见原因。
- [x] 1.3 `HttpListener::serve` 在 drain 前释放 listening socket；补单测证明带活跃连接关闭时端口可立即重绑。
- [x] 1.4 GUI/native 回归测试：chip 与剪贴板随真实绑定端口一致；占用端口启动失败不绑临时端口。
- [x] 2.1 npm 启动器增加固定路径安装：macOS `/Applications/reply9842.app`（Contents 原地升级，版本不降级），Windows `%LOCALAPPDATA%/Programs/reply9842` + 开始菜单快捷方式 + App Paths 注册。
- [x] 2.2 npm 测试覆盖安装路径无版本号、同级/升级/不降级、Windows 注册命令、dry-run。
- [x] 3.1 同步 rs 0.2.14、GUI 1.0.9/build 10、npm 1.0.9/RS fallback 0.2.14 与锁文件/README/测试断言。
- [x] 3.2 运行 cargo 单测/格式、nsh check/test、npm node --test 并验证发布与 npm registry。
