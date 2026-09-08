//! FairPlay SAP client for classic RAOP (`POST /fp-setup` + `a=fpaeskey`).
//!
//! Gold standard: iPhone → AirServer capture (`research/AIRSERVER_IPHONE_CAPTURE_FINDINGS.md`).
//!
//! Production crypto lives in the external helper `fairplay_sap.exe`
//! (ported from omarroth/doubletake, LGPL-3.0-or-later). See
//! `native/fairplay-sap/`.

use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use tracing::{info, warn};

/// Encryption type advertised on fp-setup (`X-Apple-ET`).
/// iPhone → AirServer used **32**.
pub const APPLE_ET_FAIRPLAY: u32 = 32;

/// Parsed FPLY header (common prefix of fp-setup bodies).
#[derive(Debug, Clone)]
pub struct FplyHeader {
    pub magic: [u8; 4],
    pub version: u8,
    pub mode: u8,
    /// Sequence type: 1=client hello, 2=server challenge, 3=client reply, 4=server done.
    pub seq: u8,
    pub payload_len: u32,
}

impl FplyHeader {
    pub fn parse(buf: &[u8]) -> Result<(Self, &[u8])> {
        if buf.len() < 12 {
            bail!("FPLY buffer too short ({} bytes)", buf.len());
        }
        if &buf[0..4] != b"FPLY" {
            bail!("not FPLY magic: {:02x?}", &buf[0..4.min(buf.len())]);
        }
        let version = buf[4];
        let mode = buf[5];
        let seq = buf[6];
        let payload_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let hdr = Self {
            magic: *b"FPLY",
            version,
            mode,
            seq,
            payload_len,
        };
        Ok((hdr, &buf[12..]))
    }
}

/// AES session material used to encrypt classic RAOP RTP and fill SDP.
#[derive(Debug, Clone)]
pub struct FairPlaySessionKeys {
    /// AES-128 key for RTP payload encryption.
    pub aes_key: [u8; 16],
    /// 16-byte IV for SDP `a=aesiv` and cipher init.
    pub aes_iv: [u8; 16],
    /// Opaque blob for SDP `a=fpaeskey` (base64-encoded on the wire).
    pub fpaeskey_blob: Vec<u8>,
}

/// Client-side FairPlay SAP: multi-step `POST /fp-setup` then session keys.
pub trait FairPlaySapClient: Send {
    /// Call with `server_body = None` for m1; then m2 → m3; then m4 → finalize.
    fn next_request(&mut self, server_body: Option<&[u8]>) -> Result<Vec<u8>>;

    fn is_complete(&self) -> bool;

    fn session_keys(&self) -> Result<FairPlaySessionKeys>;
}

/// Locate `fairplay_sap.exe` next to the running binary, cwd, or env override.
pub fn find_fairplay_helper() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FAIRPLAY_SAP_HELPER") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("fairplay_sap.exe"));
            candidates.push(dir.join("fairplay_sap"));
            // target/release/deps → target/release
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("fairplay_sap.exe"));
                candidates.push(parent.join("fairplay_sap"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("fairplay_sap.exe"));
        candidates.push(cwd.join("native/fairplay-sap/fairplay_sap.exe"));
        candidates.push(cwd.join("target/release/fairplay_sap.exe"));
        candidates.push(cwd.join("target/debug/fairplay_sap.exe"));
    }
    // Workspace-relative from crate
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../native/fairplay-sap/fairplay_sap.exe"));
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/fairplay_sap.exe"));
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release/fairplay_sap.exe"));

    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

