//! mDNS discovery for AirPlay 2 devices on the local network.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use tracing::{debug, warn};

/// Coarse classification for connect strategy selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReceiverKind {
    HomePod,
    AirServer,
    AppleTv,
    /// This project's receiver advertise (clear classic RAOP path).
    HomeCast,
    Generic,
}

impl ReceiverKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::HomePod => "HomePod",
            Self::AirServer => "AirServer",
            Self::AppleTv => "Apple TV",
            Self::HomeCast => "HomeCast",
            Self::Generic => "Generic",
        }
    }
}

/// Represents a discovered AirPlay device.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AirPlayDevice {
    /// Human-readable name of the device (e.g. "Living Room")
    pub name: String,
    /// Hostname advertised by the device.
    pub host: String,
    /// Port for the RTSP control connection (usually 7000).
    pub port: u16,
    /// IP addresses the device is reachable on.
    pub addresses: Vec<IpAddr>,
    /// Model identifier from TXT record (e.g. "AudioAccessory5,1" for HomePod mini).
    pub model: Option<String>,
    /// Raw TXT records for advanced use.
    pub txt_records: Vec<(String, String)>,
    /// mDNS service type that produced this entry (e.g. `_airplay._tcp.local.`).
    #[serde(default)]
    pub service_type: String,
}

impl AirPlayDevice {
    /// Returns the best IP address to connect to.
    ///
    /// Prefer private/LAN IPv4, then any IPv4, then link-local IPv6.
    /// Global IPv6 is last — it often fails for same-LAN AirPlay.
    pub fn best_ip(&self) -> Option<IpAddr> {
        fn score(ip: &IpAddr) -> i32 {
            match ip {
                IpAddr::V4(v4) if v4.is_loopback() => 100,
                IpAddr::V4(v4) if v4.is_private() => 90,
                IpAddr::V4(v4) if !v4.is_unspecified() && !v4.is_broadcast() && !v4.is_link_local() => {
                    70
                }
                IpAddr::V4(v4) if v4.is_link_local() => 60,
                IpAddr::V6(v6) if v6.is_loopback() => 40,
                IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80 => 30, // link-local
                IpAddr::V6(v6) if (v6.segments()[0] & 0xfe00) == 0xfc00 => 25, // ULA
                IpAddr::V6(_) => 5, // global IPv6 — last resort
                _ => 0,
            }
        }
        self.addresses.iter().max_by_key(|ip| score(ip)).copied()
    }

    /// Returns a SocketAddr for the RTSP control port using the best IP.
    ///
    pub fn rtsp_addr(&self) -> Option<std::net::SocketAddr> {
        Some(std::net::SocketAddr::new(self.best_ip()?, self.port))
    }

    /// True if any advertised address is this PC (loopback or a local interface).
    pub fn is_on_this_machine(&self) -> bool {
        let locals = local_ip_addrs();
        self.addresses.iter().any(|ip| {
            ip.is_loopback() || locals.iter().any(|local| same_host_ip(*ip, *local))
        })
    }

    /// This process's own inbound speaker — never a valid send target.
    pub fn is_this_homecast_instance(&self) -> bool {
        matches!(self.receiver_kind(), ReceiverKind::HomeCast) && self.is_on_this_machine()
    }

