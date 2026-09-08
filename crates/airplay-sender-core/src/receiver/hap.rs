//! HAP accessory pair-setup (transient + M5/M6) + pair-verify.

use std::sync::{Arc, Mutex};

use airplay_crypto::chacha::{decrypt_with_nonce, encrypt_with_nonce, nonce_from_string};
use airplay_crypto::curve25519::EcdhKeyPair;
use airplay_crypto::ed25519::{verify, IdentityKeyPair};
use airplay_crypto::hkdf;
use airplay_crypto::keys::{SessionKeys, SharedSecret};
use airplay_crypto::tlv::{Tlv8, TlvType};
use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};

use super::identity::AccessoryIdentity;
use super::pairings::PairingStore;
use super::srp_server::SrpServer;

const PS_MSG05: &[u8] = b"PS-Msg05";
const PS_MSG06: &[u8] = b"PS-Msg06";

/// Per-connection HAP state.
pub struct HapConn {
    identity: IdentityKeyPair,
    device_id: String,
    pin: String,
    pair_setup: Option<PairSetupAccessory>,
    pair_verify: Option<PairVerifyAccessory>,
    pairings: Arc<Mutex<PairingStore>>,
    /// After successful pair-verify (or transient setup key for verify).
    pub shared_secret: Option<Vec<u8>>,
    pub control_keys: Option<SessionKeys>,
    pub paired: bool,
    /// True after pair-verify M4 (control channel should encrypt next).
    pub verify_complete: bool,
}

impl HapConn {
    /// Controller write/read keys (swap when using as accessory).
    pub fn control_key_bytes(&self) -> Option<([u8; 32], [u8; 32])> {
        self.control_keys.as_ref().map(|k| {
            (*k.write_key.as_bytes(), *k.read_key.as_bytes())
        })
    }

    pub fn new(identity: &AccessoryIdentity, pairings: Arc<Mutex<PairingStore>>) -> Result<Self> {
        Ok(Self {
            identity: identity.keypair()?,
            device_id: identity.device_id_colon(),
            pin: identity.pin.clone(),
            pair_setup: None,
            pair_verify: None,
            pairings,
            shared_secret: None,
            control_keys: None,
            paired: false,
            verify_complete: false,
        })
    }

    /// Handle `POST /pair-setup` body → response body.
    pub fn handle_pair_setup(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        let tlv = Tlv8::parse(body).map_err(|e| anyhow::anyhow!("TLV parse: {e}"))?;
        let state = tlv.state().unwrap_or(0);
        debug!("pair-setup state={state} body_len={}", body.len());

        match state {
            1 => {
                // M1 from controller → M2
                let srp = SrpServer::new(b"Pair-Setup", self.pin.as_bytes());
                let mut out = Tlv8::new();
                out.set(TlvType::State, vec![0x02]);
                out.set(TlvType::Salt, srp.salt().to_vec());
                out.set(TlvType::PublicKey, srp.public_key());
                self.pair_setup = Some(PairSetupAccessory { srp });
                info!("pair-setup M1→M2 (PIN={})", self.pin);
                Ok(out.encode())
            }
            3 => {
                // M3 → M4
                let setup = self
                    .pair_setup
                    .as_mut()
                    .context("pair-setup M3 without M1")?;
                let a = tlv
                    .get(TlvType::PublicKey)
                    .context("M3 missing client public key")?;
                let m1 = tlv.get(TlvType::Proof).context("M3 missing client proof")?;
                // Pad A to 384 if needed
                let a = pad_srp_key(a);
                match setup.srp.process_client_proof(&a, m1) {
                    Ok(m2) => {
                        let secret = setup
                            .srp
                            .shared_secret()
                            .context("missing shared secret")?
                            .to_vec();
                        self.shared_secret = Some(secret.clone());
                        // Control keys after transient pair-setup (some paths skip verify).
                        match SessionKeys::derive_control_keys(&SharedSecret::new(secret)) {
                            Ok(keys) => {
                                self.control_keys = Some(keys);
                                self.paired = true;
                            }
                            Err(e) => warn!("derive_control_keys: {e:?}"),
                        }
                        let mut out = Tlv8::new();
                        out.set(TlvType::State, vec![0x04]);
                        out.set(TlvType::Proof, m2);
                        info!("pair-setup M3→M4 OK (transient complete)");
                        self.pair_setup = None;
                        Ok(out.encode())
                    }
                    Err(e) => {
                        warn!("pair-setup M3 failed: {e}");
                        let mut out = Tlv8::new();
                        out.set(TlvType::State, vec![0x04]);
                        out.set(TlvType::Error, vec![0x02]); // authentication
                        Ok(out.encode())
                    }
                }
            }
            5 => self.pair_setup_m5(&tlv),
            _ => {
                warn!("pair-setup unexpected state {state}");
                let mut out = Tlv8::new();
                out.set(TlvType::State, vec![state.wrapping_add(1)]);
                out.set(TlvType::Error, vec![0x01]);
                Ok(out.encode())
            }
        }
    }

