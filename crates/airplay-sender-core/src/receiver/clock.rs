//! Inbound RTP ↔ wall-clock mapping (AirPlay PT=84 / first-packet lead).
//!
//! Apple Music lyrics follow the sender's RTP/NTP timeline. If we play packets
//! as they arrive, audio is early. This clock says when each RTP timestamp
//! should hit the speaker.

use std::collections::VecDeque;

use tracing::info;

use std::sync::atomic::{AtomicU32, Ordering};

use crate::rtp::{ntp_to_unix_ns, unix_now_ns};

/// How far ahead of the sender's official play time we start audio (ms).
/// Always 0 in product use so Apple Music lyrics stay on the sender clock.
static INBOUND_PLAY_AHEAD_MS: AtomicU32 = AtomicU32::new(0);

/// Live inbound snappiness. Applies to the current receive session.
pub fn set_inbound_play_ahead_ms(ms: u32) {
    INBOUND_PLAY_AHEAD_MS.store(ms.min(1_600), Ordering::Relaxed);
}

pub fn inbound_play_ahead_ms() -> u32 {
    INBOUND_PLAY_AHEAD_MS.load(Ordering::Relaxed)
}

fn play_ahead_ns() -> i128 {
    inbound_play_ahead_ms() as i128 * 1_000_000
}

/// How far NTP may drift from our wall clock before we treat it as a private domain.
const NTP_DOMAIN_SLACK_NS: u128 = 30_000_000_000;
/// Drop frames later than this (already missed).
const LATE_DROP_NS: i128 = 250_000_000;
/// Cap wait so a bad mapping cannot stall forever.
const MAX_EARLY_NS: i128 = 4_000_000_000;

/// Shared play timeline for one inbound session.
#[derive(Debug, Clone)]
pub struct PlayClock {
    rate: u32,
    /// RTP timestamp that corresponds to [`sync_unix_ns`].
    sync_rtp: u32,
    sync_unix_ns: u128,
    has_mapping: bool,
    has_remote_sync: bool,
    /// Used until the first PT=84 (Apple Music lyric lead).
    lead_ns: u128,
}

impl PlayClock {
    pub fn new(rate: u32, lead_ms: u32) -> Self {
        Self {
            rate: rate.max(1),
            sync_rtp: 0,
            sync_unix_ns: 0,
            has_mapping: false,
            has_remote_sync: false,
            lead_ns: lead_ms.max(80) as u128 * 1_000_000,
        }
    }

    /// PT=84: `sync_rtp` is what should be playing at `ntp`.
    pub fn note_pt84(&mut self, sync_rtp: u32, ntp: u64, next_rtp: u32) {
        let now = unix_now_ns();
        let mapped = ntp_to_unix_ns(ntp);
        let sync_unix = if mapped.abs_diff(now) > NTP_DOMAIN_SLACK_NS {
            // Sender NTP is not wall-clock (classic RAOP domain). Trust "playing now".
            now
        } else {
            mapped
        };
        let first = !self.has_remote_sync;
        self.sync_rtp = sync_rtp;
        self.sync_unix_ns = sync_unix;
        self.has_mapping = true;
        self.has_remote_sync = true;
        if first {
            let lead_samp = next_rtp.wrapping_sub(sync_rtp);
            let lead_ms = (lead_samp as u64).saturating_mul(1000) / self.rate as u64;
            info!(
                "Play clock locked to PT=84 sync_rtp={sync_rtp} next_rtp={next_rtp} \
                 sender_lead≈{lead_ms}ms play_ahead={}ms ntp_wall={}",
                inbound_play_ahead_ms(),
                mapped.abs_diff(now) <= NTP_DOMAIN_SLACK_NS
            );
        }
    }

    /// No PT=84 yet: first audio frame plays after `lead_ms`.
    pub fn note_audio(&mut self, rtp_ts: u32) {
        if self.has_mapping {
            return;
        }
        self.sync_rtp = rtp_ts;
        let ahead = inbound_play_ahead_ms() as u128 * 1_000_000;
        let hold = self.lead_ns.saturating_sub(ahead).max(80_000_000);
        self.sync_unix_ns = unix_now_ns().saturating_add(hold);
        self.has_mapping = true;
        info!(
            "Play clock local anchor rtp={rtp_ts} hold={}ms (lead={} ahead={})",
            hold / 1_000_000,
            self.lead_ns / 1_000_000,
            inbound_play_ahead_ms()
        );
    }

    pub fn reset_anchor(&mut self) {
        if !self.has_remote_sync {
            self.has_mapping = false;
        }
    }

