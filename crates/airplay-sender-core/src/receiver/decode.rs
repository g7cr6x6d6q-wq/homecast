//! ALAC decode for inbound RAOP frames (R0.4).

use alac::{Decoder, StreamInfo};
use anyhow::{bail, Context, Result};

/// Streaming ALAC decoder configured from SDP `a=fmtp:96 …`.
pub struct AlacRx {
    decoder: Decoder,
    pcm_scratch: Vec<i16>,
    samples_per_frame: usize,
    channels: usize,
    sample_rate: u32,
}

impl AlacRx {
    /// Build from classic RAOP fmtp parameters (everything after `a=fmtp:96 `).
    pub fn from_fmtp(params: &str) -> Result<Self> {
        let info = StreamInfo::from_sdp_format_parameters(params.trim())
            .map_err(|e| anyhow::anyhow!("ALAC StreamInfo from SDP: {e}"))?;
        let samples_per_frame = info.max_frames_per_packet() as usize;
        let channels = info.channels() as usize;
        let sample_rate = info.sample_rate();
        let decoder = Decoder::new(info);
        let pcm_scratch = vec![0i16; samples_per_frame * channels.max(1)];
        Ok(Self {
            decoder,
            pcm_scratch,
            samples_per_frame,
            channels,
            sample_rate,
        })
    }

    /// Default 352@44.1 stereo (HomeCast / common RAOP).
    pub fn default_raop() -> Result<Self> {
        Self::from_fmtp("352 0 16 40 10 14 2 255 0 0 44100")
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Samples per channel per packet (classic RAOP default 352).
    pub fn samples_per_frame(&self) -> usize {
        self.samples_per_frame
    }

    /// Decode one ALAC packet → interleaved i16 PCM (owned copy for the ring).
    pub fn decode_frame(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        if packet.is_empty() {
            bail!("empty ALAC packet");
        }
        let need = self.samples_per_frame * self.channels;
        if self.pcm_scratch.len() < need {
            self.pcm_scratch.resize(need, 0);
        }
        let out = self
            .decoder
            .decode_packet(packet, &mut self.pcm_scratch)
            .map_err(|e| anyhow::anyhow!("ALAC decode: {e}"))?;
        Ok(out.to_vec())
    }
}

/// Parse SDP body for fmtp line and optional AES material (base64).
#[derive(Debug, Clone, Default)]
pub struct SdpAudioInfo {
    pub fmtp: Option<String>,
    pub rtpmap: Option<String>,
    pub is_alac: bool,
    pub is_lpcm: bool,
    /// Raw base64 rsaaeskey / fpaeskey (not unwrapped).
    pub aes_key_b64: Option<String>,
    pub aes_iv_b64: Option<String>,
    pub has_fpaeskey: bool,
}

impl SdpAudioInfo {
    pub fn parse(sdp: &str) -> Self {
        let mut info = Self::default();
        for line in sdp.lines() {
            let line = line.trim().trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("a=fmtp:96 ") {
                info.fmtp = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("a=fmtp:96\t") {
                info.fmtp = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("a=rtpmap:96 ") {
                info.rtpmap = Some(rest.trim().to_string());
                let lower = rest.to_ascii_lowercase();
                info.is_alac = lower.contains("applelossless") || lower.contains("alac");
                info.is_lpcm = lower.contains("l16") || lower.contains("lpcm") || lower.contains("pcm");
            } else if let Some(rest) = line.strip_prefix("a=rsaaeskey:") {
                info.aes_key_b64 = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("a=fpaeskey:") {
                info.aes_key_b64 = Some(rest.trim().to_string());
                info.has_fpaeskey = true;
            } else if let Some(rest) = line.strip_prefix("a=aesiv:") {
                info.aes_iv_b64 = Some(rest.trim().to_string());
            }
        }
        if info.fmtp.is_some() && !info.is_lpcm {
            info.is_alac = true;
        }
        info
    }

    pub fn make_decoder(&self) -> Result<AlacRx> {
        if let Some(ref fmtp) = self.fmtp {
            AlacRx::from_fmtp(fmtp).context("create ALAC decoder from SDP fmtp")
        } else {
            AlacRx::default_raop()
        }
    }
}