    fn pair_setup_m5(&mut self, tlv: &Tlv8) -> Result<Vec<u8>> {
        let secret = self
            .shared_secret
            .as_ref()
            .context("pair-setup M5 without M4 shared secret")?;
        let session_key = hkdf::derive_pair_setup_key(secret)
            .map_err(|e| anyhow::anyhow!("pair-setup encrypt key: {e:?}"))?;

        let enc = tlv
            .get(TlvType::EncryptedData)
            .context("M5 missing EncryptedData")?;
        let nonce = nonce_from_string(PS_MSG05);
        let plain = decrypt_with_nonce(&session_key, &nonce, enc)
            .map_err(|e| anyhow::anyhow!("decrypt M5: {e:?}"))?;
        let inner = Tlv8::parse(&plain).map_err(|e| anyhow::anyhow!("M5 inner TLV: {e}"))?;

        let identifier = inner
            .get(TlvType::Identifier)
            .context("M5 missing Identifier")?;
        let ltpk_raw = inner
            .get(TlvType::PublicKey)
            .context("M5 missing controller LTPK")?;
        let sig_raw = inner
            .get(TlvType::Signature)
            .context("M5 missing Signature")?;
        if ltpk_raw.len() != 32 || sig_raw.len() != 64 {
            bail!(
                "M5 LTPK/sig lengths {} / {}",
                ltpk_raw.len(),
                sig_raw.len()
            );
        }
        let mut ltpk = [0u8; 32];
        ltpk.copy_from_slice(ltpk_raw);
        let mut sig = [0u8; 64];
        sig.copy_from_slice(sig_raw);

        let ios_device_x = hkdf::derive_key(
            secret,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
            32,
        )
        .map_err(|e| anyhow::anyhow!("controller sign key: {e:?}"))?;
        let mut message = Vec::new();
        message.extend_from_slice(&ios_device_x);
        message.extend_from_slice(identifier);
        message.extend_from_slice(&ltpk);
        verify(&ltpk, &message, &sig)
            .map_err(|e| anyhow::anyhow!("M5 signature verify: {e:?}"))?;

        if let Ok(mut store) = self.pairings.lock() {
            if let Err(e) = store.upsert(identifier, &ltpk) {
                warn!("Failed to persist pairing: {e:#}");
            }
        }

        let accessory_x = hkdf::derive_key(
            secret,
            b"Pair-Setup-Accessory-Sign-Salt",
            b"Pair-Setup-Accessory-Sign-Info",
            32,
        )
        .map_err(|e| anyhow::anyhow!("accessory sign key: {e:?}"))?;
        let acc_pk = self.identity.public_key();
        let id_bytes = self.device_id.as_bytes();
        let mut acc_msg = Vec::new();
        acc_msg.extend_from_slice(&accessory_x);
        acc_msg.extend_from_slice(id_bytes);
        acc_msg.extend_from_slice(&acc_pk);
        let acc_sig = self.identity.sign(&acc_msg);

        let mut out_inner = Tlv8::new();
        out_inner.set(TlvType::Identifier, id_bytes.to_vec());
        out_inner.set(TlvType::PublicKey, acc_pk.to_vec());
        out_inner.set(TlvType::Signature, acc_sig.to_vec());
        let nonce6 = nonce_from_string(PS_MSG06);
        let encrypted = encrypt_with_nonce(&session_key, &nonce6, &out_inner.encode())
            .map_err(|e| anyhow::anyhow!("encrypt M6: {e:?}"))?;

        self.paired = true;
        info!(
            "pair-setup M5→M6 OK — stored controller id={}",
            String::from_utf8_lossy(identifier)
        );

        let mut out = Tlv8::new();
        out.set(TlvType::State, vec![0x06]);
        out.set(TlvType::EncryptedData, encrypted);
        Ok(out.encode())
    }

