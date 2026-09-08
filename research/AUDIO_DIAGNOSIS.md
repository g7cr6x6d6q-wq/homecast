# Audio decode / playout diagnosis (Xbox AirServer)

## What we already know (from logs)

| Layer | Status | Evidence |
|-------|--------|----------|
| RTSP session | OK | SETUP/RECORD/FLUSH 200, OPTIONS keepalive |
| UI latch | OK | Device name, 500×500 art, no early back-out |
| UDP path | OK | PT=85 retransmits, seq in range |
| NTP timing | OK | Hundreds of PT=82 → PT=83 |
| Sync source IP | OK | `data_src` + `ctrl_src` both PC IP |
| AES encrypt (local) | OK | `AES-CBC RAOP decrypt round-trip: ok=true` |
| Clear ALAC on wire | OK | `rtp_head` ends with `20 00 00 04…` (CPE) |
| **Audible playout** | **FAIL** | Both FairPlay and clear silent |

### Run 2026-07-29 clear + KNOWN_GOOD (log.txt) — real progress

| Check | Result |
|-------|--------|
| `KNOWN_GOOD_ALAC: 16 frames` | YES |
| `mode=KNOWN_GOOD_ALAC` | YES (frame1=32B silence, frame2+=~200B sine) |
| underruns | **0** for full 45s |
| packet rate | ~125/s (5687 @ 45s) — correct 8 ms |
| First RTP | `80 60` marker=false SSRC=0 clear ALAC `20…` |
| Timeline | seq/rtptime match FLUSH |
| PT=85 from Xbox | YES (ctrl_udp_rx up to 19) |
| NTP PT=83 | continuous (~900) |
| Session hold | full 45s, no TEARDOWN |
| **Sound** | **none** |

**Ruled out by this run**

1. Capture starvation / live encoder (pre-verified ALAC still silent).
2. Known-good gated on WASAPI (fix verified: underruns=0, steady send).
3. “Xbox never sees our RTP” (PT=85 proves otherwise).

**Still open**

1. **Xbox may require FairPlay** — iPhone gold always has `a=fpaeskey`; never clear.
2. **FairPlay key wrap** wrong → decrypt garbage (FairPlay path only).
3. **Packing/sync** still wrong for this decoder (both paths).
4. POST `/command` still **500** (UI name may fail; art 200 OK — unlikely sole cause of silence).

### Run 2026-07-29 fairplay + KNOWN_GOOD (log.txt) — path OK, still silent

| Check | Result |
|-------|--------|
| `MODE: fairplay` | YES |
| fp-setup ×2 → 200 | YES (m1/m2/m3/m4 sizes OK) |
| `FairPlay SAP complete`, ekey 72 B | YES |
| `encrypted=true`, AES round-trip `ok=true` | YES |
| `KNOWN_GOOD_ALAC` underruns=0 | YES (~5682 pkts / 45s) |
| RTP header | `80 60` SSRC=0 (matches iPhone gold) |
| PT=85 | late first (~7s), few total (6) |
| **Sound** | **none** |

**iPhone gold delta (pcap frame 3696–3697):** only **1×** PT=84 (`90 d4`) before first audio; first audio also 44 B encrypted silence. HomeCast was sending **7×** sync burst — now changed to 1×.

### Run 2026-07-29 fairplay + 1× PT=84 + KNOWN_GOOD — still silent

Log confirms `sent 1× PT=84 first-sync`. Still no audio. **1× burst alone is not the fix.**

### Next experiments (code ready)

1. **No NTP future-lead** on first PT=84 (latency already in rtp fields).
2. **LPCM clear + known sine** — **REJECTED by Xbox** (2026-07-29):
   - ANNOUNCE `L16/44100/2` → **peer closed TCP / EOF**
   - LPCM is not a valid diagnostic path for AirServer Xbox (iPhone gold never uses L16).
3. FairPlay retest after NTP-lead removal — still silent.
4. **Deferred FLUSH** (RTP then FLUSH, iPhone order) — log confirms; still silent.
5. **FairPlay m1 caps** match iPhone fixture (`02 00 01 bb` not `02 00 03 bb`).
6. **RSA-AES A/B** — Xbox **rejects** RSA ANNOUNCE (EOF), same class as LPCM.
   Only **FairPlay** completes a full media session on this receiver.
7. FairPlay + m1 caps=1 — still silent.
8. **RTSP header mismatch:** iPhone classic uses only `CSeq`+`User-Agent`;
   HomeCast was adding DACP-ID / Active-Remote / Device-ID / ProtocolVersion.
   Stripped for classic path.
9. **CSeq reuse bug (pcap-confirmed, 2026-07-29):** fairplay_run.pcapng shows
   `fp-setup ×2`, `ANNOUNCE`, and `SETUP` all as **CSeq: 2**. iPhone increments
   every request (8,9,10,11…). Fixed: `post_fp_setup` + `announce_classic` now
   bump CSeq. Also classic `OPTIONS *` (not UUID path).
10. **homecast_xbox_audio.pcapng** is **clear** path (SDP 240 B, no fp-setup), not FairPlay.
11. **NTP domain latch** (peer 0x83aa…) confirmed on wire — still silent.
12. **ffmpeg known-good CRASHED Xbox AirServer** (clear + FairPlay):
    - ffmpeg ignored 352-sample framing → ~**4096 samples/packet**, ~1.5–1.6 KB each
    - SDP `fmtp` says **352** samples → decoder OOB / crash within ~1s of RTP
    - FairPlay: TCP RST before deferred FLUSH; Clear: crash a few seconds later
    - **Progress:** receiver *is* parsing payloads (crash ≠ ignore)
