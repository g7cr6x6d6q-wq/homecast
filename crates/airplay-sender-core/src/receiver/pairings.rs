//! Persistent HAP controller pairings (identifier → Ed25519 LTPK).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// One paired AirPlay / HomeKit controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedController {
    /// Controller pairing identifier (UTF-8, often a UUID).
    pub identifier: String,
    /// Ed25519 long-term public key (32 bytes, hex).
    pub ltpk_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PairingsFile {
    controllers: Vec<PairedController>,
}

/// Disk-backed pairing store under `%AppData%\HomeCast\pairings.json`.
#[derive(Debug, Clone)]
pub struct PairingStore {
    path: PathBuf,
    controllers: Vec<PairedController>,
}

impl PairingStore {
    /// Empty store that still writes to the default path on first upsert.
    pub fn empty() -> Self {
        Self {
            path: store_path().unwrap_or_else(|_| {
                std::env::temp_dir().join("homecast-pairings.json")
            }),
            controllers: Vec::new(),
        }
    }

    pub fn load_or_create() -> Result<Self> {
        let path = store_path()?;
        if path.exists() {
            let data = fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let file: PairingsFile =
                serde_json::from_str(&data).unwrap_or_else(|e| {
                    warn!("pairings.json parse failed ({e}) — starting empty");
                    PairingsFile::default()
                });
            info!(
                "Loaded {} HAP pairing(s) from {}",
                file.controllers.len(),
                path.display()
            );
            return Ok(Self {
                path,
                controllers: file.controllers,
            });
        }
        Ok(Self {
            path,
            controllers: Vec::new(),
        })
    }

    pub fn upsert(&mut self, identifier: &[u8], ltpk: &[u8; 32]) -> Result<()> {
        let id = String::from_utf8_lossy(identifier).into_owned();
        let hex = hex::encode(ltpk);
        if let Some(existing) = self
            .controllers
            .iter_mut()
            .find(|c| c.identifier == id || c.ltpk_hex == hex)
        {
            existing.identifier = id.clone();
            existing.ltpk_hex = hex;
        } else {
            self.controllers.push(PairedController {
                identifier: id.clone(),
                ltpk_hex: hex,
            });
        }
        self.save()?;
        info!("Stored HAP pairing for controller id={id:?}");
        Ok(())
    }

    pub fn lookup(&self, identifier: &[u8]) -> Option<[u8; 32]> {
        let id = String::from_utf8_lossy(identifier);
        self.controllers
            .iter()
            .find(|c| c.identifier.as_bytes() == identifier || c.identifier == id)
            .and_then(|c| decode_ltpk(&c.ltpk_hex))
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.controllers.len()
    }

    fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = PairingsFile {
            controllers: self.controllers.clone(),
        };
        let json = serde_json::to_string_pretty(&file)?;
        fs::write(&self.path, json)
            .with_context(|| format!("write {}", self.path.display()))?;
        Ok(())
    }
}

fn decode_ltpk(hex_str: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(hex_str).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

fn store_path() -> Result<PathBuf> {
    let base = directories::ProjectDirs::from("com", "HomeCast", "HomeCast")
        .map(|d| d.config_dir().to_path_buf())
        .or_else(|| {
            std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("HomeCast"))
        })
        .context("resolve HomeCast config dir")?;
    Ok(base.join("pairings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_and_lookup_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "homecast-pairings-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("pairings.json");
        let _ = fs::remove_file(&path);
        let mut store = PairingStore {
            path: path.clone(),
            controllers: Vec::new(),
        };
        let id = b"AABBCCDD-EEFF-0011-2233-445566778899";
        let mut ltpk = [0u8; 32];
        ltpk[0] = 0xAB;
        ltpk[31] = 0xCD;
        store.upsert(id, &ltpk).unwrap();
        assert_eq!(store.lookup(id), Some(ltpk));

        let reloaded = {
            let data = fs::read_to_string(&path).unwrap();
            let file: PairingsFile = serde_json::from_str(&data).unwrap();
            PairingStore {
                path,
                controllers: file.controllers,
            }
        };
        assert_eq!(reloaded.lookup(id), Some(ltpk));
        let _ = fs::remove_dir_all(&dir);
    }
}
