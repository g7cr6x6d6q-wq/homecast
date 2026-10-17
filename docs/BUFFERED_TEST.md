# Buffered TCP/PTP diagnostic test

This is an opt-in experiment, not the normal HomeCast transport. Set
`AIRPLAY_BUFFERED_TEST=1` only in the isolated test process. It requires the
native paired HomePod ALAC path. The normal launch continues using its existing
UDP/NTP implementation. The test app does not register itself in the normal
Start Menu or Desktop shortcuts.

Current status: **not ready for a listening test**. Bedroom still rejects the
rate-1 playback anchor. The next prepared comparison is described in
[REALTIME_PTP_TEST.md](REALTIME_PTP_TEST.md). The launch script requires a
successful setup probe for the exact executable hash.

## What this comparison tests

The confirmed smooth iPhone capture used bulk TCP and PTP. Its observed media
frames have a four-byte inclusive length prefix; the exact negotiated mode and
codec remain unknown. This experiment uses conventional type-103 buffered
audio, **not a reproduction of that undocumented iPhone framing**. A smooth
result would support the transport/clock/buffering hypothesis. It would not
identify which of those three changes fixed playback.

The live capture and resampler still produce 44.1 kHz stereo signed 16-bit
samples. Bedroom advertises 24-bit buffered ALAC. The experiment widens each
sample to signed 24-bit PCM without changing its amplitude, then uses the
encoder's existing 24-bit implementation. An independent FFmpeg round trip
matched all samples across 480 stress frames. This verifies the codec, not
HomePod playback.

Session SETUP starts an actual PTP clock on the reachable Ethernet address.
The receiver's `skipRecord` response is honored; otherwise RECORD precedes
stream SETUP. Realtime latency bounds are omitted for type 103. SETPEERS
supplies receiver and sender IP addresses. The receiver must exchange delay
probes and accept SETRATEANCHORTIME before capture starts. One encoded silent
frame primes the media path. That frame's RTP timestamp is scheduled about
two seconds ahead of the anchor request. Capture initialization
and TCP connection time reduce the actual initial headroom; the logged anchor
and first TCP packet allow it to be measured. Protocol acceptance is not proof
of audible playback.

TCP frames have a two-byte big-endian inclusive length, 12-byte media header,
encrypted ALAC, a 16-byte authentication tag and an eight-byte counter nonce.
The header carries a 23-bit sequence and a format word. The ALAC 44.1 kHz/24-bit
format word is inferred from the reference receiver's enum; it still requires
HomePod validation. Nonce counters do not wrap with the packet sequence. A separate writer
retains partially written frames and retries socket timeouts. The real-time
thread uses a bounded 512-frame queue (about four seconds). Queue exhaustion or
a broken socket aborts the sender with an explicit log instead of dropping a
frame or falling back to UDP. Capture-source changes require a full reconnect
to preserve nonce and anchor consistency. Do not change tracks, source, or
latency settings during a listening test.

With `AIRPLAY_PTP_FOLLOW=1`, the experiment follows Bedroom's announced clock
using Sync/Follow_Up and four-timestamp delay measurements. Delay_Resp's
correction field is added, consistent with the captured Apple packets. At least
three valid measurements and a fresh clock estimate are required. The anchor
uses the followed clock's identity and time domain. Session SETUP is refreshed
with the receiver's returned clock identity before stream SETUP. The alternate master mode
emits Sync/Follow_Up and Announce. Both modes answer delay probes and unicast
negotiation and emit Apple clock TLVs. Software
timestamps are used. Clock probes demonstrate exchanges, not hardware-level
accuracy or a measured receiver servo lock.

## Collection

`scripts/launch-buffered-test.ps1 -OutputDirectory <fresh-session-directory>`
launches the release build with trace/codec directories and a 600-second maximum
diagnostic duration. It uses the existing `target/release/homecast.exe` private
network firewall allowance, keeps a hashed executable snapshot, and leaves the
normal `dist/HomeCast/homecast.exe` in place. The test flag belongs only to the
launched process. Keep the USB microphone beside Bedroom.
Stop iPhone AirPlay, connect Bedroom in the test app, and play the same continuous
track in Chrome. Confirm audible music before beginning the three-minute
microphone/packet/probe run. `scripts/record-buffered-speaker-test.ps1` collects
the existing USB mic, Ethernet packet capture and gateway/Bedroom probes.
Packet capture must include TCP media and UDP 319/320. Save the app log and
actual binary hash in the session folder. Capture setup checks go in a separate
folder and are not playback evidence.

Before interpreting a run, verify type-103 acceptance, delay exchanges, accepted
rate-1 anchor, successful TCP data connection and a progressing sender. Verify
the mic contains music. Retain the user listening report; quiet music is not
automatically a dropout. Use TCP reassembly to inspect frame continuity and
timing; sender counters and PC captures alone do not prove uninterrupted sound
at the speaker. Restore normal playback by closing the test app and launching
the regular HomeCast executable (the flag is process-local).

## Primary references

- [airplay-cli design: buffered audio and PTP](https://github.com/music-assistant/airplay-cli/blob/main/DESIGN.md)
- [airplay-cli protocol implementation](https://github.com/music-assistant/airplay-cli/blob/main/src/ap2_client.c)
- [airplay-cli PTP implementation](https://github.com/music-assistant/airplay-cli/blob/main/src/ap2_ptp.c)
- [Shairport Sync buffered receiver](https://github.com/mikebrady/shairport-sync/blob/master/ap2_buffered_audio_processor.c)

These were studied for wire formats; the test implementation is new Rust code.
