# iPhone USB capture with the Bedroom microphone

The isolated Python environment is `research/tools/iphone-capture-venv`.
It contains pymobiledevice3 11.26.0 and its dependencies; the installed package
list is saved in `research/tools/iphone-capture-requirements.txt`. Apple Mobile
Device Service must be running and the connected iPhone must trust the PC.
No jailbreak, VPN, developer image, or phone application was needed for the
successful setup checks on the connected iPhone (iOS 27.0).

Start the actual observation only after the user confirms iPhone AirPlay is
playing on Bedroom, with HomeCast closed and the USB mic beside the speaker:

```powershell
& scripts/record-iphone-speaker-test.ps1 -OutputDirectory research/iphone-captures/NEW_SESSION -Seconds 180
```

The runner refuses to start while HomeCast is running. It starts a bounded
phone-side USB packet capture, waits for the packet service, then starts the
stereo USB microphone and the same gateway/Bedroom latency probes used in
earlier comparisons. Packet collection continues for ten seconds longer than
the requested microphone duration. Source isolation is checked again at the
end; a restarted HomeCast marks the session for source verification. Only the
runner's own workers are stopped on failure. No Wi-Fi route or settings change
is needed for this method.

Outputs:

- `iphone.pcapng`: mirrored phone packets, readable by Wireshark/TShark.
- `iphone-packet-index.csv`: packet numbers, original phone timestamps, PC
  receipt timestamps (wall/monotonic), interface name/unit, direction, and
  originating process metadata. No payloads are printed to logs.
- `iphone-capture.json`: device/version, start/end times, counts, filtering,
  and phone-clock queries bracketed by PC timestamps before/after capture.
- `speaker.wav`, `recording.json`: original microphone audio and launch times.
- `network-latency.csv`: identical gateway/Bedroom probes with PC UTC timestamps.
- `iphone-session.json`: collection results and source-isolation checks.

The runner saves local-network traffic across all phone interfaces. It retains
private/local IPv4, private/link-local IPv6, IPv6 peers sharing a /64,
multicast, and non-IP control packets. Unrelated internet flows are counted
and excluded from the saved file. This filtering assumes Bedroom is on the
current local network; it is not a universal filter for globally routed peers.
Verify actual Bedroom control/audio flows after playback starts. The underlying
pcapd stream does not expose a capture-loss counter here, so successful
collection cannot certify zero phone-side capture loss.

The wrapper explicitly sets each PCAP timestamp from the phone's packet
seconds/microseconds. The installed library otherwise falls back to PC write
time. It also corrects the synthetic Ethernet type when a raw IPv6 packet was
given an IPv4 type by the library. The packet index preserves interface unit
metadata that is not present in the library's default PCAP interface block.

Setup clock queries measured the PC about 1.1 seconds ahead of the phone.
Use each recording's fresh before/after clock samples when correlating phone
packet time with microphone/PC time. A phone clock query has finite precision
and unknown service delay; PC receipt times also include USB buffering.
Microphone launch precedes device initialization. These timestamps are not
exact acoustic playout timing; use listening markers/source correlation where
available. Capture is at the phone's network stack, not the Wi-Fi radio or
HomePod decoder/buffer. Encrypted AirPlay payloads may prevent audio decoding,
but transport/timing/control behavior can still be inspected.

Successful staging checks are under `research/iphone-captures/setup-*20261008`.
They are setup checks without a user-confirmed AirPlay playback result.

For the live USB comparison, arm the phone capture **before** the user starts
AirPlay so the capture includes connection/setup traffic. The prepared session
directory is recorded in `research/iphone-capture-ready.json`:

```powershell
& research/tools/iphone-capture-venv/Scripts/python.exe -u scripts/capture-iphone-packets.py SESSION_DIRECTORY --seconds 600 --local-only --stop-file SESSION_DIRECTORY/stop-requested
```

After playback is confirmed, run `record-speaker-test.ps1` (180 seconds,
`-Channels 2`) and `probe-network-latency.ps1` (180 seconds) concurrently in
that same directory. Record source confirmation and collection launch times.
When they finish, create `SESSION_DIRECTORY/stop-requested` to flush/close the
phone capture gracefully and verify `iphone-capture.json` reports complete
with `end_reason: requested_stop`. The ten-minute limit remains a fallback.
Do not run `record-iphone-speaker-test.ps1` against an already armed session:
that runner creates its own packet capture and expects a fresh directory.

Primary references:
- https://doronz88.github.io/pymobiledevice3/api/capture/
- https://github.com/doronz88/pymobiledevice3
- https://developer.apple.com/documentation/network/recording-a-packet-trace
