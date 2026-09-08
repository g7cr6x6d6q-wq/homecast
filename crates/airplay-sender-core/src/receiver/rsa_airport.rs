//! Airport Express well-known RSA private key — unwrap `a=rsaaeskey` (OAEP-SHA1).
//!
//! Same key used by shairport / shairport-sync (MIT). Required for classic RAOP
//! from iPhone when FairPlay is not available.

use anyhow::{Context, Result};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::{Oaep, RsaPrivateKey};
use sha1::Sha1;

/// PKCS#1 DER of the Airport private key (from shairport common.c PEM).
static AIRPORT_RSA_DER: &[u8] = include_bytes!("airport_rsa.der");

fn airport_private_key() -> Result<RsaPrivateKey> {
    RsaPrivateKey::from_pkcs1_der(AIRPORT_RSA_DER).context("parse Airport RSA private key DER")
}

/// Decrypt RSA-OAEP-SHA1 wrapped AES-128 key from SDP `a=rsaaeskey` (256-byte ciphertext).
pub fn decrypt_rsaaeskey(ciphertext: &[u8]) -> Result<[u8; 16]> {
    let key = airport_private_key()?;
    let padding = Oaep::new::<Sha1>();
    let plain = key
        .decrypt(padding, ciphertext)
        .map_err(|e| anyhow::anyhow!("RSA-OAEP decrypt failed: {e}"))?;
    if plain.len() != 16 {
        anyhow::bail!("unwrapped AES key length {} (want 16)", plain.len());
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&plain);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;
    use rsa::RsaPublicKey;

    #[test]
    fn parse_private_key() {
        airport_private_key().expect("load Airport key");
    }

    #[test]
    fn roundtrip_matching_key_pair() {
        // Encrypt with the public half of *our* private key (not airplay-crypto's
        // APPLE_RSA_MODULUS, which is a different transcription used for TX wrap).
        let privk = airport_private_key().unwrap();
        let pubk = RsaPublicKey::from(&privk);
        let aes = [0x11u8; 16];
        let padding = Oaep::new::<Sha1>();
        let ct = pubk
            .encrypt(&mut OsRng, padding, &aes)
            .expect("encrypt");
        assert_eq!(ct.len(), 256);
        let plain = decrypt_rsaaeskey(&ct).expect("decrypt");
        assert_eq!(plain, aes);
    }
}
