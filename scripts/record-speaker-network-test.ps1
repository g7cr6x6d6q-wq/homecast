param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [int]$Seconds = 180,
    [string]$ReceiverIp = '192.168.1.117',
    [string]$Interface = '\Device\NPF_{0CF4F57F-9904-4AC1-97E7-3054F22B8673}'
)
$ErrorActionPreference = 'Stop'
if ($Seconds -lt 5 -or $Seconds -gt 600) { throw 'Duration must be 5–600 seconds.' }
if ($ReceiverIp -notmatch '^\d{1,3}(\.\d{1,3}){3}$') { throw 'Expected receiver IPv4 address.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
$capturePath = Join-Path $sessionPath 'bedroom.pcapng'
if (Test-Path -LiteralPath $capturePath) { throw 'Capture already exists; choose a fresh output directory.' }
$metadata = [ordered]@{ receiver_ip=$ReceiverIp; interface=$Interface; filter="host $ReceiverIp"; requested_audio_seconds=$Seconds; requested_packet_seconds=($Seconds+5); packet_launch_utc=[DateTimeOffset]::UtcNow.ToString('o') }
$captureArguments = @('-i', $Interface, '-f', ('"host ' + $ReceiverIp + '"'), '-a', ('duration:' + ($Seconds+5)), '-w', ('"' + $capturePath + '"'))
$captureProcess = Start-Process -FilePath 'C:\Program Files\Wireshark\dumpcap.exe' -ArgumentList $captureArguments -WindowStyle Hidden -PassThru -RedirectStandardError (Join-Path $sessionPath 'dumpcap.log') -RedirectStandardOutput (Join-Path $sessionPath 'dumpcap.stdout.log')
$metadata['dumpcap_pid'] = $captureProcess.Id
$metadata | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $sessionPath 'network-session.json') -Encoding utf8
try {
    Start-Sleep -Milliseconds 500
    $captureProcess.Refresh()
    if ($captureProcess.HasExited) { throw 'Packet capture exited before microphone recording; see dumpcap.log.' }
    & (Join-Path $PSScriptRoot 'record-speaker-test.ps1') -OutputDirectory $sessionPath -Seconds $Seconds -Channels 2
    if (-not $captureProcess.WaitForExit(15000)) { throw 'Packet capture did not stop at its requested duration.' }
    $metadata['dumpcap_exit_code'] = $captureProcess.ExitCode
    if ($captureProcess.ExitCode -ne 0) { throw 'Packet capture failed; see dumpcap.log.' }
} finally {
    $captureProcess.Refresh()
    if (-not $captureProcess.HasExited) { $captureProcess.Kill(); $metadata['capture_terminated_early'] = $true }
    $metadata['completed_utc'] = [DateTimeOffset]::UtcNow.ToString('o')
    $metadata | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $sessionPath 'network-session.json') -Encoding utf8
}
Write-Output "Combined capture complete: $sessionPath"
