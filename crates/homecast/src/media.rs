//! Windows SMTC now-playing + reverse DACP control for AirServer Xbox UI buttons.

use std::io::{Cursor, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use tracing::{debug, info, warn};
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
use windows::Storage::Streams::DataReader;
use windows_core::RuntimeType;
use windows_future::{AsyncStatus, IAsyncOperation};

// ── Now playing ─────────────────────────────────────────────────────────────

/// Controls explicitly supported by the current Windows media session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaControls {
    pub play: bool,
    pub pause: bool,
    pub previous: bool,
    pub next: bool,
}

/// Snapshot of whatever Windows is currently showing as media metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Cover art as JPEG (converted from PNG/WebP/etc when needed).
    pub artwork_jpeg: Option<Vec<u8>>,
    /// True when SMTC reports Playing (for the transport button).
    pub playing: bool,
    pub controls: MediaControls,
}

impl NowPlaying {
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.title,
            self.artist,
            self.album,
            self.artwork_jpeg
                .as_ref()
                .map(|a| {
                    let sum: u32 = a.iter().step_by(64).map(|&b| b as u32).sum();
                    format!("{}:{sum}", a.len())
                })
                .unwrap_or_else(|| "0".into())
        )
    }
}

/// Best-effort poll of the current SMTC session (Brave, Spotify, etc.).
pub fn poll_now_playing_for(source: Option<&str>) -> Option<NowPlaying> {
    match poll_now_playing_inner(source) {
        Ok(np) => Some(np),
        Err(e) => {
            debug!("SMTC poll: {e}");
            None
        }
    }
}

fn wait_async<T: RuntimeType + Clone>(op: IAsyncOperation<T>) -> Result<T> {
    for _ in 0..500 {
        match op.Status().context("async Status")? {
            AsyncStatus::Started => std::thread::sleep(Duration::from_millis(4)),
            AsyncStatus::Completed => return op.GetResults().context("async GetResults"),
            AsyncStatus::Error => {
                let _ = op.GetResults();
                bail!("WinRT async Error");
            }
            AsyncStatus::Canceled => bail!("WinRT async Canceled"),
            _ => bail!("WinRT async unknown status"),
        }
    }
    bail!("WinRT async timed out");
}

fn source_matches(app_id: &str, executable: &str) -> bool {
    let stem = std::path::Path::new(executable).file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let id = app_id.to_lowercase();
    id == stem || id == format!("{stem}.exe") || id.ends_with(&format!("\\{stem}.exe"))
        || (stem == "spotify" && id.starts_with("spotifyab.spotifymusic_"))
        || (stem == "applemusic" && id.starts_with("appleinc.applemusic_"))
}

fn selected_media_session(mgr: &GlobalSystemMediaTransportControlsSessionManager, source: Option<&str>) -> Result<windows::Media::Control::GlobalSystemMediaTransportControlsSession> {
    if let Some(source) = source {
        let sessions = mgr.GetSessions()?;
        for index in 0..sessions.Size()? {
            let session = sessions.GetAt(index)?;
            if source_matches(&session.SourceAppUserModelId()?.to_string(), source) { return Ok(session); }
        }
        bail!("Selected audio app has no identifiable Windows playback controls");
    }
    Ok(mgr.GetCurrentSession().context("no current media session")?)
}

fn poll_now_playing_inner(source: Option<&str>) -> Result<NowPlaying> {
    let mgr = wait_async(
        GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .context("SMTC RequestAsync")?,
    )
    .context("SMTC manager")?;

    let session = selected_media_session(&mgr, source)?;

    let props = wait_async(
        session
            .TryGetMediaPropertiesAsync()
            .context("TryGetMediaPropertiesAsync")?,
    )
    .context("media properties")?;

    let title = props.Title().map(|s| s.to_string()).unwrap_or_default();
    let artist = props.Artist().map(|s| s.to_string()).unwrap_or_default();
    let album = props
        .AlbumTitle()
        .map(|s| s.to_string())
        .unwrap_or_default();

    let raw = read_thumbnail(&props).ok().flatten();
    let artwork_jpeg = raw.as_deref().and_then(to_cover_jpeg);

    let playback = session.GetPlaybackInfo().ok();
    let playing = playback.as_ref()
        .and_then(|p| p.PlaybackStatus().ok())
        .is_some_and(|s| {
            s == windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
        });

    let controls = playback.and_then(|info| info.Controls().ok()).map(|controls| {
        let toggle = controls.IsPlayPauseToggleEnabled().unwrap_or(false);
        MediaControls {
            play: toggle || controls.IsPlayEnabled().unwrap_or(false),
            pause: toggle || controls.IsPauseEnabled().unwrap_or(false),
            previous: controls.IsPreviousEnabled().unwrap_or(false),
            next: controls.IsNextEnabled().unwrap_or(false),
        }
    }).unwrap_or_default();

    Ok(NowPlaying {
        title: title.trim().to_string(),
        artist: artist.trim().to_string(),
        album: album.trim().to_string(),
        artwork_jpeg,
        playing,
        controls,
    })
}

