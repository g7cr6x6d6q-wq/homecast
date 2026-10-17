This directory vendors `alac-encoder` 0.3.0 from the local Cargo registry.
Upstream: https://github.com/LinusU/rust-alac-encoder
The upstream MIT and Apache 2.0 licenses are included.

The local extension exposes `FormatDescription::pcm_s24be` and
`FormatDescription::alac_with_bit_depth`. These select the encoder's existing
24-bit implementation through public constructors. Its 24-bit PCM input is
big endian. The existing 16-bit constructors and encoding implementation are
unchanged.

The buffered experiment widens each captured signed 16-bit sample by shifting
it left eight bits. FFmpeg's independently decoded 16-bit output was compared
with the original samples for 480 stress frames (silence, sine, random,
extremes, impulses, ramps); all samples matched. Evidence:
`research/codec-validation/2026-10-09-044650-buffered24/` in the parent repository.
