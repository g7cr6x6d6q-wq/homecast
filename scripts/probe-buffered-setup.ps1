param([Parameter(Mandatory=$true)][string]$OutputDirectory, [ValidateSet('0','1')][string]$FollowReceiverClock='1', [string]$ProbeExecutable, [ValidateSet('buffered','realtime-ptp')][string]$Mode='buffered')
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$appPath = Join-Path $repo 'target/release/homecast.exe'
$probeBuild = if ($ProbeExecutable) { (Resolve-Path -LiteralPath $ProbeExecutable).Path } else { Join-Path $repo 'target/debug/homecast.exe' }
$currentRoot = (Get-Content -LiteralPath (Join-Path $repo 'research/buffered-test-current.txt') -Raw).Trim()
$currentManifest = Get-Content -LiteralPath (Join-Path $currentRoot 'prepared-session.json') -Raw | ConvertFrom-Json
$owned = Get-Process -Id $currentManifest.process_id -ErrorAction SilentlyContinue
if ($owned) {
    if ($owned.Path -ine $currentManifest.executable) { throw 'Diagnostic process identity changed; refusing to stop it.' }
    Stop-Process -Id $owned.Id
    $owned.WaitForExit()
}
if (Get-Process homecast -ErrorAction SilentlyContinue) { throw 'Another HomeCast instance is running.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
$backup = Join-Path $sessionPath 'previous-release.exe'
if (Test-Path -LiteralPath $backup) { throw 'Probe directory already used.' }
Copy-Item -LiteralPath $appPath -Destination $backup
$metadata = [ordered]@{ started_utc=[DateTimeOffset]::UtcNow.ToString('o'); purpose='buffered setup only; encoded silence, no source audio'; source_audio_sent=$false; probe_executable=$probeBuild; prior_release_sha256=(Get-FileHash -LiteralPath $backup).Hash; probe_sha256=(Get-FileHash -LiteralPath $probeBuild).Hash }
$saved = @{}
$capture = $null
$probe = $null
try {
    # Borrow the already allowed network path temporarily; restore it in finally.
    if ($probeBuild -ine $appPath) { Copy-Item -LiteralPath $probeBuild -Destination $appPath -Force }
    $values = @{ AIRPLAY_BUFFERED_TEST=$(if($Mode -eq 'buffered'){'1'}else{'0'}); AIRPLAY_REALTIME_PTP_TEST=$(if($Mode -eq 'realtime-ptp'){'1'}else{'0'}); AIRPLAY_BUFFERED_SETUP_PROBE='1'; AIRPLAY_TIMING='PTP'; AIRPLAY_PTP_FOLLOW=$FollowReceiverClock; AIRPLAY_RAOP_CRYPTO=''; AIRPLAY_DIAGNOSTICS_DIR=(Join-Path $sessionPath 'trace'); AIRPLAY_DIAGNOSTICS_SECONDS='30'; RUST_LOG='info,mdns_sd=off' }
    $metadata['mode']=$Mode
    $metadata['follow_receiver_clock']=$FollowReceiverClock
    foreach ($key in $values.Keys) { $saved[$key]=[Environment]::GetEnvironmentVariable($key,'Process'); [Environment]::SetEnvironmentVariable($key,$values[$key],'Process') }
    $captureArgs = @('-i','8','-f','"host 192.168.1.117"','-a','duration:15','-w',('"' + (Join-Path $sessionPath 'setup.pcapng') + '"'))
    $capture = Start-Process -FilePath 'C:/Program Files/Wireshark/dumpcap.exe' -ArgumentList $captureArgs -WindowStyle Hidden -PassThru -RedirectStandardError (Join-Path $sessionPath 'dumpcap.log')
    Start-Sleep -Milliseconds 400
    $probe = Start-Process -FilePath $appPath -WorkingDirectory (Split-Path -Parent $appPath) -WindowStyle Hidden -PassThru -RedirectStandardOutput (Join-Path $sessionPath 'probe.stdout.log') -RedirectStandardError (Join-Path $sessionPath 'probe.stderr.log')
    $metadata['probe_pid']=$probe.Id
    if (-not $probe.WaitForExit(30000)) { throw 'Setup probe exceeded its 30-second bound.' }
    $metadata['probe_exit_code']=$probe.ExitCode
    if (-not $capture.WaitForExit(16000)) { throw 'Setup packet capture did not stop.' }
    $metadata['dumpcap_exit_code']=$capture.ExitCode
} finally {
    if ($probe) { $probe.Refresh(); if (-not $probe.HasExited) { $probe.Kill(); $probe.WaitForExit(); $metadata['probe_terminated_early']=$true } }
    if ($capture) { $capture.Refresh(); if (-not $capture.HasExited) { $capture.Kill(); $capture.WaitForExit(); $metadata['capture_terminated_early']=$true } }
    Copy-Item -LiteralPath $backup -Destination $appPath -Force
    $metadata['restored_release_sha256']=(Get-FileHash -LiteralPath $appPath).Hash
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key,$saved[$key],'Process') }
    $metadata['completed_utc']=[DateTimeOffset]::UtcNow.ToString('o')
    $metadata | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $sessionPath 'probe-session.json') -Encoding utf8
}
Get-Content -LiteralPath (Join-Path $sessionPath 'probe.stderr.log') -Tail 35
if ($metadata.probe_exit_code -ne 0) { throw 'Buffered setup probe failed; see probe.stderr.log.' }
$readiness = [ordered]@{ status='setup_passed'; mode=$Mode; executable_sha256=$metadata.probe_sha256; follow_receiver_clock=$FollowReceiverClock; probe_session=$sessionPath; checked_utc=$metadata.completed_utc; source_audio_sent=$false; acoustic_playback_verified=$false }
$readyFile = if($Mode -eq 'buffered'){'research/buffered-setup-ready.json'}else{'research/ptp-setup-ready.json'}
$readiness | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $repo $readyFile) -Encoding utf8
Write-Output "Buffered setup probe passed: $sessionPath"