    pub fn txt(&self, key: &str) -> Option<&str> {
        self.txt_records
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Heuristic receiver class for connect profiles (HomePod vs AirServer vs …).
    ///
    /// **Order matters:** AirServer on Xbox often spoofs `am=AudioAccessory` / `AppleTV6,2`
    /// in TXT records. Name/host "XBOX" / "AirServer" must win over model spoofing,
    /// otherwise we take the HomePod-only path and mis-handle the device.
    pub fn receiver_kind(&self) -> ReceiverKind {
        let name_host = format!("{} {}", self.name, self.host).to_lowercase();
        let model = self.model.as_deref().unwrap_or("").to_lowercase();
        let txt = self
            .txt_records
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let blob = format!("{name_host} {model} {txt}");

        // 0) Our own receiver advertise (must win over minilab/AirServer heuristics).
        if name_host.contains("homecast")
            || blob.contains("manufacturer=homecast")
            || model.contains("homecast")
        {
            return ReceiverKind::HomeCast;
        }

        // 1) Explicit AirServer / Xbox (before model spoof checks)
        // PC AirServer often uses a machine hostname (e.g. MINILAB) while spoofing AppleTV.
        // Do not treat "minilab" alone as AirServer when the name is HomeCast (handled above).
        if name_host.contains("xbox")
            || name_host.contains("airserver")
            || blob.contains("airsquirrels")
            || blob.contains("airserver")
            || (blob.contains("minilab") && !name_host.contains("homecast"))
        {
            return ReceiverKind::AirServer;
        }

        // Port 5000 RAOP with FairPlay et= is almost always AirServer-style, not HomePod.
        // HomePod uses HAP/AP2 on 7000-class services; classic :5000 + et=3 is the iPhone path.
        let et = self
            .txt_records
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("et"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if self.port == 5000 && (et.contains('3') || et.contains('5')) {
            return ReceiverKind::AirServer;
        }

        // 2) Real HomePod
        if model.contains("audioaccessory")
            || name_host.contains("homepod")
            || blob.contains("homepod")
        {
            // Extra guard: don't call a device HomePod if it only spoofs on a non-Apple name
            return ReceiverKind::HomePod;
        }

        // 3) Apple TV model string — but AirServer PC spoofs AppleTV6,2 on :5000/:7000.
        // Prefer AirServer profile when RAOP advertises FairPlay encryption types.
        if model.starts_with("appletv")
            || name_host.contains("apple tv")
            || name_host.contains("appletv")
        {
            if et.contains('3') || et.contains('5') || self.port == 5000 {
                return ReceiverKind::AirServer;
            }
            return ReceiverKind::AppleTv;
        }

        ReceiverKind::Generic
    }

    /// Short label for UI: name + port + role hint.
    pub fn display_label(&self) -> String {
        let role = match (self.port, self.receiver_kind()) {
            (5000, ReceiverKind::AirServer) => "audio",
            (7000, ReceiverKind::AirServer) => "airplay",
            (_, ReceiverKind::AirServer) if self.model.as_deref().is_some_and(|m| m.starts_with("AppleTV")) => {
                "mirror?"
            }
            (_, ReceiverKind::HomePod) => "homepod",
            (_, ReceiverKind::AppleTv) => "appletv",
            (_, ReceiverKind::HomeCast) => "homecast",
            _ => "airplay",
        };
        format!("{}  (:{} · {})", self.name, self.port, role)
    }

    /// Prefer this endpoint when several share the same IP (AirServer multi-service).
    /// Higher = better for *audio* streaming from HomeCast.
    pub fn audio_preference_score(&self) -> i32 {
        let mut s = 0;
        // Port 5000 is AirServer's HAP/AP2 audio control (worked RTSP in logs).
        // Port 7000 is classic AirPlay and has crashed AirServer with modern SETUP.
        s += match self.port {
            5000 => 100,
            7000 => 10,
            0 => 0,
            p if (49152..65535).contains(&p) => 40, // ephemeral RAOP-style
            _ => 30,
        };
        match self.receiver_kind() {
            ReceiverKind::AirServer => s += 20,
            ReceiverKind::HomePod => s += 50,
            ReceiverKind::AppleTv => s -= 30, // often mirror-only / crashy for pure audio
            ReceiverKind::HomeCast => s += 40, // peer HomeCast on another PC
            ReceiverKind::Generic => {}
        }
        // Prefer _airplay over pure _raop when both exist for same name
        if self.service_type.contains("_airplay") {
            s += 5;
        }
        s
    }

    /// Returns true if this device appears to support audio streaming.
    ///
    /// We consider a device audio-capable if:
    /// - It has the `am` (audio model) TXT record, or
    /// - The `features` bitmask includes audio support bits (common values).
    pub fn supports_audio(&self) -> bool {
        // Check for common audio model indicators
        if self.txt_records.iter().any(|(k, _)| k == "am") {
            return true;
        }

        // Check features bitmask (bit 0 or 1 often indicate audio in AirPlay)
        if let Some((_, features)) = self.txt_records.iter().find(|(k, _)| k == "features") {
            // features may be hex with 0x prefix or decimal
            let cleaned = features.trim().trim_start_matches("0x");
            if let Ok(val) = u64::from_str_radix(cleaned, 16) {
                if val & 0x3 != 0 {
                    return true;
                }
            }
        }

        // Fallback: most _airplay._tcp devices support audio unless proven otherwise
        true
    }
}

/// Discovers AirPlay devices on the local network.
///
/// This is a blocking operation for up to `timeout`.
/// It is recommended to call this from a `tokio::task::spawn_blocking`
/// or a dedicated thread if you are in an async context.
pub fn discover_airplay_devices(timeout: Duration) -> Result<Vec<AirPlayDevice>> {
    discover_airplay_devices_notify(timeout, |_| {})
}

/// Like [`discover_airplay_devices`], but calls `on_found` with each new raw
/// endpoint as soon as it resolves (before merging/sorting), so callers can act
/// on a known device without waiting for the full `timeout`. This PC's own
/// HomeCast speaker is never reported.
pub fn discover_airplay_devices_notify(
    timeout: Duration,
    mut on_found: impl FnMut(&AirPlayDevice),
) -> Result<Vec<AirPlayDevice>> {
    let daemon = ServiceDaemon::new().context("Failed to create mDNS daemon")?;

    // Browse both AirPlay and classic RAOP (AirServer / older receivers often use RAOP).
    let services = ["_airplay._tcp.local.", "_raop._tcp.local."];
    let mut receivers = Vec::new();
    for svc in services {
        match daemon.browse(svc) {
            Ok(rx) => receivers.push((svc, rx)),
            Err(e) => warn!("Failed to browse {svc}: {e}"),
        }
    }
    if receivers.is_empty() {
        anyhow::bail!("Failed to start any mDNS browse");
    }

    let mut devices = Vec::new();
    let start = std::time::Instant::now();

    while start.elapsed() < timeout {
        for (svc, receiver) in &receivers {
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    let addresses: Vec<IpAddr> = info.get_addresses().iter().cloned().collect();

                    let txt_records: Vec<(String, String)> = info
                        .get_properties()
                        .iter()
                        .map(|prop| (prop.key().to_string(), prop.val_str().to_string()))
                        .collect();

                    let model = info
                        .get_property("model")
                        .or_else(|| info.get_property("am"))
                        .map(|p| p.val_str().to_string());

                    // RAOP names are often "MAC@Friendly Name"
                    let raw_name = info.get_fullname().to_string();
                    let name = raw_name
                        .split('@')
                        .nth(1)
                        .unwrap_or(raw_name.split('.').next().unwrap_or("Unknown"))
                        .split('.')
                        .next()
                        .unwrap_or("Unknown")
                        .to_string();

                    let device = AirPlayDevice {
                        name: name.clone(),
                        host: info.get_hostname().to_string(),
                        port: info.get_port(),
                        addresses,
                        model,
                        txt_records,
                        service_type: (*svc).to_string(),
                    };

                    // De-dupe same endpoint (AirServer double-publishes _airplay + _raop
                    // as "XBOX" / "XBOX (2)" on the same :5000, sometimes IPv4 vs IPv6).
                    let exists = devices.iter().any(|d: &AirPlayDevice| {
                        same_endpoint(d, &device)
                    });
                    if !exists {
                        debug!(
                            "Discovered {} via {} port={} kind={:?}",
                            device.name,
                            svc,
                            device.port,
                            device.receiver_kind()
                        );
                        if !device.is_this_homecast_instance() {
                            on_found(&device);
                        }
                        devices.push(device);
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    }

    for (svc, _) in &receivers {
        if let Err(e) = daemon.stop_browse(svc) {
            warn!("Failed to stop mDNS browse {svc}: {:?}", e);
        }
    }

    // Never offer this PC's own HomeCast speaker as a send target.
    let before = devices.len();
    devices.retain(|d| !d.is_this_homecast_instance());
    if devices.len() != before {
        debug!(
            "Filtered {} local HomeCast speaker(s) from discovery",
            before - devices.len()
        );
    }

    // One UI row per physical receiver: keep the best audio endpoint only
    // (AirServer :5000 wins over :7000 / AppleTV spoof on the same box).
    devices = collapse_to_best_per_receiver(devices);

    // Stable sort: higher audio preference first
    devices.sort_by(|a, b| {
        b.audio_preference_score()
            .cmp(&a.audio_preference_score())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.port.cmp(&b.port))
    });

    Ok(devices)
}

/// IPv4/IPv6 addresses assigned to this machine (plus loopback).
pub fn local_ip_addrs() -> Vec<IpAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr, UdpSocket};

    let mut ips = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                ips.push(addr.ip());
            }
        }
    }
    if let Ok(sock) = UdpSocket::bind("[::]:0") {
        if sock.connect("[2001:4860:4860::8888]:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                ips.push(addr.ip());
            }
        }
    }
    ips.sort();
    ips.dedup();
    ips
}

