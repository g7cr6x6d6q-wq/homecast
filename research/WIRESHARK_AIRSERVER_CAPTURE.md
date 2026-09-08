# Wireshark guide: iPhone vs HomeCast → AirServer Xbox

**Goal:** Capture a **working** Apple client session (iPhone/Mac → AirServer on Xbox) and compare it to a **silent** HomeCast session. That tells us whether we need FairPlay SAP, screen mirroring, or only a smaller client-identity / packet-layout fix.

**Time:** about 1–2 hours once Wireshark is installed.  
**Outcome:** a short list of answers (checklist at the end) — not a full protocol reverse-engineer.

---

## 1. Why the capture position matters

| Path | Who talks to whom | Can your PC see it by default? |
|------|-------------------|--------------------------------|
| **HomeCast → Xbox** | PC ↔ Xbox | **Yes** — run Wireshark on the PC while HomeCast connects |
| **iPhone → Xbox** | iPhone ↔ Xbox | **Usually no** — traffic never hits the PC unless you force it onto the same capture point |

You need **both** captures if possible:

1. HomeCast → AirServer (easy baseline — we already know it “connects” but is silent).  
2. iPhone → AirServer (gold standard — this is what works for you).

Without (2), we are guessing. Without (1), we cannot line up sequence numbers / ports.

---

## 2. Recommended capture setups (pick one)

### Setup A — Easiest for **iPhone gold standard** (recommended)

Make the **Windows PC the network hub** so all AirPlay packets pass through it.

1. On Windows: **Settings → Mobile hotspot** — turn on.  
   - Note the hotspot Wi‑Fi name/password.  
   - Prefer **2.4 GHz** if Xbox or iPhone is picky; 5 GHz is fine if both connect.
2. Connect **iPhone** to that hotspot.  
3. Connect **Xbox** to that hotspot (wired Ethernet on Xbox will **not** go through the PC — both devices must use the hotspot Wi‑Fi, or Xbox Ethernet must be bridged — keep it simple: **both on hotspot Wi‑Fi**).  
4. Install / open **Wireshark** on the PC.  
5. Capture on the **Microsoft Wi‑Fi Direct Virtual Adapter** / **Local Area Connection\* X** / adapter that shows hotspot traffic (see §3).  
6. Play music on iPhone → AirPlay to AirServer on Xbox → confirm **you hear audio**.  
7. Stop capture and save.

**Pros:** No managed switch; full pcap of a working session.  
**Cons:** Xbox on phone-style hotspot can be flaky; keep sessions short.

### Setup B — HomeCast baseline only (do this even if A is hard)

1. PC and Xbox on the **same normal LAN** (as today).  
2. Wireshark on PC, capture the **Ethernet or Wi‑Fi adapter** that reaches Xbox.  
3. Connect HomeCast → AirServer, wait ~15–20 s (UI may appear).  
4. Stop and save.

This documents what HomeCast already sends. Alone it cannot prove FairPlay is required.

### Setup C — Managed switch / router mirror (best quality, more hardware)

If you have a switch with **port mirroring** (SPAN):

1. Mirror the Xbox port (or the iPhone’s AP port) to the PC’s capture port.  
2. Capture on the PC’s mirrored NIC.  
3. Run iPhone → AirServer as usual on the main LAN.

Same filters as below. Prefer this if hotspot is unreliable.

### Setup D — AirServer on Windows (optional extra, not Xbox)

If you also have **AirServer for Windows** on this PC:

- Capture loopback / the listening interface while iPhone AirPlays to **that** instance.  
- Useful for learning the protocol; **not** a substitute for Xbox if Xbox is the real target (stack may differ).

---

## 3. Install and start Wireshark (Windows)

1. Download Wireshark: https://www.wireshark.org/  
2. Install with **Npcap** (required).  
3. Run Wireshark **as Administrator** if an adapter shows no packets.  
4. Double-click the correct interface:
   - Normal LAN: your Ethernet or Wi‑Fi adapter (IP in the same subnet as Xbox).  
   - Hotspot setup: look for adapters with names like  
     `Microsoft Wi-Fi Direct Virtual Adapter`,  
     `Local Area Connection* 9`,  
     or the one whose IPv4 is the hotspot gateway (often `192.168.137.1`).  
5. If unsure: start a capture on each candidate for 5 s while pinging Xbox; keep the one that sees the traffic.

**Optional:** Before starting, note Xbox IP (AirServer / Xbox network settings, or HomeCast device list). Example: `192.168.1.50`.

