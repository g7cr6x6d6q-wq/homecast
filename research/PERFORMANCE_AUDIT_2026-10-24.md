# Performance & size audit — 2026-10-24

Scope: Phase 1 (discovery) and Phase 2 §1 (startup and loading) of the audit brief.
The brief was truncated after §1, so later Phase 2 categories are not covered here.
No code was changed.

## Project map

| Area | What it is | Size |
|---|---|---|
| `crates/homecast` | egui/eframe (glow) Windows UI, tray, SMTC media, settings | ~4.6k lines |
| `crates/airplay-sender-core` | RTSP/RTP/pairing/FairPlay sender + RAOP receiver | ~16k lines (`rtsp.rs` alone 4.2k) |
| `crates/airplay-windows-capture` | WASAPI loopback / per-app capture | ~1.5k lines |
| `vendor/alac-encoder` | patched ALAC encoder | — |
| `native/fairplay-sap` | Go helper, shipped as committed `fairplay_sap.exe` (2.8 MB) | — |
| `scripts/`, `docs/`, `research/` | diagnostics, not shipped | — |

Release profile already uses `lto = true`, `codegen-units = 1`, `strip = true`.
Current `target/release/homecast.exe` is 18.5 MB.

Startup sequence (`crates/homecast/src/main.rs`):
1. tracing init + log rotation
2. single-instance mutex
3. `Settings::load()` (one small JSON read)
4. **release only:** `startup::refresh_app_identity()`: sets the AUMID, then runs a thread that the main thread joins, which COM-inits and rewrites `.lnk` shortcuts
5. tokio runtime + `spawn_backend` (async: optional receiver, 4 s mDNS discovery, auto-connect)
6. `branding::window_icon()` decodes the 256 px PNG
7. eframe window opens → `apply_style`, tray icon (PNG decode + Lanczos resize)
8. **first frame:** `sync_art_texture` decodes four 1254×1254 PNGs on the UI thread

## Findings, ranked by impact

### 1. Oversized embedded artwork: 7.2 MB of the exe, decoded on the first frame
`app.rs:82-95` uses `include_bytes!` for `default-art.png` (2.5 MB), `device-homepod.png` (1.9 MB),
`device-apple-tv.png` (1.3 MB) and `device-speaker.png` (1.5 MB). Each is 1254×1254 RGBA.
At most they're drawn at 256 px (art) and much smaller (device rows).

- **Size:** about 39% of the 18.5 MB binary.
- **Startup:** the first `update()` decodes about 6.3 Mpx of PNG and uploads four ~6 MB RGBA textures
  (~25 MB of GPU memory) before the first paint. This is the biggest blocking step between the window
  appearing and its content.

**Fix:** re-export the assets at 2× their largest display size (512 px for art; 128–192 px is enough for the
device icons). The PNGs should shrink to roughly 0.3–0.5 MB total and decoding becomes negligible. There's no code change,
and they look the same at display size. Optionally decode the device icons lazily on first use.

### 2. Shortcut rewrite blocks every release launch
`main.rs:110-117` → `startup.rs:113-125`. On each launch, the main thread waits while another thread:
CoInitializes, then for the Start Menu (and Desktop, if present) `.lnk` creates an `IShellLinkW`,
sets the property store and `IPersistFile::Save`s to disk. `branding::icon_path()` also reads the
135 KB `.ico` back from disk on every call to compare it. Shell COM activation plus two file writes
typically costs tens of milliseconds and occasionally more (AV scanning `.lnk` writes).

**Fix:** keep `SetCurrentProcessExplicitAppUserModelID` on the main thread (it must happen before
the window), but don't join the shortcut thread: let it run in the background. Better, skip the rewrite when
the existing shortcut already points at `current_exe()` with the right AUMID, or store a
"shortcuts written for version X / exe path Y" marker in settings. Behaviour stays the same: shortcuts
still get migrated, just not every launch.

