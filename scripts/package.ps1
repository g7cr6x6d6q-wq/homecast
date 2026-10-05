# Build a runnable HomeCast distribution folder (no installer).
# Usage (from repo root):
#   powershell -ExecutionPolicy Bypass -File scripts\package.ps1
# Output: dist\HomeCast\

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $Root

Write-Host "==> Building release HomeCast..." -ForegroundColor Cyan
cargo build -p homecast --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$Release = Join-Path $Root "target\release"
$Dist = Join-Path $Root "dist\HomeCast"
New-Item -ItemType Directory -Force -Path $Dist | Out-Null

$Exe = Join-Path $Release "homecast.exe"
if (-not (Test-Path $Exe)) { throw "homecast.exe not found at $Exe" }
Copy-Item -Path $Exe -Destination $Dist -Force

$FpCandidates = @(
    (Join-Path $Release "fairplay_sap.exe"),
    (Join-Path $Root "native\fairplay-sap\fairplay_sap.exe"),
    (Join-Path $Root "crates\homecast\fairplay_sap.exe")
)
$Fp = $null
foreach ($c in $FpCandidates) {
    if (Test-Path $c) {
        $Fp = $c
        break
    }
}
if ($null -ne $Fp) {
    Copy-Item -Path $Fp -Destination (Join-Path $Dist "fairplay_sap.exe") -Force
    Write-Host "Copied fairplay_sap.exe" -ForegroundColor Green
} else {
    Write-Warning "fairplay_sap.exe not found - Xbox/AirServer will not work until you add it."
}

if (Test-Path (Join-Path $Root "LICENSE")) {
    Copy-Item -Path (Join-Path $Root "LICENSE") -Destination (Join-Path $Dist "LICENSE") -Force
}
$Lgpl = Join-Path $Root "native\fairplay-sap\LICENSE.LGPL"
if (Test-Path $Lgpl) {
    Copy-Item -Path $Lgpl -Destination (Join-Path $Dist "LICENSE.LGPL.fairplay_sap") -Force
}

$Readme = @"
HomeCast - PC system audio to AirPlay, and this PC as a speaker
===============================================================

Run:  homecast.exe

Send (this PC -> speaker)
  HomePod: Auto or HomePod. Optional password in Settings if Home requires one.
  Xbox: AirServer on the same LAN, fairplay_sap.exe next to this exe,
        Receiver mode Auto or AirServer / Xbox (not Legacy ladder).
  Capture: Settings -> What you hear (Windows default Speakers/Headphones).

Receive (phone / another PC -> this PC)
  Settings -> Advertise as AirPlay speaker. PIN 3939 if asked.
  Another PC: run HomeCast there and pick this name. iPhone: Control Center -> AirPlay.

Settings: %AppData%\HomeCast\HomeCast\config\settings.json
Logs:     %AppData%\HomeCast\HomeCast\config\logs\homecast.log

Latency Low/Normal/Stable applies when sending to HomePod/Xbox (next Connect).
Incoming AirPlay always follows the sender clock (Apple Music lyrics).
Auto-reconnect and sleep/resume reconnect are on by default.

Open from Desktop or Start Menu (this script installs both). No black command window.

fairplay_sap is LGPL-3.0-or-later (see LICENSE.LGPL.fairplay_sap).
HomeCast overall: see LICENSE.
"@
Set-Content -Path (Join-Path $Dist "README.txt") -Value $Readme -Encoding UTF8

$Third = @"
THIRD-PARTY: fairplay_sap.exe
-----------------------------
FairPlay SAP helper adapted from omarroth/doubletake (LGPL-3.0-or-later).
Source: native/fairplay-sap/ in the HomeCast repository.
You may replace this binary with a rebuild from that source.
"@
Set-Content -Path (Join-Path $Dist "THIRD_PARTY_FAIRPLAY.txt") -Value $Third -Encoding UTF8

$ExePath = Join-Path $Dist "homecast.exe"
$Wsh = New-Object -ComObject WScript.Shell
function New-HomeCastShortcut([string]$Path) {
    $dir = Split-Path -Parent $Path
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $Sc = $Wsh.CreateShortcut($Path)
    $Sc.TargetPath = $ExePath
    $Sc.WorkingDirectory = $Dist
    $Sc.Description = "HomeCast - PC audio to AirPlay"
    $Sc.IconLocation = "$ExePath,0"
    $Sc.Save()
    Write-Host "Shortcut: $Path" -ForegroundColor Green
}
$StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\HomeCast.lnk"
$Desktop = Join-Path ([Environment]::GetFolderPath('Desktop')) "HomeCast.lnk"
try {
    New-HomeCastShortcut $StartMenu
    New-HomeCastShortcut $Desktop
} catch {
    Write-Warning "Could not create shortcuts: $_"
}

Write-Host ""
Write-Host "Packaged: $Dist" -ForegroundColor Green
Get-ChildItem $Dist | Format-Table Name, Length -AutoSize
Write-Host "Open HomeCast from the Desktop or Start Menu - no command window." -ForegroundColor Cyan
Write-Host "Or copy dist\HomeCast\ anywhere; keep fairplay_sap.exe beside homecast.exe." -ForegroundColor Cyan