fn same_host_ip(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(x), IpAddr::V4(y)) => x == y,
        (IpAddr::V6(x), IpAddr::V6(y)) => x == y,
        (IpAddr::V6(v6), IpAddr::V4(v4)) | (IpAddr::V4(v4), IpAddr::V6(v6)) => {
            v6.to_ipv4_mapped() == Some(v4)
        }
    }
}

/// True if two discoveries are the same RTSP endpoint (same port + overlapping address).
fn same_endpoint(a: &AirPlayDevice, b: &AirPlayDevice) -> bool {
    a.port == b.port && addresses_overlap(&a.addresses, &b.addresses)
}

fn addresses_overlap(a: &[IpAddr], b: &[IpAddr]) -> bool {
    a.iter().any(|ip| b.contains(ip))
}

/// Strip mDNS " (2)" / " (3)" suffixes from friendly names.
fn normalize_device_name(name: &str) -> String {
    let n = name.trim().to_lowercase();
    if let Some(i) = n.rfind(" (") {
        if n.ends_with(')') {
            let inner = &n[i + 2..n.len() - 1];
            if inner.chars().all(|c| c.is_ascii_digit()) {
                return n[..i].to_string();
            }
        }
    }
    n
}

/// Same physical box advertised under multiple services/ports/names.
fn same_receiver(a: &AirPlayDevice, b: &AirPlayDevice) -> bool {
    if addresses_overlap(&a.addresses, &b.addresses) {
        return true;
    }
    let ha = a.host.trim_end_matches('.').to_lowercase();
    let hb = b.host.trim_end_matches('.').to_lowercase();
    if !ha.is_empty() && ha == hb {
        return true;
    }
    // "XBOX" vs "XBOX (2)" on the same LAN when one resolve only has IPv6
    let na = normalize_device_name(&a.name);
    let nb = normalize_device_name(&b.name);
    !na.is_empty()
        && na == nb
        && (a.receiver_kind() == ReceiverKind::AirServer
            || b.receiver_kind() == ReceiverKind::AirServer)
}

