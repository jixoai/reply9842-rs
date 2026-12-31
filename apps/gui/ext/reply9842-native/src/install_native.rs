//! Installation location, OS registration and legacy migration.
//!
//! A packaged copy that was installed by an older launcher can live at a
//! versioned path (`.../reply9842/rs/0.2.13/gui/reply9842`). The NSH updater
//! swaps the directory it is running from in place, so that path survives
//! every self-update. This module moves such a copy to the fixed
//! versionless OS path once, registers it with Windows, and relaunches the
//! new copy once the old process exits.
//!
//! Everything here is best-effort and never prevents the app from running:
//! a failure leaves the user on the current copy and returns a readable
//! message. Development builds never migrate (`nsh run`/`nsh test` have no
//! packaged `nsh/app.json`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nsh_core::prelude::*;

const APP_ID: &str = "com.jixoai.reply9842";
const APP_NAME: &str = "reply9842";
const APP_BUNDLE: &str = "reply9842.app";
const EXE_NAME: &str = "reply9842.exe";
const UNINSTALL_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\com.jixoai.reply9842";
const APP_PATHS_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\App Paths\reply9842.exe";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// Installation native helpers.
#[module]
pub struct InstallNative;

#[module]
impl InstallNative {
    /// The absolute path of the running executable, empty when unknown.
    pub fn current_exe() -> String {
        current_exe_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The fixed, versionless installation root (the `.app` on macOS, the
    /// program directory on Windows), empty on unsupported hosts.
    pub fn fixed_root() -> String {
        fixed_root_for_current().to_string_lossy().into_owned()
    }

    /// Whether this packaged copy is running from outside the fixed OS path.
    pub fn needs_migration() -> bool {
        match current_layout() {
            Some(layout) => !same_root(&layout.root, &fixed_root_for_current()),
            None => false,
        }
    }

    /// Moves a legacy versioned copy to the fixed OS path, registers it, and
    /// starts the fixed copy once this process exits. Returns true when a
    /// relaunch was started (the caller should then quit the app).
    pub fn migrate_and_relaunch() -> Result<bool, String> {
        migrate(current_exe_path(), fixed_root_for_current())
    }

    /// Keeps the OS registration current for an already-fixed install and
    /// removes stale versioned copies. Returns true when anything changed.
    pub fn maintain() -> Result<bool, String> {
        let Some(layout) = current_layout() else {
            return Ok(false);
        };
        let root = layout.root;
        if !same_root(&root, &fixed_root_for_current()) {
            return Ok(false);
        }
        let mut changed = false;
        if cfg!(windows) {
            changed |= register_windows_if_needed(&root)?;
            changed |= sync_run_login_item(&root);
            changed |= register_uninstall_if_needed(&root)?;
        }
        changed |= apply_migration_record(&root);
        changed |= cleanup_legacy_installs(&root) > 0;
        Ok(changed)
    }

    /// Removes stale versioned installed copies under the user cache. Returns
    /// the number of removed directories.
    pub fn cleanup_legacy() -> u64 {
        let Some(layout) = current_layout() else {
            return 0;
        };
        let root = layout.root;
        let removed = cleanup_legacy_installs(&root);
        removed as u64
    }
}

struct CurrentLayout {
    root: PathBuf,
    version: String,
}

fn current_exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok().map(normalise_path)
}

fn normalise_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

fn fixed_root_for_current() -> PathBuf {
    fixed_root_for(
        std::env::consts::OS,
        &|name| std::env::var(name).ok(),
    )
}

fn fixed_root_for(platform: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match platform {
        "macos" => PathBuf::from(format!("/Applications/{APP_BUNDLE}")),
        "windows" => {
            let local = env("LOCALAPPDATA")
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| {
                    let profile = env("USERPROFILE").unwrap_or_default();
                    format!(r"{profile}\AppData\Local")
                });
            PathBuf::from(format!(
                r"{}\Programs\{}",
                local.trim_end_matches(['\\', '/']),
                APP_NAME
            ))
        }
        _ => PathBuf::new(),
    }
}

fn current_layout() -> Option<CurrentLayout> {
    let executable = current_exe_path()?;
    current_layout_from(&executable)
}

