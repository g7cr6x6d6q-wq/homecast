# HomeCast

Play audio from your Windows PC on a HomePod, Apple TV, or Xbox with AirServer. Send everything you hear, or just one app. You can also use the PC as an AirPlay speaker for an iPhone or another computer.

**[Download HomeCast for Windows](https://github.com/g7cr6x6d6q-wq/homecast/releases/latest/download/HomeCast-windows.zip)** · [Latest release](https://github.com/g7cr6x6d6q-wq/homecast/releases/latest) · [Build from source](#build-from-source)

Windows 10 or 11, 64-bit. No virtual audio cable required.

## See it in action

Compact player, with now playing, volume, and nearby speakers:

![HomeCast compact player connected to a HomePod](docs/images/player.png)

Split view keeps the player and speaker list side by side:

![HomeCast split view with player and speaker list](docs/images/split.png)

Settings cover layout, capture, latency, and using this PC as a speaker:

![HomeCast Settings for layout, speakers, and capture](docs/images/settings-speakers.png)

![HomeCast Settings for latency, receiver mode, and AirPlay receive](docs/images/settings-receive.png)

## Play audio on a speaker

1. Download the ZIP, extract the whole folder, and run **homecast.exe**. Keep **fairplay_sap.exe** in the same folder if you want Xbox playback.
2. Put the PC and speaker on the same local network. On Xbox, open AirServer first.
3. Choose a speaker and click **Connect to speaker**. Then play something on the PC.

HomeCast starts with **system audio**, so music, video, and notifications all go to the speaker. Sound still plays on the PC too.

To send only one app, open **Settings → Capture → One app**, pick the music app or browser, then click **Switch source**. A browser selection includes every tab. Single-app capture needs Windows 11, or Windows 10 build 20348 or later.

The bar at the bottom shows the live room and source. Click another speaker to preview it, then **Switch to** that room when you want to move playback.

## Use this PC as a speaker

Open **Settings → Receive** and turn on **Advertise as AirPlay speaker**. On an iPhone, open Control Center, tap AirPlay, and choose this PC. If a pairing PIN is requested, enter **3939**. Turn advertising off when you no longer want the PC to appear on the network.

## Everyday settings

| I want to… | Where to go |
| --- | --- |
| Favorite a speaker or give it a nickname | **Settings → Speakers** |
| Reduce delay, or smooth out dropouts | **Settings → Playback**. Start with **Normal**. Try **Low** for less delay, or **Stable** if Wi-Fi is unreliable, then reconnect. |
| Use a compact window or a side-by-side layout | **Settings → Layout** |
| Change the theme, or keep casting with the window closed | **Settings → Appearance** |
| Reconnect to the last speaker when HomeCast opens | **Settings → General** |

**Keyboard shortcuts:** **Ctrl + comma** opens Settings, **Esc** goes back, **↑** and **↓** choose a speaker, and **Enter** connects.

## Troubleshooting

- **Speaker missing?** Confirm both devices are on the same network, then refresh the list. Guest Wi-Fi and VPNs often block discovery.
- **HomePod asks for a password?** Enter it in **Settings → Speaker password**. The incoming pairing PIN is separate.
- **Xbox not listed?** Open AirServer on the Xbox and keep `fairplay_sap.exe` next to `homecast.exe`. [Xbox setup](docs/AIRSERVER.md)
- **Can't find an app?** Play audio in it briefly, then click **Refresh apps**. [Single-app capture](docs/APPLICATION_AUDIO.md)
- **Need a log?** HomeCast writes `%AppData%\HomeCast\HomeCast\config\logs\homecast.log`. Review it before sharing; it can include device names and network addresses.

## Build from source

Install Git, stable Rust for Windows MSVC, and the Visual Studio C++ build tools. Then run:

```powershell
git clone https://github.com/g7cr6x6d6q-wq/homecast.git
cd homecast
cargo run --locked --release -p homecast
```

Run tests with `cargo test --locked --workspace`. See the [setup guide](docs/SETUP.md) for packaging and the [contributing guide](CONTRIBUTING.md) for development notes.

## Credits and license

HomeCast builds on [airplay2-rs](https://github.com/lmcgartland/airplay2-rs) and AirSend. HomeCast uses [GPL-2.0-only](LICENSE). The [AirServer helper](native/fairplay-sap/README.md) uses LGPL-3.0-or-later.
