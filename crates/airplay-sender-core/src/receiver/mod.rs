//! AirPlay / classic RAOP **receiver** (HomeCast as a speaker).
//!
//! Classic RAOP (FairPlay/AES or clear), AirPlay 2 type-96 ChaCha realtime,
//! type-103 buffered, HAP pair-setup M1–M6 + pair-verify, encrypted RTSP.

mod aac_rx;
mod advertise;
mod buffered;
mod clock;
mod decode;
mod fairplay_server;
mod hap;
mod identity;
mod pairings;
mod playout;
mod render;
mod rsa_airport;
mod rtsp_server;
mod session;
mod srp_server;

pub use advertise::RaopAdvertiser;
pub use clock::set_inbound_play_ahead_ms;
pub use identity::AccessoryIdentity;
pub use rtsp_server::{ClassicSessionState, RtspServerHandle};
pub use session::{ReceiverConfig, ReceiverSession, ReceiverStatus};
