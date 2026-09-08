# Xbox / AirServer setup

HomeCast streams **PC system audio** to AirServer on Xbox (or Windows) using the
iPhone-style **FairPlay classic RAOP** path — no VB-CABLE required.

## Requirements

1. AirServer running on the Xbox (or PC), same LAN as the Windows PC.
2. `fairplay_sap.exe` next to `homecast.exe` (release build / package script copies it).
3. HomeCast **Receiver mode = Auto** (default) or **AirServer / Xbox**.  
   Do **not** use **Legacy ladder** for daily use (it was a debug multi-path trial).

## Connect

1. Launch HomeCast → Refresh if needed.
2. Select the Xbox row (kind **AirServer**, path **FairPlay**, port **5000** preferred).
3. **Connect** → play audio on the PC default speakers/headphones.

You should see status **Connected** with a short path like `FairPlay RAOP · ~125 pkt/s`.

## What success looks like in the log

```
Connect attempt 1/1: AirServer FairPlay SAP + classic RAOP (iPhone path)
FairPlay SAP complete
ANNOUNCE response: 200 OK
RECORD successful
Connected using: AirServer FairPlay SAP + classic RAOP (iPhone path)
FairPlay path accepted (no control-UDP probe …)
RTSP OPTIONS keepalive ok
```

**No** `AirServer probe failed` / `trying next connect path` after audio starts.

## Latency

Xbox delay is dominated by classic **PT=84 sync lag** (how far ahead of “now” we
tell AirServer to play). Old builds fixed this at the iPhone value **77175 samples
≈ 1.75 s**, which felt like multi-second lag once AirServer’s own buffer stacked
on top.

HomeCast **Latency** profiles now set that lag:

| Profile | PT=84 lag | Rough end-to-end feel |
|---------|-----------|------------------------|
| **Low** | 11025 (~0.25 s) | Snappiest; may glitch on busy Wi‑Fi |
| **Normal** | 22050 (~0.50 s) | Recommended daily Xbox default |
| **Stable** | 44100 (~1.0 s) | Extra headroom if you hear dropouts |

Changes apply on the **next Connect** (Disconnect → Connect). Log line:

```
Classic/FairPlay playout lag: 22050 samples (~500 ms)
```

Lab override (advanced): `$env:AIRPLAY_SYNC_LATENCY = "11025"` before launch
(HomeCast clears this on Connect so the UI profile wins for product use — set
the Latency buttons instead).

## Stability

- OPTIONS keepalive every 2 s keeps classic RAOP sessions alive.
- **Auto-reconnect if session drops** (settings, default on) retries up to 5 times
  when keepalive fails or RTP stalls.
- After Xbox **controller headset unplug**, the OS may mute TV speakers while
  keeping AirPlay connected — open the AirServer app or Disconnect → Connect.
  (A periodic volume re-SET was removed; it caused ~30 s audio glitches.)
- After sleep/resume: Disconnect → Connect if auto-reconnect does not recover.

## Now playing + media buttons

- HomeCast polls Windows SMTC (same source as the taskbar media flyout) for
  title / artist / album art.
- Thumbnails are converted to **JPEG ~500×500** (PNG/WebP from browsers work).
- **HomeCast UI** has ⏮ ⏯ ⏭ buttons that control the PC player (SMTC + media keys).

### Why Xbox on-screen play/pause/next often do nothing

Packet captures of classic FairPlay RAOP → AirServer Xbox show:

- HomeCast advertises reverse DACP (`iTunes_Ctrl_<Active-Remote>` on `_dacp._tcp`).
- **Xbox never opens a TCP connection back to the PC** when those buttons are pressed.
- The RTSP session only carries responses to our keepalives / metadata — no reverse
  `SET_PARAMETER rate` or DACP `GET /ctrl-int/1/playpause`.

So those Xbox UI buttons are **not wired by AirServer for this sender path**
(unlike a real iPhone AirPlay 2 session). Use the **Media (PC player)** controls
in HomeCast, or the media keys / player UI on the PC.

DACP reverse control is still advertised for receivers that do implement it.

## Packaging

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

Produces `dist\HomeCast\` with `homecast.exe`, `fairplay_sap.exe`, and licenses.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| `fairplay_sap.exe not found` | Rebuild, or copy helper next to the exe |
| Audio ~6 s then silence (old builds) | Update; use Auto, not Legacy ladder |
| AirServer crashes | ALAC must be 352 samples/frame (product path already is) |
| Wrong device selected | List shows kind + IP; pick AirServer :5000 |
| No devices | Same LAN; disable AP isolation; allow mDNS |

See also [SETUP.md](./SETUP.md) and [LATENCY_TUNING.md](./LATENCY_TUNING.md).