struct HelperProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl HelperProcess {
    fn spawn(path: &Path) -> Result<Self> {
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawn FairPlay helper {}", path.display()))?;
        let stdin = child.stdin.take().context("helper stdin")?;
        let stdout = child.stdout.take().context("helper stdout")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn cmd(&mut self, line: &str) -> Result<String> {
        writeln!(self.stdin, "{line}").context("write helper")?;
        self.stdin.flush().context("flush helper")?;
        let mut resp = String::new();
        self.stdout
            .read_line(&mut resp)
            .context("read helper response")?;
        let resp = resp.trim_end().to_string();
        if resp.is_empty() {
            bail!("FairPlay helper empty response to: {line}");
        }
        if let Some(rest) = resp.strip_prefix("ERR ") {
            bail!("FairPlay helper: {rest}");
        }
        if let Some(rest) = resp.strip_prefix("OK") {
            return Ok(rest.trim().to_string());
        }
        bail!("FairPlay helper unexpected: {resp}");
    }
}

impl Drop for HelperProcess {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Real FairPlay SAP via `fairplay_sap.exe` (doubletake crypto).
pub struct HelperFairPlayClient {
    helper: Mutex<HelperProcess>,
    session_id: u64,
    step: u8,
    keys: Option<FairPlaySessionKeys>,
    /// True after m4 confirmed and ekey produced.
    complete: bool,
}

impl HelperFairPlayClient {
    pub fn new() -> Result<Self> {
        let path = find_fairplay_helper().context(
            "fairplay_sap.exe not found — build native/fairplay-sap or set FAIRPLAY_SAP_HELPER",
        )?;
        info!("FairPlay: using helper {}", path.display());
        let mut helper = HelperProcess::spawn(&path)?;
        let id_str = helper.cmd("NEW")?;
        let session_id: u64 = id_str
            .parse()
            .with_context(|| format!("parse session id {id_str}"))?;
        Ok(Self {
            helper: Mutex::new(helper),
            session_id,
            step: 0,
            keys: None,
            complete: false,
        })
    }

    fn with_helper<R>(&self, f: impl FnOnce(&mut HelperProcess) -> Result<R>) -> Result<R> {
        let mut g = self
            .helper
            .lock()
            .map_err(|_| anyhow::anyhow!("FairPlay helper mutex poisoned"))?;
        f(&mut g)
    }
}

impl FairPlaySapClient for HelperFairPlayClient {
    fn next_request(&mut self, server_body: Option<&[u8]>) -> Result<Vec<u8>> {
        match self.step {
            0 => {
                // m1
                let sid = self.session_id;
                let hex = self.with_helper(|h| h.cmd(&format!("M1 {sid}")))?;
                let m1 = hex::decode(hex.trim()).context("decode m1")?;
                info!("FairPlay: m1 {} bytes", m1.len());
                self.step = 1;
                Ok(m1)
            }
            1 => {
                let m2 = server_body.context("expected m2 body for m3")?;
                if let Ok((hdr, _)) = FplyHeader::parse(m2) {
                    info!(
                        "FairPlay: m2 seq={} payload_len={} (total {})",
                        hdr.seq,
                        hdr.payload_len,
                        m2.len()
                    );
                }
                let sid = self.session_id;
                let m2_hex = hex::encode(m2);
                let hex = self.with_helper(|h| h.cmd(&format!("M3 {sid} {m2_hex}")))?;
                let m3 = hex::decode(hex.trim()).context("decode m3")?;
                info!("FairPlay: m3 {} bytes", m3.len());
                self.step = 2;
                Ok(m3)
            }
            2 => {
                // Finalize: confirm m4, wrap random AES key → fpaeskey
                let m4 = server_body.context("expected m4 body")?;
                if let Ok((hdr, _)) = FplyHeader::parse(m4) {
                    info!(
                        "FairPlay: m4 seq={} payload_len={}",
                        hdr.seq, hdr.payload_len
                    );
                }
                let sid = self.session_id;
                let m4_hex = hex::encode(m4);
                self.with_helper(|h| h.cmd(&format!("M4 {sid} {m4_hex}")))?;

                use rand::RngCore;
                let mut aes_key = [0u8; 16];
                let mut aes_iv = [0u8; 16];
                let mut mask = [0u8; 16];
                let mut rng = rand::thread_rng();
                rng.fill_bytes(&mut aes_key);
                rng.fill_bytes(&mut aes_iv);
                rng.fill_bytes(&mut mask);

                let ekey_hex = self.with_helper(|h| {
                    h.cmd(&format!(
                        "WRAP {sid} {} {}",
                        hex::encode(aes_key),
                        hex::encode(mask)
                    ))
                })?;
                let fpaeskey_blob = hex::decode(ekey_hex.trim()).context("decode ekey")?;
                info!(
                    "FairPlay: ekey {} bytes, AES key ready (first4={:02x?})",
                    fpaeskey_blob.len(),
                    &aes_key[..4]
                );
                self.keys = Some(FairPlaySessionKeys {
                    aes_key,
                    aes_iv,
                    fpaeskey_blob,
                });
                self.complete = true;
                self.step = 3;
                // No further client body after m4.
                Ok(Vec::new())
            }
            _ => bail!("FairPlay SAP already finished"),
        }
    }

    fn is_complete(&self) -> bool {
        self.complete
    }

