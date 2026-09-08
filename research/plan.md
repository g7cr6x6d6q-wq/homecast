# Plan: Low-Latency Windows AirPlay 2 Audio Sender (PC → HomePod / AirPlay Receivers)

## Context
The user wants a Windows application to stream audio from their PC to Apple HomePod Mini (and other AirPlay 2 receivers) using the native AirPlay protocol. Key goals:
- As low latency as realistically possible while preserving high (preferably lossless) audio quality.
- Support for system-wide "what you hear" audio (all apps, games, browsers, Spotify, etc.).
- Store all project artifacts, research, source, and future related work under `C:\Users\av143\Grok\...`.
- Use existing proven tools, libraries, and strategies rather than building the complex protocol stack from scratch.

AirPlay (especially AirPlay 2) is a reverse-engineered protocol involving mDNS discovery, HomeKit-based pairing (SRP + Ed25519 + ChaCha20-Poly1305), RTSP session negotiation (binary plists), RTP/UDP audio transport with ALAC, and precise clock synchronization (NTP or PTP/gPTP). HomePods are particularly demanding: they use a tight ~70 ms arrival-to-render buffer and require accurate timing to avoid pops.

Research (May 2026) identified two critical existing projects that provide the "proven strategies":

1. **lmcgartland/airplay2-rs** (https://github.com/lmcgartland/airplay2-rs) — The strongest open-source AirPlay 2 *sender/transmitter* implementation. Actively tested with HomePod Mini. Includes full discovery, multiple pairing modes (including HomePod's easy transient "3939" flow), ALAC encoding, RTP with correct ChaCha20-Poly1305 encryption/nonces, PTP timing with BMCA yield flow, and — most importantly — extensive low-jitter real-time sender engineering documented in `JITTER.md` and `AIRPLAY_2_SPEC.md`.
2. **Pabldi08/AirSend** (https://github.com/Pabldi08/AirSend) — A pre-alpha (v0.1.x as of May 2026) Windows desktop app that does *exactly* the target use-case: WASAPI loopback system audio capture → AirPlay 2 (ALAC + encryption) to HomePod using airplay2-rs crates + Tauri v2. It already solved the Windows equivalent of the jitter problem using MMCSS "Pro Audio" + high thread priority. GPL-2.0, actively developed, with releases and tray UX.

These two projects represent the current state-of-the-art for open-source low-latency AirPlay 2 sending. Commercial tools (TuneBlade, former Airfoil) use similar techniques under the hood but are closed-source.

No other OSS sender libraries come close in completeness or HomePod validation.

## Recommended Approach
**Build a personal polished GUI tool in Rust (GPL-2.0 compatible) that reuses the airplay2-rs protocol engine and the exact real-time + jitter techniques validated by both airplay2-rs (Linux/Pi) and AirSend (Windows).**

### High-Level Architecture
- **Core**: Rust Cargo workspace at `C:\Users\av143\Grok\airplay-sender\`.
  - Depend on (or initially vendor/submodule) the key crates from airplay2-rs: `airplay-core`, `airplay-discovery`, `airplay-rtsp`, `airplay-audio` (ALAC + RTP packetization), `airplay-timing` (NTP + PTP), `airplay-pairing`, `airplay-client`.
  - New crate(s): `airplay-windows-audio` for WASAPI loopback capture (using `cpal` for simplicity or raw `windows-rs` for maximum control).
  - Main app: Tauri v2 (preferred, matches AirSend exactly for webview UI + single-binary distribution + tray) **or** egui (lighter, pure Rust, no webview). Tauri recommended for polished modern tray + settings UX with less custom drawing work.
- **Audio Capture Path (system-wide)**:
  - **Primary (required path):** WASAPI shared-mode endpoint loopback on the default Speakers/Headphones (`GetDefaultAudioEndpoint` + `AUDCLNT_STREAMFLAGS_LOOPBACK`). No third-party virtual cable.
  - **Optional later:** process loopback for per-app capture (still driver-free).
  - Virtual cables (VB-CABLE etc.) are **not** recommended or required; see `docs/AUDIO_CAPTURE.md`.
- **Low-Latency Sender Pipeline (the hard part — reuse proven code)**:
  - Follow `JITTER.md` exactly: Small ALAC frames (352 samples @ 44.1 kHz = 8 ms packets), dedicated real-time sender thread (not inside heavy async runtime for the hot path).
  - **Windows port of the jitter solution** (directly from AirSend's working implementation):
    - `HIGH_PRIORITY_CLASS` process.
    - `AvSetMmThreadCharacteristics(L"Pro Audio", ...)` (MMCSS) on the critical thread.
    - `THREAD_PRIORITY_TIME_CRITICAL`.
    - Precise deadline-based timing (use `QueryPerformanceCounter` / waitable timers or high-resolution threadpool timers instead of `clock_nanosleep`).
    - Pre-compute / burst where helpful; DSCP EF marking; lock-free queues between capture/encode and send threads.
  - PTP timing for HomePod (preferred when possible; requires raw UDP 319/320 — may need admin or capability handling).
  - Negotiate lowest viable latency in RTSP SETUP while staying stable on the user's Wi-Fi.
- **GUI / UX** (polished but personal-use scope):
  - System tray icon + menu (show/hide, connect/disconnect, volume, quit).
  - Discovery list (mDNS + manual IP fallback, like AirSend).
  - Connection status, current device, latency/buffer tuning slider (with presets: Music, Gaming, Balanced).
  - Simple settings: Preferred sample rate (44.1 kHz primary for compatibility), virtual cable hints, logging level, auto-reconnect + last-device memory.
  - Toast notifications for errors (pairing failures, network issues, underruns).
- **Scope for v1 (MVP that feels polished)**:
  - Single-target streaming (multi-room later).
  - Audio only (no video mirroring).
  - 44.1 kHz 16-bit (or 24-bit) stereo ALAC primary path (lossless + widely supported).
  - Persistent settings and device identities.
  - Good error messages (especially HomePod Home-access-control vs real protocol errors).
- **Out of initial scope**: Custom kernel virtual audio driver (signing on Win11 is heavy; leverage existing cables), per-app process loopback (add later), video.

### Why This Is the Best Path (Trade-off Analysis)
- Reuses the only battle-tested sender stack that already works reliably with HomePod Mini + PTP.
- Reuses the only working Windows jitter solution (AirSend).
- Rust gives excellent control over threads, allocation, and timing — necessary for sub-1 ms jitter targets.
- Tauri gives a modern, small, auto-updatable (optional) GUI with web tech the user already knows, matching a proven Windows AirPlay sender.
- Avoids reinventing crypto, pairing state machines, RTP nonce/encryption details, or PTP BMCA logic.
- Practical latency expectation (from AirSend + airplay2-rs data): 500 ms – 2 s end-to-end on good 5 GHz Wi-Fi with tuning; can be pushed lower with aggressive settings + strong network. Sub-200 ms is extremely difficult due to HomePod buffer behavior + Wi-Fi.
- GPL-2.0 is acceptable per user clarification.

Alternative stacks (pure .NET, Python/pyatv, from-scratch C++) were evaluated and rejected because they either lack the proven low-jitter sender or require reimplementing the hardest parts.

## Critical Files & Directories to Create/Modify
All new work lives under the user's requested location:

- `C:\Users\av143\Grok\airplay-sender\` (root)
  - `README.md`, `CONTRIBUTING.md`, `LICENSE` (GPL-2.0)
  - `Cargo.toml` (workspace) + `Cargo.lock`
  - `research/` — copy/fork of key fetched docs (`JITTER.md`, `AIRPLAY_2_SPEC.md`, this plan, latency measurement notes, HomePod access-control guide)
  - `docs/` — user-facing setup (virtual cable recommendations, Wi-Fi tuning, PTP requirements)
  - `crates/`
    - `airplay-windows-capture/` (new) — WASAPI loopback using cpal + fallback raw windows-rs; format negotiation, ring buffers, stats (underruns, latency)
    - `airplay-sender-core/` (thin glue + config + session management; re-exports or lightly wraps airplay2-rs crates)
  - `src-tauri/` (if choosing Tauri) or `src/` (if egui) — GUI, tray, device list, settings, IPC to backend
  - `utils/` — build scripts, Windows installer (NSIS or wix, optional for personal use), latency test tone generator
  - `.github/workflows/` (optional CI for personal builds)

**Key external references (do not copy large amounts; study + cite + vendor crates selectively):**
- `lmcgartland/airplay2-rs/crates/airplay-audio/src/streamer.rs` (and the real-time thread pattern described in `JITTER.md`)
- `lmcgartland/airplay2-rs/AIRPLAY_2_SPEC.md` and `JITTER.md`
- `Pabldi08/AirSend/src-tauri/...` and its WASAPI + MMCSS jitter fix code (study the exact Windows thread setup)
- `airplay2-rs` pairing examples for the HomePod transient flow (`X-Apple-HKP: 4`, PIN 3939, M1-M4 only)

## Existing Functions, Utilities & Patterns to Reuse (High Value)
- **Real-time sender loop + absolute deadline timing + jitter mitigation** — Directly from `airplay2-rs` `JITTER.md` + `streamer.rs`. Port the dedicated thread + priority + precise sleep logic using Windows MMCSS equivalents proven in AirSend.
- **ALAC encoding + RTP packetization + ChaCha20-Poly1305 with correct nonce construction (seqnum in trailer)** — `airplay-audio` crate (already working with HomePod).
- **Full pairing (transient + normal), RTSP two-phase SETUP with binary plists, PTP BMCA yield flow** — `airplay-pairing`, `airplay-rtsp`, `airplay-timing`, `airplay-client`.
- **mDNS discovery** (`mdns-sd` crate) + manual IP fallback (AirSend pattern).
- **WASAPI loopback capture** patterns from AirSend + Microsoft docs (event-driven `IAudioClient`, `IAudioCaptureClient`, `GetBuffer`/`ReleaseBuffer` loop, format matching to avoid resampling).
- **MMCSS "Pro Audio" + HIGH_PRIORITY_CLASS + TIME_CRITICAL** thread boosting (exact pattern from AirSend that made Windows builds stable).
- **HomePod-specific quirks** (ignores latency requests, uses ~70 ms buffer, transient pairing with 3939, PTP preference) — extensively documented and tested in both upstream projects.

## Verification & Success Criteria (End-to-End)
1. **Build & Run**:
   - `cargo build --release` (or Tauri `tauri build`) succeeds on Windows 10/11 (MSVC toolchain).
   - App launches, shows tray icon, discovers HomePod Mini (or other AirPlay 2 device) via mDNS.

2. **Pairing & Connection**:
   - Connects to HomePod using the transient flow (no user PIN for HomePod).
   - Handles both fresh and cached identities.
   - Graceful error if Home app "Speakers & TV" access control blocks the device.

3. **Audio Streaming — Core Quality & Latency Goals**:
   - Play system audio (music/video with known timing) through the app to HomePod.
   - **No audible pops/glitches** for at least 10–15 continuous minutes on a clean 5 GHz network.
   - Subjective latency: User can compare local PC speakers vs HomePod (e.g., clap test or drum track). Target "feels responsive" for music (< ~800–1200 ms end-to-end with good tuning). Provide a visible "render delay" / buffer slider and log actual achieved latency stats.
   - Lossless path: Confirm ALAC 44.1 kHz (use a high-quality source + virtual cable at matching rate).

4. **Measurement & Diagnostics**:
   - Built-in stats overlay or log: packets sent, retransmits, estimated one-way latency, jitter, buffer fill.
   - Use external tools: LatencyMon (DPC/ISR), Wireshark (RTP/RTCP/PTP), audio recording comparison (record both local and HomePod output and measure offset).
   - Test with and without virtual cable.

5. **Robustness (Personal Tool Polish)**:
   - Auto-reconnect on network hiccup or device wake.
   - Volume control from Windows and app both work and persist.
   - Clean shutdown (FLUSH + TEARDOWN).
   - Good logging (daily rotated files) + in-app error toasts.
   - Works after PC sleep/resume.

6. **Stretch / Future Verification**:
   - PTP mode stable (may require "Run as administrator" initially).
   - Multiple quick connect/disconnect cycles without leaks or orphaned sessions on the HomePod.
   - Low CPU (< 5–10% on modern machine during streaming).

**Exit Criteria for v1**: User can reliably use the app daily for music/podcasts/games with subjectively excellent quality and the lowest stable latency the environment allows.

## Open Items / Future Work (Not Blocking v1)
- Upstream Windows jitter / build fixes back to airplay2-rs.
- Per-app process loopback capture (Win10+ `AUDCLNT_STREAMFLAGS_LOOPBACK` + process ID).
- Multi-room / group streaming.
- EV code signing (only if user later wants easy public distribution).
- Video AirPlay mirroring (much harder; separate project).

## Execution Notes
- Start by cloning `airplay2-rs` and `AirSend` locally into `research/` for reference.
- Create the Cargo workspace first, add dependencies on the airplay2-rs crates (git or path), then implement the Windows capture crate + a minimal CLI streamer before adding the GUI.
- Use the `implement` skill (or manual) for the Rust work once this plan is approved.
- Store all research artifacts, build logs, test recordings, and this plan under `C:\Users\av143\Grok\airplay-sender\research\`.

This plan gives a clear, low-risk, high-leverage path that directly reuses the best existing work in the ecosystem while delivering a polished personal tool tailored to the user's exact goals and hardware.

**Research Sources** (all fetched May 2026):
- airplay2-rs README + JITTER.md + AIRPLAY_2_SPEC.md
- AirSend README + architecture
- Microsoft WASAPI / MMCSS low-latency docs
- Community discussions on HomePod timing (e.g. Jeff Geerling gPTP analysis)
- TuneBlade technical notes (commercial reference for expected latency ranges)