fn read_thumbnail(
    props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> Result<Option<Vec<u8>>> {
    let thumb = match props.Thumbnail() {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let stream = wait_async(thumb.OpenReadAsync().context("OpenReadAsync")?)
        .context("open thumbnail stream")?;

    let size = stream.Size().unwrap_or(0);
    if size == 0 || size > 8 * 1024 * 1024 {
        return Ok(None);
    }
    let len = size as u32;

    let reader = DataReader::CreateDataReader(&stream).context("CreateDataReader")?;
    let _ = wait_async(reader.LoadAsync(len).context("LoadAsync")?).context("load thumb")?;
    let mut bytes = vec![0u8; len as usize];
    reader.ReadBytes(&mut bytes).context("ReadBytes")?;
    Ok(Some(bytes))
}

/// Decode any common image and re-encode as ~500×500 JPEG for AirServer.
pub fn to_cover_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 8 {
        return None;
    }
    let img = image::load_from_memory(bytes).ok()?;
    let img = img.thumbnail(500, 500);
    let rgb = img.to_rgb8();
    let mut out = Vec::with_capacity(64 * 1024);
    {
        let mut cursor = Cursor::new(&mut out);
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 85);
        enc.encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    }
    if out.len() < 64 {
        return None;
    }
    Some(out)
}

// ── SMTC transport controls (Xbox UI → PC player) ───────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
}

impl MediaCommand {
    pub fn from_dacp_path(path: &str) -> Option<Self> {
        let path = path.split('?').next().unwrap_or(path);
        let leaf = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        match leaf.as_str() {
            "play" => Some(Self::Play),
            "pause" => Some(Self::Pause),
            "playpause" | "playpausetoggle" => Some(Self::PlayPause),
            "nextitem" | "nexttrack" | "next" => Some(Self::Next),
            "previtem" | "previousitem" | "prevtrack" | "previous" => Some(Self::Previous),
            _ => None,
        }
    }
}

/// Send a transport command to the current Windows media session (Brave/Spotify/…).
/// Falls back to global media keys if SMTC rejects the command.
pub fn send_media_command(cmd: MediaCommand) -> Result<bool> {
    match send_media_command_smtc(cmd) {
        Ok(true) => {
            info!("SMTC {:?} → ok=true", cmd);
            return Ok(true);
        }
        Ok(false) => {
            warn!("SMTC {:?} returned false — trying media keys", cmd);
        }
        Err(e) => {
            warn!("SMTC {:?} failed ({e}) — trying media keys", cmd);
        }
    }
    let ok = send_media_key(cmd);
    info!("Media-key {:?} → ok={ok}", cmd);
    Ok(ok)
}

fn send_media_command_smtc(cmd: MediaCommand) -> Result<bool> {
    send_media_command_to_source(cmd, None)
}

pub fn send_media_command_for(cmd: MediaCommand, source: Option<&str>) -> Result<bool> {
    if source.is_some() {
        // A global media-key fallback could control a different app.
        send_media_command_to_source(cmd, source)
    } else { send_media_command(cmd) }
}

fn send_media_command_to_source(cmd: MediaCommand, source: Option<&str>) -> Result<bool> {
    let mgr = wait_async(
        GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .context("SMTC RequestAsync")?,
    )?;
    let session = selected_media_session(&mgr, source)?;
    let op = match cmd {
        MediaCommand::Play => session.TryPlayAsync()?,
        MediaCommand::Pause => session.TryPauseAsync()?,
        MediaCommand::PlayPause => session.TryTogglePlayPauseAsync()?,
        MediaCommand::Next => session.TrySkipNextAsync()?,
        MediaCommand::Previous => session.TrySkipPreviousAsync()?,
    };
    Ok(wait_async(op).unwrap_or(false))
}