    fn session_keys(&self) -> Result<FairPlaySessionKeys> {
        self.keys
            .clone()
            .context("FairPlay session keys not ready")
    }
}

/// Create the best available client: helper if present, else stub.
pub fn create_fairplay_client() -> Result<Box<dyn FairPlaySapClient>> {
    match HelperFairPlayClient::new() {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => {
            warn!("FairPlay helper unavailable ({e}); using stub");
            Ok(Box::new(UnimplementedFairPlayClient::default()))
        }
    }
}

/// Placeholder until helper is available.
#[derive(Debug, Default)]
pub struct UnimplementedFairPlayClient {
    step: u8,
}

impl FairPlaySapClient for UnimplementedFairPlayClient {
    fn next_request(&mut self, server_body: Option<&[u8]>) -> Result<Vec<u8>> {
        match self.step {
            0 => {
                self.step = 1;
                let body = vec![
                    b'F', b'P', b'L', b'Y', 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x02,
                    0x00, 0x01, 0xBB,
                ];
                info!(
                    "FairPlay: stub hello ({} bytes) — install fairplay_sap.exe for real SAP",
                    body.len()
                );
                Ok(body)
            }
            1 => {
                if let Some(resp) = server_body {
                    if let Ok((hdr, _)) = FplyHeader::parse(resp) {
                        info!(
                            "FairPlay: server resp seq={} payload_len={}",
                            hdr.seq, hdr.payload_len
                        );
                    }
                }
                self.step = 2;
                bail!(
                    "FairPlay SAP helper not running. Build: native/fairplay-sap/fairplay_sap.exe \
                     (see research/AIRSERVER_IPHONE_CAPTURE_FINDINGS.md). Put it next to homecast.exe \
                     or set FAIRPLAY_SAP_HELPER."
                );
            }
            _ => bail!("FairPlay SAP already finished or failed"),
        }
    }

    fn is_complete(&self) -> bool {
        false
    }

    fn session_keys(&self) -> Result<FairPlaySessionKeys> {
        bail!("FairPlay SAP not implemented — no session keys")
    }
}

/// Run the two-round fp-setup exchange using the client trait.
pub fn run_sap_exchange(
    client: &mut dyn FairPlaySapClient,
    mut send_recv: impl FnMut(&[u8]) -> Result<Vec<u8>>,
) -> Result<FairPlaySessionKeys> {
    let req1 = client.next_request(None).context("fp-setup client hello")?;
    let resp1 = send_recv(&req1).context("fp-setup round 1 RTSP")?;
    if resp1.is_empty() {
        bail!("fp-setup round 1 empty body");
    }

    let req2 = client
        .next_request(Some(&resp1))
        .context("fp-setup client reply")?;
    let resp2 = send_recv(&req2).context("fp-setup round 2 RTSP")?;

    // Finalize (m4 confirm + wrap) — may return empty body.
    let _ = client
        .next_request(Some(&resp2))
        .context("fp-setup finalize")?;

    if !client.is_complete() {
        if let Ok(keys) = client.session_keys() {
            return Ok(keys);
        }
        bail!("FairPlay SAP incomplete after two rounds");
    }
    client.session_keys()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iphone_hello_fixture_shape() {
        let body = [
            0x46u8, 0x50, 0x4C, 0x59, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x02, 0x00,
            0x01, 0xBB,
        ];
        let (hdr, rest) = FplyHeader::parse(&body).unwrap();
        assert_eq!(hdr.seq, 1);
        assert_eq!(hdr.version, 3);
        assert_eq!(hdr.payload_len, 4);
        assert_eq!(rest, &[0x02, 0x00, 0x01, 0xBB]);
    }

    #[test]
    fn stub_hello_is_fply() {
        let mut c = UnimplementedFairPlayClient::default();
        let b = c.next_request(None).unwrap();
        let (hdr, _) = FplyHeader::parse(&b).unwrap();
        assert_eq!(hdr.seq, 1);
        assert!(c.next_request(Some(&[0u8; 32])).is_err());
    }

    #[test]
    fn helper_m1_if_available() {
        let Ok(mut c) = HelperFairPlayClient::new() else {
            eprintln!("skip: fairplay_sap.exe not found");
            return;
        };
        let m1 = c.next_request(None).unwrap();
        assert!(m1.starts_with(b"FPLY"));
        assert_eq!(m1.len(), 16);
        let (hdr, _) = FplyHeader::parse(&m1).unwrap();
        assert_eq!(hdr.seq, 1);
    }
}
