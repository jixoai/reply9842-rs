# install Specification (delta: fix-install-migration-and-header)

## ADDED Requirements

### Requirement: 旧版本化路径安装自动迁移到固定系统路径

已安装的 reply9842 GUI MUST 在 packaged 启动时检测自己是否位于旧版本化路径（如 `.../reply9842/rs/<version>/gui`）；若是，MUST 复制到固定路径（macOS `/Applications/reply9842.app`，Windows `%LOCALAPPDATA%\Programs\reply9842\reply9842.exe`）、完成系统注册、从固定路径重启并退出旧进程；迁移 MUST NOT 用旧版本覆盖已安装的新版本；旧版本化缓存必须在迁移完成后清理。development/test 构建 MUST NOT 触发迁移。

#### Scenario: Windows 旧路径升级
- GIVEN 已安装应用位于 `%LOCALAPPDATA%\reply9842\rs\0.2.13\gui\reply9842`
- WHEN 新版 GUI 首次启动
- THEN 应用复制到 `%LOCALAPPDATA%\Programs\reply9842\reply9842.exe`，注册开始菜单/App Paths/卸载项/开机启动路径，从固定路径重启，旧版本化目录被清理。

### Requirement: Windows 完整系统应用注册

Windows 安装/升级 MUST 写入开始菜单快捷方式、`HKCU\...\App Paths\reply9842.exe`（默认值与 `Path`）、`HKCU\...\Uninstall\com.jixoai.reply9842`（DisplayName/DisplayVersion/Publisher/InstallLocation/DisplayIcon/UninstallString/NoModify/NoRepair）；若已有 `HKCU\...\Run\com.jixoai.reply9842` MUST 同步到固定路径。卸载命令 MUST 清理安装目录、快捷方式、App Paths 与卸载项。

#### Scenario: Windows 已安装应用列表
- GIVEN 用户在 Windows 安装或升级 reply9842
- WHEN 检查“已安装的应用”
- THEN 可见 reply9842 卸载项，点击卸载可移除程序目录及注册。

### Requirement: 无需 Node.js 的 sh / PowerShell 安装脚本

仓库 MUST 提供 `scripts/install.sh`（macOS `curl | sh`）与 `scripts/install.ps1`（Windows `irm | iex`）。脚本 MUST 从 `latest.json` 读取版本与归档 URL/SHA-256/大小并校验，停止运行中的应用，安装到固定路径，注册 Windows 系统应用，清理旧版本化缓存并启动应用；脚本 MUST 随版本 release 与 `latest` feed 发布。

#### Scenario: macOS 无 Node 安装
- GIVEN 用户未安装 Node.js 的 macOS Apple Silicon
- WHEN 运行 `curl -fsSL <install.sh> | sh`
- THEN 应用安装到 `/Applications/reply9842.app` 并启动；重复运行按原地升级并保留 `.app` 身份。

#### Scenario: Windows PowerShell 安装
- GIVEN 用户未安装 Node.js 的 Windows x64
- WHEN 运行 `irm <install.ps1> | iex`
- THEN 应用安装到固定 Programs 路径，完成系统注册并启动。
