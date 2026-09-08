//! FairPlay SAP **server** (iPhone → HomeCast) via fairplay_sap.exe helper.
//!
//! Commands: NEW, SM2, SM4, SUNWRAP (see native/fairplay-sap/main.go).

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::fairplay::find_fairplay_helper;

struct Helper {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Helper {
    fn spawn(path: &std::path::Path) -> Result<Self> {
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn {}", path.display()))?;
        let stdin = child.stdin.take().context("helper stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("helper stdout")?);
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn cmd(&mut self, line: &str) -> Result<String> {
        writeln!(self.stdin, "{line}").context("write helper")?;
        self.stdin.flush().ok();
        let mut resp = String::new();
        self.stdout.read_line(&mut resp).context("read helper")?;
        let resp = resp.trim_end().to_string();
        if let Some(rest) = resp.strip_prefix("OK") {
            return Ok(rest.trim().to_string());
        }
        if let Some(err) = resp.strip_prefix("ERR") {
            bail!("fairplay helper: {}", err.trim());
        }
        bail!("fairplay helper unexpected: {resp}");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One FairPlay SAP exchange as the **receiver**.
pub struct FairPlayServerSession {
    id: u64,
    helper: Mutex<Helper>,
    complete: bool,
}

impl FairPlayServerSession {
    pub fn new() -> Result<Self> {
        let path = find_fairplay_helper().context(
            "fairplay_sap.exe not found (needed for iPhone FairPlay SAP server)",
        )?;
        let mut helper = Helper::spawn(&path)?;
        let id_s = helper.cmd("NEW")?;
        let id: u64 = id_s.parse().context("parse session id")?;
        info!("FairPlay server session {id} via {}", path.display());
        Ok(Self {
            id,
            helper: Mutex::new(helper),
            complete: false,
        })
    }

    /// Process client body; return server response body for POST /fp-setup.
    pub fn handle(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        if body.len() < 12 || &body[0..4] != b"FPLY" {
            bail!("not FPLY ({body:02x?})");
        }
        let seq = body[6];
        match seq {
            1 => {
                // m1 → m2
                let hex_in = hex::encode(body);
                let mut h = self.helper.lock().unwrap();
                let out_hex = h.cmd(&format!("SM2 {} {}", self.id, hex_in))?;
                let m2 = hex::decode(out_hex.trim()).context("decode m2")?;
                info!("FairPlay server m1→m2 ({} → {} bytes)", body.len(), m2.len());
                Ok(m2)
            }
            3 => {
                // m3 → m4
                let hex_in = hex::encode(body);
                let mut h = self.helper.lock().unwrap();
                let out_hex = h.cmd(&format!("SM4 {} {}", self.id, hex_in))?;
                let m4 = hex::decode(out_hex.trim()).context("decode m4")?;
                self.complete = true;
                info!("FairPlay server m3→m4 ({} → {} bytes)", body.len(), m4.len());
                Ok(m4)
            }
            other => {
                warn!("FairPlay unexpected seq={other}");
                bail!("unexpected FPLY seq {other}");
            }
        }
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Unwrap SDP fpaeskey (72 raw bytes) → AES-128 key.
    pub fn unwrap_fpaeskey(&self, ekey: &[u8]) -> Result<[u8; 16]> {
        if !self.complete {
            bail!("FairPlay SAP not complete");
        }
        if ekey.len() != 72 {
            bail!("fpaeskey len {} want 72", ekey.len());
        }
        let mut h = self.helper.lock().unwrap();
        let out_hex = h.cmd(&format!("SUNWRAP {} {}", self.id, hex::encode(ekey)))?;
        let key = hex::decode(out_hex.trim()).context("decode unwrapped key")?;
        if key.len() != 16 {
            bail!("unwrapped key len {}", key.len());
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(&key);
        info!("FairPlay unwrapped AES key first4={:02x?}", &out[..4]);
        Ok(out)
    }
}

impl Drop for FairPlayServerSession {
    fn drop(&mut self) {
        if let Ok(mut h) = self.helper.lock() {
            let _ = h.cmd(&format!("FREE {}", self.id));
        }
    }
}
