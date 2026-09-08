//! Low-latency raw audio sample delivery using a lock-free SPSC ring buffer.
//!
//! This is the preferred architecture for real-time audio pipelines.
//! We push individual `i16` samples (after converting from whatever WASAPI gave us).
//! This eliminates per-frame allocations entirely in the hot path.
//!
//! The consumer (e.g. the future AirPlay sender) can read as many samples as it needs.

use rtrb::{Consumer, Producer, RingBuffer};

/// Creates a raw audio sample ring buffer.
///
/// Returns (producer, consumer) for `i16` samples.
/// The producer should be moved into the capture thread.
/// The consumer can be used by the AirPlay sender or test code.
pub fn create_audio_sample_ring(
    capacity: usize,
) -> (Producer<i16>, Consumer<i16>) {
    RingBuffer::new(capacity)
}

/// Re-export for convenience.
pub type AudioSampleProducer = Producer<i16>;
pub type AudioSampleConsumer = Consumer<i16>;

/// Convenience alias for raw audio samples.
pub type AudioSample = i16;

