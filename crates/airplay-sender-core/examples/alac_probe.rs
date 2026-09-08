use alac_encoder::{AlacEncoder, FormatDescription};
fn main() {
    let out_fmt = FormatDescription::alac(44100.0, 352, 2);
    let in_fmt = FormatDescription::pcm::<i16>(44100.0, 2);
    let mut enc = AlacEncoder::new(&out_fmt);
    let cookie = enc.magic_cookie();
    println!("cookie len={} hex={}", cookie.len(), cookie.iter().take(64).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(""));
    // tone-ish samples
    let mut pcm = vec![0i16; 352*2];
    for i in 0..352 {
        let s = ((i as f32 * 0.1).sin() * 10000.0) as i16;
        pcm[i*2] = s; pcm[i*2+1] = s;
    }
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(pcm.as_ptr() as *const u8, pcm.len()*2) };
    let mut out = vec![0u8; 4096];
    let n = enc.encode(&in_fmt, bytes, &mut out);
    println!("frame len={n} head={}", out[..n.min(32)].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" "));
    // silence
    let silence = vec![0u8; 352*2*2];
    let n2 = enc.encode(&in_fmt, &silence, &mut out);
    println!("silence len={n2} head={}", out[..n2.min(32)].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" "));
}
