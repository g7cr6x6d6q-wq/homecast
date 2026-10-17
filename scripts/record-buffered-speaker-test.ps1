param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [int]$Seconds = 180,
    [ValidateSet('buffered','realtime-ptp','ntp')][string]$Mode = 'buffered'
)
$ErrorActionPreference = 'Stop'
if ($Seconds -lt 5 -or $Seconds -gt 600) { throw 'Duration must be 5–600 seconds.' }
$repo = Split-Path -Parent $PSScriptRoot
$currentFile = switch($Mode){'buffered'{'research/buffered-test-current.txt'} 'ntp'{'research/ntp-test-current.txt'} default{'research/ptp-test-current.txt'}}
$testRoot = (Get-Content -LiteralPath (Join-Path $repo $currentFile) -Raw).Trim()
$manifest = Get-Content -LiteralPath (Join-Path $testRoot 'prepared-session.json') -Raw | ConvertFrom-Json
$app = Get-Process -Id $manifest.process_id -ErrorAction Stop
if ($app.Path -ine $manifest.executable) { throw 'The expected diagnostic process is not running.' }
if ((Get-FileHash -LiteralPath $app.Path -Algorithm SHA256).Hash -ne $manifest.executable_sha256) { throw 'The diagnostic executable changed; prepare a new session.' }
$senderLog = Get-Content -LiteralPath (Join-Path $testRoot 'app.stderr.log') -Raw
if ($Mode -eq 'buffered') {
    if ($senderLog -notmatch 'rate=1 anchor accepted' -or $senderLog -notmatch 'TCP data connected to') { throw 'Buffered playback has not connected and accepted its anchor yet.' }
} elseif ($Mode -eq 'ntp') {
    if ($manifest.mode -ne 'ntp' -or $senderLog -notmatch 'NTP sync mode PT=84' -or $senderLog -notmatch 'RTP/UDP sender ready') { throw 'NTP diagnostic playback is not running yet.' }
    if ($senderLog -match 'REALTIME PTP TEST enabled|BUFFERED TEST enabled') { throw 'An experimental timing mode is active; refusing to label this an NTP recording.' }
} else {
    if ($manifest.mode -ne 'realtime-ptp' -or $senderLog -notmatch 'REALTIME PTP TEST: frozen anchor' -or $senderLog -notmatch 'RTP/UDP sender ready') { throw 'Realtime PTP playback is not running yet.' }
}
if ($senderLog -match 'BUFFERED TEST ABORTED|REALTIME PTP TEST ABORTED|Buffered TCP write failed|BUFFERED PTP clock stopped') { throw 'The diagnostic sender failed; inspect the app log before recording.' }
$senderReady = [regex]::Matches($senderLog, 'RTP/UDP sender ready[^\r\n]*render_delay_ms=(\d+)')
$actualRenderDelay = if($senderReady.Count){[int]$senderReady[$senderReady.Count-1].Groups[1].Value}else{$null}
if ($Mode -eq 'ntp' -and $manifest.expected_render_delay_ms -and $actualRenderDelay -ne $manifest.expected_render_delay_ms) { throw "Expected $($manifest.expected_render_delay_ms) ms of render lead; connected sender reports $actualRenderDelay ms. Select the intended latency profile and reconnect before recording." }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
if (Test-Path -LiteralPath (Join-Path $sessionPath 'speaker.wav')) { throw 'Use a fresh recording directory.' }
$metadataPath = Join-Path $sessionPath 'buffered-session.json'
$metadata = [ordered]@{ mode=$Mode; launch_utc=[DateTimeOffset]::UtcNow.ToString('o'); requested_seconds=$Seconds; status='recording'; prepared_session=$testRoot; executable_sha256=$manifest.executable_sha256; process_id=$manifest.process_id }
$metadata['actual_render_delay_ms']=$actualRenderDelay
if ($manifest.comparison_condition) { $metadata['comparison_condition']=$manifest.comparison_condition }
$probe = $null
try {
    $probeArguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + (Join-Path $PSScriptRoot 'probe-network-latency.ps1') + '"'), '-OutputDirectory', ('"' + $sessionPath + '"'), '-Seconds', $Seconds)
    $probe = Start-Process -FilePath 'powershell.exe' -ArgumentList $probeArguments -WindowStyle Hidden -PassThru -RedirectStandardOutput (Join-Path $sessionPath 'probes.stdout.log') -RedirectStandardError (Join-Path $sessionPath 'probes.stderr.log')
    $metadata['probe_pid'] = $probe.Id
    $metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
    & (Join-Path $PSScriptRoot 'record-speaker-network-test.ps1') -OutputDirectory $sessionPath -Seconds $Seconds
    if (-not $probe.WaitForExit(15000)) { throw 'Latency probe did not stop on time.' }
    $metadata['probe_exit_code'] = $probe.ExitCode
    if ($probe.ExitCode -ne 0) { throw 'Latency probe failed; see probes.stderr.log.' }
    $metadata['status'] = 'complete'
} catch {
    $metadata['status'] = 'failed'
    $metadata['error'] = $_.Exception.Message
    throw
} finally {
    if ($probe) {
        $probe.Refresh()
        if (-not $probe.HasExited) { $probe.Kill(); $metadata['probe_terminated_early'] = $true }
    }
    $metadata['completed_utc'] = [DateTimeOffset]::UtcNow.ToString('o')
    $metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
}
Write-Output "Buffered test collection complete: $sessionPath"