13. Restored **352-sample alac-encoder** known-good + sender guard (skip frames >1536 B).
14. Classic volume default **-20 dB** (iPhone gold).
15. **FIRST AUDIBLE TONE (2026-07-29)** FairPlay + 352 ALAC to Xbox AirServer!
    Clicking was the short pre-baked loop (~21 frames ≈ 168 ms). Switched known-good
    to **continuous live-encoded 440 Hz sine** (`KNOWN_GOOD_SINE_ALAC`).

---

## Decisive tests (in order)

### Test A — Capture **iPhone → this Xbox** (gold for *this* receiver)

We only have iPhone → **PC** AirServer pcap. Xbox may differ.

1. Start Wireshark on the PC (or a span port), filter:
   ```
   ip.addr == <xbox-ip> and (tcp.port == 5000 or udp)
   ```
2. AirPlay **music** from iPhone to Xbox until you hear audio.
3. Save as `iphone_xbox_audio.pcapng`.
4. Compare to HomeCast capture (Test B):
   - ANNOUNCE SDP (`a=fmtp`, `a=fpaeskey` length, `i=`)
   - First PT=84 (bytes 0,4–19, latency = next−sync)
   - First PT=96 (byte1 should be `0x60` not `0xE0`; seq/ts/ssrc)
   - RTP payload sizes

**If iPhone→Xbox and HomeCast differ only in encrypted payload**, FairPlay wrap is the prime suspect.  
**If clear ALAC structure differs from decrypted iPhone**, packing/ALAC is the issue.

### Test B — Capture HomeCast → Xbox at the same time

```powershell
$env:AIRPLAY_RTP_DUMP = "1"
$env:AIRPLAY_RAOP_CRYPTO = "clear"   # plaintext ALAC on wire — easiest to inspect
# run airserver_fairplay_test
```

Dumps land in `%TEMP%\homecast_rtp_dump\pkt_XXXX.bin` (full UDP payload = RTP header + body).

### Test C — Offline ALAC encode check (already runnable)

```powershell
cargo run -p airplay-sender-core --example alac_offline_diag --release
```

Writes `%TEMP%\homecast_alac_frames.bin`. Frames start with `0x20` (stereo CPE). Silence frames are 32 bytes (same ballpark as iPhone silence).

### Test C2 — Known-good ALAC injection (isolates capture + encoder)

Pre-verified frames in `assets/known_good_alac.bin` (ffmpeg CAF decode peak ≈ 12k).  
**Bug fixed:** sends were gated on WASAPI fill; now fire every 8 ms deadline.

```powershell
$env:AIRPLAY_KNOWN_GOOD_ALAC = "1"
$env:AIRPLAY_RAOP_CRYPTO = "clear"
$env:AIRPLAY_TARGET_HOST = "192.168.1.160"
# optional: $env:AIRPLAY_SYNC_LATENCY = "11025"
cargo run -p airplay-sender-core --example airserver_fairplay_test --release
```

Log must show `KNOWN_GOOD_ALAC: N pre-verified frames` and `mode=KNOWN_GOOD_ALAC`.  
If still silent → packing/sync/session (not capture, not live encoder).

### Test D — Clear vs FairPlay isolation (already in test harness)

| Clear has audio | FairPlay silent | → FairPlay **key wrap** only |
| FairPlay has audio | Clear silent | → Xbox requires encryption |
| Both silent | | → ALAC packing and/or sync (not key) |

Current result: **both silent** → lean ALAC packing **or** sync **or** Xbox rejects clear *and* FairPlay wrap is also wrong (two bugs).

### Test E — Sync latency A/B

```powershell
$env:AIRPLAY_SYNC_LATENCY = "11025"   # vs default 77175
```

iPhone→PC used 77175; Xbox might want min-latency only.

### Test F — HomePod still works (control)

If HomePod still plays with the same build, ALAC encoder + capture are fine for AP2; classic path packaging remains the gap.

---

## Wire format checklist (iPhone gold)

| Field | iPhone | HomeCast target |
|-------|--------|-----------------|
| RTP byte0 | `0x80` | `0x80` |
| RTP byte1 | `0x60` (PT=96, **no** marker) | `0x60` (classic; fixed) |
| SSRC | `0` | `0` |
| Payload (clear) | ALAC CPE `0x20…` | ALAC CPE `0x20…` |
| AES | CBC, fixed IV, trailer clear | same; local round-trip OK |
| PT=84 first | `0x90 d4 00 04` | `0x90` once then `0x80` |
| PT=84 latency | 77175 | 77175 (override via env) |

---

## What we cannot infer from sender logs alone

- Whether Xbox **successfully decrypts** FairPlay (needs correct wrap *or* a receiver-side log).
- Whether Xbox **decodes** ALAC (needs decode on a known-good stack, or silence vs noise from a corrupt decode).
- Whether samples are scheduled in the past/future relative to Xbox’s clock (needs capture of PT=84 NTP vs wall clock on both ends).

**Wireshark iPhone→Xbox is the single highest-value next capture.**