---

## 4. Capture checklist (do this in order)

### Before start

- [ ] AirServer running and visible on Xbox  
- [ ] iPhone and/or PC on the capture network (§2)  
- [ ] Xbox IP written down: `________________`  
- [ ] Wireshark open on the right interface  
- [ ] Display filter empty at start (capture **everything**, filter later)

### Capture 1 — iPhone success (gold)

1. Click the blue shark fin **Start**.  
2. On iPhone: Control Center → AirPlay → **AirServer / Xbox** → play **music** (not screen mirror first).  
3. Confirm **audio on Xbox** for at least **20–30 seconds**.  
4. Optionally try **Screen Mirroring** in a **second separate capture** (name files differently).  
5. Stop AirPlay on iPhone.  
6. Wireshark → **Stop**.  
7. **File → Save As**  
   - `iphone_airserver_audio_YYYYMMDD.pcapng`

### Capture 2 — HomeCast silence (baseline)

1. New capture (or continue only if you mark the time).  
2. Start HomeCast → connect to the same AirServer.  
3. Play something on the PC so WASAPI has signal.  
4. Wait **20–30 s** (even if no audio / black square).  
5. Disconnect.  
6. Save as  
   - `homecast_airserver_YYYYMMDD.pcapng`

### Capture 3 (optional) — iPhone screen mirror

Only if you want to test the “audio needs video” hypothesis:

- `iphone_airserver_mirror_YYYYMMDD.pcapng`  
- Mirror for 15–20 s, confirm picture + audio.

---

## 5. Display filters (paste into Wireshark filter bar)

Replace `XBOX_IP` with the real address (example `192.168.1.50`).

### Broad “anything involving Xbox”

```
ip.addr == XBOX_IP
```

### AirPlay-ish control (RTSP/HTTP-ish on common ports)

```
ip.addr == XBOX_IP and (tcp.port == 7000 or tcp.port == 7100 or tcp.port == 5000 or tcp.port == 49152 or tcp.port == 47000)
```

AirServer on Xbox may use **5000** (seen in HomeCast discovery) rather than classic 7000. After a first pass, check **Statistics → Conversations → TCP** for high-byte ports Xbox uses and add them.

### mDNS / discovery

```
udp.port == 5353
```

### RTP / timing / control UDP (media plane)

```
ip.addr == XBOX_IP and udp and not udp.port == 5353
```

### RTSP by name (if dissector works)

```
rtsp
```

### Search for FairPlay / setup strings (packet bytes)

Use **Edit → Find Packet → String → Packet bytes** (or Packet details):

| String | Meaning if found |
|--------|------------------|
| `fp-setup` | FairPlay SAP handshake |
| `fpaeskey` | Classic FairPlay-wrapped AES key in SDP |
| `aesiv` | AES IV in SDP |
| `pair-setup` | HAP / HomeKit pairing (what HomeCast uses) |
| `pair-verify` | HAP verify |
| `/stream` | Classic screen-mirroring start |
| `stream.xml` | Mirror capability probe |
| `ANNOUNCE` | Classic RAOP SDP announce |
| `RECORD` | Stream start |
| `SET_PARAMETER` | Volume / metadata / progress |
| `AppleLossless` / `mpeg4-generic` | Codec in SDP |
| `AudioAccessory` | Model spoof / device type |
| `AirPlay` / `iTunes` / `MediaControl` | Client User-Agent family |

**Find tip:** Case sensitive off; search in “Packet bytes”. Jump through matches with Find Next.

---

## 6. What to look for (decision matrix)

Work through the **iPhone audio** capture first. Fill this table:

### 6.1 Control protocol

| Question | How to see it | If YES | If NO |
|----------|---------------|--------|-------|
| TCP session to Xbox on 5000 / 7000 / other? | Conversations → TCP | Note **exact port** | Discovery-only; wrong interface |
| `pair-setup` / HAP? | Find `pair-setup` | Apple may use HAP too; compare to HomeCast | Classic/FP path more likely |
| `fp-setup` present? | Find `fp-setup` | **FairPlay SAP is on the critical path** | FairPlay may not be required for audio-only |
| `ANNOUNCE` + SDP? | Find `ANNOUNCE` or `fpaeskey` | Classic RAOP keying | Likely binary-plist SETUP only (AP2 style) |
| Two-phase binary SETUP? | After OPTIONS, large binary/plist bodies | AP2-like (similar to us) | Different stack |

