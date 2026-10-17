param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [int]$Seconds = 180,
    [ValidateSet(1,2)][int]$Channels = 1,
    [string]$Microphone = 'Microphone (2- USB PnP Audio Device)'
)
$ErrorActionPreference = 'Stop'
if ($Seconds -lt 5 -or $Seconds -gt 600) { throw 'Recording duration must be 5–600 seconds.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$sessionPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
$wavePath = Join-Path $sessionPath 'speaker.wav'
if (Test-Path -LiteralPath $wavePath) { throw 'speaker.wav already exists; choose a fresh session directory.' }
$metadata = [ordered]@{
    microphone = $Microphone
    requested_seconds = $Seconds
    sample_rate = 48000
    channels = $Channels
    encoding = 'PCM signed 16-bit'
    launched_utc = [DateTimeOffset]::UtcNow.ToString('o')
    timing_note = 'Launch time precedes device initialization. Sample offsets are precise within the WAV; correlate with trace using audio markers, not launch time alone.'
}
$metadataPath = Join-Path $sessionPath 'recording.json'
$metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
& ffmpeg.exe -hide_banner -nostdin -n -f dshow -sample_rate 48000 -channels $Channels -audio_buffer_size 50 -i "audio=$Microphone" -t $Seconds -c:a pcm_s16le $wavePath 2> (Join-Path $sessionPath 'microphone-ffmpeg.log')
$recordingExit = $LASTEXITCODE
$metadata['completed_utc'] = [DateTimeOffset]::UtcNow.ToString('o')
$metadata['ffmpeg_exit_code'] = $recordingExit
Copy-Item -LiteralPath "$env:APPDATA\HomeCast\HomeCast\config\logs\homecast.log" -Destination (Join-Path $sessionPath 'homecast.log') -ErrorAction SilentlyContinue
$metadata | ConvertTo-Json | Set-Content -LiteralPath $metadataPath -Encoding utf8
if ($recordingExit -ne 0) { throw "Microphone recording failed (exit $recordingExit). See microphone-ffmpeg.log." }
& ffprobe.exe -v error -show_entries format=duration,size -show_entries stream=sample_rate,channels,codec_name -of json $wavePath | Set-Content -LiteralPath (Join-Path $sessionPath 'wave-info.json') -Encoding utf8
Write-Output "Recording complete: $wavePath"
