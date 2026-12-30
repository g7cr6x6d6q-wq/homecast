//! Start with Windows via HKCU Run key.

use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing::info;
use windows::core::{w, Interface, PCWSTR, PWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoUninitialize, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink, SHGetKnownFolderPath, FOLDERID_Desktop, KF_FLAG_DEFAULT, SetCurrentProcessExplicitAppUserModelID};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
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
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None)?;
        let value = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(value?).join("HomeCast.lnk"))
    }
}

pub fn start_menu_shortcut_exists() -> bool {
    start_menu_shortcut_path()
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Create or refresh shortcuts so HomeCast opens with one click (no console).
pub fn install_app_shortcuts() -> Result<()> {
    install_shortcuts_on_sta(true)
}

/// Migrate old shortcuts too: their AUMID and icon may be missing.
/// The AUMID must be set before the window exists; the shortcut rewrite runs
/// in the background so shell COM and `.lnk` writes don't delay startup.
pub fn refresh_app_identity() -> Result<()> {
    unsafe { SetCurrentProcessExplicitAppUserModelID(w!("HomeCast.Desktop"))?; }
    std::thread::Builder::new()
        .name("homecast-shortcuts".into())
        .spawn(|| {
            if let Err(e) = shortcuts_on_sta(false) {
                tracing::warn!("Could not refresh HomeCast shortcuts: {e:#}");
            }
        })
        .context("spawn shortcut refresh thread")?;
    Ok(())
}

fn install_shortcuts_on_sta(force_desktop: bool) -> Result<()> {
    std::thread::spawn(move || shortcuts_on_sta(force_desktop))
        .join()
        .map_err(|_| anyhow::anyhow!("shortcut registration thread panicked"))?
}

/// Call on a thread that has not initialized COM yet.
fn shortcuts_on_sta(force_desktop: bool) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = install_shortcuts_inner(force_desktop);
        CoUninitialize();
        result
    }
}

fn install_shortcuts_inner(force_desktop: bool) -> Result<()> {
    let exe = std::env::current_exe().context("current_exe")?;
    let work = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let first_install = !start_menu_shortcut_exists();
    let mut paths = vec![start_menu_shortcut_path()?];
    if let Ok(desk) = desktop_shortcut_path() {
        if force_desktop || first_install || desk.exists() {
            paths.push(desk);
        }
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
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &std::path::Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let exe = wide(exe);
    let work = wide(work);
    let lnk = wide(lnk);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(exe.as_ptr()))?;
        link.SetWorkingDirectory(PCWSTR(work.as_ptr()))?;
        link.SetDescription(w!("HomeCast — PC audio to AirPlay"))?;
        // build.rs embeds homecast.ico as the exe's first icon resource.
        link.SetIconLocation(PCWSTR(exe.as_ptr()), 0)?;
        let store: IPropertyStore = link.cast()?;
        let key = windows::Win32::Foundation::PROPERTYKEY {
            fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5,
        };
        // PROPVARIANT's Drop calls PropVariantClear, which CoTaskMemFree's the
        // string. A pointer into a Rust Vec is the wrong heap and crashes startup.
        let value = propvariant_lpwstr(crate::branding::APP_ID)?;
        store.SetValue(&key, &value)?;
        store.Commit()?;
        let persist: IPersistFile = link.cast()?;
        persist.Save(PCWSTR(lnk.as_ptr()), true)?;
    }
    Ok(())
}

/// `VT_LPWSTR` allocated with `CoTaskMemAlloc` so `PROPVARIANT`'s destructor can free it.
fn propvariant_lpwstr(text: &str) -> Result<PROPVARIANT> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let mem = CoTaskMemAlloc(bytes).cast::<u16>();
        if mem.is_null() {
            anyhow::bail!("CoTaskMemAlloc failed");
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
        let mut value = PROPVARIANT::default();
        (*value.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*value.Anonymous.Anonymous).Anonymous.pwszVal = PWSTR(mem);
        Ok(value)
    }
}