fn collapse_to_best_per_receiver(devices: Vec<AirPlayDevice>) -> Vec<AirPlayDevice> {
    let mut out: Vec<AirPlayDevice> = Vec::new();
    for d in devices {
        if let Some(existing) = out.iter_mut().find(|e| same_receiver(e, &d)) {
            // Merge addresses; keep the higher-scoring endpoint as the primary record.
            for ip in &d.addresses {
                if !existing.addresses.contains(ip) {
                    existing.addresses.push(*ip);
                }
            }
            if d.audio_preference_score() > existing.audio_preference_score() {
                let mut merged = d;
                for ip in &existing.addresses {
                    if !merged.addresses.contains(ip) {
                        merged.addresses.push(*ip);
                    }
                }
                *existing = merged;
            }
        } else {
            out.push(d);
        }
    }
    out
}

/// Async-friendly wrapper around discovery.
/// Runs the blocking discovery in a separate thread.
pub async fn discover_airplay_devices_async(timeout: Duration) -> Result<Vec<AirPlayDevice>> {
    tokio::task::spawn_blocking(move || discover_airplay_devices(timeout))
        .await
        .context("Discovery task panicked")?
}

/// Async wrapper around [`discover_airplay_devices_notify`]: each endpoint is
/// sent on `found` as it resolves; the full merged list is returned at the end.
pub async fn discover_airplay_devices_streaming(
    timeout: Duration,
    found: tokio::sync::mpsc::UnboundedSender<AirPlayDevice>,
) -> Result<Vec<AirPlayDevice>> {
    tokio::task::spawn_blocking(move || {
        discover_airplay_devices_notify(timeout, |d| {
            let _ = found.send(d.clone());
        })
    })
    .await
    .context("Discovery task panicked")?
}

/// Prints a nicely formatted, numbered list of discovered devices.
///
/// Example output:
/// ```text
/// Found 2 AirPlay devices:
///   [0] Living Room  (AudioAccessory5,1)  192.168.1.50:7000
///   [1] Bedroom TV   (AppleTV6,2)        192.168.1.51:7000
/// ```
pub fn print_device_list(devices: &[AirPlayDevice]) {
    if devices.is_empty() {
        println!("No AirPlay devices found.");
        return;
    }

    println!("Found {} AirPlay device(s):", devices.len());
    for (i, dev) in devices.iter().enumerate() {
        let model = dev.model.as_deref().unwrap_or("Unknown");
        let ip = dev
            .best_ip()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "N/A".to_string());
        println!("  [{:>2}] {}  ({})  {}:{}", i, dev.name, model, ip, dev.port);
    }
}

