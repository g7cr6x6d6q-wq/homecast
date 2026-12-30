# Setup

HomeCast runs on 64-bit Windows 10 or 11. For everyday use, download the latest ZIP. Build from source only if you want to change the app.

## Download and run

1. Get [HomeCast-windows.zip](https://github.com/g7cr6x6d6q-wq/homecast/releases/latest/download/HomeCast-windows.zip).
2. Extract the whole ZIP. Do not run the EXE from inside the archive.
3. Open the **HomeCast** folder and run **homecast.exe**.
4. Keep **fairplay_sap.exe** next to it if you want to play to Xbox with AirServer.

The PC and speaker need to be on the same local network. A wired connection or strong 5 GHz Wi-Fi is best.

## Capture

HomeCast records the audio Windows is already playing. You do not need VB-CABLE or another virtual driver.

- **System audio** sends everything playing through the selected output, including notifications.
- **One app** sends a single music app or browser. See [single-app capture](APPLICATION_AUDIO.md).

If nothing is captured, play audio through Speakers or Headphones and turn off exclusive mode on that device in Windows sound settings.

## Build from source

Install:

- [Git](https://git-scm.com/)
- [Rust](https://rustup.rs) with the stable MSVC toolchain
- Visual Studio Build Tools with the C++ workload

Then:

```powershell
git clone https://github.com/g7cr6x6d6q-wq/homecast.git
cd homecast
cargo run --locked --release -p homecast
```

To make a folder you can copy to another PC:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

That writes `dist\HomeCast\` with `homecast.exe`, `fairplay_sap.exe`, licenses, and a short README.

## Where files live

| What | Location |
| --- | --- |
| Settings | `%AppData%\HomeCast\HomeCast\config\settings.json` |
| Logs | `%AppData%\HomeCast\HomeCast\config\logs\homecast.log` |

## If something goes wrong

| Problem | What to try |
| --- | --- |
| HomePod missing | Same Wi-Fi; in the Home app, allow speakers for anyone on the same network |
| Xbox missing | Same network; AirServer open; pick the AirServer entry |
| `fairplay_sap.exe not found` | Put the helper next to `homecast.exe` |
| HomePod asks for a password | Enter it in **Settings → Speaker password** |
| Dropouts | Switch **Settings → Playback** to **Stable**, then reconnect |
| No captured audio | Play through the selected output; disable exclusive mode |
