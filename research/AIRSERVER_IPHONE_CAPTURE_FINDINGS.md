# AirServer iPhone capture findings (gold standard)

**Source capture:** `C:\Users\av143\Downloads\iphone_airserver_on_pc_audio.pcapng`  
**Date:** 2026-07-28  
**Path:** iPhone → AirServer on Windows PC (audible success)  
**Fixtures:** `research/fixtures/airserver_iphone/`

## Hosts

| Role | Address |
|------|---------|
| iPhone | `192.168.1.180` |
| AirServer PC | `192.168.1.233` |
| RAOP control | TCP **:5000** (~618 KB) |
| Info / AirPlay | TCP **:7000** short `GET /info` |
| Audio RTP | UDP iPhone → PC ~3 MB |

## RTSP sequence on :5000 (working)

```text
OPTIONS *
POST /command …          → often 501 NotImplemented (non-fatal)
OPTIONS *
POST /fp-setup           → 200  (FairPlay SAP step 1, X-Apple-ET: 32)
POST /fp-setup           → 200  (FairPlay SAP step 2)
ANNOUNCE …/SID           → 200  (SDP + fpaeskey + aesiv)
SETUP …/SID              → 200  (classic Transport)
GET_PARAMETER …
RECORD …                 → 200
SET_PARAMETER / FLUSH / OPTIONS …
```

**Not used for media:** HAP `pair-setup`, modern binary two-phase SETUP, ChaCha `shk`, port 7100 mirror.

## FairPlay fp-setup

Header: `X-Apple-ET: 32`  
Content-Type: `application/octet-stream`  
Body magic: `FPLY` (46 50 4C 59)

| Step | Direction | Body file | Len | Type byte pattern |
|------|-----------|-----------|-----|-------------------|
| 1 req | client→server | `fp_setup_req1_body.bin` | 16 | `FPLY 03 01 01 …` |
| 1 resp | server→client | `fp_setup_resp1_body.bin` | 142 | `FPLY 03 01 02 …` |
| 2 req | client→server | `fp_setup_req2_body.bin` | 164 | `FPLY 03 01 03 …` |
| 2 resp | server→client | `fp_setup_resp2_body.bin` | 32 | `FPLY 03 01 04 …` |

After step 2 the client can emit `a=fpaeskey:` (FairPlay-wrapped AES key blob, base64) and `a=aesiv:`.

## ANNOUNCE SDP (excerpt)

```text
v=0
o=AirTunes <session-id> 0 IN IP4 <client-ip>
s=AirTunes
c=IN IP4 <client-ip>
t=0 0
m=audio 0 RTP/AVP 96
a=rtpmap:96 AppleLossless
a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100
a=fpaeskey:<base64>
a=aesiv:<base64 16-byte IV>
a=min-latency:11025
a=max-latency:88200
```

User-Agent: `AirPlay/950.7.1`  
URI path: numeric session id, e.g. `rtsp://192.168.1.233/17611214620719661337`

## SETUP (classic)

```text
SETUP rtsp://<server-ip>/<session-id> RTSP/1.0
Transport: RTP/AVP/UDP;unicast;mode=record;timing_port=<local>;control_port=<local>
User-Agent: AirPlay/950.7.1
```

Response includes `server_port`, `timing_port`, `control_port`, `Session:`.

## GET /info on :7000 (optional)

AirServer PC advertised spoofed **AppleTV6,2**, `et=0,3` (none + FairPlay), features `0x527D5FD1,0x4000A`.

Xbox AirServer previously advertised **AudioAccessory1,1** on :5000 — same FairPlay RAOP path expected; bring-up after PC works.

## HomeCast gap

HomeCast used HAP + AP2 SETUP + ChaCha. AirServer accepts control but does not play that media path.  
**Required:** FairPlay SAP client + classic ANNOUNCE/SETUP/RECORD + AES RTP.

## Implication

Implement dual profile: keep HomePod HAP path; add **AirServer FairPlay classic RAOP** profile. No screen mirroring required for music-only.
