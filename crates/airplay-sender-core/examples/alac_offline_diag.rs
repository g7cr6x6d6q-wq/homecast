//! Offline ALAC encode → structural checks → optional dump for Wireshark/ffmpeg.
use alac_encoder::{AlacEncoder, FormatDescription};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let out_fmt = FormatDescription::alac(44100.0, 352, 2);
    let in_fmt = FormatDescription::pcm::<i16>(44100.0, 2);
    let mut enc = AlacEncoder::new(&out_fmt);
    let cookie = enc.magic_cookie();
    println!("magic_cookie ({} bytes): {:02x?}", cookie.len(), cookie);

    // 1s of 440 Hz stereo sine + silence frame
    let mut pcm = vec![0i16; 352 * 2 * 20];
    for i in 0..352 * 20 {
        let s = ((i as f64 * 440.0 * 2.0 * std::f64::consts::PI / 44100.0).sin() * 12000.0) as i16;
        pcm[i * 2] = s;
        pcm[i * 2 + 1] = s;
    }
    let mut frames: Vec<Vec<u8>> = Vec::new();
    for chunk in pcm.chunks(352 * 2) {
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(chunk.as_ptr() as *const u8, chunk.len() * 2)
        };
        let mut out = vec![0u8; 4096];
        let n = enc.encode(&in_fmt, bytes, &mut out);
        out.truncate(n);
        frames.push(out);
    }
    // silence
    let sil = vec![0u8; 352 * 2 * 2];
    let mut out = vec![0u8; 4096];
    let n = enc.encode(&in_fmt, &sil, &mut out);
    out.truncate(n);
    frames.insert(0, out);

    println!("frames={} first_len={} last_len={}", frames.len(), frames[0].len(), frames.last().unwrap().len());
    for (i, f) in frames.iter().take(3).enumerate() {
        let end_ok = alac_has_end_marker(f);
        println!(
            "frame[{i}] len={} head={:02x?} end_marker≈{end_ok}",
            f.len(),
            &f[..f.len().min(12)]
        );
    }

    // Dump: [u32 BE len][frame]... for offline tools
    let path = PathBuf::from(std::env::temp_dir()).join("homecast_alac_frames.bin");
    let mut file = File::create(&path).unwrap();
    for f in &frames {
        file.write_all(&(f.len() as u32).to_be_bytes()).unwrap();
        file.write_all(f).unwrap();
    }
    println!("wrote {} ({} frames)", path.display(), frames.len());

    // Also write a raw concatenated for experiments
    let raw = PathBuf::from(std::env::temp_dir()).join("homecast_alac_raw.bin");
    let mut file = File::create(&raw).unwrap();
    for f in &frames {
        file.write_all(f).unwrap();
    }
    println!("wrote {}", raw.display());
}

/// Heuristic: ALAC frames end with a 3-bit END (7) element; last bytes often non-zero packing.
fn alac_has_end_marker(frame: &[u8]) -> bool {
    if frame.is_empty() {
        return false;
    }
    // Very rough: frame must start with CPE (top 3 bits = 001) for stereo
    let top3 = frame[0] >> 5;
    top3 == 1 || top3 == 0 // CPE or SCE
}
