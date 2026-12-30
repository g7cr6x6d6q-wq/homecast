# Xbox and AirServer

HomeCast can play PC audio on an Xbox that is running AirServer.

## Before you connect

1. Install and open **AirServer** on the Xbox.
2. Put the Xbox and the Windows PC on the same local network.
3. Keep **fairplay_sap.exe** in the same folder as **homecast.exe**. The release ZIP already includes it.

Leave **Settings → Playback → Receiver mode** on **Auto** unless you are troubleshooting. **Auto** picks the right connection type for each speaker.

## Connect

1. Open HomeCast and refresh the speaker list if needed.
2. Choose the Xbox entry. It usually appears as **AirServer**.
3. Click **Connect to speaker**, then play audio on the PC.

You should see **Connected** on that speaker. Use the play, pause, and skip buttons in HomeCast to control the PC player. AirServer on Xbox often does not pass those buttons back from the TV screen.

## Latency

Xbox playback usually has more delay than a HomePod. Use **Settings → Playback**:

| Choice | When to use it |
| --- | --- |
| **Low** | Strong network, and you want the smallest delay |
| **Normal** | Everyday listening |
| **Stable** | Dropouts on Low or Normal |

Latency changes take effect the next time you connect.

## Troubleshooting

| Problem | What to try |
| --- | --- |
| Xbox missing | Same network; AirServer open; refresh the list |
| Helper missing | Put `fairplay_sap.exe` next to `homecast.exe` |
| Connects, then goes silent | Update HomeCast and leave Receiver mode on **Auto** |
| Audio drops after a controller headset unplug | Open AirServer again, or disconnect and reconnect in HomeCast |
| After sleep | Disconnect and connect again if auto-reconnect does not recover |
