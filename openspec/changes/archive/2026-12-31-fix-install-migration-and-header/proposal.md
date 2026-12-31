# fix-install-migration-and-header

## Why

1. Existing Windows installs upgraded to 1.0.9 still lived at the old versioned cache path (`%LOCALAPPDATA%\reply9842\rs\0.2.13\gui\reply9842`) because the NSH updater updates an installation in place; fixing only the fresh-install path in the npm launcher did not migrate already-installed users. Windows also lacked full OS application registration (Start Menu, App Paths, Installed apps uninstall entry and launch-at-login path synchronization).
2. The top-left brand rendered a hand-made letter tile (`glyph: "R"`) instead of the app's real 9842 logo, and the top-right address chip/power button needed consistent Solid Glass sizing, Lucide icons, tooltip copy and clear running/stopped semantics.
3. Users without Node.js need first-class installers: `curl | sh` on macOS and PowerShell `irm | iex` on Windows.

## What Changes

- Packaged GUI startup (`InstallNative`) migrates a legacy install root (e.g. `rs/<version>/gui`) to the fixed OS path, copies/does not downgrade, registers Windows (Start Menu shortcut, App Paths, App Paths `Path`, Installed apps uninstall entry with encoded PowerShell uninstall command, existing Run login item), writes a one-shot migration record and relaunches from the fixed path; fixed-path launches refresh registration and remove stale versioned copies.
- npm launcher Windows registration extends with Apps & Features uninstall entry + launch-at-login synchronization and cleans legacy versioned GUI cache directories after install.
- macOS also migrates legacy versioned install roots via the same packaged runtime.
- Add `scripts/install.sh` (macOS) and `scripts/install.ps1` (Windows) that read the signed `latest.json`, verify size/SHA-256, stop the running app, install to the fixed path, register the Windows OS app, clean legacy caches, and launch; attach/publish them with the version release and rolling `latest` feed.
- GUI header polish: 26pt glass address chip with Lucide copy/check icon, tooltip, success color flash; 26pt power control with tooltip and running=停止 secondary / stopped=启动 primary; real 9842 `BrandMark` via `ShellBrand.logo` in the main shell and route-editor SmallWindow.
- Version bump: rs 0.2.15, GUI 1.0.10 (build 11), npm 1.0.10 (RS fallback 0.2.15).

## Non-goals

- No change to port default 18901, routing model, protocol, or protected production services.