    /// Handle `POST /pair-verify` body → response body.
    pub fn handle_pair_verify(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        // Transient raw format (68 bytes) or TLV8.
        if body.len() == 68 || body.len() == 64 {
            return self.handle_pair_verify_raw(body);
        }
        let tlv = Tlv8::parse(body).map_err(|e| anyhow::anyhow!("pair-verify TLV: {e}"))?;
        let state = tlv.state().unwrap_or(0);
        debug!("pair-verify TLV state={state} body_len={}", body.len());

        match state {
            1 => self.pair_verify_m1_tlv(&tlv),
            3 => self.pair_verify_m3_tlv(&tlv),
            _ => {
                let mut out = Tlv8::new();
                out.set(TlvType::State, vec![0x02]);
                out.set(TlvType::Error, vec![0x01]);
                Ok(out.encode())
            }
        }
    }

    fn pair_verify_m1_tlv(&mut self, tlv: &Tlv8) -> Result<Vec<u8>> {
        let client_pk = tlv
            .get(TlvType::PublicKey)
            .context("pair-verify M1 missing PublicKey")?;
        if client_pk.len() != 32 {
            bail!("pair-verify M1 ECDH key len {}", client_pk.len());
        }
        let mut client_ecdh = [0u8; 32];
        client_ecdh.copy_from_slice(client_pk);
        self.pair_verify_build_m2(client_ecdh)
    }

    fn handle_pair_verify_raw(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        // Common transient: [state=1][32B client ECDH][optional flags…]
        // Or flags-first variants — try to find 32-byte key.
        if body.len() < 33 {
            bail!("pair-verify raw too short");
        }
        // Layout A: byte0=1, bytes1..33 = ecdh
        let client_ecdh = if body[0] == 1 && body.len() >= 33 {
            let mut k = [0u8; 32];
            k.copy_from_slice(&body[1..33]);
            k
        } else if body.len() >= 36 && body[4] == 1 {
            // flags LE u32 then state then key
            let mut k = [0u8; 32];
            k.copy_from_slice(&body[5..37]);
            k
        } else {
            // last resort: bytes 1..33
            let mut k = [0u8; 32];
            k.copy_from_slice(&body[1..33]);
            k
        };
        self.pair_verify_build_m2(client_ecdh)
    }

    fn pair_verify_build_m2(&mut self, client_ecdh: [u8; 32]) -> Result<Vec<u8>> {
        let ecdh = EcdhKeyPair::generate();
        let server_ecdh = ecdh.public_key();
        let shared = ecdh
            .diffie_hellman(&client_ecdh)
            .map_err(|e| anyhow::anyhow!("ECDH: {e:?}"))?;

        let session_key = hkdf::derive_pair_verify_key(&shared)
            .map_err(|e| anyhow::anyhow!("PV key: {e:?}"))?;

        // Accessory signs: server_ecdh || identifier || client_ecdh
        let id_bytes = self.device_id.as_bytes();
        let mut msg = Vec::new();
        msg.extend_from_slice(&server_ecdh);
        msg.extend_from_slice(id_bytes);
        msg.extend_from_slice(&client_ecdh);
        let signature = self.identity.sign(&msg);

        // Encrypted sub-TLV: Identifier + Signature
        let mut sub = Tlv8::new();
        sub.set(TlvType::Identifier, id_bytes.to_vec());
        sub.set(TlvType::Signature, signature.to_vec());
        let plain = sub.encode();
        let nonce = nonce_from_string(b"PV-Msg02");
        let encrypted = encrypt_with_nonce(&session_key, &nonce, &plain)
            .map_err(|e| anyhow::anyhow!("encrypt M2: {e:?}"))?;

        let mut out = Tlv8::new();
        out.set(TlvType::State, vec![0x02]);
        out.set(TlvType::PublicKey, server_ecdh.to_vec());
        out.set(TlvType::EncryptedData, encrypted);

        self.pair_verify = Some(PairVerifyAccessory {
            client_ecdh,
            server_ecdh,
            session_key,
            shared_ecdh: shared.to_vec(),
        });
        info!("pair-verify M1→M2");
        Ok(out.encode())
    }

