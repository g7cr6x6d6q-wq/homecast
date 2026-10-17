"""Inspect AirPlay RTP headers exported by TShark; payload audio stays encrypted."""
import argparse
import csv
import json
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('directory', type=Path)
parser.add_argument('--receiver', default='192.168.1.117')
args = parser.parse_args()
directory = args.directory
audio, control = [], []
counts = Counter()
with (directory / 'udp-packets.csv').open(encoding='utf-8-sig') as stream:
    for row in csv.DictReader(stream):
        payload = bytes.fromhex(row.get('udp.payload', '').replace(':', ''))
        if len(payload) < 4 or payload[0] >> 6 != 2:
            continue
        pt = payload[1] & 127
        direction = 'to_receiver' if row['ip.dst'] == args.receiver else 'from_receiver'
        counts[f'{direction}_PT{pt}'] += 1
        packet = {'frame': int(row['frame.number']), 'wall_seconds': float(row['frame.time_epoch']),
                  'direction': direction, 'payload_type': pt,
                  'seq': int.from_bytes(payload[2:4], 'big'),
                  'rtp_ts': int.from_bytes(payload[4:8], 'big') if len(payload) >= 8 else None,
                  'src_port': row['udp.srcport'], 'dst_port': row['udp.dstport']}
        if pt == 96 and direction == 'to_receiver' and len(payload) >= 12:
            audio.append(packet)
        else:
            control.append(packet)
captured_audio_count = len(audio)
first_audio = {}
duplicate_audio = []
for packet in audio:
    key = (packet['seq'], packet['rtp_ts'])
    if key in first_audio:
        duplicate_audio.append({**packet, 'first_capture_wall_seconds': first_audio[key]['wall_seconds'],
                                'repeat_after_ms': (packet['wall_seconds'] - first_audio[key]['wall_seconds']) * 1000})
    else:
        first_audio[key] = packet
audio = list(first_audio.values())
sequence_anomalies, long_gaps = [], []
gaps = []
for previous, current in zip(audio, audio[1:]):
    gap = (current['wall_seconds'] - previous['wall_seconds']) * 1000
    gaps.append(gap)
    if (current['seq'] - previous['seq']) & 65535 != 1 or (current['rtp_ts'] - previous['rtp_ts']) & 4294967295 != 352:
        sequence_anomalies.append({'previous': previous, 'current': current})
    if gap > 16:
        long_gaps.append({**current, 'gap_ms': gap})
trace_files = list(directory.glob('rtp-trace-*.csv'))
comparison = {}
if trace_files and audio:
    with trace_files[0].open() as stream:
        rows = list(csv.DictReader(line for line in stream if not line.startswith('#')))
    captured = {(packet['seq'], packet['rtp_ts']): packet for packet in audio}
    # Ignore boundaries where capture/device initialization differ.
    lower = audio[0]['wall_seconds'] + 1
    upper = audio[-1]['wall_seconds'] - 1
    sends = [row for row in rows if row['event'] == 'rtp_send' and lower <= int(row['wall_unix_ns']) / 1e9 <= upper]
    missing = [row for row in sends if (int(row['seq']), int(row['rtp_ts'])) not in captured]
    deltas = [(captured[(int(row['seq']), int(row['rtp_ts']))]['wall_seconds'] - int(row['wall_unix_ns']) / 1e9) * 1000 for row in sends if (int(row['seq']), int(row['rtp_ts'])) in captured]
    comparison = {'interior_sender_packets': len(sends), 'not_found_in_capture': len(missing),
                  'missing_examples': missing[:10],
                  'capture_vs_sender_clock_delta_ms_range': [min(deltas), max(deltas)] if deltas else None,
                  'timing_note': 'Software capture and sender clocks measure different events; delta is not network latency.'}
metadata = json.loads((directory / 'recording.json').read_text(encoding='utf-8-sig'))
launch = datetime.fromisoformat(metadata['launched_utc']).timestamp()
for packet in long_gaps:
    packet['approx_recording_offset_seconds'] = packet['wall_seconds'] - launch
    packet['wall_utc'] = datetime.fromtimestamp(packet['wall_seconds'], timezone.utc).isoformat()
summary = {'rtp_type_counts': dict(counts), 'captured_audio_packets': captured_audio_count,
           'unique_audio_packets': len(audio), 'duplicate_audio_packets': duplicate_audio,
           'max_captured_audio_gap_ms': max(gaps, default=0), 'sequence_or_timestamp_anomalies': sequence_anomalies,
           'audio_gaps_above_16ms': long_gaps, 'sender_capture_comparison': comparison,
           'receiver_retransmission_requests': [packet for packet in control if packet['payload_type'] == 85 and packet['direction'] == 'from_receiver'],
           'limitations': 'PC software capture cannot establish HomePod arrival, decode, or playout. Check dumpcap loss statistics. Encrypted audio is not decoded.'}
(directory / 'packet-summary.json').write_text(json.dumps(summary, indent=2))
print(json.dumps(summary, indent=2))
