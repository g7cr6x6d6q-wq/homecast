"""Inspect captured PT82/83 timing exchanges and PT84 audio clock mappings.

Uses the same TShark UDP CSV as analyze-bedroom-packets.py. Request arrival
variation is relative to the peer timestamp, not measured one-way latency.
The HomePod's response-arrival timestamp (T4) is unavailable on the PC, so
neither NTP RTT nor the receiver's selected clock offset can be calculated.
"""
import argparse
import csv
import json
from pathlib import Path


def ntp_delta_ms(later, earlier):
    delta = (later - earlier) & ((1 << 64) - 1)
    if delta >= 1 << 63:
        delta -= 1 << 64
    return delta * 1000 / (1 << 32)


def stats(values):
    if not values:
        return None
    ordered = sorted(values)
    return {"count": len(values), "min": ordered[0], "max": ordered[-1],
            "median": ordered[len(ordered) // 2]}


def analyze(directory, receiver):
    packets = []
    with (directory / "udp-packets.csv").open(encoding="utf-8-sig") as stream:
        for row in csv.DictReader(stream):
            payload = bytes.fromhex(row.get("udp.payload", "").replace(":", ""))
            if len(payload) < 4 or row["ip.src"] != receiver and row["ip.dst"] != receiver:
                continue
            pt = payload[1] & 127
            if pt not in (82, 83, 84):
                continue
            packets.append({"wall": float(row["frame.time_epoch"]), "pt": pt,
                            "incoming": row["ip.src"] == receiver,
                            "seq": int.from_bytes(payload[2:4], "big"), "payload": payload})
    requests = [p for p in packets if p["pt"] == 82 and p["incoming"] and len(p["payload"]) >= 32]
    replies = [p for p in packets if p["pt"] == 83 and not p["incoming"] and len(p["payload"]) >= 32]
    syncs = [p for p in packets if p["pt"] == 84 and not p["incoming"] and len(p["payload"]) >= 20]
    pending = {}
    for reply in replies:
        key = (reply["seq"], reply["payload"][8:16])
        pending.setdefault(key, []).append(reply)
    exchanges = []
    for request in requests:
        matches = pending.get((request["seq"], request["payload"][24:32]), [])
        reply = next((p for p in matches if p["wall"] >= request["wall"]), None)
        entry = {"request_wall_seconds": request["wall"], "sequence": request["seq"],
                 "matched_response": reply is not None}
        if reply:
            matches.remove(reply)
            t2 = int.from_bytes(reply["payload"][16:24], "big")
            t3 = int.from_bytes(reply["payload"][24:32], "big")
            entry.update(pc_capture_turnaround_ms=(reply["wall"] - request["wall"]) * 1000,
                         server_timestamp_processing_ms=ntp_delta_ms(t3, t2))
        if requests:
            t1 = int.from_bytes(request["payload"][24:32], "big")
            first_t1 = int.from_bytes(requests[0]["payload"][24:32], "big")
            entry["relative_request_arrival_variation_ms"] = (
                (request["wall"] - requests[0]["wall"]) * 1000 - ntp_delta_ms(t1, first_t1))
        exchanges.append(entry)
    clock_mappings = []
    for packet in syncs:
        data = packet["payload"]
        entry = {"wall_seconds": packet["wall"], "rtp_timestamp": int.from_bytes(data[4:8], "big"),
                 "receive_head": int.from_bytes(data[16:20], "big"),
                 "ntp": int.from_bytes(data[8:16], "big")}
        if syncs:
            first = syncs[0]["payload"]
            sample_delta = (entry["rtp_timestamp"] - int.from_bytes(first[4:8], "big")) & 0xffffffff
            entry["mapping_drift_from_first_ms"] = ntp_delta_ms(entry["ntp"], int.from_bytes(first[8:16], "big")) - sample_delta * 1000 / 44100
        clock_mappings.append(entry)
    result = {
        "timing_requests": len(requests), "timing_replies": len(replies),
        "unmatched_requests": sum(not p["matched_response"] for p in exchanges),
        "pc_capture_turnaround_ms": stats([p["pc_capture_turnaround_ms"] for p in exchanges if p["matched_response"]]),
        "server_timestamp_processing_ms": stats([p["server_timestamp_processing_ms"] for p in exchanges if p["matched_response"]]),
        "relative_request_arrival_variation_ms": stats([p["relative_request_arrival_variation_ms"] for p in exchanges]),
        "sync_packets": len(syncs),
        "sync_mapping_drift_from_first_ms": stats([p["mapping_drift_from_first_ms"] for p in clock_mappings]),
        "limitations": "PC timestamps cannot show reply arrival at HomePod (T4), selected receiver clock offset, audio arrival, or playout. Request variation also includes peer clock drift/steps. Sync calculation assumes a single 44.1 kHz session shorter than an RTP timestamp wrap.",
        "exchanges": exchanges, "sync_mappings": clock_mappings,
    }
    (directory / "clock-analysis.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({k: v for k, v in result.items() if k not in ("exchanges", "sync_mappings")}, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--receiver", default="192.168.1.117")
    args = parser.parse_args()
    analyze(args.directory, args.receiver)
