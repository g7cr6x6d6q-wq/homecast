# Play one app

HomeCast can send a single app to the speaker and leave other PC sounds local.

## Choose an app

1. Open **Settings → Capture → One app**.
2. Select the music app or browser.
3. Click **Switch source**.
4. Connect to a speaker if you are not already casting.

Opening the picker does not change the current source. **Cancel**, or leaving Settings, keeps the previous choice.

If the app is missing, play audio in it briefly, then click **Refresh apps**. HomeCast remembers the app, not a one-time process ID.

## What the speaker hears

- **System audio** sends everything playing through the selected Windows output, including notifications.
- **One app** sends that app, including a browser's helper processes. Other apps and Windows alerts stay on the PC.
- A browser selection includes all tabs, not just one tab.
- Audio still plays on the PC. This changes what HomeCast captures, not the app's Windows output device.

If the chosen app closes, HomeCast stops capture. It does not silently switch back to system audio. Reopen the app, select it again, click **Switch source**, and reconnect.

If several copies of the same app are open, pick the instance you want. After a restart, HomeCast may ask you to choose again.

## Windows support

Single-app capture needs Windows 11, or Windows 10 build **20348** or later. On older systems HomeCast keeps **One app** unavailable and continues with system audio.
