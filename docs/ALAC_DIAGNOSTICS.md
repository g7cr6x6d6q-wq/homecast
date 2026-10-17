# Independent live ALAC validation

Set `AIRPLAY_CODEC_DIAGNOSTICS_DIR` when launching HomeCast. Set
`AIRPLAY_CODEC_DIAGNOSTICS_SECONDS` for a 5–600-second window (default 180).
The normal live ALAC path records paired 44.1 kHz stereo i16 encoder input and
actual encoded payload immediately before RTP encryption. This saves audio;
it does not save encryption keys. Ordinary launches leave this disabled.

A bounded 128-frame queue uses `try_send`; the audio thread never writes files
or waits for queue space. A worker writes `codec-*.bin`. The completion footer
reports saved and dropped frames. A missing footer or nonzero drop count makes
the full-session comparison incomplete. Known-good tone and LPCM branches are
not recorded by this live hook.

Run `python scripts/validate-alac-dump.py PATH_TO_DUMP`. It packages the exact
captured payloads as CAF using their ALAC cookie, runs FFmpeg's independent
decoder, and compares the resulting s16le bytes with encoder input. It reports
sample/byte counts, mismatches, hashes, and packet sequence/timestamp continuity.
An exact result establishes lossless encoding for the captured input/output;
it does not establish correct source/resampling, encryption, delivery, HomePod
decoder behavior, or playout timing.

`cargo run -p airplay-sender-core --example codec_roundtrip_probe -- OUTPUT_DIR`
creates 480 synthetic encoder pairs to exercise silence, independent stereo
tones, pseudorandom noise, integer extrema, impulses at packet boundaries,
and ramps. This validates the harness before collecting live samples.

## Dump format, little endian

- Header: `HCALAC01`, u32 cookie byte count, cookie bytes (24-byte ALAC config).
- Frame: u8 `1`, u16 sequence, u32 RTP timestamp, u64 anchored wall Unix ns,
  u32 interleaved PCM sample count, u32 encoded byte count, i16 PCM values,
  encoded bytes.
- Footer: u8 `255`, u64 saved frame count, u64 dropped frame count.

Wall time is anchored to the recorder's monotonic start. It measures encoding,
not speaker output. The CAF wrapper uses a variable packet-size table and
352 frames per packet; no audio re-encoding is performed before decoding.

Primary container references:
- https://github.com/FFmpeg/FFmpeg/blob/master/libavformat/cafdec.c
- https://github.com/FFmpeg/FFmpeg/blob/master/libavformat/cafenc.c
