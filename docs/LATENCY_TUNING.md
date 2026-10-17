# Latency & Jitter Tuning Guide

## The Fundamental Constraint (from research/JITTER.md)

HomePod uses a very tight ~70 ms arrival-to-render buffer for AirPlay 2 audio.
This means the sender must deliver packets with extremely low jitter (< ~1 ms) or you get audible pops.

CPU is almost never the bottleneck. **Timer precision and thread scheduling are everything.**

## Windows-Specific Techniques (Proven in AirSend)

1. **Process priority**
   ```rust
   use winapi::um::processthreadsapi::SetPriorityClass;
   SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
   ```

2. **MMCSS "Pro Audio" task**
   ```rust
   AvSetMmThreadCharacteristics("Pro Audio", &mut task_index);
   ```

3. **Thread priority**
   ```rust
   SetThreadPriority(thread, THREAD_PRIORITY_TIME_CRITICAL);
   ```

4. **High-resolution timing**
   - Use `QueryPerformanceCounter` + `CreateWaitableTimerEx` or threadpool timers with high resolution.
   - Accumulate absolute deadlines (never `sleep(relative)` in a loop).

5. **Capture side**
   - Small buffer periods via IAudioClient3 where the driver supports it.
   - Match sample rate exactly (44.1 kHz preferred) to avoid Windows resampler.

## HomeCast UI profiles

| Profile | HAP `render_delay` | Xbox PT=84 lag | Use when |
|---------|--------------------|----------------|----------|
| **Low** | 60 ms | ~0.25 s (11025) | Strong Wi‑Fi / wired, want snappy Xbox |
| **Normal** | 120 ms | ~0.50 s (22050) | Daily music / video (default) |
| **Stable** | 600 ms | ~1.0 s (44100) | Dropouts on Low/Normal |

Applies on the **next Connect**. Live card shows `~pkt/s` and the active delay.

**Xbox FairPlay:** end-to-end delay is mostly **PT=84 classic sync lag**, not the
HAP render_delay. Older builds used iPhone gold **77175 ≈ 1.75 s** (felt like 2–3+ s
with AirServer buffering). Profiles above cut that. If audio glitches after
lowering, step up to **Stable**.

## Practical Targets (Realistic on Good Hardware + Network)

- **Excellent**: 400–800 ms end-to-end, rock solid
- **Good**: 800–1500 ms, occasional minor glitches under load
- **Usable**: 1.5–3 s (what many commercial tools deliver by default)

Pushing significantly below ~300–400 ms on Wi-Fi to HomePod while staying glitch-free is very difficult due to the receiver's buffer behavior.

## Tools for Measurement

- LatencyMon (DPC/ISR latency)
- Wireshark (RTP timing analysis)
- Audio recording comparison (record PC speakers + HomePod output simultaneously and measure offset in Audacity/Reaper)
- Built-in stats in the app (packets sent, estimated latency, underruns)

See the verification section of `research/plan.md` for the exact test procedure.
