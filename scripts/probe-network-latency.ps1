param([Parameter(Mandatory=$true)][string]$OutputDirectory, [int]$Seconds=180)
$ErrorActionPreference = 'Stop'
$targets = @('192.168.1.254', '192.168.1.117')
$probes = @([System.Net.NetworkInformation.Ping]::new(), [System.Net.NetworkInformation.Ping]::new())
$clock = [System.Diagnostics.Stopwatch]::StartNew()
$rows = [System.Collections.Generic.List[object]]::new()
try {
    while ($clock.Elapsed.TotalSeconds -lt $Seconds) {
        $roundStarted = $clock.Elapsed.TotalSeconds
        $startedUtc = [DateTimeOffset]::UtcNow.ToString('o')
        $tasks = @($probes[0].SendPingAsync($targets[0], 750), $probes[1].SendPingAsync($targets[1], 750))
        for ($index=0; $index -lt 2; $index++) {
            try {
                $reply = $tasks[$index].GetAwaiter().GetResult()
                $rows.Add([pscustomobject]@{started_utc=$startedUtc; elapsed_seconds=$roundStarted; target=$targets[$index]; status=[string]$reply.Status; rtt_ms=$reply.RoundtripTime})
            } catch {
                $rows.Add([pscustomobject]@{started_utc=$startedUtc; elapsed_seconds=$roundStarted; target=$targets[$index]; status=$_.Exception.Message; rtt_ms=''})
            }
        }
        $remaining = 1000 - (($clock.Elapsed.TotalSeconds-$roundStarted)*1000)
        if ($remaining -gt 0) { Start-Sleep -Milliseconds ([int]$remaining) }
    }
} finally {
    $probes | ForEach-Object { $_.Dispose() }
    $rows | Export-Csv -LiteralPath (Join-Path $OutputDirectory 'network-latency.csv') -NoTypeInformation -Encoding utf8
}
Write-Output 'Router/Bedroom latency probes complete.'
