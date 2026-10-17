"""Exploratory RMS alignment of exact encoder PCM and recorded speaker audio."""
import array
import csv
import json
import math
import sys
from datetime import datetime
from pathlib import Path

directory = Path(sys.argv[1])
validation = next(directory.glob('codec-*-validation'))
launch = datetime.fromisoformat(json.loads((directory / 'recording.json').read_text(encoding='utf-8-sig'))['launched_utc']).timestamp()
metadata = list(csv.DictReader((validation / 'frame-index.csv').open()))
source_power = {}
with (validation / 'encoder-input.s16le').open('rb') as stream:
    for row in metadata:
        samples = array.array('h', stream.read(1408))
        if sys.byteorder != 'little': samples.byteswap()
        power = sum(float(value)**2 for value in samples) / len(samples)
        bucket = math.floor((int(row['wall_unix_ns']) / 1e9 - launch)*10)
        source_power.setdefault(bucket, []).append(power)
source = {bucket: 10*math.log10(max(sum(values)/len(values), 1e-8)/(32768**2)) for bucket, values in source_power.items()}
microphone_power = {}
with (directory / 'speaker.levels.csv').open() as stream:
    for row in csv.DictReader(stream):
        microphone_power.setdefault(math.floor(float(row['offset_seconds'])*10), []).append(10**(float(row['rms_dbfs'])/10))
microphone = {bucket: 10*math.log10(sum(values)/len(values)) for bucket, values in microphone_power.items()}
scores = []
for lag in range(-20, 21):
    pairs = [(value, source[bucket-lag]) for bucket,value in microphone.items() if bucket-lag in source]
    mx = sum(x for x,y in pairs)/len(pairs); my = sum(y for x,y in pairs)/len(pairs)
    score = sum((x-mx)*(y-my) for x,y in pairs) / math.sqrt(max(sum((x-mx)**2 for x,y in pairs)*sum((y-my)**2 for x,y in pairs), 1e-12))
    scores.append((score,lag))
score,lag = max(scores)
differences = sorted(value-source[bucket-lag] for bucket,value in microphone.items() if bucket-lag in source)
gain = differences[len(differences)//2]
candidates = []
for candidate in json.loads((directory / 'speaker.summary.json').read_text())['low_energy_candidates']:
    buckets = range(math.floor(candidate['start_seconds']*10), math.ceil((candidate['start_seconds']+candidate['duration_seconds'])*10))
    levels = [source[bucket-lag] for bucket in buckets if bucket-lag in source]
    deficits = [microphone[bucket]-source[bucket-lag]-gain for bucket in buckets if bucket in microphone and bucket-lag in source]
    candidates.append({**candidate, 'source_rms_dbfs_range': [min(levels),max(levels)] if levels else None,
                       'median_acoustic_level_deficit_db': sorted(deficits)[len(deficits)//2] if deficits else None})
report = {'best_rms_envelope_correlation':score,'coarse_alignment_offset_seconds':lag/10,'median_acoustic_minus_source_level_db':gain,
          'quiet_candidates':candidates,'interpretation':'Approximate alignment and relative acoustic energy only; room response, microphone processing, and volume affect levels. Does not measure exact latency or prove which network component failed.'}
(directory / 'pcm-acoustic-comparison.json').write_text(json.dumps(report,indent=2))
print(json.dumps(report,indent=2))