/// Global Windows media keys (VK_MEDIA_*) — works even when SMTC session APIs refuse.
fn send_media_key(cmd: MediaCommand) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
    };

    let vk = match cmd {
        MediaCommand::Play | MediaCommand::Pause | MediaCommand::PlayPause => VK_MEDIA_PLAY_PAUSE,
        MediaCommand::Next => VK_MEDIA_NEXT_TRACK,
        MediaCommand::Previous => VK_MEDIA_PREV_TRACK,
    };

    unsafe {
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYBD_EVENT_FLAGS(0),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        let n = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        n == 2
    }
}

// ── Reverse DACP HTTP + mDNS (AirServer → HomeCast) ─────────────────────────

/// Handle returned so we can stop the server on disconnect.
pub struct DacpServer {
    shutdown: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    mdns: Option<ServiceDaemon>,
    service_name: String,
}

impl DacpServer {
    /// Start listening and advertise `_dacp._tcp` as `iTunes_Ctrl_<active_remote>`.
    pub fn start(active_remote: &str) -> Result<Self> {
        let listener = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
            .context("bind DACP")?;
        let port = listener.local_addr()?.port();
        let service_name = format!("iTunes_Ctrl_{active_remote}");

        let mdns = ServiceDaemon::new().ok();
        if let Some(ref daemon) = mdns {
            let host = hostname_for_mdns();
            let ip = local_ipv4().unwrap_or(Ipv4Addr::new(127, 0, 0, 1));
            // TXT records mirror typical iTunes DACP advertisements.
            let props = [
                ("txtvers", "1"),
                ("Ver", "131075"),
                ("DbId", "1"),
                ("OSsi", "0x1F46"),
            ];
            match ServiceInfo::new(
                "_dacp._tcp.local.",
                &service_name,
                &host,
                &ip.to_string(),
                port,
                &props[..],
            ) {
                Ok(info) => {
                    if let Err(e) = daemon.register(info) {
                        warn!("DACP mDNS register failed: {e}");
                    } else {
                        info!(
                            "DACP reverse control advertised: {} port={} (Active-Remote={})",
                            service_name, port, active_remote
                        );
                    }
                }
                Err(e) => warn!("DACP ServiceInfo: {e}"),
            }
        } else {
            warn!("DACP mDNS daemon unavailable — Xbox buttons may not reach us");
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let join = std::thread::Builder::new()
            .name("homecast-dacp".into())
            .spawn(move || dacp_accept_loop(listener, flag))
            .context("spawn DACP thread")?;

        Ok(Self {
            shutdown,
            join: Some(join),
            mdns,
            service_name,
        })
    }

    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(daemon) = self.mdns.take() {
            let full = format!("{}._dacp._tcp.local.", self.service_name);
            let _ = daemon.unregister(&full);
            let _ = daemon.shutdown();
        }
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DacpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(daemon) = self.mdns.take() {
            let full = format!("{}._dacp._tcp.local.", self.service_name);
            let _ = daemon.unregister(&full);
            let _ = daemon.shutdown();
        }
    }
}

fn dacp_accept_loop(listener: std::net::TcpListener, shutdown: Arc<AtomicBool>) {
    listener.set_nonblocking(true).ok();
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                stream.set_nonblocking(false).ok();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .ok();
                if let Err(e) = handle_dacp_client(&mut stream) {
                    debug!("DACP from {peer}: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                if !shutdown.load(Ordering::Relaxed) {
                    debug!("DACP accept: {e}");
                }
            }
        }
    }
}

fn handle_dacp_client(stream: &mut (impl Read + Write)) -> Result<()> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).context("read DACP")?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first = req.lines().next().unwrap_or("");
    let path = first.split_whitespace().nth(1).unwrap_or("");

    if let Some(cmd) = MediaCommand::from_dacp_path(path) {
        info!("DACP remote: {path} → {:?}", cmd);
        let _ = send_media_command(cmd);
    } else {
        debug!("DACP unhandled: {first}");
    }

    let body = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    stream.write_all(body.as_bytes())?;
    Ok(())
}

fn hostname_for_mdns() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "HomeCast".into());
    let base = raw.split('.').next().unwrap_or("HomeCast");
    format!("{base}.local.")
}

fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;
    #[test]
    fn app_mode_never_matches_a_different_media_source() {
        assert!(source_matches("Brave.exe", "C:\\Browser\\brave.exe"));
        assert!(source_matches("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "C:\\Music\\Spotify.exe"));
        assert!(!source_matches("Brave.exe", "C:\\Music\\Spotify.exe"));
        assert!(!source_matches("fake-spotify-player", "C:\\Music\\Spotify.exe"));
    }
}
