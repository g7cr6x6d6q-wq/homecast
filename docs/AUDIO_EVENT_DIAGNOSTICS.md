# Timestamped audio event diagnostics

Set `AIRPLAY_DIAGNOSTICS_DIR` to a local output directory before launching HomeCast.
`AIRPLAY_DIAGNOSTICS_SECONDS` selects a 5–600 second session window (default 60).
Each new RTP sender creates a separate `rtp-trace-*.csv`. Ordinary launches leave
this recorder disabled. The capture begins when the RTP sender is created,
including its initial priming period.

Records contain metadata only. A bounded queue uses `try_send`; a background
thread writes and flushes the CSV. The completion footer reports lost diagnostic
records. A nonzero loss count, missing footer, or writer warning makes the trace
incomplete. No payloads, encryption keys, or recordings are saved.

`elapsed_ns` comes from a monotonic clock. `wall_unix_ns` anchors that elapsed
time to UTC at session start, so an OS clock adjustment cannot reorder events.
Actual transmitted clock values are recorded in sync events. Timestamps mark
application processing/send completion, not NIC arrival or receiver playout.

Every row has `seq`, `rtp_ts`, and numeric values `a,b,c,d`:

| Event | a | b | c | d |
|---|---|---|---|---|
| rtp_config | render lead ms | — | — | — |
| capture_read | resampled samples appended | capture ring samples remaining | got capture data | — |
| audio_buffer | pending PCM samples after padding | capture ring samples | padded samples | packet PCM peak |
| backlog_drop | discarded PCM samples | pending samples after discard | — | — |
| capture_resume | preceding capture gap ns | pending PCM samples | — | — |
| encode_ready | encoded payload bytes | — | — | — |
| encode_empty | — | — | — | — |
| rtp_send | wire bytes | UDP call duration ns | full send succeeded | OS error code |
| control_rx | payload type | received bytes | current sender sequence | — |
| rtx_request | requested packet count, capped at 64 | current sender sequence | request header sequence | — |
| rtx_miss | stored sequence if present | 1 if slot held a different sequence | current sender sequence | — |
| rtx_rejected | requested count | current sequence | modular forward distance | — |
| rtx_data / rtx_control | wire bytes | resend call duration ns | full send succeeded | OS error code |
| rtp_sync_ntp | transmitted NTP clock | next RTP position | send succeeded | call duration ns |
| rtp_sync_ptp | transmitted wall ns | earliest RTP position | send succeeded | call duration ns |
| deadline_reset | lateness ns | pending PCM samples | — | — |

PCM sample counts include both channels: divide by two for stereo sample frames.
For retransmission requests, `seq` is the first requested sequence and `rtp_ts`
is the sender's current position; responses record the cached packet's position.
For sync records, `seq` belongs to the sync packet, not the audio sequence.

Run `python scripts/analyze-audio-trace.py PATH_TO_CSV` to generate a JSON summary
with per-second buffer/audio/send statistics and timestamped recovery events.
UDP send success proves acceptance by the local socket, not receiver delivery.
A retransmission request identifies data the receiver wants again; missing
requests do not prove loss-free playback. This recorder cannot observe the
HomePod's internal buffer occupancy, time stretching, or physical speaker output.

When a matching packet capture has been exported to `udp-packets.csv`, run
`python scripts/analyze-airplay-clocks.py SESSION_DIRECTORY` to inspect PT82/83
request/reply matching, PC response turnaround, relative request-arrival
variation, and PT84 NTP-to-RTP mapping drift. The analysis writes
`clock-analysis.json`. It assumes a single 44.1 kHz session shorter than an RTP
timestamp wrap. The PC cannot supply the receiver's reply-arrival timestamp,
so this is not a measurement of NTP RTT, selected receiver clock offset, or
speaker playout.
