param([Parameter(Mandatory=$true)][string]$OutputDirectory, [ValidateSet('realtime-ptp','ntp')][string]$Mode = 'realtime-ptp')
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$appPath = Join-Path $repo 'target/release/homecast.exe'
if (Get-Process homecast -ErrorAction SilentlyContinue) { throw 'Close the existing HomeCast before preparing the diagnostic app.' }
$ready = Get-Content -LiteralPath (Join-Path $repo 'research/ptp-setup-ready.json') -Raw | ConvertFrom-Json
$hash = (Get-FileHash -LiteralPath $appPath).Hash
if ($ready.status -ne 'setup_passed' -or $ready.mode -ne 'realtime-ptp' -or $ready.executable_sha256 -ne $hash) { throw 'This build has not passed the realtime PTP setup check.' }
if ($Mode -eq 'realtime-ptp' -and $ready.acoustic_playback_status -eq 'silent_failed') { throw 'This PTP build connected silently; investigate before repeating it. Use -Mode ntp for the regular-timing diagnostic collection.' }
$settings = Get-Content -LiteralPath "$env:APPDATA/HomeCast/HomeCast/config/settings.json" -Raw | ConvertFrom-Json
if ($settings.auto_connect) { throw 'Automatic connection must be off before preparing the idle app.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$root = (Resolve-Path -LiteralPath $OutputDirectory).Path
if (Test-Path -LiteralPath (Join-Path $root 'prepared-session.json')) { throw 'Use a fresh directory.' }
foreach ($child in @('trace','codec','app-snapshot')) { New-Item -ItemType Directory -Path (Join-Path $root $child) -Force | Out-Null }
Copy-Item -LiteralPath $appPath -Destination (Join-Path $root 'app-snapshot/homecast.exe')
$manifest = [ordered]@{ status='prepared_idle'; mode=$Mode; prepared_utc=[DateTimeOffset]::UtcNow.ToString('o'); executable=$appPath; executable_sha256=$hash; setup_probe=$ready.probe_session; receiver='Bedroom'; latency_profile=$settings.latency_profile; microphone='Microphone (2- USB PnP Audio Device)'; requested_recording_seconds=180; source_audio_started=$false; recordings_started=$false; acoustic_playback_verified=$false }
$manifest['normal_executable_sha256']=(Get-FileHash -LiteralPath (Join-Path $repo 'dist/HomeCast/homecast.exe')).Hash
$values = @{ AIRPLAY_BUFFERED_TEST='0'; AIRPLAY_BUFFERED_SETUP_PROBE='0'; AIRPLAY_REALTIME_PTP_TEST='1'; AIRPLAY_TIMING='PTP'; AIRPLAY_PTP_FOLLOW='1'; AIRPLAY_PTP_YIELD='0'; AIRPLAY_RAOP_CRYPTO=''; AIRPLAY_DIAGNOSTICS_DIR=(Join-Path $root 'trace'); AIRPLAY_DIAGNOSTICS_SECONDS='600'; AIRPLAY_CODEC_DIAGNOSTICS_DIR=(Join-Path $root 'codec'); AIRPLAY_CODEC_DIAGNOSTICS_SECONDS='600'; RUST_LOG='info,mdns_sd=off' }
$values['AIRPLAY_KNOWN_GOOD_ALAC']='0'
if ($Mode -eq 'ntp') {
    $values['AIRPLAY_REALTIME_PTP_TEST']='0'
    $values['AIRPLAY_TIMING']='NTP'
    $values['AIRPLAY_PTP_FOLLOW']='0'
}
$saved = @{}
try {
    foreach ($key in $values.Keys) { $saved[$key]=[Environment]::GetEnvironmentVariable($key,'Process'); [Environment]::SetEnvironmentVariable($key,$values[$key],'Process') }
    $app = Start-Process -FilePath $appPath -WorkingDirectory (Split-Path -Parent $appPath) -WindowStyle Normal -PassThru -RedirectStandardOutput (Join-Path $root 'app.stdout.log') -RedirectStandardError (Join-Path $root 'app.stderr.log')
    $manifest['process_id']=$app.Id
    $manifest | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $root 'prepared-session.json') -Encoding utf8
    $currentFile = if($Mode -eq 'ntp'){'research/ntp-test-current.txt'}else{'research/ptp-test-current.txt'}
    $root | Set-Content -LiteralPath (Join-Path $repo $currentFile) -Encoding utf8
    Start-Sleep -Seconds 2
    $app.Refresh()
    if ($app.HasExited) { throw "Diagnostic app exited with $($app.ExitCode)." }
    Write-Output "Diagnostic app prepared and idle: $root"
} finally {
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key,$saved[$key],'Process') }
}
