//! mDNS advertisement for classic RAOP + modern AirPlay browse types.

use std::net::Ipv4Addr;
use std::time::Duration;

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tracing::{debug, info, warn};

/// Advertises HomeCast as a speaker on the LAN (`_raop._tcp` + `_airplay._tcp`).
pub struct RaopAdvertiser {
    daemon: ServiceDaemon,
    /// RAOP instance e.g. `AABBCCDDEEFF@MINILAB-HomeCast`
    raop_instance: String,
    /// AirPlay instance e.g. `MINILAB HomeCast`
    airplay_instance: String,
    port: u16,
    friendly_name: String,
}

impl RaopAdvertiser {
    /// Register both service types so browse tools and (some) Apple clients can find us.
    ///
    /// **Expectations (R0):**
    /// - Will **not** appear under Windows Sound → Output devices (not a WDM driver).
    /// - Modern iOS Control Center often needs HAP/`_airplay` + pairing (R1) before it lists us.
    /// - Self-browse / another HomeCast / Bonjour Browser should see `_raop._tcp`.
    pub fn start(
        friendly_name: &str,
        raop_port: u16,
        airplay_port: u16,
        device_id: [u8; 6],
        pk_b64: Option<&str>,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("create mDNS daemon for RAOP advertise")?;
        let mac_hex: String = device_id.iter().map(|b| format!("{b:02X}")).collect();
        let name_for_raop = sanitize_instance_label(friendly_name);
        let raop_instance = format!("{mac_hex}@{name_for_raop}");
        let airplay_instance = friendly_name.trim().to_string();
        let host = hostname_for_mdns();
        let ip = local_ipv4().unwrap_or(Ipv4Addr::new(127, 0, 0, 1));
        let device_id_hex = mac_hex.to_lowercase();
        let deviceid_colon = format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            device_id[0], device_id[1], device_id[2], device_id[3], device_id[4], device_id[5]
        );

        // iPhone gold (→ AirServer) uses FairPlay et=0,3 + fp-setup. Advertise both
        // RSA (1) and FairPlay (3) so either path can negotiate.
        let raop_props = [
            ("txtvers", "1"),
            ("ch", "2"),
            ("cn", "0,1"),
            ("et", "0,3"),
            ("ek", "1"),
            ("sv", "false"),
            ("da", "true"),
            ("sr", "44100"),
            ("ss", "16"),
            ("tp", "UDP"),
            ("vn", "65537"),
            ("md", "0,1,2"),
            ("am", "AppleTV6,2"),
            ("vs", "220.68"),
            ("sf", "0x4"),
        ];

