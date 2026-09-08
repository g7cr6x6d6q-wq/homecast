//! Start with Windows via HKCU Run key.

use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing::info;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
    REG_CREATE_KEY_DISPOSITION, REG_OPTION_NON_VOLATILE, REG_SZ,
};

const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("HomeCast");

/// Absolute path to the running `homecast.exe` (quoted for spaces).
pub fn current_exe_quoted() -> Result<String> {
    let path = std::env::current_exe().context("current_exe")?;
    Ok(format!("\"{}\"", path.display()))
}

/// Enable or disable auto-start at user logon (HKCU Run).
pub fn set_start_with_windows(enable: bool) -> Result<()> {
    unsafe {
        let mut hkey = Default::default();
        let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            Some(&mut disposition as *mut _),
        )
        .ok()
        .context("RegCreateKeyExW Run")?;

        let result = if enable {
            let cmd = current_exe_quoted()?;
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(
                wide.as_ptr() as *const u8,
                wide.len() * std::mem::size_of::<u16>(),
            );
            RegSetValueExW(hkey, VALUE_NAME, Some(0), REG_SZ, Some(bytes))
                .ok()
                .context("RegSetValueExW HomeCast")
        } else {
            match RegDeleteValueW(hkey, VALUE_NAME).ok() {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(()),
                Err(e) => Err(e).context("RegDeleteValueW HomeCast"),
            }
        };

        let _ = RegCloseKey(hkey);
        result
    }
}

/// Path used for packaging docs (exe directory).
#[allow(dead_code)]
pub fn install_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("current_exe")?;
    Ok(exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".")))
}

/// `%AppData%\Microsoft\Windows\Start Menu\Programs\HomeCast.lnk`
pub fn start_menu_shortcut_path() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA")?;
    Ok(PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("HomeCast.lnk"))
}

/// `%USERPROFILE%\Desktop\HomeCast.lnk`
pub fn desktop_shortcut_path() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE").context("USERPROFILE")?;
    Ok(PathBuf::from(home).join("Desktop").join("HomeCast.lnk"))
}

pub fn start_menu_shortcut_exists() -> bool {
    start_menu_shortcut_path()
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Create or refresh shortcuts so HomeCast opens with one click (no console).
pub fn install_app_shortcuts() -> Result<()> {
    let exe = std::env::current_exe().context("current_exe")?;
    let work = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let mut paths = vec![start_menu_shortcut_path()?];
    if let Ok(desk) = desktop_shortcut_path() {
        paths.push(desk);
    }

    for lnk in &paths {
        if let Some(dir) = lnk.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create {}", dir.display()))?;
        }
        create_shortcut(lnk, &exe, &work)?;
        info!("Shortcut: {}", lnk.display());
    }
    Ok(())
}

fn create_shortcut(lnk: &std::path::Path, exe: &std::path::Path, work: &std::path::Path) -> Result<()> {
    let exe_s = exe.to_string_lossy().replace('\'', "''");
    let work_s = work.to_string_lossy().replace('\'', "''");
    let lnk_s = lnk.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{lnk_s}'); \
         $s.TargetPath = '{exe_s}'; \
         $s.WorkingDirectory = '{work_s}'; \
         $s.Description = 'HomeCast — PC audio to AirPlay'; \
         $s.Save()"
    );
    let status = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-STA",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .status()
        .context("powershell CreateShortcut")?;
    if !status.success() {
        anyhow::bail!("powershell shortcut exit {status}");
    }
    Ok(())
}
