# HomeCast

Play audio from your Windows PC on a HomePod or an Xbox running AirServer. Send a single app or everything you hear. You can also use your PC as an AirPlay speaker for an iPhone or another PC.

**[Download HomeCast for Windows](https://github.com/g7cr6x6d6q-wq/homecast/releases/latest/download/HomeCast-windows.zip)** · [Release notes](https://github.com/g7cr6x6d6q-wq/homecast/releases/latest) · [Build from source](#build-from-source)

Windows 10 or 11, 64-bit. No virtual audio driver required. Single-app capture requires Windows 11 or Windows build 20348 or later.

## Play audio on a speaker

1. Extract the entire ZIP. Open the **HomeCast** folder and run **homecast.exe**. Keep **fairplay_sap.exe** beside it for Xbox playback.
2. Connect your PC and speaker to the same local network. For Xbox, open AirServer first.
3. Choose a speaker and click **Connect to speaker**. Play something on your PC.

By default, HomeCast sends all system audio, including notifications. Sound also plays on the PC. To keep notifications private, open **Settings → Capture → One app**, choose your music app or browser, then click **Switch source**. Browser capture includes all tabs.

The bottom of the player shows where your audio is going. Selecting another room lets you preview the choice. Click **Switch to** to move playback.

## Use your PC as a speaker

Open **Settings → Receive** and turn on **Advertise as AirPlay speaker**. On your iPhone, open Control Center, tap AirPlay and choose the PC's speaker name. If prompted for a pairing PIN, enter **3939**. Turn advertising off when you no longer want the PC to appear on the network.

## Make it yours

| I want to… | Where to go |
| --- | --- |
| Pin a favorite or give a speaker a nickname | **Settings → Speakers**. HomeCast remembers volume and latency for each room. |
| Reduce delay or smooth out dropouts | **Settings → Playback**. Start with Normal. Try Low for less delay or Stable for unreliable Wi-Fi, then reconnect. |
| Pick a compact or side-by-side player | **Settings → Layout** |
| Change theme or keep casting with the window closed | **Settings → Appearance**. Enable **Close to tray** and click the tray icon to return. |
| Choose what happens at launch | **Settings → General**. Auto-connect uses the last connected speaker. Auto-reconnect retries a lost connection. |

**Keyboard shortcuts** — Press **Ctrl + comma** for Settings and **Esc** to go back. Use **↑** and **↓** to select a speaker and **Enter** to connect.

## Troubleshooting

- **Speaker missing?** Check that both devices are on the same network, then refresh the speaker list. Guest networks and VPNs can prevent discovery.
- **HomePod asks for a password?** Enter the AirPlay password in **Settings → Speaker password**. Windows protects it for your account. The incoming pairing PIN is separate.
- **Can't find an app?** Play audio in it briefly, then click **Refresh apps**. [More about single-app capture](docs/APPLICATION_AUDIO.md)
- **Need help?** Open **Settings → Advanced → Preview diagnostics**. Review the summary before sharing it. Raw logs can contain device names and network addresses.

[AirServer setup](docs/AIRSERVER.md) · [Latency guide](docs/LATENCY_TUNING.md) · [Connection recovery](docs/CONNECTION_RECOVERY.md)

## Build from source

Install Git, stable Rust for Windows MSVC and the Visual Studio C++ build tools. From PowerShell, run the following commands.

```powershell
git clone https://github.com/g7cr6x6d6q-wq/homecast.git
cd homecast
cargo run --locked --release -p homecast
```

Run the tests with `cargo test --locked --workspace`. See the [setup guide](docs/SETUP.md) and [contributing guide](CONTRIBUTING.md) for development details.

## Credits and license

HomeCast builds on [airplay2-rs](https://github.com/lmcgartland/airplay2-rs) and AirSend. HomeCast uses [GPL-2.0-only](LICENSE). The [AirServer helper](native/fairplay-sap/README.md) uses LGPL-3.0-or-later.
