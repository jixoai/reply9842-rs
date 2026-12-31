# reply9842 Windows installer — no Node.js required.
#
#   irm https://raw.githubusercontent.com/jixoai/reply9842-rs/main/scripts/install.ps1 | iex
#
# Downloads the signed-update manifest, verifies the archive SHA-256, stops a
# running copy, installs to the fixed %LOCALAPPDATA%\Programs\reply9842 path,
# removes stale versioned cache installs, registers the OS application
# (Start Menu shortcut, App Paths, Apps & Features uninstall entry, and an
# existing launch-at-login value), then opens the installed app.
# Supports Windows PowerShell 5.1+. No Node.js required.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$AppName = 'reply9842'
$AppId = 'com.jixoai.reply9842'
$ExeName = 'reply9842.exe'
$ManifestUrl = if ($env:REPLY9842_INSTALL_MANIFEST_URL) {
  $env:REPLY9842_INSTALL_MANIFEST_URL
} else {
  'https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json'
}
$Mirror = if ($null -ne $env:REPLY9842_INSTALL_MIRROR) {
  $env:REPLY9842_INSTALL_MIRROR
} else {
  'https://gh-proxy.com'
}

function Fail([string]$Message) {
  Write-Host "reply9842 安装失败：$Message" -ForegroundColor Red
  throw $Message
}

function Log([string]$Message) {
  Write-Host "reply9842: $Message"
}

if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') {
  Fail "GUI 仅提供 Windows x64 版本，当前架构：$env:PROCESSOR_ARCHITECTURE"
}

if ($env:LOCALAPPDATA) {
  $LocalBase = $env:LOCALAPPDATA
} else {
  $LocalBase = Join-Path $env:USERPROFILE 'AppData\Local'
}
if ($env:APPDATA) {
  $RoamingBase = $env:APPDATA
} else {
  $RoamingBase = Join-Path $env:USERPROFILE 'AppData\Roaming'
}
$InstallRoot = if ($env:REPLY9842_INSTALL_DIR) {
  $env:REPLY9842_INSTALL_DIR
} else {
  Join-Path $LocalBase "Programs\$AppName"
}
$ExePath = Join-Path $InstallRoot $ExeName
$StartMenuDir = Join-Path $RoamingBase 'Microsoft\Windows\Start Menu\Programs'
$ShortcutPath = Join-Path $StartMenuDir "$AppName.lnk"

function Get-UrlCandidates([string]$Url) {
  $list = @()
  if ($Mirror -and $Mirror -notin @('direct', 'DIRECT')) {
    $prefix = $Mirror.TrimEnd('/')
    if ($Url.StartsWith('https://github.com/')) {
      $list += "$prefix/$Url"
    }
  }
  $list += $Url
  return $list
}

function Download-To([string]$Url, [string]$OutFile) {
  $last = $null
  foreach ($candidate in (Get-UrlCandidates $Url)) {
    try {
      $request = [System.Net.HttpWebRequest]::Create($candidate)
      $request.UserAgent = 'reply9842-installer'
      $request.Timeout = 30000
      $request.ReadWriteTimeout = 300000
      $request.AllowAutoRedirect = $true
      $response = $request.GetResponse()
      try {
        $inputStream = $response.GetResponseStream()
        $outputStream = [System.IO.File]::Create($OutFile)
        try {
          $inputStream.CopyTo($outputStream)
        } finally {
          $outputStream.Close()
        }
      } finally {
        $response.Close()
      }
      if ((Get-Item $OutFile).Length -gt 0) {
        return
      }
      $last = "空响应"
    } catch {
      $last = $_.Exception.Message
    }
  }
  Fail "下载失败：$Url（$last）"
}

