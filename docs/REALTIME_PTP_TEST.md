# Realtime PTP diagnostic comparison

**Playback update, 2026-10-09:** the prepared PTP path connected and sent nonzero
audio, but the user heard no sound. Setup success did not establish playback.
The experiment is held aside while its timeline acceptance is investigated.
The next usable collection runs the same verified build with regular NTP timing
and bounded sender/codec diagnostics: launch with `-Mode ntp`, then record with
`scripts/record-buffered-speaker-test.ps1 -Mode ntp` after audible confirmation.
Session pointers for that mode use `research/ntp-test-current.txt`.

This is the next prepared listening comparison. The type-103 buffered TCP
experiment is retained separately but is **not ready**: Bedroom accepts pairing,
stream SETUP, TCP connection, clock exchanges and `/audioMode`, then rejects
the rate-1 `SETRATEANCHORTIME` command with HTTP/RTSP 400 and an empty body.
That rejection must not be presented as a pairing failure or an audio fix.

The smaller experiment keeps native paired type-96 UDP and the existing
44.1 kHz stereo signed 16-bit ALAC capture/encoding path. It switches from NTP
to measured receiver PTP timing and the corresponding PT=87 sync semantics:

- Bind UDP 319/320 on the Ethernet address before session SETUP.
- Follow Bedroom's announced clock using four-timestamp delay measurements;
  require at least three valid samples and an estimate under two seconds old.
- Put both network time and clock ID in the same measured receiver domain.
- Freeze the RTP/time mapping on the first sync. Later sync positions follow
  clock elapsed time instead of redefining the timeline from the send head.
- Use the reference receiver's PT=87 fields: `frame_1 - 11035` renders at
  network time and `frame_2 - frame_1` is 77175 samples. The configured render
  delay determines the first sample's scheduled lead.
- Abort the diagnostic sender explicitly if its measured clock becomes stale
  or a UDP send fails. Source changes require reconnecting the test session.

This is an opt-in hypothesis test, not proof that PTP fixes the acoustic gaps.
It changes clock protocol and its associated sync mapping together. The normal
installed `dist/HomeCast/homecast.exe` remains unchanged. Normal launches do
not enable either experiment.

## Preparation and collection

Run `scripts/probe-buffered-setup.ps1 -Mode realtime-ptp -ProbeExecutable
target/release/homecast.exe -OutputDirectory <fresh-directory>` to validate the
exact release build. This negotiates a session without sending media, checks
five seconds of clock freshness, then tears down. Its captures are setup
evidence, not listening evidence.

`scripts/launch-realtime-ptp-test.ps1 -OutputDirectory <fresh-directory>` requires
that successful build hash and saved `auto_connect=false`. It opens the app
idle with process-local diagnostic flags and bounded 600-second source/ALAC
and timing traces. It does not start playback or microphone/network recording.

When the user authorizes the listening test, disconnect iPhone AirPlay, connect
Bedroom in the prepared app, play one continuous Chrome track and confirm it
is audible. Then invoke `scripts/record-buffered-speaker-test.ps1 -Mode
realtime-ptp -OutputDirectory <fresh-directory> -Seconds 180`. This coordinates
the already verified USB microphone, Ethernet packets, and gateway/Bedroom
latency probes. Keep the exact binary snapshot and sender logs. Independently
decode the paired ALAC/source dump and align audible events with PT=87, RTP
continuity, retransmissions, clock freshness and network observations.

## References

- [Reference sender's PTP sync mapping](https://github.com/music-assistant/airplay-cli/blob/main/src/ap2_client.c)
- [Shairport Sync receiver timing math](https://github.com/mikebrady/shairport-sync/blob/master/rtp.c)
- [Buffered experiment](BUFFERED_TEST.md)

The Rust implementation is original. Clock software timestamps and an accepted
setup do not measure the HomePod's actual playout or hardware clock lock.
