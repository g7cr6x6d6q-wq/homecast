//! Persistent accessory identity for HAP pair-setup / pair-verify.

use std::fs;
use std::path::PathBuf;

use airplay_crypto::ed25519::IdentityKeyPair;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

/// Long-lived HomeCast speaker identity (seed, device id, setup PIN).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessoryIdentity {
    /// Ed25519 seed (32 bytes, hex).
    pub ed25519_seed_hex: String,
    /// 6-byte device id (MAC-like), hex.
    pub device_id_hex: String,
    /// Pair-setup PIN (default HomePod-style 3939 for transient).
    pub pin: String,
    /// Friendly name last used when advertising.
    pub name: String,
}

impl AccessoryIdentity {
    pub fn store_path() -> Result<PathBuf> {
        let base = directories::ProjectDirs::from("com", "HomeCast", "HomeCast")
            .map(|d| d.config_dir().to_path_buf())
            .or_else(|| {
                std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("HomeCast"))
            })
            .context("resolve HomeCast config dir")?;
        Ok(base.join("accessory_identity.json"))
    }

    pub fn load_or_create(default_name: &str) -> Result<Self> {
        let path = Self::store_path()?;
        if path.exists() {
            let data = fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let mut id: Self =
                serde_json::from_str(&data).context("parse accessory_identity.json")?;
            if id.pin.is_empty() {
                id.pin = "3939".into();
            }
            if id.name.is_empty() {
                id.name = default_name.to_string();
            }
            info!(
                "Loaded accessory identity device_id={} pin={} ({})",
                id.device_id_hex,
                id.pin,
                path.display()
            );
            return Ok(id);
        }

        let kp = IdentityKeyPair::generate();
        let seed = kp.seed();
        let mut device_id = [0u8; 6];
        // Locally administered MAC shape from public key bytes.
        let pk = kp.public_key();
        device_id.copy_from_slice(&pk[..6]);
        device_id[0] |= 0x02;

        let id = Self {
            ed25519_seed_hex: hex::encode(seed),
            device_id_hex: hex::encode(device_id),
            pin: "3939".into(),
            name: default_name.to_string(),
        };
        id.save()?;
        info!(
            "Created accessory identity device_id={} pin={} ({})",
            id.device_id_hex,
            id.pin,
            path.display()
        );
        Ok(id)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::store_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(&path, json).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    pub fn keypair(&self) -> Result<IdentityKeyPair> {
        let bytes = hex::decode(&self.ed25519_seed_hex).context("decode ed25519 seed")?;
        if bytes.len() != 32 {
            anyhow::bail!("ed25519 seed must be 32 bytes");
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes);
        Ok(IdentityKeyPair::from_seed(&seed))
    }

    pub fn device_id_bytes(&self) -> Result<[u8; 6]> {
        let bytes = hex::decode(&self.device_id_hex).context("decode device_id")?;
        if bytes.len() != 6 {
            anyhow::bail!("device_id must be 6 bytes");
        }
        let mut out = [0u8; 6];
        out.copy_from_slice(&bytes);
        Ok(out)
    }

    pub fn device_id_colon(&self) -> String {
        match self.device_id_bytes() {
            Ok(b) => format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                b[0], b[1], b[2], b[3], b[4], b[5]
            ),
            Err(_) => self.device_id_hex.clone(),
        }
    }

    /// Base64 (no pad) of Ed25519 public key for mDNS `pk=` / plist.
    pub fn public_key_b64(&self) -> Result<String> {
        use base64::Engine;
        let pk = self.keypair()?.public_key();
        Ok(base64::engine::general_purpose::STANDARD_NO_PAD.encode(pk))
    }
}
