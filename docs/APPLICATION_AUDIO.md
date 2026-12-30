# Cast one app's audio

In HomeCast, open **Settings → Capture → One app**, select your music app or browser, and click **Switch source**. Connect to a speaker if you aren't already casting. Opening the picker leaves the current source running. **Cancel** or leaving Settings discards a pending selection.

If the app isn't listed, open it and play audio briefly, then choose **Refresh apps**. Paused apps with an existing Windows audio session are also listed. The chosen executable is remembered across HomeCast restarts; a process ID is never saved.

## What gets sent

- **System audio** sends the mix playing through the selected Windows output.
- **One app** sends that application's process tree, including audio from browser helper processes. It excludes unrelated applications and Windows system alerts. A browser selection includes its tabs, not just one tab.
- Audio continues playing locally on the PC. This feature changes the capture source, not the app's Windows output routing.
- If the app closes or capture fails, HomeCast stops capture. It never silently falls back to the full system mix. Reopen the app, select its new instance in Capture, click **Switch source**, and reconnect.
- If several independent copies of the executable are running, select the intended process in the picker. After a restart, an ambiguous selection requires choosing an instance again.
- Playback controls and artwork use only an identifiable Windows media session for the selected application. Unsupported controls stay disabled, and app mode never sends global media-key fallbacks to an unrelated application. Reverse AirServer DACP control remains available in system-audio mode.

## Windows support

The process-loopback API requires Windows build **20348 or later**, including Windows 11. HomeCast checks the actual OS build and disables the One app choice on unsupported systems. See Microsoft's [application-loopback sample](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/).

## Implementation and verification

`airplay-windows-capture::applications` discovers audio sessions across active render devices, maps browser helpers to their same-executable root, validates process identity against its full executable path, and activates `VAD\\Process_Loopback` with `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`. An open process handle prevents reuse of the selected PID during capture.

The existing sample conversion, packet draining and sender path remain in use. The process source delivers 44.1 kHz stereo PCM16 with Windows conversion enabled. Capture startup now returns an initialization failure directly instead of returning an empty ring and claiming success.

The activation callback and capture worker run in the same multithreaded COM apartment. The activation BLOB borrows stack-owned parameters; its `PROPVARIANT` is wrapped in `ManuallyDrop` because the Windows Rust binding would otherwise free that borrowed memory. Callback results cross only between threads in the same apartment, with no unsupported IAudioClient proxy marshalling.

Run the controlled local integration check with:

```powershell
cargo run -p airplay-windows-capture --example app_isolation_probe
```

This plays quiet tones in two independent test processes. It verifies silence while the selected process is idle, captures a 440 Hz tone from a child created after capture starts, checks that an unrelated 880 Hz tone is present in the system baseline but excluded from isolated capture, and checks that root-process exit marks capture unhealthy. It does not connect to an AirPlay receiver.
