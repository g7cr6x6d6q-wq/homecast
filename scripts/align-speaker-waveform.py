"""Find local waveform alignment around a confirmed acoustic gap.

Uses filtered normalized correlation, not a receiver arrival timestamp. Local
alignment can change with playback recovery, microphone processing or room echo.
"""
import argparse
import csv
import json
import wave
from datetime import datetime
from pathlib import Path

import numpy as np
from scipy import signal

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('directory', type=Path)
parser.add_argument('--start', type=float, default=165.82)
parser.add_argument('--duration', type=float, default=.42)
args = parser.parse_args()
root = args.directory
validation = next(root.glob('codec-*-validation'))
with (validation / 'frame-index.csv').open() as stream:
    first = next(csv.DictReader(stream))
source_wall = int(first['wall_unix_ns']) / 1e9
launch = datetime.fromisoformat(json.loads((root / 'recording.json').read_text(encoding='utf-8-sig'))['launched_utc']).timestamp()
source = np.fromfile(validation / 'encoder-input.s16le', dtype='<i2').reshape(-1, 2).mean(axis=1) / 32768
with wave.open(str(root / 'speaker.wav'), 'rb') as stream:
    rate, channels = stream.getframerate(), stream.getnchannels()
    assert stream.getsampwidth() == 2
    microphone = np.frombuffer(stream.readframes(stream.getnframes()), dtype='<i2').reshape(-1, channels).mean(axis=1) / 32768
microphone = signal.resample_poly(microphone, 147, 160) if rate == 48000 else microphone
assert rate in (44100, 48000)
rate = 44100
sos = signal.butter(4, [200, 4500], fs=rate, btype='bandpass', output='sos')
filtered_source = signal.sosfiltfilt(sos, source)
filtered_mic = signal.sosfiltfilt(sos, microphone)
matches = []
for start in (args.start - 12, args.start - 6, args.start + 2):
    duration = 4
    query = filtered_mic[round(start * rate):round((start + duration) * rate)]
    expected = launch + start + 1 - source_wall
    low = max(0, round((expected - 2) * rate))
    high = min(len(source), round((expected + duration + 2) * rate))
    segment = filtered_source[low:high]
    numerator = signal.correlate(segment, query, mode='valid', method='fft')
    energy = np.concatenate(([0], np.cumsum(segment * segment)))
    denominator = np.sqrt(np.maximum((energy[len(query):] - energy[:-len(query)]) * np.sum(query * query), 1e-30))
    scores = numerator / denominator
    index = int(np.argmax(np.abs(scores)))
    offset = source_wall + (low + index) / rate - launch - start
    matches.append({'microphone_start_seconds': start, 'duration_seconds': duration,
                    'normalized_filtered_waveform_correlation': float(scores[index]),
                    'source_wall_minus_nominal_microphone_seconds': offset})
offset = float(np.median([m['source_wall_minus_nominal_microphone_seconds'] for m in matches[:2]]))
gap_low = round((launch + args.start + offset - source_wall) * rate)
gap_high = gap_low + round(args.duration * rate)
active = source[gap_low:gap_high]
quiet = microphone[round(args.start * rate):round((args.start + args.duration) * rate)]
db = lambda samples: float(20 * np.log10(max(float(np.sqrt(np.mean(samples * samples))), 1e-12)))
report = {'confirmed_gap_start_seconds': args.start, 'confirmed_gap_duration_seconds': args.duration,
          'local_matches': matches, 'before_gap_alignment_seconds': offset,
          'estimated_gap_wall_start_utc': datetime.fromtimestamp(launch + args.start + offset).astimezone().isoformat(),
          'estimated_gap_wall_start_unix': launch + args.start + offset,
          'source_rms_dbfs_during_gap': db(active), 'microphone_rms_dbfs_during_gap': db(quiet),
          'limitations': 'Estimated source-send time for recorded content, not HomePod arrival or absolute acoustic latency. Correlation is affected by room response and playback rate; compare several local windows.'}
(root / 'confirmed-gap-alignment.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
