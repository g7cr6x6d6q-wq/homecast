//! Stress the actual ALAC encoder format with independent channels and extremes.
#[path = "../src/codec_diagnostics.rs"]
#[allow(dead_code)]
mod codec_diagnostics;
#[path = "../src/diagnostics.rs"]
#[allow(dead_code)]
mod diagnostics;
#[path = "../src/buffered_test.rs"]
#[allow(dead_code)]
mod buffered_test;
use alac_encoder::{AlacEncoder, FormatDescription};
use std::io::Write;

fn main() -> anyhow::Result<()> {
    let directory = std::path::PathBuf::from(std::env::args().nth(1).expect("output directory"));
    std::fs::create_dir_all(&directory)?;
    let buffered24 = std::env::args().nth(2).as_deref() == Some("24");
    let input_format = if buffered24 { FormatDescription::pcm_s24be(44100.0, 2) } else { FormatDescription::pcm::<i16>(44100.0, 2) };
    let mut encoder = AlacEncoder::new(&if buffered24 { buffered_test::alac_format() } else { FormatDescription::alac(44100.0, 352, 2) });
    let trace = codec_diagnostics::CodecTrace::start(std::fs::File::create(directory.join("codec-probe.bin"))?, encoder.magic_cookie(), std::time::Duration::from_secs(60))?;
    let mut input = vec![0i16; 704];
    let mut random = 0x12345678u32;
    for frame_index in 0..480u32 {
        for sample in 0..352 {
            let position = frame_index as usize * 352 + sample;
            random ^= random << 13; random ^= random >> 17; random ^= random << 5;
            let (left, right) = match frame_index / 80 {
                0 => (0, 0),
                1 => (((position as f64 * std::f64::consts::TAU * 440.0 / 44100.0).sin() * 14000.0) as i16,
                      ((position as f64 * std::f64::consts::TAU * 731.0 / 44100.0).cos() * 9000.0) as i16),
                2 => (random as i16, (random >> 16) as i16),
                3 => (if sample % 2 == 0 { i16::MIN } else { i16::MAX }, if sample % 2 == 0 { i16::MAX } else { i16::MIN }),
                4 => (if sample == 0 { i16::MAX } else { 0 }, if sample == 351 { i16::MIN } else { 0 }),
                _ => ((position as u16) as i16, (position as u16).wrapping_mul(17) as i16),
            };
            input[sample * 2] = left; input[sample * 2 + 1] = right;
        }
        let packed = buffered24.then(|| buffered_test::pack_s24be(&input));
        let bytes = packed.as_deref().unwrap_or_else(|| unsafe { std::slice::from_raw_parts(input.as_ptr() as *const u8, input.len() * 2) });
        let mut output = vec![0u8; 4096];
        let length = encoder.encode(&input_format, bytes, &mut output);
        anyhow::ensure!(length > 0, "Empty ALAC frame");
        trace.record(frame_index as u16, frame_index * 352, &input, &output[..length]);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    drop(trace);
    writeln!(std::io::stdout(), "Wrote 480 ALAC/PCM pairs: {}", directory.display())?;
    Ok(())
}
