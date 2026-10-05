//! Copy fairplay_sap.exe next to the HomeCast binary after build (AirServer / Xbox).
//!
//! Searches workspace `native/fairplay-sap/` and `target/{debug,release}/`.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    compile_windows_resources();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PROFILE");

    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".into());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| manifest_dir.clone());

    let candidates = [
        workspace.join("native/fairplay-sap/fairplay_sap.exe"),
        workspace.join("target").join(&profile).join("fairplay_sap.exe"),
        workspace
            .join("target")
            .join(&profile)
            .join("examples")
            .join("fairplay_sap.exe"),
        manifest_dir.join("fairplay_sap.exe"),
    ];

    let Some(src) = candidates.into_iter().find(|p| p.is_file()) else {
        println!("cargo:warning=fairplay_sap.exe not found — Xbox/AirServer connect will fail until you place it next to HomeCast.exe");
        return;
    };

    // OUT_DIR is target/{profile}/build/homecast-.../out — walk up to target/{profile}
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let mut dest_dirs = vec![workspace.join("target").join(&profile)];
    // Also copy beside deps-style outputs if present
    if let Some(profile_dir) = out_dir.ancestors().nth(3) {
        dest_dirs.push(profile_dir.to_path_buf());
    }

    for dir in dest_dirs {
        if !dir.is_dir() {
            continue;
        }
        let dest = dir.join("fairplay_sap.exe");
        if dest == src {
            continue;
        }
        match fs::copy(&src, &dest) {
            Ok(_) => println!(
                "cargo:warning=Copied fairplay_sap.exe → {}",
                dest.display()
            ),
            Err(e) => println!(
                "cargo:warning=Could not copy fairplay_sap.exe to {}: {e}",
                dest.display()
            ),
        }
    }
}

fn compile_windows_resources() {
    println!("cargo:rerun-if-changed=assets/homecast.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") { return; }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let icon = manifest.join("assets/homecast.ico").to_string_lossy().replace('\\', "/");
    let source = out.join("homecast.rc");
    let resource = out.join("homecast.res");
    fs::write(&source, format!("1 ICON \"{icon}\"\n")).expect("write icon resource");
    let sdk_bin = env::var_os("WindowsSdkDir").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("ProgramFiles(x86)").expect("Windows SDK required")).join("Windows Kits/10"))
        .join("bin");
    let mut versions: Vec<_> = fs::read_dir(&sdk_bin).expect("Windows SDK bin directory")
        .filter_map(|e| e.ok().map(|e| e.path())).collect();
    versions.sort();
    let compiler = versions.into_iter().rev().map(|p| p.join("x64/rc.exe"))
        .find(|p| p.is_file()).expect("Windows SDK rc.exe required to embed HomeCast icon");
    let status = std::process::Command::new(compiler).arg("/nologo")
        .arg("/fo").arg(&resource).arg(&source).status().expect("run resource compiler");
    assert!(status.success(), "compile HomeCast icon resource");
    println!("cargo:rustc-link-arg={}", resource.display());
}
