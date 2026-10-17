"""Exploratory alignment of microphone energy and sender PCM peaks, not waveform validation."""
import csv
import json
import math
import sys
from datetime import datetime
from pathlib import Path

directory = Path(sys.argv[1])
launch = datetime.fromisoformat(json.loads((directory / 'recording.json').read_text(encoding='utf-8-sig'))['launched_utc']).timestamp()
mic = {}
with (directory / 'speaker.levels.csv').open() as stream:
    for row in csv.DictReader(stream):
        bucket = int(float(row['offset_seconds']) * 10)
        mic.setdefault(bucket, []).append(float(row['rms_dbfs']))
mic = {key: sum(value) / len(value) for key, value in mic.items()}
source = {}
with next(directory.glob('rtp-trace-*.csv')).open() as stream:
    for row in csv.DictReader(line for line in stream if not line.startswith('#')):
        if row['event'] == 'audio_buffer':
            bucket = math.floor((int(row['wall_unix_ns']) / 1e9 - launch) * 10)
            source[bucket] = max(source.get(bucket, 0), int(row['d']))
source = {key: 20 * math.log10(max(value, 1) / 32768) for key, value in source.items()}
results = []
for lag in range(-20, 21):
    pairs = [(value, source[key - lag]) for key, value in mic.items() if key - lag in source]
    mean_x = sum(x for x, y in pairs) / len(pairs)
    mean_y = sum(y for x, y in pairs) / len(pairs)
    variance_x = sum((x - mean_x) ** 2 for x, y in pairs)
    variance_y = sum((y - mean_y) ** 2 for x, y in pairs)
    score = sum((x - mean_x) * (y - mean_y) for x, y in pairs) / math.sqrt(max(variance_x * variance_y, 1e-12))
    results.append((score, lag))
score, lag = max(results)
report = {'best_envelope_correlation': score, 'approximate_alignment_offset_seconds': lag / 10,
          'note': 'Offset combines launch/device initialization, buffer and acoustic delay. Sender peak and microphone RMS are different measurements. This is not a measured end-to-end latency or proof of audio integrity.',
          'quiet_candidates': []}
for candidate in json.loads((directory / 'speaker.summary.json').read_text())['low_energy_candidates']:
    first = int(candidate['start_seconds'] * 10)
    last = math.ceil((candidate['start_seconds'] + candidate['duration_seconds']) * 10)
    levels = [source[key - lag] for key in range(first, last) if key - lag in source]
    report['quiet_candidates'].append({**candidate, 'source_peak_dbfs_range': [min(levels), max(levels)] if levels else None})
(directory / 'envelope-comparison.json').write_text(json.dumps(report, indent=2))
print(json.dumps(report, indent=2))