    /// Nanoseconds until `rtp_ts` should play (negative = late).
    pub fn wait_ns(&self, rtp_ts: u32) -> i128 {
        if !self.has_mapping {
            return self.lead_ns as i128;
        }
        let d = rtp_ts.wrapping_sub(self.sync_rtp) as i32 as i128;
        let target = self.sync_unix_ns as i128
            + d.saturating_mul(1_000_000_000) / self.rate as i128;
        (target - unix_now_ns() as i128 - play_ahead_ns())
            .clamp(-LATE_DROP_NS * 4, MAX_EARLY_NS)
    }

    pub fn is_due(&self, rtp_ts: u32) -> bool {
        self.wait_ns(rtp_ts) <= 2_000_000 // 2 ms slack
    }

    pub fn too_late(&self, rtp_ts: u32) -> bool {
        self.wait_ns(rtp_ts) < -LATE_DROP_NS
    }

    pub fn has_remote_sync(&self) -> bool {
        self.has_remote_sync
    }
}

/// PCM frames waiting for their RTP play time.
#[derive(Default)]
pub struct FrameQueue {
    frames: VecDeque<(u32, Vec<i16>)>,
}

impl FrameQueue {
    pub fn push(&mut self, rtp_ts: u32, pcm: Vec<i16>) {
        self.frames.push_back((rtp_ts, pcm));
        // Keep ~6 s @ 352-sample frames (≈ 750 frames) max.
        while self.frames.len() > 800 {
            self.frames.pop_front();
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Pop every frame whose play time has arrived (or is slightly late).
    pub fn take_due(&mut self, clock: &PlayClock) -> Vec<Vec<i16>> {
        let mut out = Vec::new();
        while let Some((ts, _)) = self.frames.front() {
            if clock.too_late(*ts) {
                self.frames.pop_front();
                continue;
            }
            if clock.is_due(*ts) {
                if let Some((_, pcm)) = self.frames.pop_front() {
                    out.push(pcm);
                }
            } else {
                break;
            }
        }
        out
    }
}

/// Parse classic / AP2 PT=84 sync (20 bytes).
pub fn parse_pt84(packet: &[u8]) -> Option<(u32, u64, u32)> {
    if packet.len() < 20 {
        return None;
    }
    if (packet[1] & 0x7f) != 84 {
        return None;
    }
    let sync_rtp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let ntp = u64::from_be_bytes([
        packet[8], packet[9], packet[10], packet[11], packet[12], packet[13], packet[14],
        packet[15],
    ]);
    let next_rtp = u32::from_be_bytes([packet[16], packet[17], packet[18], packet[19]]);
    Some((sync_rtp, ntp, next_rtp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_packet_waits_for_lead() {
        set_inbound_play_ahead_ms(0);
        let mut c = PlayClock::new(44_100, 1_500);
        c.note_audio(1_000);
        let w = c.wait_ns(1_000);
        assert!(w > 1_000_000_000, "first frame should wait ~1.5s, got {w}");
        assert!(w < 1_700_000_000);
        // 441 samples later ≈ 10 ms more
        let w2 = c.wait_ns(1_000 + 441);
        assert!(w2 > w);
    }

    #[test]
    fn pt84_sync_rtp_is_due_now() {
        set_inbound_play_ahead_ms(0);
        let mut c = PlayClock::new(44_100, 1_500);
        let now_ntp = crate::rtp::unix_ns_to_ntp(unix_now_ns());
        c.note_pt84(50_000, now_ntp, 50_000 + 22_050);
        let w = c.wait_ns(50_000);
        assert!(w.abs() < 20_000_000, "sync_rtp should be ~now, wait_ns={w}");
        let later = c.wait_ns(50_000 + 22_050);
        assert!(later > 400_000_000, "next_rtp (~0.5s) should wait, got {later}");
    }

    #[test]
    fn parse_pt84_roundtrip_shape() {
        let mut p = [0u8; 20];
        p[0] = 0x80;
        p[1] = 0xd4;
        p[4..8].copy_from_slice(&10u32.to_be_bytes());
        p[8..16].copy_from_slice(&0x1111_2222_3333_4444u64.to_be_bytes());
        p[16..20].copy_from_slice(&20u32.to_be_bytes());
        let (s, n, n2) = parse_pt84(&p).unwrap();
        assert_eq!(s, 10);
        assert_eq!(n2, 20);
        assert_eq!(n, 0x1111_2222_3333_4444);
    }
}