### 6.2 Encryption / keys

| Question | How to see it | Implication |
|----------|---------------|-------------|
| `fpaeskey` / `aesiv` in clear text SDP? | Find strings | Classic FairPlay AES for RTP |
| Only HAP + encrypted RTSP after pair? | Traffic becomes non-ASCII after pair-setup | Similar shell to HomeCast; dig into SETUP plist if possible |
| Feature / et negotiation? | mDNS TXT in udp/5353 answers for AirServer | Note `et=`, `features=`, `model=` |

Decode mDNS: select a packet → expand **DNS** → look for `_airplay._tcp` / `_raop._tcp` TXT records.

### 6.3 Media plane

| Question | How to see it | Implication |
|----------|---------------|-------------|
| Many UDP packets PC/iPhone → Xbox after RECORD? | `ip.addr == XBOX and udp` | Audio (and maybe control) flowing |
| UDP **back** from Xbox (retransmit/sync)? | Same filter; direction Xbox → client | Working receivers often send **some** reverse UDP; HomeCast sees **0** reverse control |
| Payload size ~ stable every ~8 ms? | UDP length histogram | ALAC/LPCM frame cadence |
| TCP bulk on **7100** during music-only? | `tcp.port == 7100` | Unexpected → music may open mirror-like path |

### 6.4 Mirroring (audio-only capture vs mirror capture)

| In **music-only** iPhone capture… | Conclusion |
|------------------------------------|------------|
| **No** port 7100, no `/stream`, no H.264-sized TCP | Pure audio path exists on AirServer — focus FairPlay/RAOP/AP2 audio differences |
| **Yes** 7100 or large TCP video-like stream | AirServer may expect screen/video class session even for “music” UI |
| Mirror capture has 7100; music-only does not | Mirror is separate; audio-only **should** be possible without DXGI |

### 6.5 Client identity (often overlooked)

In the first RTSP/HTTP requests from iPhone, note:

- `User-Agent: …`  
- `X-Apple-Device-ID` / `X-Apple-Client-Name`  
- `Client-Instance` / `DACP-ID`  
- Any `model=` in SETUP plists  

HomeCast may be rejected for **profile** reasons even with “correct” crypto. Copy exact strings into notes.

---

## 7. Side-by-side: iPhone vs HomeCast

Open both pcaps (or one at a time) and compare **timeline**:

```
Typical healthy order (conceptual):

  mDNS browse
  TCP connect → Xbox:PORT
  OPTIONS / GET /info
  [pair-setup and/or fp-setup]
  SETUP (phase 1 timing/event)
  SETUP (phase 2 streams / audio)
  RECORD
  UDP audio + timing
  SET_PARAMETER (volume, metadata) optional
  /feedback or keepalive
  TEARDOWN
```

| Step | iPhone | HomeCast | Interesting if… |
|------|--------|----------|------------------|
| Port | ? | often 5000 | Different ports |
| fp-setup | ? | no | **iPhone yes → FairPlay gap** |
| pair-setup | ? | yes | Both HAP → look elsewhere |
| ANNOUNCE | ? | often skipped | iPhone yes → classic RAOP gap |
| RECORD then UDP | yes + audio | yes + silence | Media accepted but not decoded |
| Reverse UDP | ? | **0** | iPhone has reverse → control path gap |
| Session length | stable | ~30 s drop | Keepalive / policy difference |

**Highest-value single finding:**  
`fp-setup` or `fpaeskey` **only on iPhone** → FairPlay epic is justified.  
**Neither**, but iPhone still plays → compare SETUP body fields, stream `type` / `ct` / `audioFormat`, User-Agent, and reverse UDP.

---

## 8. How to export evidence for analysis (shareable)

Do **not** need to share full multi-minute pcaps if privacy is a concern; these extracts are enough:

### 8.1 Quick stats (from each file)

Wireshark → **Statistics → Conversations**  
- Screenshot or note: top TCP/UDP conversations with Xbox.  

**Statistics → Protocol Hierarchy**  
- Note % TCP vs UDP after connect.

### 8.2 Follow the control stream

1. Filter `ip.addr == XBOX_IP and tcp`.  
2. Find the long-lived connection (largest bytes or port 5000/7000).  
3. Right-click → **Follow → TCP Stream**.  
4. If mostly binary after a point, switch to **Hex Dump** or **Raw**.  
5. **Save as** `iphone_tcp_follow.txt` / `homecast_tcp_follow.txt`  
   - Redact personal device names if you want.

