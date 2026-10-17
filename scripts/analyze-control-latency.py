"""Correlate observed control retries and ICMP probes; neither locates packet loss alone."""
import csv
import json
import sys
from datetime import datetime
from pathlib import Path

directory = Path(sys.argv[1])
launch = datetime.fromisoformat(json.loads((directory / 'recording.json').read_text(encoding='utf-8-sig'))['launched_utc']).timestamp()
rows = list(csv.DictReader((directory / 'rtsp-tcp.csv').open(encoding='utf-8-sig')))
keys = {(row['ip.src'], row['tcp.seq']) for row in rows if row['tcp.analysis.retransmission']}
groups = []
for source, seq in sorted(keys):
    copies = [row for row in rows if row['ip.src'] == source and row['tcp.seq'] == seq and int(row['tcp.len']) > 0]
    if not copies:
        continue
    first = copies[0]
    end = int(seq) + int(first['tcp.len'])
    started = float(first['frame.time_epoch'])
    acknowledgements = [row for row in rows if row['ip.src'] == first['ip.dst'] and float(row['frame.time_epoch']) >= started and int(row['tcp.ack']) >= end]
    groups.append({'source': source, 'sequence': int(seq), 'payload_bytes': int(first['tcp.len']),
                   'first_observed_offset_seconds': round(started-launch, 3),
                   'retransmission_offsets_seconds': [round(float(row['frame.time_epoch'])-launch, 3) for row in copies if row['tcp.analysis.retransmission']],
                   'all_observed_copies_have_same_payload': len({row['tcp.payload'] for row in copies}) == 1,
                   'first_observed_cumulative_ack_delay_ms': round((float(acknowledgements[0]['frame.time_epoch'])-started)*1000, 3) if acknowledgements else None})
probes = list(csv.DictReader((directory / 'network-latency.csv').open(encoding='utf-8-sig')))
latency = {}
for target in sorted({row['target'] for row in probes}):
    samples = [row for row in probes if row['target'] == target]
    successful = [int(row['rtt_ms']) for row in samples if row['status'] == 'Success']
    unusual = [dict(row, approximate_recording_offset_seconds=datetime.fromisoformat(row['started_utc']).timestamp()-launch) for row in samples if row['status'] != 'Success' or int(row['rtt_ms']) > 100]
    latency[target] = {'requests': len(samples), 'successful': len(successful), 'failures': len(samples)-len(successful),
                        'min_rtt_ms': min(successful, default=None), 'max_rtt_ms': max(successful, default=None),
                        'mean_rtt_ms': sum(successful)/len(successful) if successful else None,
                        'failures_or_above_100ms': unusual}
report = {'flagged_retransmitted_tcp_packets': sum(bool(row['tcp.analysis.retransmission']) for row in rows),
          'tcp_groups': groups, 'icmp_targets': latency,
          'interpretation': 'TCP observations show local retransmissions/ACK delays, not their location or cause. ICMP response may have different priority from audio; cannot establish audio delivery by itself.'}
(directory / 'control-latency-summary.json').write_text(json.dumps(report, indent=2))
print(json.dumps(report, indent=2))
