param([Parameter(Mandatory=$true)][string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
if (Get-Process homecast -ErrorAction SilentlyContinue) { throw 'Close the existing HomeCast before launching the diagnostic instance.' }
$repo = Split-Path -Parent $PSScriptRoot
$appPath = Join-Path $repo 'target/release/homecast.exe'
if (-not (Test-Path -LiteralPath $appPath)) { throw 'Build the release diagnostic app first.' }
$readyPath = Join-Path $repo 'research/buffered-setup-ready.json'
if (-not (Test-Path -LiteralPath $readyPath)) { throw 'Buffered setup has not passed yet; do not begin a listening test.' }
$ready = Get-Content -LiteralPath $readyPath -Raw | ConvertFrom-Json
if ($ready.status -ne 'setup_passed' -or $ready.executable_sha256 -ne (Get-FileHash -LiteralPath $appPath).Hash) { throw 'This executable has not passed the buffered setup check.' }
$settings = Get-Content -LiteralPath "$env:APPDATA/HomeCast/HomeCast/config/settings.json" -Raw | ConvertFrom-Json
if ($settings.auto_connect) { throw 'Turn off automatic connection before preparing this test.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
$manifestPath = Join-Path $sessionPath 'prepared-session.json'
if (Test-Path -LiteralPath $manifestPath) { throw 'Session already launched; use a fresh directory.' }
foreach ($child in @('trace','codec','app-snapshot')) {
    New-Item -ItemType Directory -Path (Join-Path $sessionPath $child) -Force | Out-Null
}
Copy-Item -LiteralPath $appPath -Destination (Join-Path $sessionPath 'app-snapshot/homecast.exe')
$manifest = [ordered]@{
    status='awaiting_playback'
    mode='type103-tcp-ptp'
    prepared_utc=[DateTimeOffset]::UtcNow.ToString('o')
    executable=$appPath
    executable_sha256=(Get-FileHash -LiteralPath $appPath -Algorithm SHA256).Hash
    normal_executable=(Join-Path $repo 'dist/HomeCast/homecast.exe')
    normal_executable_sha256=(Get-FileHash -LiteralPath (Join-Path $repo 'dist/HomeCast/homecast.exe') -Algorithm SHA256).Hash
    receiver='Bedroom'
    microphone='Microphone (2- USB PnP Audio Device)'
    diagnostic_limit_seconds=600
    intended_recording_seconds=180
    setup_check='setup-check; separate from playback evidence'
    firewall_note='Uses existing target/release private-network app allowance; no firewall rules changed.'
}
$testEnvironment = @{
    AIRPLAY_BUFFERED_TEST='1'
    AIRPLAY_TIMING='PTP'
    AIRPLAY_PTP_FOLLOW=$ready.follow_receiver_clock
    AIRPLAY_RAOP_CRYPTO=''
    AIRPLAY_KNOWN_GOOD_ALAC='0'
    AIRPLAY_PTP_YIELD='0'
    AIRPLAY_DIAGNOSTICS_DIR=(Join-Path $sessionPath 'trace')
    AIRPLAY_DIAGNOSTICS_SECONDS='600'
    AIRPLAY_CODEC_DIAGNOSTICS_DIR=(Join-Path $sessionPath 'codec')
    AIRPLAY_CODEC_DIAGNOSTICS_SECONDS='600'
    RUST_LOG='info,mdns_sd=off'
}
$saved = @{}
try {
    foreach ($key in $testEnvironment.Keys) {
        $saved[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, $testEnvironment[$key], 'Process')
    }
    $app = Start-Process -FilePath $appPath -WorkingDirectory (Split-Path -Parent $appPath) -WindowStyle Normal -PassThru -RedirectStandardOutput (Join-Path $sessionPath 'app.stdout.log') -RedirectStandardError (Join-Path $sessionPath 'app.stderr.log')
    $manifest['process_id'] = $app.Id
    $manifest | ConvertTo-Json | Set-Content -LiteralPath $manifestPath -Encoding utf8
    $sessionPath | Set-Content -LiteralPath (Join-Path $repo 'research/buffered-test-current.txt') -Encoding utf8
    Start-Sleep -Seconds 2
    $app.Refresh()
    if ($app.HasExited) { throw "Diagnostic app exited with $($app.ExitCode); see app.stderr.log." }
    Write-Output "Test app ready (PID $($app.Id)): $manifestPath"
} finally {
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process') }
}
