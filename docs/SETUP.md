# Setup & Installation Guide

## Prerequisites

- Windows 10 or 11 (64-bit)
- Rust toolchain (stable, MSVC) — https://rustup.rs
- Git
- A good 5 GHz Wi-Fi connection or wired Ethernet on the PC (recommended)

## Audio capture (no virtual cable)

System audio is captured with **WASAPI loopback** on your default Speakers/Headphones.
You do **not** need VB-CABLE or any other virtual driver.

1. Play music or video normally through Speakers/Headphones.
2. Run the capture example (see below) — samples should count up.
3. If nothing is captured: ensure something is actually playing, and that exclusive
   mode is disabled on the playback device (Sound → Properties → Advanced).

Full policy: [AUDIO_CAPTURE.md](./AUDIO_CAPTURE.md).

## Building from the directory containing your clone

```powershell
cd homecast
cargo check
```

### Verify capture (no HomePod needed)

```powershell
cargo run -p airplay-windows-capture --example minimal_streamer --release
```

Optional: pick a device by index or name (`-- 0` or `-- Speakers`).

### HomeCast (daily use)

```powershell
cargo run -p homecast --release
```

- **HomePod:** Receiver mode **Auto** or **HomePod** → Connect → play PC audio.  
  Optional: Settings → **Speaker password** if Home requires a password.
- **Xbox AirServer:** Receiver mode **Auto** or **AirServer / Xbox** → select the Xbox → Connect.  
  Details: [AIRSERVER.md](./AIRSERVER.md).
- **This PC as a speaker:** Settings → Advertise as AirPlay speaker. PIN 3939.  
  Another PC running HomeCast, or an iPhone, can send here.
- Requires `fairplay_sap.exe` next to `homecast.exe` for AirServer (build copies it when present).
- Logs: `%AppData%\HomeCast\HomeCast\config\logs\homecast.log`

### Package for another PC / permanent install location

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

Copy `dist\HomeCast\` anywhere and run `homecast.exe`. The package script also adds a **Start Menu** shortcut. Optional: **Start with Windows** or **Start Menu shortcut** in Settings.

### CLI session tests

```powershell
# HomePod AP2
cargo run -p airplay-sender-core --example homepod_test --release

# Xbox / AirServer FairPlay (lab)
cargo run -p airplay-sender-core --example airserver_fairplay_test --release
```

Optional PIN when the speaker requires a password:

```powershell
$env:AIRPLAY_PIN = "your-password"
```

## Troubleshooting

| Symptom | What to try |
|---------|-------------|
| HomePod not appearing | Same Wi-Fi; Home app → Speakers & TV access (try “Anyone on the Same Network”) |
| Xbox not appearing / wrong kind | Same LAN; AirServer running; pick the **AirServer** / port 5000 entry |
| `fairplay_sap.exe not found` | Copy helper next to `homecast.exe` or rebuild so `build.rs` can find it |
| `/pair-setup` timeout or 401 | Access control; set **Speaker password** in Settings (or `$env:AIRPLAY_PIN` for CLI) |
| No log when launched from Explorer | `%AppData%\HomeCast\HomeCast\config\logs\homecast.log` |
| Session dies after ~10–30 s | HomePod needs `/feedback` keepalive (built-in); AirServer uses OPTIONS keepalive |
| Audio for ~6 s then silence, blue art stays | Fixed: do not use **Legacy ladder** for Xbox (use **Auto** or **AirServer / Xbox**). Old builds killed FairPlay when `ctrl_udp_rx=0` and fell through to silent HAP |
| Pops / glitches | Sender jitter — see `research/JITTER.md` |
| No local audio captured | Play through the selected render device; disable exclusive mode |
| AirServer crashes | Ensure ALAC is 352 samples/frame (not ffmpeg 4096-frame assets) |

## Implementation order

See `research/plan.md` and `research/IMPLEMENTATION_PROGRESS.md`.
