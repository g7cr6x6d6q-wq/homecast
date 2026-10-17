"""Summarize this iPhone capture's observed TCP framing; do not decode audio.

Input is a TShark media-tcp.csv export for one outbound connection. The observed
four-byte length includes itself. Header words are described by position until
the negotiated stream format is independently established. No keys or payload
contents are printed. All segments must be from one direction/connection, with
relative TCP sequences and no 32-bit sequence wrap.
"""
from bisect import bisect_left
from collections import Counter
import csv
import json
from pathlib import Path
import sys

directory = Path(sys.argv[1])
rows = list(csv.DictReader((directory / "media-tcp.csv").open(encoding="utf-8-sig")))
segments = sorted((int(row["tcp.seq"]), float(row["frame.time_epoch"]),
                   bytes.fromhex(row["tcp.payload"].replace(":", ""))) for row in rows)
data = bytearray()
end = segments[0][0] if segments else 0
origin = end
gaps, duplicate_segments = [], 0
overlap_conflicts = []
byte_boundaries, packet_times = [], []
for sequence, packet_time, payload in segments:
    if sequence > end:
        gaps.append({"missing_start": end, "next_sequence": sequence})
        break
    skip = max(0, end - sequence)
    overlap = min(skip, len(payload))
    if overlap and data[sequence - origin:sequence - origin + overlap] != payload[:overlap]:
        overlap_conflicts.append({"sequence": sequence, "overlapping_bytes": overlap})
    if skip >= len(payload):
        duplicate_segments += 1
        continue
    data.extend(payload[skip:])
    end = sequence + len(payload)
    byte_boundaries.append(len(data))
    packet_times.append(packet_time)

frames, position, invalid_length = [], 0, None
while position + 16 <= len(data):
    length = int.from_bytes(data[position:position + 4], "big")
    if not 16 <= length <= 16384:
        invalid_length = {"offset": position, "length": length}
        break
    if position + length > len(data):
        break
    frames.append({"frame_number": len(frames) + 1, "byte_offset": position,
                   "length_including_prefix": length,
                   "header_word_0": int.from_bytes(data[position + 4:position + 8], "big"),
                   "timestamp_like_word": int.from_bytes(data[position + 8:position + 12], "big"),
                   "header_word_2": int.from_bytes(data[position + 12:position + 16], "big"),
                   "frame_complete_in_capture_at_device_unix_seconds": packet_times[bisect_left(byte_boundaries, position + length)]})
    position += length

deltas = Counter((b["timestamp_like_word"] - a["timestamp_like_word"]) & 0xffffffff
                 for a, b in zip(frames, frames[1:]))
summary = {"tcp_segments": len(segments), "fully_duplicated_segments": duplicate_segments,
           "contiguous_unique_bytes": len(data), "tcp_reassembly_gaps": gaps,
           "overlapping_payload_conflicts": overlap_conflicts,
           "observed_length_prefix_bytes": 4, "length_includes_prefix": True,
           "complete_observed_frames": len(frames), "unparsed_bytes": len(data) - position,
           "invalid_length": invalid_length,
           "timestamp_like_step_counts": dict(deltas),
           "header_word_0_counts": dict(Counter(f["header_word_0"] for f in frames)),
           "header_word_2_counts": dict(Counter(f["header_word_2"] for f in frames)),
           "limitations": "Structural observation only. This does not establish codec, stream type, encrypted audio correctness, receiver buffer occupancy, or playout. Timestamp-like transitions may be intentional; control is encrypted. A contiguous reassembly does not certify zero capture loss."}
(directory / "media-framing-summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
if frames:
    with (directory / "media-frame-index.csv").open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(frames[0]))
        writer.writeheader()
        writer.writerows(frames)
print(json.dumps(summary, indent=2))