fn current_layout_from(executable: &Path) -> Option<CurrentLayout> {
    let exe = normalise_path(executable.to_path_buf());
    let root = if cfg!(windows) {
        let parent = exe.parent()?.to_path_buf();
        if !parent.join("nsh").is_dir() {
            return None;
        }
        parent
    } else if cfg!(target_os = "macos") {
        let macos = exe.parent()?;
        if macos.file_name()?.to_string_lossy() != "MacOS" {
            return None;
        }
        let contents = macos.parent()?;
        if contents.file_name()?.to_string_lossy() != "Contents" {
            return None;
        }
        let bundle = contents.parent()?;
        if bundle.extension()?.to_string_lossy() != "app" {
            return None;
        }
        bundle.to_path_buf()
    } else {
        return None;
    };
    let manifest = manifest_path(&root)?;
    if !manifest.is_file() {
        return None;
    }
    let version = read_app_version(&manifest)?;
    Some(CurrentLayout { root, version })
}

fn manifest_path(root: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        Some(root.join("nsh").join("app.json"))
    } else if cfg!(target_os = "macos") {
        Some(root.join("Contents").join("Resources").join("nsh").join("app.json"))
    } else {
        None
    }
}

fn read_app_version(manifest: &Path) -> Option<String> {
    let raw = fs::read_to_string(manifest).ok()?;
    let value: nsh_core::JsonValue = serde_json::from_str(&raw).ok()?;
    let version = value.get("version")?.as_str()?.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

fn same_root(a: &Path, b: &Path) -> bool {
    if b.as_os_str().is_empty() {
        return false;
    }
    let (a, b) = if cfg!(windows) {
        (
            a.to_string_lossy().replace('/', "\\").to_lowercase(),
            b.to_string_lossy().replace('/', "\\").to_lowercase(),
        )
    } else {
        (
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        )
    };
    a.trim_end_matches(['/', '\\']) == b.trim_end_matches(['/', '\\'])
}

fn migrate(current_exe: Option<PathBuf>, fixed_root: PathBuf) -> Result<bool, String> {
    if fixed_root.as_os_str().is_empty() {
        return Ok(false);
    }
    let Some(exe) = current_exe else {
        return Ok(false);
    };
    let Some(layout) = current_layout_from(&exe) else {
        return Ok(false);
    };
    if same_root(&layout.root, &fixed_root) {
        return Ok(false);
    }

    let fixed_manifest = manifest_path(&fixed_root);
    let fixed_version = fixed_manifest
        .as_deref()
        .and_then(read_app_version);
    let source_newer = fixed_version
        .as_deref()
        .map(|fixed| compare_versions(&layout.version, fixed) > 0)
        .unwrap_or(true);

    if source_newer {
        install_tree(&layout.root, &fixed_root)?;
    }
    if cfg!(windows) {
        register_windows(&fixed_root, &current_layout_version(&fixed_root, &layout.version))?;
        sync_run_login_item(&fixed_root);
    }
    // Record which installed tree we moved from so the fixed copy can remove
    // the cached copy once the old process has exited (the old ``.exe`` is
    // still locked on Windows while this process runs).
    let _ = write_migration_record(&layout.root, &fixed_root, source_newer);
    launch_relaunch(&exe_to_launch(&fixed_root), std::process::id())?;
    Ok(true)
}

fn current_layout_version(root: &Path, fallback: &str) -> String {
    manifest_path(root)
        .and_then(|path| read_app_version(&path))
        .unwrap_or_else(|| fallback.to_owned())
}

fn exe_to_launch(fixed_root: &Path) -> PathBuf {
    if cfg!(windows) {
        fixed_root.join(EXE_NAME)
    } else {
        fixed_root
            .join("Contents")
            .join("MacOS")
            .join(APP_NAME)
    }
}

fn launch_relaunch(exe: &Path, pid: u32) -> Result<(), String> {
    if cfg!(windows) {
        let child = Command::new(exe)
            .env("NSH_RESTART_AFTER", pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("无法从固定路径重启应用（{}）：{error}", exe.display()))?;
        drop(child);
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        // Wait for this process (and Launch Services' stale listing) before
        // opening the installed bundle, mirroring nsh_core::restart.
        let bundle = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .unwrap_or(exe);
        let script = format!(
            "i=0; while {{ kill -0 {pid} 2>/dev/null || [ -n \"$(/usr/bin/lsappinfo find pid={pid} 2>/dev/null)\" ]; }} && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done; exec /usr/bin/open -n \"$1\""
        );
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .arg("reply9842-relaunch")
            .arg(bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("无法从固定路径重启应用（{}）：{error}", exe.display()))?;
        drop(child);
        return Ok(());
    }
    Ok(())
}

fn install_tree(source_root: &Path, fixed_root: &Path) -> Result<(), String> {
    let parent = fixed_root.parent().ok_or_else(|| {
        format!("固定安装路径没有父目录：{}", fixed_root.display())
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "无法创建应用安装目录 {}（{error}）。请检查该目录的写权限。",
            parent.display()
        )
    })?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or(0);
    let stage = parent.join(format!(
        ".{APP_NAME}.install-{}-{stamp}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&stage);

    let result = (|| -> Result<(), String> {
        copy_tree(source_root, &stage)?;
        if !exe_to_launch(&stage).is_file() {
            return Err(format!(
                "旧安装里没有可执行文件：{}",
                exe_to_launch(source_root).display()
            ));
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            let exe = stage.join("Contents").join("MacOS").join(APP_NAME);
            if exe.is_file() {
                let _ = fs::set_permissions(&exe, fs::Permissions::from_mode(0o755));
            }
            if fixed_root.is_dir() {
                // Keep the `.app` directory itself (Dock/Launch Services
                // identity) and swap its contents, as the NSH updater does.
                let backup = parent.join(format!(
                    ".{APP_NAME}.old-{}-{stamp}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&backup);
                fs::rename(fixed_root.join("Contents"), &backup)
                    .map_err(|error| format!("无法替换现有应用 {}：{error}", fixed_root.display()))?;
                if let Err(error) = fs::rename(stage.join("Contents"), fixed_root.join("Contents")) {
                    let _ = fs::rename(&backup, fixed_root.join("Contents"));
                    return Err(format!("无法写入新应用 {}：{error}", fixed_root.display()));
                }
                let _ = fs::remove_dir_all(&backup);
                return Ok(());
            }
            fs::rename(&stage, fixed_root)
                .map_err(|error| format!("无法安装到 {}：{error}", fixed_root.display()))?;
            return Ok(());
        }

        #[cfg(not(target_os = "macos"))]
        {
            if fixed_root.exists() {
                let backup = parent.join(format!(
                    ".{APP_NAME}.old-{}-{stamp}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&backup);
                fs::rename(fixed_root, &backup).map_err(|error| {
                    format!("无法更新 {}：{error}（应用可能仍在运行）", fixed_root.display())
                })?;
                if let Err(error) = fs::rename(&stage, fixed_root) {
                    let _ = fs::rename(&backup, fixed_root);
                    return Err(format!("无法安装到 {}：{error}", fixed_root.display()));
                }
                let _ = fs::remove_dir_all(&backup);
            } else {
                fs::rename(&stage, fixed_root)
                    .map_err(|error| format!("无法安装到 {}：{error}", fixed_root.display()))?;
            }
            return Ok(());
        }
        #[allow(unreachable_code)]
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage);
    result
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    let entries = fs::read_dir(from)
        .map_err(|error| format!("无法读取 {}：{error}", from.display()))?;
    fs::create_dir_all(to).map_err(|error| format!("无法创建 {}：{error}", to.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with(".nsh-updater-")
            || name_text == ".DS_Store"
            || name_text == "__MACOSX"
        {
            continue;
        }
        let source = entry.path();
        let target = to.join(&name);
        let metadata = fs::symlink_metadata(&source).map_err(|error| error.to_string())?;
        if metadata.is_dir() {
            copy_tree(&source, &target)?;
        } else if metadata.file_type().is_symlink() {
            continue;
        } else if metadata.is_file() {
            fs::copy(&source, &target).map_err(|error| {
                format!("复制 {} 失败：{error}", source.display())
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(metadata.permissions().mode()));
            }
        }
    }
    Ok(())
}

/// The deferred legacy-cleanup record lives in the system temp directory,
/// never inside the installed app bundle: writing there after installation
/// would invalidate the bundle's code signature on macOS.
fn migration_record_path() -> PathBuf {
    std::env::temp_dir().join("reply9842-migrate-from")
}

fn write_migration_record(old_root: &Path, _fixed_root: &Path, copied: bool) -> io::Result<()> {
    let path = migration_record_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Tab-separated: the old root and whether its cached copy is disposable.
    fs::write(&path, format!("{}\t{}\n", old_root.display(), if copied { "1" } else { "0" }))
}

/// Removes a copied legacy tree after the old process has exited. Returns
/// true when a record was consumed (or found stale and deleted).
fn apply_migration_record(fixed_root: &Path) -> bool {
    let path = migration_record_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let mut parts = text.trim().splitn(2, '\t');
    let old = parts.next().unwrap_or("").trim();
    let disposable = parts.next().unwrap_or("").trim() == "1";
    if disposable && !old.is_empty() {
        let old_path = PathBuf::from(old);
        if !same_root(&old_path, fixed_root) && old_path.is_dir() {
            let _ = fs::remove_dir_all(&old_path);
        }
    }
    let _ = fs::remove_file(&path);
    true
}

fn cleanup_legacy_installs(current_root: &Path) -> usize {
    let mut removed = 0;
    for base in legacy_cache_bases() {
        let rs = base.join("rs");
        let Ok(versions) = fs::read_dir(&rs) else {
            continue;
        };
        for version in versions.flatten() {
            if !version.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let gui = version.path().join("gui");
            if gui.is_dir() && !current_root.starts_with(&gui) {
                if fs::remove_dir_all(&gui).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

fn legacy_cache_bases() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            bases.push(PathBuf::from(local).join(APP_NAME));
        }
    } else {
        if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
            bases.push(PathBuf::from(cache).join(APP_NAME));
        }
        if let Some(home) = std::env::var_os("HOME") {
            bases.push(PathBuf::from(home).join(".cache").join(APP_NAME));
        }
    }
    bases
}

fn parse_version(text: &str) -> Option<Vec<u64>> {
    let core = text.trim().split(['-', '+']).next()?;
    if core.is_empty() {
        return None;
    }
    core.split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect()
}

fn compare_versions(a: &str, b: &str) -> i32 {
    let (Some(a), Some(b)) = (parse_version(a), parse_version(b)) else {
        return 0;
    };
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        if left < right {
            return -1;
        }
        if left > right {
            return 1;
        }
    }
    0
}

// ---- Windows registration ----

fn register_windows_if_needed(root: &Path) -> Result<bool, String> {
    if !cfg!(windows) {
        return Ok(false);
    }
    let version = manifest_path(root)
        .and_then(|path| read_app_version(&path))
        .unwrap_or_default();
    let exe = root.join(EXE_NAME);
    let lnk = start_menu_shortcut();
    let up_to_date = lnk.is_file()
        && reg_query_contains(APP_PATHS_KEY, None, &exe.to_string_lossy())
        && reg_query_contains(UNINSTALL_KEY, Some("DisplayVersion"), &version);
    if up_to_date {
        return Ok(false);
    }
    register_windows(root, &version)?;
    Ok(true)
}

fn register_uninstall_if_needed(root: &Path) -> Result<bool, String> {
    if !cfg!(windows) {
        return Ok(false);
    }
    let version = manifest_path(root)
        .and_then(|path| read_app_version(&path))
        .unwrap_or_default();
    if reg_query_contains(UNINSTALL_KEY, Some("DisplayVersion"), &version) {
        return Ok(false);
    }
    write_uninstall_entry(root, &version)?;
    Ok(true)
}

fn register_windows(root: &Path, version: &str) -> Result<(), String> {
    if !cfg!(windows) {
        return Ok(());
    }
    let exe = root.join(EXE_NAME);
    if !exe.is_file() {
        return Err(format!("安装目录缺少 {}", exe.display()));
    }
    write_start_menu_shortcut(root, &exe)?;
    reg(&[APP_PATHS_KEY, "/ve", "/t", "REG_SZ", "/d", &exe.to_string_lossy(), "/f"])?;
    reg(&[APP_PATHS_KEY, "/v", "Path", "/t", "REG_SZ", "/d", &root.to_string_lossy(), "/f"])?;
    write_uninstall_entry(root, version)
}

fn write_uninstall_entry(root: &Path, version: &str) -> Result<(), String> {
    let exe = root.join(EXE_NAME);
    let icon = root.join("nsh").join("icon.ico");
    let display_icon = if icon.is_file() {
        format!("{},0", icon.to_string_lossy())
    } else {
        exe.to_string_lossy().into_owned()
    };
    let uninstall_script = windows_uninstall_script(root);
    let uninstall_command = format!(
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
        utf16le_base64(&uninstall_script)
    );
    let display_name = "reply9842";
    let publisher = "jixoai";
    for args in [
        vec![UNINSTALL_KEY, "/v", "DisplayName", "/t", "REG_SZ", "/d", display_name, "/f"],
        vec![UNINSTALL_KEY, "/v", "DisplayVersion", "/t", "REG_SZ", "/d", version, "/f"],
        vec![UNINSTALL_KEY, "/v", "Publisher", "/t", "REG_SZ", "/d", publisher, "/f"],
        vec![UNINSTALL_KEY, "/v", "InstallLocation", "/t", "REG_SZ", "/d", &root.to_string_lossy(), "/f"],
        vec![UNINSTALL_KEY, "/v", "DisplayIcon", "/t", "REG_SZ", "/d", &display_icon, "/f"],
        vec![UNINSTALL_KEY, "/v", "UninstallString", "/t", "REG_SZ", "/d", &uninstall_command, "/f"],
        vec![UNINSTALL_KEY, "/v", "NoModify", "/t", "REG_DWORD", "/d", "1", "/f"],
        vec![UNINSTALL_KEY, "/v", "NoRepair", "/t", "REG_DWORD", "/d", "1", "/f"],
        vec![UNINSTALL_KEY, "/v", "InstallDate", "/t", "REG_SZ", "/d", &today_ymd(), "/f"],
    ] {
        reg(&args)?;
    }
    Ok(())
}

fn windows_uninstall_script(root: &Path) -> String {
    let root_text = escape_ps_single_quoted(&root.to_string_lossy());
    let lnk_text = escape_ps_single_quoted(&start_menu_shortcut().to_string_lossy());
    format!(
        "$ErrorActionPreference='SilentlyContinue'; \
         Get-Process -Name '{APP_NAME}' | Stop-Process -Force; \
         Start-Sleep -Milliseconds 300; \
         Remove-Item -LiteralPath '{root_text}' -Recurse -Force; \
         Remove-Item -LiteralPath '{lnk_text}' -Force; \
         Remove-Item -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\reply9842.exe' -Recurse -Force; \
         Remove-Item -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\com.jixoai.reply9842' -Recurse -Force"
    )
}

fn write_start_menu_shortcut(root: &Path, exe: &Path) -> Result<(), String> {
    let lnk = start_menu_shortcut();
    if let Some(parent) = lnk.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("无法创建开始菜单目录 {}：{error}", parent.display()))?;
    }
    let icon = root.join("nsh").join("icon.ico");
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         $ws=New-Object -ComObject WScript.Shell; \
         $s=$ws.CreateShortcut('{lnk}'); \
         $s.TargetPath='{exe}'; \
         $s.WorkingDirectory='{root}'; \
         {icon_line}\
         $s.Description='reply9842'; \
         $s.Save()",
        lnk = escape_ps_single_quoted(&lnk.to_string_lossy()),
        exe = escape_ps_single_quoted(&exe.to_string_lossy()),
        root = escape_ps_single_quoted(&root.to_string_lossy()),
        icon_line = if icon.is_file() {
            format!(
                "$s.IconLocation='{},0'; ",
                escape_ps_single_quoted(&icon.to_string_lossy())
            )
        } else {
            String::new()
        }
    );
    powershell_encoded(&script, "注册开始菜单快捷方式")
}

fn start_menu_shortcut() -> PathBuf {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let profile = std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default();
            profile
                .join("AppData")
                .join("Roaming")
        });
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join(format!("{APP_NAME}.lnk"))
}

fn sync_run_login_item(root: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let exe = root.join(EXE_NAME);
    let Ok(output) = Command::new("reg")
        .args(["query", RUN_KEY, "/v", APP_ID])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        // The user never enabled launch-at-login; do not create it.
        return false;
    }
    let current = String::from_utf8_lossy(&output.stdout);
    if current.to_lowercase().contains(&exe.to_string_lossy().to_lowercase()) {
        return false;
    }
    let command = format!("\"{}\"", exe.to_string_lossy());
    reg(&[RUN_KEY, "/v", APP_ID, "/t", "REG_SZ", "/d", &command, "/f"]).is_ok()
}

fn reg_query_contains(key: &str, value: Option<&str>, needle: &str) -> bool {
    let mut command = Command::new("reg");
    command.arg("query").arg(key);
    if let Some(value) = value {
        command.arg("/v").arg(value);
    } else {
        command.arg("/ve");
    }
    let Ok(output) = command.output() else {
        return false;
    };
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .to_lowercase()
            .contains(&needle.to_lowercase())
}

fn reg(args: &[&str]) -> Result<(), String> {
    let output = Command::new("reg")
        .arg("add")
        .args(args)
        .output()
        .map_err(|error| format!("无法执行 reg.exe：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "注册表写入失败（{}）：{}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn powershell_encoded(script: &str, action: &str) -> Result<(), String> {
    let encoded = utf16le_base64(script);
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .output()
        .map_err(|error| format!("{action}失败：无法执行 powershell.exe（{error}）"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{action}失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn escape_ps_single_quoted(text: &str) -> String {
    text.replace('\'', "''")
}

fn utf16le_base64(text: &str) -> String {
    let bytes: Vec<u8> = text
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64_encode(&bytes)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn today_ymd() -> String {
    // Days since Unix epoch → civil date (Howard Hinnant's algorithm).
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| (value.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_paths_are_versionless() {
        let mac = fixed_root_for("macos", &|_| None);
        assert_eq!(mac, PathBuf::from("/Applications/reply9842.app"));
        let win = fixed_root_for("windows", &|name| match name {
            "LOCALAPPDATA" => Some(r"C:\Users\me\AppData\Local".to_owned()),
            _ => None,
        });
        assert_eq!(
            win,
            PathBuf::from(r"C:\Users\me\AppData\Local\Programs\reply9842")
        );
    }

    #[test]
    fn version_comparison_is_numeric() {
        assert!(compare_versions("1.0.10", "1.0.9") > 0);
        assert!(compare_versions("1.0.9", "1.0.9") == 0);
        assert!(compare_versions("0.2.13", "0.2.14") < 0);
    }

    #[test]
    fn powershell_encoding_is_base64_utf16le_and_handles_single_quotes() {
        let text = "Write-Output 'a''b'";
        let encoded = utf16le_base64(text);
        assert_eq!(encoded, "VwByAGkAdABlAC0ATwB1AHQAcAB1AHQAIAAnAGEAJwAnAGIAJwA=");
        assert_eq!(escape_ps_single_quoted("C:\\O'Brien\\x"), "C:\\O''Brien\\x");
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn uninstall_script_removes_registration_and_install_dir() {
        let script = windows_uninstall_script(Path::new(r"C:\Users\me\AppData\Local\Programs\reply9842"));
        assert!(script.contains("Stop-Process -Force"));
        assert!(script.contains(r"C:\Users\me\AppData\Local\Programs\reply9842"));
        assert!(script.contains("Uninstall\\com.jixoai.reply9842"));
        assert!(script.contains("App Paths\\reply9842.exe"));
    }

    #[test]
    fn a_bundle_layout_is_detected_from_its_executable() {
        let dir = std::env::temp_dir().join(format!("r9842-layout-{}.app", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let manifest_dir = dir.join("Contents").join("Resources").join("nsh");
        let macos_dir = dir.join("Contents").join("MacOS");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::create_dir_all(&macos_dir).unwrap();
        fs::write(manifest_dir.join("app.json"), r#"{"id":"com.jixoai.reply9842","version":"1.0.9"}"#).unwrap();
        let exe = macos_dir.join("reply9842");
        fs::write(&exe, b"x").unwrap();
        if cfg!(target_os = "macos") {
            let layout = current_layout_from(&exe).expect("bundle layout");
            assert_eq!(layout.root, dir);
            assert_eq!(layout.version, "1.0.9");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copying_skips_updater_leftovers_and_preserves_files() {
        let dir = std::env::temp_dir().join(format!("r9842-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let source = dir.join("source");
        let target = dir.join("target");
        fs::create_dir_all(source.join(".nsh-updater-old-1")).unwrap();
        fs::create_dir_all(source.join("nsh")).unwrap();
        fs::write(source.join("nsh").join("app.json"), b"{}").unwrap();
        fs::write(source.join("reply9842.exe"), b"exe").unwrap();
        fs::write(source.join(".nsh-updater-old-1").join("junk"), b"junk").unwrap();
        copy_tree(&source, &target).unwrap();
        assert!(target.join("reply9842.exe").is_file());
        assert!(target.join("nsh").join("app.json").is_file());
        assert!(!target.join(".nsh-updater-old-1").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
