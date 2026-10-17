"""Summarize metadata traces, including a per-second timeline and recovery events."""
import argparse
import csv
import json
from collections import Counter, defaultdict
from datetime import datetime, timezone
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("trace", type=Path)
args = parser.parse_args()
lines = args.trace.read_text().splitlines()
rows = list(csv.DictReader(line for line in lines if not line.startswith("#")))
for row in rows:
    for key in row:
        if key != "event":
            row[key] = int(row[key])
counts = Counter(row["event"] for row in rows)
sends = [row for row in rows if row["event"] == "rtp_send"]
gaps = [(b["elapsed_ns"] - a["elapsed_ns"]) / 1e6 for a, b in zip(sends, sends[1:])]
successful = [row for row in sends if row["c"] == 1]
sequence_gaps = []
for before, after in zip(successful, successful[1:]):
    if (after["seq"] - before["seq"]) % 65536 != 1 or (after["rtp_ts"] - before["rtp_ts"]) % (2**32) != 352:
        sequence_gaps.append({"elapsed_s": after["elapsed_ns"] / 1e9, "before": before["seq"], "after": after["seq"]})
buffers = [row for row in rows if row["event"] == "audio_buffer"]
sync = [row for row in rows if row["event"] == "rtp_sync_ntp" and row["c"] == 1]
sync_errors_ms = []
for before, after in zip(sync, sync[1:]):
    clock_seconds = (after["a"] - before["a"]) / (2**32)
    rtp_seconds = ((after["rtp_ts"] - before["rtp_ts"]) % (2**32)) / 44100
    sync_errors_ms.append((clock_seconds - rtp_seconds) * 1000)
summary = {
    "trace": str(args.trace.resolve()),
    "events": counts,
    "footer": [line for line in lines if line.startswith("# complete")],
    "rtp_send_failures": sum(row["c"] != 1 for row in sends),
    "sync_send_failures": sum(row["c"] != 1 for row in rows if row["event"] in ("rtp_sync_ntp", "rtp_sync_ptp")),
    "max_observed_rtp_send_gap_ms": max(gaps, default=0),
    "max_udp_send_call_ms": max((row["b"] / 1e6 for row in sends), default=0),
    "sequence_or_timestamp_gaps": sequence_gaps,
    "padded_packets": sum(row["c"] > 0 for row in buffers),
    "padded_stereo_frames": sum(row["c"] for row in buffers) / 2,
    "backlog_dropped_stereo_frames": sum(row["a"] for row in rows if row["event"] == "backlog_drop") / 2,
    "retransmit_missing_packets_requested": sum(row["a"] for row in rows if row["event"] == "rtx_request"),
    "retransmit_send_failures": sum(row["c"] != 1 for row in rows if row["event"] in ("rtx_data", "rtx_control")),
    "max_sync_clock_vs_rtp_step_error_ms": max(map(abs, sync_errors_ms), default=0),
}
seconds = defaultdict(lambda: {"rtp_sends": 0, "padded_samples": 0, "zero_audio_packets": 0,
    "pcm_peak": 0, "min_buffer_samples": None, "max_buffer_samples": 0, "max_send_gap_ms": 0.0})
previous_send = None
interesting = []
for row in rows:
    second = row["elapsed_ns"] // 1_000_000_000
    bucket = seconds[second]
    if row["event"] == "rtp_send":
        bucket["rtp_sends"] += 1
        if previous_send:
            bucket["max_send_gap_ms"] = max(bucket["max_send_gap_ms"], (row["elapsed_ns"] - previous_send["elapsed_ns"]) / 1e6)
        previous_send = row
    if row["event"] == "audio_buffer":
        bucket["padded_samples"] += row["c"]
        bucket["zero_audio_packets"] += row["d"] == 0
        bucket["pcm_peak"] = max(bucket["pcm_peak"], row["d"])
        bucket["min_buffer_samples"] = min(bucket["min_buffer_samples"] if bucket["min_buffer_samples"] is not None else row["a"], row["a"])
        bucket["max_buffer_samples"] = max(bucket["max_buffer_samples"], row["a"])
    if row["event"] in ("rtx_request", "rtx_miss", "rtx_rejected", "deadline_reset", "backlog_drop", "capture_resume", "encode_empty") or (row["event"] == "audio_buffer" and row["c"] > 0) or (row["event"] in ("rtp_send", "rtx_data", "rtx_control") and row["c"] != 1):
        interesting.append({**row, "wall_utc": datetime.fromtimestamp(row["wall_unix_ns"] / 1e9, timezone.utc).isoformat()})
summary["seconds"] = dict(sorted(seconds.items()))
summary["recovery_events"] = interesting
output = args.trace.with_suffix(".summary.json")
output.write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps({key: value for key, value in summary.items() if key not in ("seconds", "recovery_events")}, indent=2))
print(f"Per-second timeline and recovery timestamps: {output}")