    fn pair_verify_m3_tlv(&mut self, tlv: &Tlv8) -> Result<Vec<u8>> {
        let pv = self
            .pair_verify
            .as_ref()
            .context("pair-verify M3 without M1")?;
        let enc = tlv
            .get(TlvType::EncryptedData)
            .context("M3 missing EncryptedData")?;
        let nonce = nonce_from_string(b"PV-Msg03");
        let plain = decrypt_with_nonce(&pv.session_key, &nonce, enc)
            .map_err(|e| anyhow::anyhow!("decrypt M3: {e:?}"))?;
        let inner = Tlv8::parse(&plain).map_err(|e| anyhow::anyhow!("M3 inner TLV: {e}"))?;
        let id = inner.get(TlvType::Identifier);
        let sig_raw = inner.get(TlvType::Signature);

        if let (Some(id), Some(sig_raw)) = (id, sig_raw) {
            if sig_raw.len() == 64 {
                let mut sig = [0u8; 64];
                sig.copy_from_slice(sig_raw);
                let stored = self
                    .pairings
                    .lock()
                    .ok()
                    .and_then(|s| s.lookup(id));
                if let Some(ltpk) = stored {
                    if !verify_pair_verify_sig(
                        &ltpk,
                        &pv.client_ecdh,
                        id,
                        &pv.server_ecdh,
                        &sig,
                    ) {
                        warn!(
                            "pair-verify M3 signature mismatch for id={}",
                            String::from_utf8_lossy(id)
                        );
                        let mut out = Tlv8::new();
                        out.set(TlvType::State, vec![0x04]);
                        out.set(TlvType::Error, vec![0x02]);
                        return Ok(out.encode());
                    }
                    info!(
                        "pair-verify M3 signature OK for id={}",
                        String::from_utf8_lossy(id)
                    );
                } else {
                    info!(
                        "pair-verify M3: no stored pairing for id={} — accepting (open speaker)",
                        String::from_utf8_lossy(id)
                    );
                }
            }
        }

        let shared = SharedSecret::new(pv.shared_ecdh.clone());
        let keys = SessionKeys::derive_control_keys(&shared)
            .map_err(|e| anyhow::anyhow!("control keys: {e:?}"))?;
        self.control_keys = Some(keys);
        self.shared_secret = Some(pv.shared_ecdh.clone());
        self.paired = true;
        self.verify_complete = true;
        self.pair_verify = None;
        info!("pair-verify M3→M4 OK — control encryption armed");

        let mut out = Tlv8::new();
        out.set(TlvType::State, vec![0x04]);
        Ok(out.encode())
    }
}

/// Try common HomeKit pair-verify signature layouts.
fn verify_pair_verify_sig(
    ltpk: &[u8; 32],
    client_ecdh: &[u8; 32],
    identifier: &[u8],
    server_ecdh: &[u8; 32],
    sig: &[u8; 64],
) -> bool {
    let layouts: [&[&[u8]]; 3] = [
        &[client_ecdh, identifier, server_ecdh],
        &[client_ecdh, server_ecdh, identifier],
        &[identifier, client_ecdh, server_ecdh],
    ];
    for parts in layouts {
        let mut msg = Vec::new();
        for p in parts {
            msg.extend_from_slice(p);
        }
        if verify(ltpk, &msg, sig).is_ok() {
            return true;
        }
    }
    false
}

struct PairSetupAccessory {
    srp: SrpServer,
}

struct PairVerifyAccessory {
    #[allow(dead_code)]
    client_ecdh: [u8; 32],
    #[allow(dead_code)]
    server_ecdh: [u8; 32],
    session_key: [u8; 32],
    shared_ecdh: Vec<u8>,
}

fn pad_srp_key(raw: &[u8]) -> Vec<u8> {
    if raw.len() >= 384 {
        raw[raw.len() - 384..].to_vec()
    } else {
        let mut p = vec![0u8; 384 - raw.len()];
        p.extend_from_slice(raw);
        p
    }
}

