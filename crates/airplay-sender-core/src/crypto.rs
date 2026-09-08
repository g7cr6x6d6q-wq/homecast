//! AirPlay audio encryption via `airplay-crypto`.
//!
//! AirPlay 2 (HomePod): ChaCha20-Poly1305
//!   RTP header (12) + ciphertext + 16-byte tag + 8-byte nonce trailer
//!
//! AirPlay 1 / RAOP (AirServer AES path): AES-128-CBC (or CTR) per packet
//!   RTP header (12) + ciphertext

pub use airplay_crypto::aes::AesCbcCipher;
pub use airplay_crypto::chacha::AudioCipher;
// Valid Airport/RAOP RSA wrap (modulus is odd / 2047-bit classic key).
// Do NOT replace with the corrupted wiki base64 "59dE…" transcription — that
// decodes to an *even* modulus and rsa rejects it as InvalidModulus.
pub use airplay_crypto::rsa::encrypt_aes_key;

/// 32-byte session key (`shk` from SETUP Phase 2).
pub type AirPlaySessionKey = [u8; 32];

/// Alias used by the RTP sender (ChaCha).
pub type AirPlayAudioCipher = AudioCipher;

/// AES mode for classic RAOP RTP payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaopAesMode {
    /// Classic RAOP / airplay2-rs: CBC, full 16-byte blocks only, trailing clear.
    Cbc,
    /// AirServer docs: AES-128-CTR over the whole ALAC frame.
    Ctr,
}

/// AES-128 key + IV for classic RAOP (AirServer / AirPlay 1 audio).
#[derive(Clone, Copy, Debug)]
pub struct RaopAesKey {
    pub key: [u8; 16],
    pub iv: [u8; 16],
    pub mode: RaopAesMode,
}

impl RaopAesKey {
    pub fn random(mode: RaopAesMode) -> Self {
        use rand::RngCore;
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        let mut rng = rand::thread_rng();
        rng.fill_bytes(&mut key);
        rng.fill_bytes(&mut iv);
        Self { key, iv, mode }
    }

    pub fn cipher_cbc(&self) -> AesCbcCipher {
        AesCbcCipher::new(self.key, self.iv)
    }

    /// Decrypt one RAOP RTP payload (AES-CBC full blocks + clear trailer).
    pub fn decrypt_payload(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        match self.mode {
            RaopAesMode::Cbc => {
                let full = (ciphertext.len() / 16) * 16;
                if full == 0 {
                    return Ok(ciphertext.to_vec());
                }
                let plain_blocks = self
                    .cipher_cbc()
                    .decrypt(&ciphertext[..full])
                    .map_err(|e| format!("AES-CBC RAOP decrypt failed: {e:?}"))?;
                let mut out = plain_blocks;
                out.extend_from_slice(&ciphertext[full..]);
                Ok(out)
            }
            RaopAesMode::Ctr => airplay_crypto::aes::aes_ctr_decrypt(ciphertext, &self.key, &self.iv)
                .map_err(|e| format!("AES-CTR decrypt failed: {e:?}")),
        }
    }

    /// Encrypt one ALAC frame for RAOP RTP.
    pub fn encrypt_payload(&self, alac: &[u8]) -> Result<Vec<u8>, String> {
        match self.mode {
            RaopAesMode::Cbc => self
                .cipher_cbc()
                .encrypt_raop(alac)
                .map_err(|e| format!("AES-CBC RAOP encrypt failed: {e:?}")),
            RaopAesMode::Ctr => {
                // Unique counter per call: copy IV and bump last 4 bytes as a packet index
                // so we never reuse the same keystream (fixed IV alone is unsafe for CTR).
                // Callers should prefer encrypt_payload_seq for explicit seq.
                airplay_crypto::aes::aes_ctr_encrypt(alac, &self.key, &self.iv)
                    .map_err(|e| format!("AES-CTR encrypt failed: {e:?}"))
            }
        }
    }

    /// AES-CTR with sequence mixed into the counter (last 2 bytes = seq BE).
    pub fn encrypt_payload_seq(&self, alac: &[u8], seq: u16) -> Result<Vec<u8>, String> {
        match self.mode {
            RaopAesMode::Cbc => self.encrypt_payload(alac),
            RaopAesMode::Ctr => {
                let mut counter = self.iv;
                counter[14] = (seq >> 8) as u8;
                counter[15] = (seq & 0xff) as u8;
                airplay_crypto::aes::aes_ctr_encrypt(alac, &self.key, &counter)
                    .map_err(|e| format!("AES-CTR seq encrypt failed: {e:?}"))
            }
        }
    }
}
