<#
.SYNOPSIS
    Zero-admin installer, upgrader, and uninstaller for Gauge (Windows x64).
.DESCRIPTION
    Downloads the official Windows x64 portable release from GitHub Releases (or installs
    from -LocalZip), verifies SHA-256 against SHA256SUMS.txt, installs to %LOCALAPPDATA%\Gauge
    (preserving existing pricing/budget/archive/terminal JSON files), adds the folder to User
    PATH while preserving REG_EXPAND_SZ, creates a Start Menu shortcut, and registers Gauge
    in Windows "Installed Apps" with an offline uninstall.ps1.
.EXAMPLE
    irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1 | iex
.EXAMPLE
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1))) -Uninstall
#>
[CmdletBinding()]
param(
    [string]$Version = 'latest',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Gauge'),
    [string]$LocalZip = '',
    [switch]$NoPath,
    [switch]$NoShortcut,
    [switch]$NoLaunch,
    [switch]$Uninstall,
    [switch]$Purge
)

$ErrorActionPreference = 'Stop'
$Repo = 'Yanagi42/gauge'
$AppName = 'Gauge'
$ShortcutPath = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Gauge.lnk'
$UninstallRegPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Gauge'
$RunRegPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$StartupApprovedRunRegPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$PayloadFiles = @(
    'gauge.exe',
    'gauge-cli.exe',
    'agy-statusline.exe',
    'agy-statusline.cmd',
    'gauge-cli.cmd',
    'README.md',
    'README.en.md',
    'LICENSE',
    'SECURITY.md'
)
$LegacyCleanupFiles = @(
    'gauge_stats.py'
)

function Send-EnvironmentSettingChange {
    try {
        if (-not ('GaugeInstallNative.Win32' -as [type])) {
            Add-Type -Namespace 'GaugeInstallNative' -Name 'Win32' -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeoutW(
    System.IntPtr hWnd,
    uint Msg,
    System.UIntPtr wParam,
    string lParam,
    uint fuFlags,
    uint uTimeout,
    out System.UIntPtr lpdwResult);
'@
        }
        $result = [System.UIntPtr]::Zero
        [void][GaugeInstallNative.Win32]::SendMessageTimeoutW(
            [System.IntPtr](-1),
            0x001A,
            [System.UIntPtr]::Zero,
            'Environment',
            0x0002,
            2000,
            [ref]$result
        )
    } catch {}
}

function Get-RawUserPath {
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
    if (-not $envKey) { return '' }
    try {
        $val = $envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $val) { return '' }
        return [string]$val
    } finally {
        $envKey.Close()
    }
}

function Set-RawUserPathExpand {
    param([string]$NewPath)
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $envKey.SetValue('Path', $NewPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    } finally {
        $envKey.Close()
    }
    Send-EnvironmentSettingChange
}

