"""Summarize PCM microphone levels; candidates are not confirmed audio dropouts."""
import argparse
import array
import csv
import json
import math
import sys
import wave
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('wav', type=Path)
args = parser.parse_args()
rows = []
clipped = 0
with wave.open(str(args.wav), 'rb') as recording:
    rate, channels = recording.getframerate(), recording.getnchannels()
    if recording.getsampwidth() != 2:
        raise SystemExit('Expected signed 16-bit PCM.')
    duration = recording.getnframes() / rate
    frame = 0
    while block := recording.readframes(round(rate * .02)):
        samples = array.array('h', block)
        if sys.byteorder != 'little':
            samples.byteswap()
        rms = math.sqrt(sum(float(v) ** 2 for v in samples) / len(samples))
        peak = max(abs(v) for v in samples)
        clipped += sum(abs(v) >= 32767 for v in samples)
        rows.append((frame / rate, 20 * math.log10(max(rms, 1e-9) / 32768), peak))
        frame += len(samples) // channels
ordered = sorted(row[1] for row in rows)
median = ordered[len(ordered) // 2]
# A quiet room is not digital silence. Flag a relative energy decrease for review.
threshold = median - 15
candidates = []
start = None
for index in range(len(rows) + 1):
    quiet = index < len(rows) and rows[index][1] < threshold
    if quiet and start is None:
        start = rows[index][0]
    elif not quiet and start is not None:
        end = rows[index][0] if index < len(rows) else duration
        if end - start >= .1:
            candidates.append({'start_seconds': round(start, 3), 'duration_seconds': round(end - start, 3)})
        start = None
with args.wav.with_suffix('.levels.csv').open('w', newline='') as output:
    writer = csv.writer(output)
    writer.writerow(['offset_seconds', 'rms_dbfs', 'peak_pcm'])
    writer.writerows(rows)
summary = {
    'duration_seconds': duration, 'sample_rate': rate, 'channels': channels,
    'clipped_samples': clipped, 'median_rms_dbfs': median,
    'low_energy_threshold_dbfs': threshold,
    'low_energy_candidates': candidates,
    'interpretation': 'Candidates require listening/source comparison. Musical pauses, room noise, and microphone processing can affect these levels. No automatic crackle or catch-up diagnosis is made.'
}
args.wav.with_suffix('.summary.json').write_text(json.dumps(summary, indent=2))
print(json.dumps(summary, indent=2))
