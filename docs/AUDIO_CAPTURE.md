# Audio Capture Policy (No Virtual Cable)

## Default model: pure WASAPI endpoint loopback

This project captures system audio with **native Windows APIs only**:

1. Resolve the **default render endpoint** (Speakers / Headphones) via
   `IMMDeviceEnumerator::GetDefaultAudioEndpoint(eRender, eConsole)`.
2. Open a **shared-mode** capture stream on that device with
   `AUDCLNT_STREAMFLAGS_LOOPBACK`.
3. Pump `IAudioCaptureClient` on a dedicated thread with MMCSS **Pro Audio**.

That yields the audio-engine mix of everything playing through that output —
Spotify, browser, games, system sounds — **without** installing VB-CABLE,
VoiceMeeter, VAC, or any other kernel driver.

Official reference:
[Loopback Recording (Microsoft Learn)](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)

## Why we do not recommend VB-CABLE

| Approach | Install? | Hears system mix while speakers work? | Notes |
|----------|----------|----------------------------------------|--------|
| **WASAPI endpoint loopback** (our default) | No | Yes | Same path as AirSend, TuneBlade Direct Loopback, AirParrot-class tools |
| Process loopback (optional later) | No | Per-app | Win10 build 20348+; MS Application Loopback sample |
| VB-CABLE / VAC / VoiceMeeter | Yes (driver) | Only if apps are routed into the cable | Extra setup; easy to break default playback |

Virtual cables exist for **routing** (force apps into a fake device, multi-path
mixers). They are **not** required for “send what I hear to HomePod.”

There is no widely used, signed open-source GitHub driver that is a good
drop-in “install this instead of VB-CABLE.” The real replacement is the OS API.

## How peers do it

- **[AirSend](https://github.com/Pabldi08/AirSend)** — WASAPI loopback only; no cable.
- **[AirBridge](https://github.com/atarantino/AirBridge)** — explicitly “no virtual audio cables.”
- **TuneBlade** — default **Direct Loopback**; Virtual Device mode only as fallback.
- **AirParrot 3** (closed source) — product docs and peer comparisons indicate WASAPI
  loopback (+ per-app picker). Support docs about exclusive-mode muting confirm it
  taps the Windows audio engine, not a mandatory third-party cable.

## Device auto-selection order

1. User `preferred_device_name` / HomeCast **What you hear** picker (live while connected)  
2. Windows **default** render endpoint  
3. First non-virtual active render device  
4. Virtual cable **last** (only if nothing else is available)

## Limitations (OS, not our choice)

- **Exclusive-mode** apps seize the endpoint and may not appear in the shared mix.
  Disable exclusive mode on the playback device if needed (AirParrot support documents
  the same issue).
- **DRM / protected** content may be omitted from loopback by the audio stack.
- Loopback is **shared mode only** (Microsoft restriction).

## One-app process loopback

Choose **Settings → Capture → One app** to capture one process tree, driver-free,
via `ActivateAudioInterfaceAsync` + `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`.
See the [application capture guide](APPLICATION_AUDIO.md) for selection, scope and verification.
([MS sample](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/)).

## Legacy note

Older docs (`VIRTUAL_AUDIO_CABLES.md`) recommended VB-CABLE. That guidance is
**superseded**. Prefer this file.
