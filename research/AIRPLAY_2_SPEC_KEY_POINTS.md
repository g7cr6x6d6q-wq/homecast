# AirPlay 2 Audio Sender — Key Implementation Points (Condensed)

**Source:** Full reverse-engineered spec derived from airplay2-rs, openairplay, owntone, and real device testing (especially HomePod).

## 1. Discovery
- Browse `_airplay._tcp.local.` (and `_raop._tcp` for legacy hints)
- Look for `model` starting with `AudioAccessory` → HomePod-class device
- Important TXT keys: `features` (bitmask), `srcvers`, `pk`, `flags`

## 2. HomePod Pairing (Transient — the easy path)
- Use `POST /pair-setup` with header `X-Apple-HKP: 4`
- SRP with 3072-bit group + SHA-512
- Username = "Pair-Setup"
- Default PIN for transient = **3939**
- Flow completes at M4 (no M5/M6 Ed25519, no pair-verify needed)
- Derive control keys directly from SRP shared secret via HKDF

This is why HomePod is relatively friendly for custom senders compared to Apple TV.

## 3. RTSP Flow (High Level)
1. Pairing (above)
2. GET /info
3. SETUP Phase 1 (eventPort, timingPort, crypto, timingProtocol: "PTP" or "NTP")
4. SETUP Phase 2 (streams array with audioFormat 0x40000 for ALAC 44.1/16/2, spf=352, ct=2, type=96 for realtime)
5. RECORD
6. Keepalive (`/feedback` every ~10s or the session dies — see AirSend)
7. TEARDOWN

## 4. Audio Transport (RTP) — Critical Details
- Payload Type 96 (realtime ALAC)
- 352 samples per frame @ 44.1 kHz = **exactly 8 ms packets**
- Encryption: ChaCha20-Poly1305 AEAD
  - Key = `shk` from SETUP Phase 2
  - Nonce construction is very specific (see full spec and airplay2-rs code)
  - Trailer on wire: [ciphertext][16-byte tag][8-byte nonce with seqnum]
- Marker bit MUST be set on the very first audio packet after RECORD/FLUSH

## 5. Latency Negotiation & HomePod Reality
- You can request latencyMin / latencyMax in SETUP Phase 2.
- **HomePod largely ignores this** and uses ~70 ms arrival-to-render buffer.
- This is why jitter control (< 1 ms) is non-negotiable.
- The real-time sender thread + deadline scheduling in JITTER.md exists because of this constraint.

## 6. Timing
- NTP for single room (simpler)
- **PTP (gPTP)** strongly preferred for HomePod (and required for stable multi-room)
- airplay2-rs implements BMCA yield flow (sender starts as master then yields to HomePod)

## 7. Windows-Specific Notes (from AirSend + this project)
- The protocol side (above) is identical.
- The hard part on Windows is the **real-time sender thread**:
  - Must not live inside a normal async runtime for the hot path
  - Must use MMCSS "Pro Audio" + high thread priority
  - Must use high-resolution timing (not standard Sleep)

## Recommended Reading Order (in research/)
1. `JITTER.md` (from airplay2-rs) — **most important document in the project**
2. This file
3. The cloned `airplay2-rs/AIRPLAY_2_SPEC.md`
4. AirSend source (especially its WASAPI + thread priority code)
5. The main `plan.md`

This condensed guide + the two cloned repos should be sufficient to implement the core correctly.