/// Build GET /info binary plist body (AirPlay speaker + buffered audio hints).
pub fn build_info_plist(identity: &AccessoryIdentity, name: &str) -> Result<Vec<u8>> {
    use plist::{Dictionary, Value};

    let device_id = identity.device_id_colon();
    let pk = identity.public_key_b64()?;
    // features 64-bit: low 0x527D5FD1, high 0x4010A (bit 40 = SupportsBufferedAudio).
    let features: u64 = (0x4010Au64 << 32) | 0x527D5FD1u64;

    let mut dict = Dictionary::new();
    dict.insert("deviceID".into(), Value::String(device_id.clone()));
    dict.insert("name".into(), Value::String(name.into()));
    dict.insert("model".into(), Value::String("AppleTV6,2".into()));
    dict.insert("manufacturer".into(), Value::String("HomeCast".into()));
    dict.insert("sourceVersion".into(), Value::String("220.68".into()));
    dict.insert("protocolVersion".into(), Value::String("1.1".into()));
    dict.insert("statusFlags".into(), Value::Integer(4.into()));
    dict.insert("features".into(), Value::Integer(features.into()));
    dict.insert("pk".into(), Value::String(pk));
    dict.insert("pi".into(), Value::String(device_id.clone()));
    dict.insert("vv".into(), Value::Integer(2.into()));
    dict.insert("keepAliveLowPower".into(), Value::Boolean(true));
    dict.insert("keepAliveSendStatsAsBody".into(), Value::Boolean(true));
    // ALAC 44.1 stereo + AAC-LC/ELD 44.1/48 stereo (buffered often uses AAC).
    let audio_formats: u64 =
        0x40000 | 0x400000 | 0x800000 | 0x1000000 | 0x2000000;
    dict.insert(
        "audioFormats".into(),
        Value::Integer(audio_formats.into()),
    );
    // Realtime stays snappy; Apple Music (buffered 103) times lyrics to ~1.5 s.
    let mut latencies = Vec::new();
    for &ty in &[96u64, 100, 102, 103] {
        let out_us: i64 = if ty == 96 { 400_000 } else { 2_000_000 };
        let mut l = Dictionary::new();
        l.insert("type".into(), Value::Integer(ty.into()));
        l.insert("inputLatencyMicros".into(), Value::Integer(0.into()));
        l.insert(
            "outputLatencyMicros".into(),
            Value::Integer(out_us.into()),
        );
        if ty != 96 {
            l.insert("audioType".into(), Value::String("media".into()));
        }
        latencies.push(Value::Dictionary(l));
    }
    dict.insert("audioLatencies".into(), Value::Array(latencies));

    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(dict))
        .context("encode /info plist")?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use airplay_crypto::ed25519::IdentityKeyPair;
    use airplay_pairing::PairSetup;

    fn test_identity() -> AccessoryIdentity {
        let kp = IdentityKeyPair::generate();
        AccessoryIdentity {
            ed25519_seed_hex: hex::encode(kp.seed()),
            device_id_hex: "aabbccddeeff".into(),
            pin: "3939".into(),
            name: "TestSpeaker".into(),
        }
    }

    #[test]
    fn pair_setup_full_m1_to_m6_stores_controller() {
        let id = test_identity();
        let store = Arc::new(Mutex::new(PairingStore::empty()));
        let mut hap = HapConn::new(&id, store.clone()).unwrap();
        let mut client = PairSetup::new("3939");

        let m1 = client.generate_m1().expect("m1");
        let m2 = hap.handle_pair_setup(&m1).expect("m2");
        client.process_m2(&m2).expect("process m2");

        let m3 = client.generate_m3().expect("m3");
        let m4 = hap.handle_pair_setup(&m3).expect("m4");
        client.process_m4(&m4).expect("process m4");

        let ctrl = IdentityKeyPair::generate();
        let m5 = client.generate_m5(&ctrl).expect("m5");
        let m6 = hap.handle_pair_setup(&m5).expect("m6");
        client.process_m6(&m6).expect("process m6");

        assert!(hap.paired);
        assert_eq!(store.lock().unwrap().len(), 1);
    }
}
