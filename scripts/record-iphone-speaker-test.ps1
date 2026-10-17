param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [int]$Seconds = 180,
    [switch]$SetupCheck
)
$ErrorActionPreference = 'Stop'
if ($Seconds -lt 5 -or $Seconds -gt 590) { throw 'Audio duration must be 5–590 seconds.' }
if (Get-Process -Name homecast -ErrorAction SilentlyContinue) {
    throw 'HomeCast is running. Close it before an iPhone-only test to keep the source isolated.'
}
$workspacePath = Split-Path -Parent $PSScriptRoot
$pythonPath = Join-Path $workspacePath 'research\tools\iphone-capture-venv\Scripts\python.exe'
if (-not (Test-Path -LiteralPath $pythonPath)) { throw 'The isolated iPhone capture environment is missing.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
if ((Test-Path -LiteralPath (Join-Path $sessionPath 'iphone.pcapng')) -or (Test-Path -LiteralPath (Join-Path $sessionPath 'speaker.wav'))) {
    throw 'Choose a fresh recording directory.'
}
$metadata = [ordered]@{
    sender = 'iPhone'; receiver = 'Bedroom'; receiver_ip = '192.168.1.117'
    purpose = $(if ($SetupCheck) { 'Setup check; no playback result inferred' } else { 'User-confirmed iPhone AirPlay comparison' })
    homecast_running_at_start = $false; requested_audio_seconds = $Seconds
    launched_utc = [DateTimeOffset]::UtcNow.ToString('o')
    timing_note = 'Phone packet timestamps and microphone sample offsets use different device clocks; recorder launch precedes microphone initialization. Keep originals and use markers/correlation for alignment.'
}
$metadataPath = Join-Path $sessionPath 'iphone-session.json'
$captureProcess = $null
$probeProcess = $null
try {
    $captureScript = Join-Path $PSScriptRoot 'capture-iphone-packets.py'
    $captureArguments = @('-u', ('"' + $captureScript + '"'), ('"' + $sessionPath + '"'), '--seconds', ($Seconds+10), '--local-only')
    $captureProcess = Start-Process -FilePath $pythonPath -ArgumentList $captureArguments -WindowStyle Hidden -PassThru -RedirectStandardOutput (Join-Path $sessionPath 'iphone-capture.stdout.log') -RedirectStandardError (Join-Path $sessionPath 'iphone-capture.stderr.log')
    $metadata['capture_pid'] = $captureProcess.Id
    $metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
    $readyClock = [System.Diagnostics.Stopwatch]::StartNew()
    $ready = $false
    while ($readyClock.Elapsed.TotalSeconds -lt 25) {
        $captureProcess.Refresh()
        if ($captureProcess.HasExited) { throw 'iPhone capture exited before microphone startup. See iphone-capture.stderr.log.' }
        $phoneMetadataPath = Join-Path $sessionPath 'iphone-capture.json'
        if (Test-Path -LiteralPath $phoneMetadataPath) {
            try {
                $phoneMetadata = Get-Content -LiteralPath $phoneMetadataPath -Raw | ConvertFrom-Json
                $ready = $phoneMetadata.status -in @('ready','capturing')
            } catch { $ready = $false }
            if ($ready) { break }
        }
        Start-Sleep -Milliseconds 100
    }
    if (-not $ready) { throw 'iPhone capture did not become ready within 25 seconds; check phone trust/unlock and capture logs.' }
    $metadata['packet_service_ready_utc'] = [DateTimeOffset]::UtcNow.ToString('o')
    $probeScript = Join-Path $PSScriptRoot 'probe-network-latency.ps1'
    $probeArguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $probeScript + '"'), '-OutputDirectory', ('"' + $sessionPath + '"'), '-Seconds', $Seconds)
    $probeProcess = Start-Process -FilePath 'powershell.exe' -ArgumentList $probeArguments -WindowStyle Hidden -PassThru -RedirectStandardOutput (Join-Path $sessionPath 'latency-probes.stdout.log') -RedirectStandardError (Join-Path $sessionPath 'latency-probes.stderr.log')
    $metadata['probe_pid'] = $probeProcess.Id
    $metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
    Write-Output 'iPhone capture ready; starting USB microphone and latency probes.'
    & (Join-Path $PSScriptRoot 'record-speaker-test.ps1') -OutputDirectory $sessionPath -Seconds $Seconds -Channels 2
    if (-not $probeProcess.WaitForExit(10000)) { throw 'Latency probes did not finish on schedule.' }
    if (-not $captureProcess.WaitForExit(20000)) { throw 'iPhone capture did not finish on schedule.' }
    $metadata['capture_exit_code'] = $captureProcess.ExitCode
    $metadata['probe_exit_code'] = $probeProcess.ExitCode
    if ($captureProcess.ExitCode -ne 0 -or $probeProcess.ExitCode -ne 0) { throw 'A collection worker failed; inspect the capture/probe logs.' }
    $metadata['homecast_running_at_end'] = [bool](Get-Process -Name homecast -ErrorAction SilentlyContinue)
    $metadata['status'] = $(if ($metadata['homecast_running_at_end']) { 'source_verification_required' } else { 'complete' })
} catch {
    $metadata['status'] = 'failed'
    $metadata['error'] = $_.Exception.Message
    throw
} finally {
    foreach ($worker in @($captureProcess, $probeProcess)) {
        if ($null -ne $worker) {
            $worker.Refresh()
            if (-not $worker.HasExited) { $worker.Kill(); $metadata['worker_terminated_early'] = $true }
        }
    }
    $metadata['completed_utc'] = [DateTimeOffset]::UtcNow.ToString('o')
    $metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
}
Write-Output "iPhone/microphone/probe session complete: $sessionPath"