### 3. UI commands are queued until initial discovery finishes (≥4 s)
`backend.rs:1153-1166`: the worker awaits `start_receiver()`, then `discover()` (fixed 4 s mDNS
window, `discovery.rs:270`), then `auto_connect()` before it starts the `select!` loop that drains
`cmd_rx`. Volume, mute, connect or disconnect clicks made in the first 4+ seconds are delayed until then.
Auto-connect also always waits the full 4 s even when the saved speaker answers within ~100 ms.

**Fix (low risk):** run initial discovery as a spawned task that posts its result back into the
loop (the same pattern as later `Refresh`), so commands are serviced immediately.
**Fix (larger win):** have discovery stream results, and let auto-connect start as soon as the
saved device (`last_device_host`/`ip`) is resolved. The full list keeps filling in afterwards.
This cuts typical time-to-audio after launch by about 3–4 s.

### 4. Device enumeration runs synchronously on the UI thread
`app.rs:592-598` (`enumerate_audio_applications`) and `app.rs:634-640`
(`enumerate_loopback_devices`) run inside `update()` every 4 s while the Settings page is open.
Both go through WASAPI/COM and can take tens of milliseconds, which shows up as periodic hitches while
the page is open.

**Fix:** run the enumeration on a background thread or the tokio `spawn_blocking`, and keep the cached
lists. The refresh cadence stays the same.

### 5. Per-frame snapshot deep-clones artwork and the device list
`backend.rs:1079-1084` clones the whole `UiSnapshot` 2–4× per second (the UI repaints every 250–500 ms).
That copies `now_playing_art: Option<Vec<u8>>` (up to ~60 KB JPEG) and `devices: Vec<…>` each time.
The worker side (`backend.rs:278`) clones it again on every `publish()`.
`sync_art_texture` then fingerprints by `title:len`, which is cheap. So it isn't re-decoding, just copying.

**Fix:** `Option<Arc<[u8]>>` for art (and optionally `Arc<Vec<DeviceRow>>`). This is a small, mechanical change.
It's minor CPU but it's free.

### 6. Smaller items
- **`fairplay_sap.exe` (2.8 MB, shipped):** build with `go build -ldflags="-s -w" -trimpath`. That typically
  saves about 30% with no behaviour change.
- **Tray icon:** `tray.rs:126-131` decodes the 256 px PNG a second time (after `window_icon`) and
  Lanczos-resizes it. That's small, but a pre-sized 32 px PNG, or reusing the decoded image, removes it.
- **`eframe` `default-features = true`:** this pulls in `wayland`/`x11`/`web_screen_reader` features. They don't
  affect the Windows binary much, but listing only `accesskit`, `default_fonts`, `glow` and `winit/default` trims
  build time and dependency count.
- **`Settings::save()`** writes `settings.json` in place, so a crash mid-write corrupts it and silently resets
  to defaults. It's a reliability issue rather than performance: write to a temp file and rename.
- **Untracked `speaker-house-refined-*.png` (3 MB)** in `crates/homecast/assets/` aren't referenced
  by code. Keep them out of the repo (or move them under `design/`).
- **`target/` is 14 GB.** Running `cargo clean` (or `cargo sweep`) reclaims disk; it doesn't affect the shipped app.

## Checked, no action needed
- Release profile (LTO, 1 CGU, strip) is already optimal. `panic = "abort"` is **not** recommended
  because `startup.rs` relies on `join()` catching a panicking thread.
- Settings load is a single small JSON parse. Logging setup is cheap.
- `discover_airplay_devices` correctly runs in `spawn_blocking`.
- `image` features (jpeg/png/webp/bmp/gif) are all justified by SMTC thumbnail formats.

## Suggested order
1. Re-export the four PNGs at display resolution (biggest size and startup win, no code change).
2. Stop joining the shortcut thread / skip it when the shortcuts are current.
3. Move initial discovery out of the worker's critical path, then add early auto-connect.
4. Move WASAPI enumeration off the UI thread.
5. `Arc` the snapshot payloads; strip `fairplay_sap.exe`.

Expected result: exe ~18.5 MB → ~11.5 MB; first paint no longer blocked by PNG decode or shell COM;
time-to-audio on auto-connect launches ~3–4 s faster. All existing behaviour is preserved.
