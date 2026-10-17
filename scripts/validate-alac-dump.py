"""Package captured ALAC without re-encoding, decode with FFmpeg, compare exact PCM."""
import argparse
import csv
import hashlib
import json
import shutil
import struct
import subprocess
from pathlib import Path

def exact(stream, size):
    value = stream.read(size)
    if len(value) != size:
        raise ValueError('Truncated diagnostic dump; require a completion footer.')
    return value

def variable(value):
    digits = [value & 127]
    value >>= 7
    while value:
        digits.insert(0, (value & 127) | 128)
        value >>= 7
    return bytes(digits)

def chunk(tag, data):
    return tag + struct.pack('>Q', len(data)) + data

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('dump', type=Path)
args = parser.parse_args()
directory = args.dump.parent / (args.dump.stem + '-validation')
directory.mkdir(exist_ok=True)
packets, pcm_parts, metadata = [], [], []
with args.dump.open('rb') as stream:
    if exact(stream, 8) != b'HCALAC01':
        raise ValueError('Unrecognized dump version')
    cookie_length, = struct.unpack('<I', exact(stream, 4))
    if cookie_length != 24:
        raise ValueError('Expected 24-byte ALACSpecificConfig')
    cookie = exact(stream, cookie_length)
    while True:
        kind = exact(stream, 1)[0]
        if kind == 255:
            count, dropped = struct.unpack('<QQ', exact(stream, 16))
            if stream.read(1):
                raise ValueError('Trailing data after completion footer')
            break
        if kind != 1:
            raise ValueError('Invalid frame record')
        seq, rtp_ts, wall_ns, pcm_count, encoded_length = struct.unpack('<HIQII', exact(stream, 22))
        if pcm_count != 704 or not 0 < encoded_length <= 4096:
            raise ValueError('Unexpected packet/sample size')
        pcm_parts.append(exact(stream, pcm_count * 2))
        packets.append(exact(stream, encoded_length))
        metadata.append((len(packets)-1, seq, rtp_ts, wall_ns, encoded_length))
if count != len(packets) or not packets:
    raise ValueError('Missing/incorrect frame count')
if dropped:
    raise ValueError(f'{dropped} diagnostic frames lost; full-session validation is incomplete')
frame_length = int.from_bytes(cookie[:4], 'big')
rate = int.from_bytes(cookie[20:24], 'big')
bits, channels = cookie[5], cookie[9]
if (frame_length, rate, channels) != (352, 44100, 2) or bits not in (16, 24):
    raise ValueError(f'Unexpected encoder configuration: {cookie.hex()}')
reference = b''.join(pcm_parts)
(directory / 'encoder-input.s16le').write_bytes(reference)
description = struct.pack('>d4sIIIII', float(rate), b'alac', 0, 0, frame_length, channels, bits)
table = struct.pack('>QQII', count, count * frame_length, 0, 0) + b''.join(variable(len(packet)) for packet in packets)
caf = b'caff\x00\x01\x00\x00' + chunk(b'desc', description) + chunk(b'kuki', cookie) + chunk(b'data', b'\x00' * 4 + b''.join(packets)) + chunk(b'pakt', table)
caf_path = directory / 'captured-alac.caf'
caf_path.write_bytes(caf)
ffmpeg = shutil.which('ffmpeg')
if not ffmpeg:
    raise ValueError('FFmpeg unavailable')
decoded_path = directory / 'ffmpeg-decoded.s16le'
decode = subprocess.run([ffmpeg, '-hide_banner', '-nostdin', '-y', '-v', 'warning', '-xerror', '-i', str(caf_path), '-map', '0:a:0', '-c:a', 'pcm_s16le', '-f', 's16le', str(decoded_path)], capture_output=True, text=True)
(directory / 'ffmpeg-decode.log').write_text(decode.stderr)
decoded = decoded_path.read_bytes() if decoded_path.exists() else b''
unequal = sum(left != right for left, right in zip(reference, decoded))
sample_mismatches = sum(reference[pos:pos+2] != decoded[pos:pos+2] for pos in range(0, min(len(reference), len(decoded)), 2))
first = next((pos for pos in range(0, min(len(reference), len(decoded)), 2) if reference[pos:pos+2] != decoded[pos:pos+2]), None)
sequence_gaps = [{'index': index, 'previous': previous[1:3], 'current': current[1:3]} for index, (previous, current) in enumerate(zip(metadata, metadata[1:]), 1) if (current[1]-previous[1]) & 65535 != 1 or (current[2]-previous[2]) & 4294967295 != 352]
report = {'dump': str(args.dump), 'frames': count, 'encoded_bit_depth': bits, 'reference_bit_depth': 16, 'duration_seconds': count * frame_length / rate,
          'dropped_diagnostic_frames': dropped, 'ffmpeg_exit_code': decode.returncode,
          'reference_bytes': len(reference), 'decoded_bytes': len(decoded),
          'mismatched_bytes': unequal, 'mismatched_interleaved_samples': sample_mismatches,
          'first_mismatch_packet': first // (704 * 2) if first is not None else None,
          'reference_sha256': hashlib.sha256(reference).hexdigest(), 'decoded_sha256': hashlib.sha256(decoded).hexdigest(),
          'bit_exact': decode.returncode == 0 and reference == decoded, 'sequence_timestamp_gaps': sequence_gaps,
          'interpretation': 'Validates captured ALAC encoding before encryption. Does not validate source/resampling quality, encrypted wire integrity, HomePod decoder behavior, or delivery.'}
(directory / 'comparison.json').write_text(json.dumps(report, indent=2))
with (directory / 'frame-index.csv').open('w', newline='') as stream:
    writer = csv.writer(stream); writer.writerow(['index', 'seq', 'rtp_ts', 'wall_unix_ns', 'encoded_bytes']); writer.writerows(metadata)
print(json.dumps(report, indent=2))
raise SystemExit(0 if report['bit_exact'] else 1)
