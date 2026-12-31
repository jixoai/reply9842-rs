# install Specification (delta: fix-port-and-os-install)

## ADDED Requirements

### Requirement: npx reply9842 安装固定路径操作系统应用

`npx reply9842`（GUI 形态）SHALL 将下载解压的 GUI 安装到不含版本号的固定操作系统路径后再启动：macOS 为 `/Applications/reply9842.app`，Windows 为 `%LOCALAPPDATA%\\Programs\\reply9842\\reply9842.exe`。Windows 安装 SHALL 注册开始菜单快捷方式与 `HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\reply9842.exe`。升级 SHALL 原地替换（macOS 保留 `.app` 目录、替换 `Contents`），同版本或旧版 payload MUST NOT 降级已安装版本；下载缓存仍可按版本隔离。

#### Scenario: macOS 首次安装与升级
- GIVEN 用户首次运行 `npx reply9842`
- THEN GUI 被安装到 `/Applications/reply9842.app` 并从该路径启动；再次运行新版本时原地替换 `Contents`，不产生带版本号的新应用路径。

#### Scenario: Windows 注册为应用
- GIVEN 用户在 Windows 上运行 `npx reply9842`
- THEN GUI 安装到 `%LOCALAPPDATA%\\Programs\\reply9842`，开始菜单出现 `reply9842` 快捷方式，App Paths 指向安装后的 exe，随后从安装路径启动。