function Remove-FromUserPath {
    param([string]$TargetDir)
    $normTarget = $TargetDir.TrimEnd('\', '/').ToLowerInvariant()
    $cur = Get-RawUserPath
    if (-not $cur) { return }
    $parts = @($cur -split ';' | Where-Object { $_.Trim() -ne '' })
    $kept = @($parts | Where-Object {
        $raw = $_.Trim().TrimEnd('\', '/').ToLowerInvariant()
        $expanded = [Environment]::ExpandEnvironmentVariables($_.Trim()).TrimEnd('\', '/').ToLowerInvariant()
        $raw -ne $normTarget -and $expanded -ne $normTarget
    })
    if ($kept.Count -ne $parts.Count) {
        Set-RawUserPathExpand -NewPath ($kept -join ';')
    }
}

function Add-ToUserPath {
    param([string]$TargetDir)
    $normTarget = $TargetDir.TrimEnd('\', '/').ToLowerInvariant()
    $cur = Get-RawUserPath
    $parts = @()
    if ($cur) {
        $parts = @($cur -split ';' | Where-Object { $_.Trim() -ne '' })
    }
    $exists = @($parts | Where-Object {
        $raw = $_.Trim().TrimEnd('\', '/').ToLowerInvariant()
        $expanded = [Environment]::ExpandEnvironmentVariables($_.Trim()).TrimEnd('\', '/').ToLowerInvariant()
        $raw -eq $normTarget -or $expanded -eq $normTarget
    }).Count -gt 0
    if (-not $exists) {
        $newPath = (@($parts) + $TargetDir) -join ';'
        Set-RawUserPathExpand -NewPath $newPath
    }
    if (($env:Path -split ';' | Where-Object { $_.Trim().TrimEnd('\', '/').ToLowerInvariant() -eq $normTarget }).Count -eq 0) {
        $env:Path = "$TargetDir;$env:Path"
    }
}

function Stop-RunningGauge {
    param([string]$TargetDir)
    $procs = Get-Process -Name gauge -ErrorAction SilentlyContinue
    if (-not $procs) { return }
    $normTarget = $TargetDir.TrimEnd('\', '/').ToLowerInvariant()
    foreach ($p in $procs) {
        $shouldStop = $true
        try {
            if ($p.Path) {
                $pDir = (Split-Path $p.Path -Parent).TrimEnd('\', '/').ToLowerInvariant()
                $shouldStop = ($pDir -eq $normTarget)
            }
        } catch {
            $shouldStop = $true
        }
        if ($shouldStop) {
            try { $p | Stop-Process -Force -ErrorAction SilentlyContinue } catch {}
        }
    }
    Start-Sleep -Milliseconds 400
}

if ($Uninstall) {
    Write-Host "Uninstalling Gauge from $InstallDir ..."
    Stop-RunningGauge -TargetDir $InstallDir

    if (Test-Path $ShortcutPath) {
        Remove-Item $ShortcutPath -Force -ErrorAction SilentlyContinue
    }
    Remove-FromUserPath -TargetDir $InstallDir

    if (Test-Path $RunRegPath) {
        Remove-ItemProperty -Path $RunRegPath -Name 'Gauge' -ErrorAction SilentlyContinue
        Remove-ItemProperty -Path $RunRegPath -Name 'AgyGauge' -ErrorAction SilentlyContinue
    }
    if (Test-Path $StartupApprovedRunRegPath) {
        Remove-ItemProperty -Path $StartupApprovedRunRegPath -Name 'Gauge' -ErrorAction SilentlyContinue
        Remove-ItemProperty -Path $StartupApprovedRunRegPath -Name 'AgyGauge' -ErrorAction SilentlyContinue
    }
    if (Test-Path $UninstallRegPath) {
        Remove-Item $UninstallRegPath -Recurse -Force -ErrorAction SilentlyContinue
    }

    if (Test-Path $InstallDir) {
        if ($Purge) {
            Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue
            Remove-Item 'HKCU:\Software\Gauge' -Recurse -Force -ErrorAction SilentlyContinue
            Write-Host 'Removed Gauge binaries, local configs, and registry preferences.'
        } else {
            foreach ($f in ($PayloadFiles + $LegacyCleanupFiles + @('uninstall.ps1'))) {
                $fp = Join-Path $InstallDir $f
                if (Test-Path $fp) {
                    Remove-Item $fp -Force -ErrorAction SilentlyContinue
                }
            }
            $remaining = Get-ChildItem $InstallDir -Force -ErrorAction SilentlyContinue
            if (-not $remaining) {
                Remove-Item $InstallDir -Force -ErrorAction SilentlyContinue
            } else {
                Write-Host "Preserved user data/config files in $InstallDir (pass -Purge to remove them)."
            }
        }
    }
    Write-Host 'Gauge uninstalled.'
    return
}

if ([Environment]::Is64BitOperatingSystem -eq $false) {
    throw 'Gauge prebuilt binaries require 64-bit Windows (x64).'
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("gauge-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    $tagName = $Version
    $zipPath = $null

    if ($LocalZip) {
        if (-not (Test-Path $LocalZip)) {
            throw "Local zip not found: $LocalZip"
        }
        $zipPath = (Resolve-Path $LocalZip).Path
        if ($tagName -eq 'latest') { $tagName = 'local' }
        Write-Host "Installing Gauge from local archive: $zipPath"
    } else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $headers = @{ 'User-Agent' = 'gauge-installer' }
        $apiUrl = if ($Version -eq 'latest') {
            "https://api.github.com/repos/$Repo/releases/latest"
        } else {
            $tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
            "https://api.github.com/repos/$Repo/releases/tags/$tag"
        }

        Write-Host "Fetching Gauge release metadata ($Version)..."
        $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers
        $tagName = $release.tag_name
        $zipAsset = $release.assets | Where-Object { $_.name -match '^gauge-.*-windows-x64\.zip$' } | Select-Object -First 1
        if (-not $zipAsset) {
            throw "Could not find windows-x64 zip asset in release $tagName."
        }
        $shaAsset = $release.assets | Where-Object { $_.name -eq 'SHA256SUMS.txt' } | Select-Object -First 1

        $zipPath = Join-Path $tmpDir $zipAsset.name
        Write-Host "Downloading $($zipAsset.name) ($tagName)..."
        Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipPath -Headers $headers -UseBasicParsing

        if ($shaAsset) {
            $shaPath = Join-Path $tmpDir 'SHA256SUMS.txt'
            Invoke-WebRequest -Uri $shaAsset.browser_download_url -OutFile $shaPath -Headers $headers -UseBasicParsing
            $expected = $null
            foreach ($line in (Get-Content $shaPath)) {
                if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                    if ($Matches[2] -eq $zipAsset.name) {
                        $expected = $Matches[1].ToLowerInvariant()
                        break
                    }
                }
            }
            if (-not $expected) {
                throw "Checksum entry for $($zipAsset.name) not found in SHA256SUMS.txt."
            }
            $actual = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected) {
                throw "SHA-256 verification failed! Expected $expected, got $actual."
            }
            Write-Host "SHA-256 verified ($($actual.Substring(0, 12))...)."
        }
    }

    $extractDir = Join-Path $tmpDir 'extracted'
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Stop-RunningGauge -TargetDir $InstallDir

    $totalBytes = 0L
    foreach ($f in $PayloadFiles) {
        $src = Join-Path $extractDir $f
        if (Test-Path $src) {
            $dst = Join-Path $InstallDir $f
            Copy-Item -Path $src -Destination $dst -Force
            Unblock-File -Path $dst -ErrorAction SilentlyContinue
            $totalBytes += (Get-Item $dst).Length
        }
    }
    $exePath = Join-Path $InstallDir 'gauge.exe'
    if (-not (Test-Path $exePath)) {
        throw 'gauge.exe not found in extracted archive.'
    }
    if (Test-Path (Join-Path $InstallDir 'gauge-cli.exe')) {
        foreach ($legacy in $LegacyCleanupFiles) {
            $lp = Join-Path $InstallDir $legacy
            if (Test-Path $lp) {
                Remove-Item -Path $lp -Force -ErrorAction SilentlyContinue
            }
        }
    }

    # Write local offline uninstaller so Windows "Installed Apps" works without internet
    $escInstallDir = $InstallDir.Replace("'", "''")
    $escShortcut = $ShortcutPath.Replace("'", "''")
    $escUninstKey = $UninstallRegPath.Replace("'", "''")
    $escRunKey = $RunRegPath.Replace("'", "''")
    $escApprovedKey = $StartupApprovedRunRegPath.Replace("'", "''")
    $payloadLiteral = ($PayloadFiles + $LegacyCleanupFiles | ForEach-Object { "'$_'" }) -join ', '
    $uninstScriptPath = Join-Path $InstallDir 'uninstall.ps1'
    $uninstContent = @"
param([switch]`$Purge)
`$ErrorActionPreference = 'SilentlyContinue'
`$installDir = '$escInstallDir'
`$shortcut = '$escShortcut'
`$uninstKey = '$escUninstKey'
`$runKey = '$escRunKey'
`$approvedKey = '$escApprovedKey'
`$payload = @($payloadLiteral)

Get-Process -Name 'gauge' -ErrorAction SilentlyContinue | Where-Object {
    try { (Split-Path `$_.Path -Parent).TrimEnd('\', '/').ToLowerInvariant() -eq `$installDir.TrimEnd('\', '/').ToLowerInvariant() } catch { `$true }
} | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 350

if (Test-Path `$shortcut) { Remove-Item `$shortcut -Force }
`$envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', `$true)
if (`$envKey) {
    try {
        `$cur = [string]`$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (`$cur) {
            `$norm = `$installDir.TrimEnd('\', '/').ToLowerInvariant()
            `$parts = @(`$cur -split ';' | Where-Object { `$_.Trim() -ne '' })
            `$kept = @(`$parts | Where-Object {
                `$r = `$_.Trim().TrimEnd('\', '/').ToLowerInvariant()
                `$e = [Environment]::ExpandEnvironmentVariables(`$_.Trim()).TrimEnd('\', '/').ToLowerInvariant()
                `$r -ne `$norm -and `$e -ne `$norm
            })
            if (`$kept.Count -ne `$parts.Count) {
                `$envKey.SetValue('Path', (`$kept -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            }
        }
    } finally {
        `$envKey.Close()
    }
}
Remove-ItemProperty -Path `$runKey -Name 'Gauge' -ErrorAction SilentlyContinue
Remove-ItemProperty -Path `$runKey -Name 'AgyGauge' -ErrorAction SilentlyContinue
Remove-ItemProperty -Path `$approvedKey -Name 'Gauge' -ErrorAction SilentlyContinue
Remove-ItemProperty -Path `$approvedKey -Name 'AgyGauge' -ErrorAction SilentlyContinue
Remove-Item -Path `$uninstKey -Recurse -Force -ErrorAction SilentlyContinue

if (`$Purge) {
    Remove-Item 'HKCU:\Software\Gauge' -Recurse -Force -ErrorAction SilentlyContinue
    Start-Process -FilePath 'cmd.exe' -ArgumentList "/c ping 127.0.0.1 -n 2 >nul & rmdir /s /q `"`$installDir`"" -WindowStyle Hidden
} else {
    foreach (`$f in `$payload) {
        `$fp = Join-Path `$installDir `$f
        if (Test-Path `$fp) { Remove-Item `$fp -Force -ErrorAction SilentlyContinue }
    }
    `$self = Join-Path `$installDir 'uninstall.ps1'
    Start-Process -FilePath 'cmd.exe' -ArgumentList "/c ping 127.0.0.1 -n 2 >nul & del /f /q `"`$self`" & rmdir `"`$installDir`" 2>nul" -WindowStyle Hidden
}
"@
    [System.IO.File]::WriteAllText($uninstScriptPath, $uninstContent, (New-Object System.Text.UTF8Encoding($true)))

    # Register in HKCU Uninstall so Gauge appears in Windows Settings -> Installed Apps
    $displayVer = $tagName.TrimStart('v')
    if ($displayVer -notmatch '^\d+\.\d+') { $displayVer = '1.2.1' }
    $sizeKb = [int][Math]::Ceiling([Math]::Max($totalBytes, 1024L) / 1024.0)
    New-Item -Path $UninstallRegPath -Force | Out-Null
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayName' -Value $AppName
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayVersion' -Value $displayVer
    Set-ItemProperty -Path $UninstallRegPath -Name 'Publisher' -Value 'Yanagi42'
    Set-ItemProperty -Path $UninstallRegPath -Name 'InstallLocation' -Value $InstallDir
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayIcon' -Value "$exePath,0"
    Set-ItemProperty -Path $UninstallRegPath -Name 'URLInfoAbout' -Value "https://github.com/$Repo"
    Set-ItemProperty -Path $UninstallRegPath -Name 'UninstallString' -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$uninstScriptPath`""
    Set-ItemProperty -Path $UninstallRegPath -Name 'QuietUninstallString' -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$uninstScriptPath`""
    Set-ItemProperty -Path $UninstallRegPath -Name 'EstimatedSize' -Value $sizeKb -Type DWord
    Set-ItemProperty -Path $UninstallRegPath -Name 'NoModify' -Value 1 -Type DWord
    Set-ItemProperty -Path $UninstallRegPath -Name 'NoRepair' -Value 1 -Type DWord

    if (-not $NoPath) {
        Add-ToUserPath -TargetDir $InstallDir
    }

    if (-not $NoShortcut) {
        $shortcutDir = Split-Path $ShortcutPath -Parent
        New-Item -ItemType Directory -Force -Path $shortcutDir | Out-Null
        $wsh = New-Object -ComObject WScript.Shell
        $sc = $wsh.CreateShortcut($ShortcutPath)
        $sc.TargetPath = $exePath
        $sc.WorkingDirectory = $InstallDir
        $sc.Description = 'Gauge - Local Multi-Agent Token, Cost & Quota Monitor'
        $sc.Save()
    }

    Write-Host ''
    Write-Host "Gauge $tagName installed to $InstallDir" -ForegroundColor Green
    if (-not $NoPath) {
        Write-Host 'Added to User PATH (REG_EXPAND_SZ preserved; run `gauge`, `gauge-cli`, or `agy-statusline` in any new terminal).'
    }
    if (-not $NoShortcut) {
        Write-Host 'Created Start Menu shortcut and registered Gauge in Windows Installed Apps.'
    }

    if (-not $NoLaunch) {
        Write-Host 'Launching Gauge...'
        Start-Process -FilePath $exePath -WorkingDirectory $InstallDir
    }
} finally {
    Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
