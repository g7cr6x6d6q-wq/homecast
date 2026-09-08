//! AAC / AAC-ELD decoder for AirPlay 2 buffered audio (type 103).
//!
//! Uses Symphonia. AAC-LC (ct=4) is reliable. AAC-ELD (ct=8) is best-effort:
//! we feed SETUP `asc` when present, then retry raw AU vs ADTS wrapping.

use anyhow::{bail, Result};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{
    CodecParameters, CodecRegistry, Decoder, DecoderOptions, CODEC_TYPE_AAC,
};
use symphonia::core::formats::Packet;
use tracing::{debug, info, warn};

/// Per-session AAC decoder.
pub struct AacRx {
    decoder: Box<dyn Decoder>,
    sample_rate: u32,
    channels: u16,
    eld: bool,
    decode_ok: u64,
    decode_err: u64,
}

impl AacRx {
    /// Create from optional AudioSpecificConfig (`asc` from SETUP) and hints.
    #[allow(dead_code)]
    pub fn new(asc: Option<&[u8]>, sample_rate: u32, channels: u16) -> Result<Self> {
        Self::new_with_hint(asc, sample_rate, channels, false)
    }

    pub fn new_with_hint(
        asc: Option<&[u8]>,
        sample_rate: u32,
        channels: u16,
        prefer_eld: bool,
    ) -> Result<Self> {
        let eld = prefer_eld || asc.map(asc_looks_eld).unwrap_or(false);
        let extra = if let Some(asc) = asc {
            if !asc.is_empty() {
                info!(
                    "AAC decoder: ASC {} B aot={} eld={} rate={} ch={}",
                    asc.len(),
                    asc_audio_object_type(asc).unwrap_or(0),
                    eld,
                    sample_rate,
                    channels
                );
                asc.to_vec()
            } else {
                default_asc(sample_rate, channels, eld)
            }
        } else {
            info!(
                "AAC decoder: synthetic {} ASC rate={} ch={}",
                if eld { "AAC-ELD" } else { "AAC-LC" },
                sample_rate,
                channels
            );
            default_asc(sample_rate, channels, eld)
        };

        let decoder = make_decoder(&extra, sample_rate, channels).or_else(|e| {
            if eld {
                warn!("AAC-ELD codec init failed ({e:#}) — trying AAC-LC ASC");
                let lc = default_asc(sample_rate, channels, false);
                make_decoder(&lc, sample_rate, channels)
            } else {
                Err(e)
            }
        })?;

        Ok(Self {
            decoder,
            sample_rate,
            channels: channels.max(1),
            eld,
            decode_ok: 0,
            decode_err: 0,
        })
    }

    /// Decode one access unit → interleaved i16 PCM.
    pub fn decode_au(&mut self, au: &[u8]) -> Result<Vec<i16>> {
        if au.is_empty() {
            bail!("empty AAC AU");
        }

        if let Ok(pcm) = self.try_decode(au) {
            self.note_ok();
            return Ok(pcm);
        }

        // Some senders already wrap ADTS; strip and retry raw if present.
        if au.len() > 7 && au[0] == 0xFF && (au[1] & 0xF0) == 0xF0 {
            if let Ok(pcm) = self.try_decode(&au[7..]) {
                self.note_ok();
                return Ok(pcm);
            }
        }

        let wrapped = wrap_adts_lc(au, self.sample_rate, self.channels);
        match self.try_decode(&wrapped) {
            Ok(pcm) => {
                self.note_ok();
                Ok(pcm)
            }
            Err(e) => {
                self.decode_err += 1;
                if self.decode_err <= 5 || self.decode_err % 200 == 0 {
                    warn!(
                        "AAC decode failed (#{}, eld={}, au={} B): {e:#}",
                        self.decode_err,
                        self.eld,
                        au.len()
                    );
                }
                Err(e)
            }
        }
    }

    fn try_decode(&mut self, au: &[u8]) -> Result<Vec<i16>> {
        let packet = Packet::new_from_slice(0, 0, 0, au);
        let decoded = self
            .decoder
            .decode(&packet)
            .map_err(|e| anyhow::anyhow!("AAC decode: {e}"))?;
        let pcm = buffer_to_i16_interleaved(decoded, self.channels as usize);
        if pcm.is_empty() {
            bail!("AAC produced no PCM");
        }
        Ok(pcm)
    }

    fn note_ok(&mut self) {
        self.decode_ok += 1;
        if self.decode_ok == 1 {
            info!(
                "AAC first frame ok (eld={} rate={} ch={})",
                self.eld, self.sample_rate, self.channels
            );
        }
    }
}

fn make_decoder(asc: &[u8], sample_rate: u32, _channels: u16) -> Result<Box<dyn Decoder>> {
    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_AAC)
        .with_sample_rate(sample_rate)
        .with_channels(
            symphonia::core::audio::Channels::FRONT_LEFT
                | symphonia::core::audio::Channels::FRONT_RIGHT,
        );
    if !asc.is_empty() {
        params.with_extra_data(asc.to_vec().into_boxed_slice());
    }
    let registry = CodecRegistry::default();
    registry
        .make(&params, &DecoderOptions::default())
        .map_err(|e| anyhow::anyhow!("AAC codec make: {e}"))
}

