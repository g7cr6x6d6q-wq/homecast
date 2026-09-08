//! High-level receiver session: advertise + RTSP server.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::advertise::RaopAdvertiser;
use super::identity::AccessoryIdentity;
use super::rtsp_server::RtspServerHandle;

/// How the receiver presents itself on the LAN.
#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    /// Friendly name shown after the MAC@ prefix (e.g. "HomeCast").
    pub name: String,
    /// Classic RAOP RTSP port (default 5000).
    pub port: u16,
    /// AirPlay control port for HAP (default 7000).
    pub airplay_port: u16,
    /// 6-byte device id used in `AABBCCDDEEFF@Name` service instance.
    pub device_id: [u8; 6],
    /// Pair-setup PIN (default 3939).
    pub pin: String,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        let name = default_receive_name();
        let identity = AccessoryIdentity::load_or_create(&name).ok();
        Self {
            name: identity
                .as_ref()
                .map(|i| i.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or(name),
            port: 5000,
            airplay_port: 7000,
            device_id: identity
                .as_ref()
                .and_then(|i| i.device_id_bytes().ok())
                .unwrap_or_else(stable_device_id),
            pin: identity
                .as_ref()
                .map(|i| i.pin.clone())
                .unwrap_or_else(|| "3939".into()),
        }
    }
}

/// Snapshot for UI / diagnostics.
#[derive(Debug, Clone, Default)]
pub struct ReceiverStatus {
    pub running: bool,
    pub advertising: bool,
    pub name: String,
    pub service_instance: String,
    pub port: u16,
    pub airplay_port: u16,
    pub session_active: bool,
    pub last_client: Option<String>,
    pub last_event: String,
    pub rtp_packets: u64,
    pub has_aes: bool,
    pub hap_paired: bool,
    pub setup_pin: String,
}

/// Owns mDNS advertisement + RTSP accept loop.
pub struct ReceiverSession {
    config: ReceiverConfig,
    identity: Option<AccessoryIdentity>,
    advertiser: Option<RaopAdvertiser>,
    server: Option<RtspServerHandle>,
    extra_accept: Option<JoinHandle<()>>,
    running: Arc<AtomicBool>,
}

impl ReceiverSession {
    pub fn new(config: ReceiverConfig) -> Self {
        Self {
            config,
            identity: None,
            advertiser: None,
            server: None,
            extra_accept: None,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn config(&self) -> &ReceiverConfig {
        &self.config
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Bind RTSP + advertise on the LAN.
    pub async fn start(&mut self) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }

        let mut identity = AccessoryIdentity::load_or_create(&self.config.name)?;
        if identity.pin != self.config.pin && !self.config.pin.is_empty() {
            identity.pin = self.config.pin.clone();
            let _ = identity.save();
        }
        identity.name = self.config.name.clone();
        let _ = identity.save();
        let device_id = identity.device_id_bytes().unwrap_or(self.config.device_id);
        let pk_b64 = identity.public_key_b64().ok();

        let server = RtspServerHandle::start(
            self.config.port,
            identity.clone(),
            self.config.name.clone(),
        )
        .await
        .context("start RTSP receiver :5000")?;
        let bound_port = server.port();

        // Also listen on AirPlay port (7000) for iPhone Control Center.
        if self.config.airplay_port != 0 && self.config.airplay_port != bound_port {
            match server.start_additional_port(self.config.airplay_port).await {
                Ok(h) => self.extra_accept = Some(h),
                Err(e) => warn!(
                    "Could not bind AirPlay port {} (continuing on :{}): {e:#}",
                    self.config.airplay_port, bound_port
                ),
            }
        }

        let advertiser = RaopAdvertiser::start(
            &self.config.name,
            bound_port,
            self.config.airplay_port,
            device_id,
            pk_b64.as_deref(),
        )
        .context("start RAOP/AirPlay mDNS advertise")?;

        info!(
            "Receiver started: name='{}' raop=:{} airplay=:{} instance={} PIN={}",
            self.config.name,
            bound_port,
            self.config.airplay_port,
            advertiser.service_instance(),
            identity.pin
        );

        self.identity = Some(identity);
        self.server = Some(server);
        self.advertiser = Some(advertiser);
        self.running.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Stop advertise + RTSP (idempotent).
    pub async fn stop(&mut self) {
        if !self.is_running() && self.server.is_none() && self.advertiser.is_none() {
            return;
        }
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.extra_accept.take() {
            h.abort();
        }
        if let Some(adv) = self.advertiser.take() {
            adv.stop();
        }
        if let Some(srv) = self.server.take() {
            srv.stop().await;
        }
        info!("Receiver stopped");
    }

    pub async fn status(&self) -> ReceiverStatus {
        let (session_active, last_client, last_event, rtp_packets, has_aes, hap_paired, setup_pin) =
            if let Some(ref s) = self.server {
                let snap = s.snapshot().await;
                (
                    snap.active,
                    snap.client,
                    snap.last_event,
                    snap.rtp_packets,
                    snap.has_aes,
                    snap.hap_paired,
                    snap.setup_pin,
                )
            } else {
                (
                    false,
                    None,
                    String::new(),
                    0,
                    false,
                    false,
                    self.config.pin.clone(),
                )
            };

        let (advertising, service_instance, port) = if let Some(ref a) = self.advertiser {
            (true, a.service_instance().to_string(), a.port())
        } else {
            (false, String::new(), self.config.port)
        };

        ReceiverStatus {
            running: self.is_running(),
            advertising,
            name: self.config.name.clone(),
            service_instance,
            port,
            airplay_port: self.config.airplay_port,
            session_active,
            last_client,
            last_event,
            rtp_packets,
            has_aes,
            hap_paired,
            setup_pin,
        }
    }
}

impl Drop for ReceiverSession {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(adv) = self.advertiser.take() {
            adv.stop();
        }
        // Prefer async `stop()`. On drop, signal the accept loop only (no tokio::spawn).
        if let Some(srv) = self.server.take() {
            srv.request_stop();
        }
    }
}

fn default_receive_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| {
            let base = s.split('.').next().unwrap_or("HomeCast");
            format!("{base} HomeCast")
        })
        .unwrap_or_else(|| "HomeCast".into())
}

/// Stable-ish 6-byte id derived from machine name (not a real MAC).
fn stable_device_id() -> [u8; 6] {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let seed = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "HomeCast".into());
    let mut h = DefaultHasher::new();
    seed.hash(&mut h);
    "homecast-raop".hash(&mut h);
    let v = h.finish();
    let b = v.to_le_bytes();
    // Locally administered unicast MAC shape: set bit 1 of first octet.
    [b[0] | 0x02, b[1], b[2], b[3], b[4], b[5]]
}
