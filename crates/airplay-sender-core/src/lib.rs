//! # airplay-sender-core
//!
//! Windows AirPlay 2 system-audio **sender** and inbound **receiver**:
//! - WASAPI loopback capture (`airplay-windows-capture`)
//! - Real-time ALAC encode + encrypted RTP (MMCSS Pro Audio)
//! - HAP transient pair-setup, two-phase RTSP SETUP, NTP timing, keepalive
//! - Receiver: mDNS + RTSP (classic RAOP, type-96 ChaCha, type-103 buffered)
//!
//! Primary TX entry: [`AirPlaySession::connect_to_device`].
//! Primary RX entry: [`ReceiverSession::start`].
//! Live test: `cargo run -p airplay-sender-core --example homepod_test --release`

pub mod config;
pub mod crypto;
pub mod discovery;
pub mod error;
pub mod fairplay;
pub mod receiver;
pub mod resampler;
pub mod rtp;
mod diagnostics;
mod codec_diagnostics;
mod buffered_test;
pub mod rtsp;
pub mod session;
pub mod windows_sender;

pub use config::SenderConfig;
pub use crypto::{AirPlayAudioCipher, AirPlaySessionKey};
pub use discovery::{
    discover_airplay_devices, discover_airplay_devices_async, discover_airplay_devices_notify,
    discover_airplay_devices_streaming, filter_audio_capable,
    find_device_by_name, load_device, print_device_list, save_device, select_device_by_index,
    AirPlayDevice, ReceiverKind,
};
pub use error::{AirPlayError, AirPlayResult};
pub use fairplay::{
    create_fairplay_client, find_fairplay_helper, FairPlaySapClient, FairPlaySessionKeys,
    HelperFairPlayClient, UnimplementedFairPlayClient,
};
pub use receiver::{AccessoryIdentity, ReceiverConfig, ReceiverSession, ReceiverStatus};
pub use receiver::set_inbound_play_ahead_ms;
pub use rtsp::{
    generate_alac_announce_sdp, generate_alac_announce_sdp_with_fpaeskey, RtspResponse,
    RtspSession, TransportInfo,
};
pub use session::{
    latency_bounds_for_render_delay, AirPlaySession, ConnectionStatus, LiveSenderStats,
    ReceiverProfile, SessionEvent, SessionHealth,
};

pub use airplay_windows_capture::CaptureStats;
