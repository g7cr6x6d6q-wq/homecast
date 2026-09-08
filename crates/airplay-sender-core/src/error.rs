//! Structured error types for the AirPlay sender core.

use thiserror::Error;

/// Top-level error type for `AirPlaySession` and related components.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum AirPlayError {
    #[error("RTSP error: {0}")]
    Rtsp(String),

    #[error("Capture error: {0}")]
    Capture(String),

    #[error("Sender error: {0}")]
    Sender(String),

    #[error("No active RTSP session")]
    NoActiveSession,

    #[error("No previous device to reconnect to")]
    NoPreviousDevice,

    #[error("Device not found: {0}")]
    DeviceNotFound(String),

    #[error("Connection error: {0}")]
    Connection(String),

    #[error("Other error: {0}")]
    Other(String),
}

pub type AirPlayResult<T> = Result<T, AirPlayError>;