/// Returns the device at the given index, if the index is valid.
pub fn select_device_by_index<'a>(devices: &'a [AirPlayDevice], index: usize) -> Option<&'a AirPlayDevice> {
    devices.get(index)
}

/// Finds the first device whose name contains the given substring (case-insensitive).
///
/// Useful for simple name-based selection, e.g. `find_device_by_name(&devices, "living")`.
pub fn find_device_by_name<'a>(devices: &'a [AirPlayDevice], name: &str) -> Option<&'a AirPlayDevice> {
    let needle = name.to_lowercase();
    devices
        .iter()
        .find(|d| d.name.to_lowercase().contains(&needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn dev(name: &str, port: u16, kind_hint: &str) -> AirPlayDevice {
        let mut txt: Vec<(String, String)> = vec![];
        if kind_hint == "airserver" {
            txt.push(("model".into(), "AudioAccessory1,1".into()));
            // Name wins AirServer classification for XBOX-like boxes
        }
        if kind_hint == "homepod" {
            txt.push(("model".into(), "AudioAccessory5,1".into()));
            txt.push(("am".into(), "AudioAccessory5,1".into()));
        }
        AirPlayDevice {
            name: name.into(),
            host: format!("{}.local.", name.to_lowercase()),
            port,
            addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))],
            model: txt.first().map(|(_, v)| v.clone()),
            txt_records: txt,
            service_type: "_airplay._tcp.local.".into(),
        }
    }

    #[test]
    fn airserver_port_5000_outranks_7000() {
        let a = dev("XBOX", 5000, "airserver");
        let b = dev("XBOX", 7000, "airserver");
        assert!(a.audio_preference_score() > b.audio_preference_score());
    }

    #[test]
    fn collapse_keeps_best_endpoint() {
        let devices = vec![dev("XBOX", 7000, "airserver"), dev("XBOX", 5000, "airserver")];
        let out = collapse_to_best_per_receiver(devices);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].port, 5000);
    }

    #[test]
    fn normalize_strips_mdns_suffix() {
        assert_eq!(normalize_device_name("XBOX (2)"), "xbox");
        assert_eq!(normalize_device_name("Living Room"), "living room");
    }

    #[test]
    fn local_homecast_is_not_a_send_target() {
        let mut mine = dev("MINILAB HomeCast", 5000, "homecast");
        mine.addresses = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
        mine.txt_records
            .push(("manufacturer".into(), "HomeCast".into()));
        assert!(mine.is_this_homecast_instance());

        let mut peer = dev("OFFICE HomeCast", 5000, "homecast");
        peer.addresses = vec![IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))];
        peer.txt_records
            .push(("manufacturer".into(), "HomeCast".into()));
        assert!(!peer.is_this_homecast_instance());
        assert!(!peer.is_on_this_machine());
    }
}

/// Filters the list to only devices that support audio streaming.
pub fn filter_audio_capable(devices: &[AirPlayDevice]) -> Vec<&AirPlayDevice> {
    devices.iter().filter(|d| d.supports_audio()).collect()
}

/// Example of a simple interactive selection loop (for CLI tools).
///
/// ```ignore
/// let devices = discover_airplay_devices_async(Duration::from_secs(3)).await?;
/// let audio_devices = filter_audio_capable(&devices);
/// print_device_list(&audio_devices);
///
/// // User enters "0", "living", etc.
/// let chosen = if let Ok(idx) = input.trim().parse::<usize>() {
///     select_device_by_index(&audio_devices, idx).copied()
/// } else {
///     find_device_by_name(&audio_devices, &input).copied()
/// };
/// ```
pub fn _example_selection_usage() {} // only for documentation

/// Saves an `AirPlayDevice` to a JSON file for later use (device persistence).
pub fn save_device(device: &AirPlayDevice, path: &std::path::Path) -> Result<()> {
    let json = serde_json::to_string_pretty(device)?;
    std::fs::write(path, json)?;
    Ok(())
}

/// Loads a previously saved `AirPlayDevice` from a JSON file.
pub fn load_device(path: &std::path::Path) -> Result<AirPlayDevice> {
    let json = std::fs::read_to_string(path)?;
    let device: AirPlayDevice = serde_json::from_str(&json)?;
    Ok(device)
}