fn buffer_to_i16_interleaved(buf: AudioBufferRef<'_>, want_ch: usize) -> Vec<i16> {
    match buf {
        AudioBufferRef::F32(b) => copy_f32(&b, want_ch),
        AudioBufferRef::F64(b) => {
            let frames = b.frames();
            let ch = b.spec().channels.count().min(want_ch).max(1);
            let mut out = Vec::with_capacity(frames * ch);
            for i in 0..frames {
                for c in 0..ch {
                    let s = b.chan(c)[i] as f32;
                    out.push(f32_to_i16(s));
                }
            }
            out
        }
        AudioBufferRef::S16(b) => {
            let frames = b.frames();
            let ch = b.spec().channels.count().min(want_ch).max(1);
            let mut out = Vec::with_capacity(frames * ch);
            for i in 0..frames {
                for c in 0..ch {
                    out.push(b.chan(c)[i]);
                }
            }
            out
        }
        AudioBufferRef::S32(b) => {
            let frames = b.frames();
            let ch = b.spec().channels.count().min(want_ch).max(1);
            let mut out = Vec::with_capacity(frames * ch);
            for i in 0..frames {
                for c in 0..ch {
                    out.push((b.chan(c)[i] >> 16) as i16);
                }
            }
            out
        }
        _ => {
            debug!("AAC unexpected sample format (not F32/F64/S16/S32)");
            Vec::new()
        }
    }
}

fn copy_f32(b: &symphonia::core::audio::AudioBuffer<f32>, want_ch: usize) -> Vec<i16> {
    let frames = b.frames();
    let ch = b.spec().channels.count().min(want_ch).max(1);
    let mut out = Vec::with_capacity(frames * ch);
    for i in 0..frames {
        for c in 0..ch {
            out.push(f32_to_i16(b.chan(c)[i]));
        }
    }
    out
}

fn f32_to_i16(s: f32) -> i16 {
    (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

fn sampling_freq_index(sample_rate: u32) -> u8 {
    match sample_rate {
        96000 => 0,
        88200 => 1,
        64000 => 2,
        48000 => 3,
        44100 => 4,
        32000 => 5,
        24000 => 6,
        22050 => 7,
        16000 => 8,
        12000 => 9,
        11025 => 10,
        8000 => 11,
        _ => 4,
    }
}

fn default_asc(sample_rate: u32, channels: u16, eld: bool) -> Vec<u8> {
    if eld {
        default_asc_eld(sample_rate, channels)
    } else {
        default_asc_lc(sample_rate, channels)
    }
}

/// Minimal AudioSpecificConfig for AAC-LC (AOT=2).
fn default_asc_lc(sample_rate: u32, channels: u16) -> Vec<u8> {
    let sfi = sampling_freq_index(sample_rate) as u16;
    let ch = match channels {
        1 => 1u16,
        _ => 2,
    };
    let aot: u16 = 2;
    let bits: u16 = (aot << 11) | (sfi << 7) | (ch << 3);
    vec![(bits >> 8) as u8, (bits & 0xff) as u8]
}

/// AAC-ELD (AOT=39) AudioSpecificConfig using the AOT escape form.
fn default_asc_eld(sample_rate: u32, channels: u16) -> Vec<u8> {
    let sfi = sampling_freq_index(sample_rate);
    let ch = if channels == 1 { 1u8 } else { 2u8 };
    // 5 bits AOT=31, 6 bits (39-32)=7, 4 bits sfi, 4 bits ch, 1 bit frameLength=0
    let mut bits: u32 = 0;
    bits |= 31 << 19;
    bits |= 7 << 13;
    bits |= (sfi as u32) << 9;
    bits |= (ch as u32) << 5;
    vec![
        (bits >> 16) as u8,
        (bits >> 8) as u8,
        bits as u8,
    ]
}

fn asc_audio_object_type(asc: &[u8]) -> Option<u8> {
    if asc.is_empty() {
        return None;
    }
    let aot = asc[0] >> 3;
    if aot == 31 {
        if asc.len() < 2 {
            return None;
        }
        let ext = ((asc[0] & 7) << 3) | (asc[1] >> 5);
        Some(32 + ext)
    } else {
        Some(aot)
    }
}

fn asc_looks_eld(asc: &[u8]) -> bool {
    matches!(asc_audio_object_type(asc), Some(39) | Some(23))
}

/// Wrap a raw AU in a 7-byte ADTS header (AAC-LC profile). Helps some decoders.
pub fn wrap_adts_lc(au: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let sfi = sampling_freq_index(sample_rate);
    let ch = match channels {
        1 => 1u8,
        _ => 2,
    };
    let frame_len = au.len() + 7;
    let mut h = [0u8; 7];
    h[0] = 0xFF;
    h[1] = 0xF1; // MPEG-4, no CRC
    h[2] = (1 << 6) | (sfi << 2) | (ch >> 2); // profile AAC-LC=1
    h[3] = ((ch & 3) << 6) | ((frame_len >> 11) as u8);
    h[4] = ((frame_len >> 3) & 0xff) as u8;
    h[5] = (((frame_len & 7) << 5) as u8) | 0x1F;
    h[6] = 0xFC;
    let mut out = Vec::with_capacity(frame_len);
    out.extend_from_slice(&h);
    out.extend_from_slice(au);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lc_asc_is_two_bytes() {
        let a = default_asc_lc(44100, 2);
        assert_eq!(a.len(), 2);
        assert_eq!(asc_audio_object_type(&a), Some(2));
        assert!(!asc_looks_eld(&a));
    }

    #[test]
    fn eld_asc_uses_escape_aot() {
        let a = default_asc_eld(44100, 2);
        assert!(a.len() >= 3);
        assert_eq!(asc_audio_object_type(&a), Some(39));
        assert!(asc_looks_eld(&a));
    }

    #[test]
    fn adts_wrap_adds_seven_bytes() {
        let au = vec![0u8; 32];
        let w = wrap_adts_lc(&au, 44100, 2);
        assert_eq!(w.len(), 39);
        assert_eq!(w[0], 0xFF);
    }
}
