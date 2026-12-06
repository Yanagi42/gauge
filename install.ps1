<#
.SYNOPSIS
    Zero-admin installer, upgrader, and uninstaller for Gauge (Windows x64).
.DESCRIPTION
    Downloads the official Windows x64 portable release from GitHub Releases,
    verifies SHA-256 against SHA256SUMS.txt, installs to %LOCALAPPDATA%\Gauge
    (preserving existing pricing/budget/archive/terminal JSON files), adds the
    folder to User PATH, and creates a Start Menu shortcut.
.EXAMPLE
    irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1 | iex
.EXAMPLE
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1))) -Uninstall
#>
[CmdletBinding()]
param(
    [string]$Version = 'latest',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Gauge'),
    [switch]$NoPath,
    [switch]$NoShortcut,
    [switch]$NoLaunch,
    [switch]$Uninstall,
    [switch]$Purge
)

$ErrorActionPreference = 'Stop'
$Repo = 'Yanagi42/gauge'
$ShortcutPath = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Gauge.lnk'
$PayloadFiles = @(
    'gauge.exe',
    'gauge-cli.exe',
    'agy-statusline.exe',
    'agy-statusline.cmd',
    'gauge-cli.cmd',
    'README.md',
    'README.en.md',
    'README.zh-CN.md'
)
$LegacyCleanupFiles = @(
    'gauge_stats.py'
)

function Remove-FromUserPath {
    param([string]$TargetDir)
    $normTarget = $TargetDir.TrimEnd('\', '/').ToLowerInvariant()
    $cur = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $cur) { return }
    $kept = $cur -split ';' | Where-Object {
        $_.Trim() -ne '' -and $_.Trim().TrimEnd('\', '/').ToLowerInvariant() -ne $normTarget
    }
    [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
}

function Add-ToUserPath {
    param([string]$TargetDir)
    $normTarget = $TargetDir.TrimEnd('\', '/').ToLowerInvariant()
    $cur = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @()
    if ($cur) {
        $parts = @($cur -split ';' | Where-Object { $_.Trim() -ne '' })
    }
    $exists = $parts | Where-Object { $_.Trim().TrimEnd('\', '/').ToLowerInvariant() -eq $normTarget }
    if (-not $exists) {
        $newPath = (@($parts) + $TargetDir) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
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

    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    if (Test-Path $runKey) {
        Remove-ItemProperty -Path $runKey -Name 'Gauge' -ErrorAction SilentlyContinue
    }

    if (Test-Path $InstallDir) {
        if ($Purge) {
            Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue
            Remove-Item 'HKCU:\Software\Gauge' -Recurse -Force -ErrorAction SilentlyContinue
            Write-Host 'Removed Gauge binaries, local configs, and registry preferences.'
        } else {
            foreach ($f in ($PayloadFiles + $LegacyCleanupFiles)) {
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

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("gauge-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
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

    $extractDir = Join-Path $tmpDir 'extracted'
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Stop-RunningGauge -TargetDir $InstallDir

    foreach ($f in $PayloadFiles) {
        $src = Join-Path $extractDir $f
        if (Test-Path $src) {
            $dst = Join-Path $InstallDir $f
            Copy-Item -Path $src -Destination $dst -Force
            Unblock-File -Path $dst -ErrorAction SilentlyContinue
        }
    }
    if (Test-Path (Join-Path $InstallDir 'gauge-cli.exe')) {
        foreach ($legacy in $LegacyCleanupFiles) {
            $lp = Join-Path $InstallDir $legacy
            if (Test-Path $lp) {
                Remove-Item -Path $lp -Force -ErrorAction SilentlyContinue
            }
        }
    }

    if (-not $NoPath) {
        Add-ToUserPath -TargetDir $InstallDir
    }

    if (-not $NoShortcut) {
        $shortcutDir = Split-Path $ShortcutPath -Parent
        New-Item -ItemType Directory -Force -Path $shortcutDir | Out-Null
        $wsh = New-Object -ComObject WScript.Shell
        $sc = $wsh.CreateShortcut($ShortcutPath)
        $sc.TargetPath = Join-Path $InstallDir 'gauge.exe'
        $sc.WorkingDirectory = $InstallDir
        $sc.Description = 'Gauge - Local Multi-Agent Token & Cost Monitor'
        $sc.Save()
    }

    Write-Host ''
    Write-Host "Gauge $tagName installed to $InstallDir" -ForegroundColor Green
    if (-not $NoPath) {
        Write-Host 'Added to User PATH (run `gauge`, `gauge-cli`, or `agy-statusline` in any new terminal).'
    }
    if (-not $NoShortcut) {
        Write-Host 'Created Start Menu shortcut: Gauge'
    }

    if (-not $NoLaunch) {
        Write-Host 'Launching Gauge...'
        Start-Process -FilePath (Join-Path $InstallDir 'gauge.exe') -WorkingDirectory $InstallDir
    }
} finally {
    Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