$tmp = Join-Path $env:TEMP ("reply9842-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null
try {
  $manifestPath = Join-Path $tmp 'latest.json'
  Download-To $ManifestUrl $manifestPath
  $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
  $version = [string]$manifest.version
  $asset = $manifest.platforms.'windows-x86_64'
  if (-not $version) { Fail '更新清单缺少 version。' }
  if (-not $asset -or -not $asset.url -or -not $asset.sha256) { Fail '更新清单缺少 Windows 产物信息。' }

  $archive = Join-Path $tmp "reply9842-$version.zip"
  if ($asset.size) {
    $sizeText = [string]$asset.size
  } else {
    $sizeText = ''
  }
  Log "下载 reply9842 $version …"
  Download-To ([string]$asset.url) $archive
  if (-not (Test-Path -LiteralPath $archive) -or (Get-Item -LiteralPath $archive).Length -le 0) {
    Fail '下载的安装包为空。'
  }
  if ($sizeText -and ((Get-Item -LiteralPath $archive).Length -ne [int64]$sizeText)) {
    Fail "安装包大小不符：期望 $sizeText，实际 $((Get-Item -LiteralPath $archive).Length)"
  }
  $expectedSha = ([string]$asset.sha256).ToLowerInvariant()
  $actualSha = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($actualSha -ne $expectedSha) {
    Fail "安装包 SHA-256 校验失败（期望 $expectedSha，实际 $actualSha）。"
  }

  # Stop a running hidden/tray copy so its directory can be replaced.
  $running = Get-Process -Name $AppName -ErrorAction SilentlyContinue
  if ($running) {
    Log "退出正在运行的 $AppName …"
    $running | ForEach-Object { try { $_.CloseMainWindow() | Out-Null } catch {} }
    Start-Sleep -Milliseconds 300
    $remaining = Get-Process -Name $AppName -ErrorAction SilentlyContinue
    if ($remaining) {
      $remaining | ForEach-Object { try { Stop-Process -Id $_.Id -Force } catch {} }
    }
    $i = 0
    while ((Get-Process -Name $AppName -ErrorAction SilentlyContinue) -and $i -lt 30) {
      Start-Sleep -Milliseconds 200
      $i += 1
    }
    if (Get-Process -Name $AppName -ErrorAction SilentlyContinue) {
      Fail 'reply9842 仍在运行，无法安全升级；请先退出应用后重试。'
    }
  }

  $extractDir = Join-Path $tmp 'extract'
  New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  [System.IO.Compression.ZipFile]::ExtractToDirectory($archive, $extractDir)
  $sourceRoot = $null
  $rootCandidate = Join-Path $extractDir $AppName
  if (Test-Path -LiteralPath (Join-Path $rootCandidate $ExeName)) {
    $sourceRoot = $rootCandidate
  } else {
    $hit = Get-ChildItem -LiteralPath $extractDir -Directory |
      Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName $ExeName) } |
      Select-Object -First 1
    if ($hit) { $sourceRoot = $hit.FullName }
  }
  if (-not $sourceRoot) { Fail "安装包内缺少 $ExeName。" }
  if (-not (Test-Path -LiteralPath (Join-Path $sourceRoot 'nsh\app.json'))) {
    Fail '安装包内缺少 nsh\app.json。'
  }

  $parent = Split-Path -Parent $InstallRoot
  New-Item -ItemType Directory -Path $parent -Force | Out-Null
  $stamp = "$PID-$(Get-Date -Format 'yyyyMMddHHmmssfff')"
  $stage = Join-Path $parent ".$AppName.install-$stamp"
  $backup = Join-Path $parent ".$AppName.old-$stamp"
  if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
  Copy-Item -LiteralPath $sourceRoot -Destination $stage -Recurse -Force
  if (-not (Test-Path -LiteralPath (Join-Path $stage $ExeName))) {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    Fail "安装包解压后缺少 $ExeName。"
  }

  if (Test-Path -LiteralPath $InstallRoot) {
    if (Test-Path -LiteralPath $backup) { Remove-Item -LiteralPath $backup -Recurse -Force -ErrorAction SilentlyContinue }
    try {
      Move-Item -LiteralPath $InstallRoot -Destination $backup -Force
    } catch {
      Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
      Fail "无法更新 $InstallRoot：$($_.Exception.Message)"
    }
    try {
      Move-Item -LiteralPath $stage -Destination $InstallRoot -Force
    } catch {
      try { Move-Item -LiteralPath $backup -Destination $InstallRoot -Force } catch {}
      Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
      Fail "安装到 $InstallRoot 失败：$($_.Exception.Message)"
    }
    Remove-Item -LiteralPath $backup -Recurse -Force -ErrorAction SilentlyContinue
  } else {
    try {
      Move-Item -LiteralPath $stage -Destination $InstallRoot -Force
    } catch {
      Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
      Fail "安装到 $InstallRoot 失败：$($_.Exception.Message)"
    }
  }

  # ---- OS application registration ----
  $iconPath = Join-Path $InstallRoot 'nsh\icon.ico'
  try {
    New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($ShortcutPath)
    $shortcut.TargetPath = $ExePath
    $shortcut.WorkingDirectory = $InstallRoot
    if (Test-Path -LiteralPath $iconPath) {
      $shortcut.IconLocation = "$iconPath,0"
    }
    $shortcut.Description = 'reply9842'
    $shortcut.Save()
  } catch {
    Fail "已安装到 $InstallRoot，但创建开始菜单快捷方式失败：$($_.Exception.Message)"
  }

  $appPathsKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\App Paths\reply9842.exe'
  try {
    New-Item -Path $appPathsKey -Force | Out-Null
    Set-ItemProperty -Path $appPathsKey -Name '(Default)' -Value $ExePath
    Set-ItemProperty -Path $appPathsKey -Name 'Path' -Value $InstallRoot
  } catch {
    Fail "已安装到 $InstallRoot，但注册 App Paths 失败：$($_.Exception.Message)"
  }

  $uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$AppId"
  try {
    $uninstallScript = @"
`$ErrorActionPreference='SilentlyContinue'
Get-Process -Name '$AppName' | Stop-Process -Force
Start-Sleep -Milliseconds 300
Remove-Item -LiteralPath '$InstallRoot' -Recurse -Force
Remove-Item -LiteralPath '$ShortcutPath' -Force
Remove-Item -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\App Paths\reply9842.exe' -Recurse -Force
Remove-Item -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$AppId' -Recurse -Force
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($uninstallScript))
    $uninstallCommand = "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand $encoded"
    $displayIcon = if (Test-Path -LiteralPath $iconPath) { "$iconPath,0" } else { $ExePath }
    New-Item -Path $uninstallKey -Force | Out-Null
    Set-ItemProperty -Path $uninstallKey -Name 'DisplayName' -Value 'reply9842'
    Set-ItemProperty -Path $uninstallKey -Name 'DisplayVersion' -Value $version
    Set-ItemProperty -Path $uninstallKey -Name 'Publisher' -Value 'jixoai'
    Set-ItemProperty -Path $uninstallKey -Name 'InstallLocation' -Value $InstallRoot
    Set-ItemProperty -Path $uninstallKey -Name 'DisplayIcon' -Value $displayIcon
    Set-ItemProperty -Path $uninstallKey -Name 'UninstallString' -Value $uninstallCommand
    Set-ItemProperty -Path $uninstallKey -Name 'NoModify' -Value 1 -Type DWord
    Set-ItemProperty -Path $uninstallKey -Name 'NoRepair' -Value 1 -Type DWord
    Set-ItemProperty -Path $uninstallKey -Name 'InstallDate' -Value (Get-Date -Format 'yyyy-MM-dd')
  } catch {
    Fail "已安装到 $InstallRoot，但注册应用列表卸载项失败：$($_.Exception.Message)"
  }

  # If launch-at-login was enabled, keep it pointing at the fixed path.
  $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
  try {
    $existing = Get-ItemProperty -Path $runKey -Name $AppId -ErrorAction SilentlyContinue
    if ($existing -and $existing.$AppId) {
      if (-not ([string]$existing.$AppId).ToLowerInvariant().Contains($ExePath.ToLowerInvariant())) {
        Set-ItemProperty -Path $runKey -Name $AppId -Value "`"$ExePath`""
      }
    }
  } catch {}

  # Remove stale versioned GUI cache trees from the old npm launcher.
  foreach ($cacheBase in @((Join-Path $LocalBase $AppName), (Join-Path $RoamingBase $AppName))) {
    $rs = Join-Path $cacheBase 'rs'
    if (Test-Path -LiteralPath $rs) {
      Get-ChildItem -LiteralPath $rs -Directory -ErrorAction SilentlyContinue | ForEach-Object {
        $gui = Join-Path $_.FullName 'gui'
        if (Test-Path -LiteralPath $gui) {
          Remove-Item -LiteralPath $gui -Recurse -Force -ErrorAction SilentlyContinue
        }
      }
    }
  }

  Log "已安装到 $InstallRoot"
  try {
    Start-Process -FilePath $ExePath -WorkingDirectory $InstallRoot | Out-Null
  } catch {
    Fail "已安装，但打开应用失败：$($_.Exception.Message)"
  }
} finally {
  Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