        // FairPlay audio (low) + SupportsBufferedAudio bit 40 (0x100 in high dword).
        // HOMECAST_BUFFERED=1 also sets bit 41 (PTP) for stronger AP2 media preference.
        // Keeps type-96 FairPlay working; phone still chooses 96 vs 103.
        let features = if std::env::var("HOMECAST_BUFFERED")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            // bits 40+41 in high: 0x100|0x200 = 0x300
            "0x527D5FD1,0x4030A"
        } else {
            "0x527D5FD1,0x4010A"
        };
        info!(
            "mDNS features={features} (bit40=buffered{}; set HOMECAST_BUFFERED=1 to also set bit41/PTP)",
            if features.contains("4010A") || features.contains("4030A") {
                " on"
            } else {
                " off"
            }
        );
        let mut airplay_props: Vec<(&str, String)> = vec![
            ("deviceid", deviceid_colon.clone()),
            ("features", features.into()),
            ("flags", "0x4".into()),
            ("model", "AppleTV6,2".into()),
            ("manufacturer", "HomeCast".into()),
            ("serialNumber", device_id_hex.clone()),
            ("protovers", "1.1".into()),
            ("srcvers", "220.68".into()),
            ("vv", "2".into()),
            ("acl", "0".into()),
            ("pi", deviceid_colon),
        ];
        if let Some(pk) = pk_b64 {
            airplay_props.push(("pk", pk.to_string()));
        }
        let airplay_prop_refs: Vec<(&str, &str)> = airplay_props
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();

        let raop_info = ServiceInfo::new(
            "_raop._tcp.local.",
            &raop_instance,
            &host,
            &ip.to_string(),
            raop_port,
            &raop_props[..],
        )
        .context("build RAOP ServiceInfo")?;

        let ap_port = if airplay_port == 0 {
            raop_port
        } else {
            airplay_port
        };
        let airplay_info = ServiceInfo::new(
            "_airplay._tcp.local.",
            &airplay_instance,
            &host,
            &ip.to_string(),
            ap_port,
            &airplay_prop_refs[..],
        )
        .context("build AirPlay ServiceInfo")?;

        daemon
            .register(raop_info)
            .context("register _raop._tcp")?;
        daemon
            .register(airplay_info)
            .context("register _airplay._tcp")?;

        info!(
            "AirPlay/RAOP advertised: friendly='{}' raop=:{} airplay=:{} ip={} pk={}",
            friendly_name,
            raop_port,
            ap_port,
            ip,
            pk_b64.is_some()
        );
        info!(
            "iPhone: open Control Center → AirPlay; pair with PIN shown in HomeCast Receive settings \
             (default 3939). Not a Windows Sound output device."
        );

        // Brief self-browse on a *separate* daemon so we don't leave open
        // browse channels on the advertiser (that caused SearchStarted
        // "sending on a closed channel" errors after drop).
        verify_self_browse_detached(&raop_instance, &airplay_instance);

        Ok(Self {
            daemon,
            raop_instance,
            airplay_instance,
            port: raop_port,
            friendly_name: friendly_name.to_string(),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    pub fn service_instance(&self) -> &str {
        &self.raop_instance
    }

    pub fn stop(self) {
        let raop_full = format!("{}.{}", self.raop_instance, "_raop._tcp.local.");
        let airplay_full = format!("{}.{}", self.airplay_instance, "_airplay._tcp.local.");
        // mdns-sd often reports "closed channel" during teardown — harmless.
        if let Err(e) = self.daemon.unregister(&raop_full) {
            let msg = e.to_string();
            if msg.contains("closed channel") {
                debug!("RAOP mDNS unregister (expected on stop): {msg}");
            } else {
                warn!("RAOP mDNS unregister: {msg}");
            }
        }
        if let Err(e) = self.daemon.unregister(&airplay_full) {
            let msg = e.to_string();
            if msg.contains("closed channel") {
                debug!("AirPlay mDNS unregister (expected on stop): {msg}");
            } else {
                warn!("AirPlay mDNS unregister: {msg}");
            }
        }
        if let Err(e) = self.daemon.shutdown() {
            let msg = e.to_string();
            if msg.contains("closed channel") {
                debug!("mDNS shutdown (expected on stop): {msg}");
            } else {
                warn!("mDNS shutdown: {msg}");
            }
        }
        info!("AirPlay/RAOP advertisement stopped ({})", self.friendly_name);
    }
}

/// Short browse on a temporary daemon (does not share the advertiser daemon).
fn verify_self_browse_detached(raop_instance: &str, airplay_instance: &str) {
    let Ok(daemon) = ServiceDaemon::new() else {
        return;
    };
    let deadline = std::time::Instant::now() + Duration::from_millis(900);
    let mut saw_raop = false;
    let mut saw_airplay = false;
    let mut addrs_note = String::new();

    let mut receivers = Vec::new();
    for svc in ["_raop._tcp.local.", "_airplay._tcp.local."] {
        if let Ok(rx) = daemon.browse(svc) {
            receivers.push((svc, rx));
        }
    }

    while std::time::Instant::now() < deadline {
        for (svc, rx) in &receivers {
            while let Ok(ev) = rx.try_recv() {
                if let ServiceEvent::ServiceResolved(info) = ev {
                    let full = info.get_fullname();
                    let addrs: Vec<_> = info.get_addresses().iter().cloned().collect();
                    if *svc == "_raop._tcp.local." && full.contains(raop_instance) {
                        saw_raop = true;
                        addrs_note = format!("{addrs:?}");
                        info!(
                            "Self-browse OK: RAOP {} port={} addrs={addrs:?}",
                            full,
                            info.get_port()
                        );
                    }
                    if *svc == "_airplay._tcp.local." && full.contains(airplay_instance) {
                        saw_airplay = true;
                        info!(
                            "Self-browse OK: AirPlay {} port={} addrs={:?}",
                            full,
                            info.get_port(),
                            addrs
                        );
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    // Drop browses then shut down this temporary daemon cleanly.
    // Swallow result — mdns-sd often errors with "closed channel" after drop.
    drop(receivers);
    match daemon.shutdown() {
        Ok(done) => {
            // Wait briefly so the daemon thread exits without ERROR spam.
            let _ = done.recv_timeout(Duration::from_millis(200));
        }
        Err(_) => {}
    }

    if !saw_raop {
        warn!(
            "Self-browse did not resolve our _raop._tcp within 900ms \
             (multicast loopback may be limited on Windows). Advertise still registered."
        );
    } else if !addrs_note.is_empty() {
        debug!("Self-browse RAOP addresses: {addrs_note}");
    }
    if !saw_airplay {
        warn!(
            "Self-browse did not resolve our _airplay._tcp within 900ms. Advertise still registered."
        );
    }
}

fn sanitize_instance_label(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else if c.is_whitespace() {
                '-'
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "HomeCast".into()
    } else {
        s
    }
}

fn hostname_for_mdns() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "HomeCast".into());
    let base = raw.split('.').next().unwrap_or("HomeCast");
    let safe: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{safe}.local.")
}

fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}
