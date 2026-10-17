# airplay-sender

**HomeCast** — Windows app that sends PC system audio to HomePod / Xbox AirServer, and can advertise this PC as an AirPlay speaker.

- System audio via **native WASAPI loopback** (default Speakers/Headphones — no virtual cable)
- Lossless ALAC 44.1 kHz; HomePod uses ChaCha RTP, Xbox uses FairPlay AES-CBC
- HAP pair (PIN 3939) or optional HomePod access password in Settings
- Incoming AirPlay (iPhone / another HomeCast PC) with RTP/NTP play clock for lyric sync

Built on patterns from [airplay2-rs](https://github.com/lmcgartland/airplay2-rs) and [AirSend](https://github.com/Pabldi08/AirSend).

## Status

| Path | Status |
|------|--------|
| **This PC → HomePod Mini** (HAP + ChaCha) | Working |
| **This PC → Xbox AirServer** (FairPlay RAOP) | Working |
| **iPhone / other PC → this PC** (inbound speaker) | Working (ALAC / AAC-LC; AAC-ELD best-effort) |

## Quick Start

```powershell
cd C:\Users\av143\Grok\airplay-sender
cargo run -p homecast --release
```

Or package a folder + Start Menu shortcut:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
# → dist\HomeCast\homecast.exe + fairplay_sap.exe
```

### Send to HomePod
Home app → Speakers & TV → Anyone on the Same Network. Password **off**, or set the password under HomeCast **Settings → Speaker password**. Receiver mode **Auto** or **HomePod** → Connect.

### Send to Xbox / AirServer
1. AirServer on the Xbox, same LAN.
2. `fairplay_sap.exe` next to `homecast.exe` (release build / package script copies it).
3. Receiver mode **Auto** or **AirServer / Xbox** (not Legacy ladder).
4. Connect → play PC audio.

### Receive on this PC
Settings → **Advertise as AirPlay speaker**. PIN **3939** if asked.  
Another PC: run HomeCast there and pick this name (this copy will not send to itself).  
iPhone: Control Center → AirPlay → this name. Incoming audio follows the sender clock so Apple Music lyrics line up.

### Settings worth knowing
| Setting | Where |
|---------|--------|
| What you hear (capture device) | Settings → Capture — live switch while connected |
| Cast one application | Settings → Capture → One app — isolates an app and its children; [guide](docs/APPLICATION_AUDIO.md) |
| Player layout | Settings → Layout — Compact player or Split view; saved across launches |
| Speaker password | Settings → Speaker password |
| Latency Low / Normal / Stable | Send to HomePod/Xbox only (next Connect) |
| Start with Windows / Start Menu shortcut | Settings → General |
| Logs | `%AppData%\HomeCast\HomeCast\config\logs\homecast.log` |
| Settings file | `%AppData%\HomeCast\HomeCast\config\settings.json` |

HomeCast does **not** mute PC speakers while sending (loopback needs that mix). Use headphones or turn the amp down.

## Docs

- [docs/SETUP.md](docs/SETUP.md)
- [docs/AIRSERVER.md](docs/AIRSERVER.md) — Xbox / AirServer
- [docs/LATENCY_TUNING.md](docs/LATENCY_TUNING.md)
- [docs/AUDIO_CAPTURE.md](docs/AUDIO_CAPTURE.md)

## License

GPL-2.0-only (compatible with upstream airplay2-rs crates). `fairplay_sap.exe` is LGPL-3.0-or-later.