Even partial ASCII (`OPTIONS`, `SETUP`, `RECORD`, `fp-setup`) is gold.

### 8.3 mDNS TXT dump

Filter `udp.port == 5353`, find answers for AirServer name:

- Copy TXT lines: `features=`, `model=`, `srcvers=`, `pk=`, `flags=`, RAOP `et=`, `cn=`.

### 8.4 Packet list CSV (optional)

**File → Export Packet Dissections → As CSV** with filter `ip.addr == XBOX_IP`  
Columns: No., Time, Source, Destination, Protocol, Length, Info.

### 8.5 What to send back (checklist for the agent)

- [ ] `iphone_airserver_audio_*.pcapng` (or TCP follow + notes if pcap is huge)  
- [ ] `homecast_airserver_*.pcapng` or existing HomeCast log  
- [ ] Xbox IP and AirServer app version if known  
- [ ] Filled answers:

```
iPhone music-only:
  TCP port(s): 
  fp-setup? Y/N
  fpaeskey/aesiv? Y/N
  pair-setup? Y/N
  ANNOUNCE? Y/N
  tcp/7100 or /stream? Y/N
  reverse UDP from Xbox? Y/N
  User-Agent: 

HomeCast:
  TCP port(s): 
  pair-setup? Y
  fp-setup? N (expected)
  reverse UDP? N (expected)
  any new error in RTSP text?

Heard audio on iPhone session? Y/N
Heard audio on HomeCast? N
```

---

## 9. Practical tips and pitfalls

| Issue | Fix |
|-------|-----|
| Capture empty | Wrong interface; run as Admin; disable VPN |
| Only see mDNS, no TCP | Different VLAN/subnet; firewall; AirPlay went another path |
| Hotspot: Xbox won’t join | Try 2.4 GHz; temporarily forget other Wi‑Fi on Xbox |
| Hotspot: no internet | OK for local AirPlay; ignore |
| All RTSP encrypted / binary | Expected after HAP; rely on string finds early in stream + UDP patterns |
| Huge pcap | Capture filter (see below) to limit size |
| Privacy | Music metadata may appear in SET_PARAMETER; use instrumental track |

### Optional capture filter (limits size at capture time)

Capture filter (bottom of start screen, pcap-filter syntax — **not** display filter):

```
host XBOX_IP or port 5353
```

Example:

```
host 192.168.137.23 or port 5353
```

---

## 10. Interpreting results → next engineering step

| Finding | Next step |
|---------|-----------|
| iPhone uses **fp-setup** / **fpaeskey**; HomeCast does not | FairPlay SAP research epic (large); no more pure-audio ladder thrash |
| iPhone uses **7100 /stream** even for music | Investigate mirror-coupled audio (very large) |
| Same HAP + SETUP shape; iPhone has reverse UDP / different stream fields | Smaller protocol bug: stream type, ct, shk, User-Agent, timing |
| iPhone classic **ANNOUNCE** + RSA/FairPlay AES; we only modern SETUP | Classic RAOP sender path prototype |
| Cannot capture iPhone at all | Stay on HomePod-primary product path; defer FairPlay |

---

## 11. Minimal “just tell me what to click” path

1. Install Wireshark + Npcap.  
2. Turn on **Mobile hotspot**; join **iPhone + Xbox**.  
3. Start capture on hotspot adapter.  
4. iPhone → AirPlay audio to AirServer → **hear it** 30 s → stop → save `iphone_….pcapng`.  
5. Display filter: `ip.addr == <xbox_ip>`.  
6. Find packet string: `fp-setup`, then `fpaeskey`, then `pair-setup`, then `ANNOUNCE`.  
7. Note Y/N for each + TCP port from Conversations.  
8. Repeat connect with **HomeCast** on same hotspot (PC is already on it) → save second pcap.  
9. Paste the Y/N checklist (§8.5) back into chat (pcap optional if checklist is complete).

That is enough to choose FairPlay vs mirror vs small fix vs “document limitation.”

---

## 12. Related project docs

- Session plan: FairPlay / mirroring scope (research only)  
- `research/AIRPLAY_2_SPEC_KEY_POINTS.md` — HomeCast’s working HomePod path  
- Unofficial AirPlay spec (nto): classic RAOP + mirroring port 7100  

**This guide does not implement FairPlay or mirroring** — it only produces evidence for the go/no-go decision.
