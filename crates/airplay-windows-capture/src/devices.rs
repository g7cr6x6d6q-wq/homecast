//! WASAPI device enumeration for loopback capture.
//!
//! Primary path: loopback on the **default render endpoint** (Speakers / Headphones).
//! That captures the Windows audio-engine mix with no virtual cable or third-party
//! driver — the same model used by AirSend, TuneBlade "Direct Loopback", and
//! commercial tools like AirParrot.
//!
//! Virtual cables (VB-CABLE, etc.) are still enumerated for optional/manual use,
//! but they are **never** preferred automatically.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows::core::PWSTR;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eConsole, eMultimedia, eRender, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantToStringAlloc, PROPVARIANT};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

/// Information about an audio device usable for loopback capture.
#[derive(Debug, Clone)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_loopback: bool,
    /// Heuristic: name/id looks like a third-party virtual cable. Kept for UI
    /// labels only — not used as an auto-selection preference.
    pub is_virtual_cable: bool,
    /// True if this is the current Windows default console render endpoint.
    pub is_default: bool,
}

impl AudioDevice {
    /// Marker for CLI lists: default endpoint first.
    pub fn selection_marker(&self) -> &'static str {
        if self.is_default {
            " ★ DEFAULT (recommended — no cable needed)"
        } else if self.is_virtual_cable {
            " (optional virtual cable — not required)"
        } else {
            ""
        }
    }
}

/// Enumerate active render devices that can be used as loopback sources.
///
/// On Windows, loopback capture opens a *render* device with
/// `AUDCLNT_STREAMFLAGS_LOOPBACK` (we capture what is being sent to that output).
///
/// Sort order: default endpoint first, then physical devices, then virtual cables.
pub fn enumerate_loopback_devices() -> anyhow::Result<Vec<AudioDevice>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

        let default_id = get_default_render_id(&enumerator);

        let collection: IMMDeviceCollection =
            enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;

        let count = collection.GetCount()?;
        let mut devices = Vec::with_capacity(count as usize);

        for i in 0..count {
            let device: IMMDevice = collection.Item(i)?;

            if let Ok(mut info) = get_device_info(&device) {
                if let Some(ref def_id) = default_id {
                    info.is_default = info.id == *def_id;
                }
                devices.push(info);
            }
        }

        // Default → physical → virtual
        devices.sort_by_key(|d| {
            if d.is_default {
                0u8
            } else if !d.is_virtual_cable {
                1
            } else {
                2
            }
        });

        Ok(devices)
    }
}

/// Resolve the Windows default console render endpoint as an `AudioDevice`.
///
/// This is the preferred source for system-wide "what you hear" loopback:
/// whatever the user has selected as Speakers/Headphones in Sound settings.
pub fn get_default_render_device() -> anyhow::Result<Option<AudioDevice>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

        // Prefer console (what you hear for media/games), fall back to multimedia.
        for role in [eConsole, eMultimedia] {
            match enumerator.GetDefaultAudioEndpoint(eRender, role) {
                Ok(device) => {
                    let mut info = get_device_info(&device)?;
                    info.is_default = true;
                    return Ok(Some(info));
                }
                Err(_) => continue,
            }
        }

        Ok(None)
    }
}

unsafe fn get_default_render_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    for role in [eConsole, eMultimedia] {
        if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, role) {
            if let Ok(id_pwstr) = device.GetId() {
                if let Ok(id) = pwstr_to_string(id_pwstr) {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn get_device_info(device: &IMMDevice) -> anyhow::Result<AudioDevice> {
    unsafe {
        let id_pwstr: PWSTR = device.GetId()?;
        let id = pwstr_to_string(id_pwstr)?;

        let name = try_get_friendly_name(device).unwrap_or_else(|| generate_good_display_name(&id));

        let name_lower = name.to_lowercase();
        let is_virtual = name_lower.contains("cable")
            || name_lower.contains("loopbe")
            || name_lower.contains("virtual")
            || name_lower.contains("hifi")
            || id.to_lowercase().contains("vb-")
            || id.to_lowercase().contains("loopbe");

        Ok(AudioDevice {
            id,
            name,
            is_loopback: true,
            is_virtual_cable: is_virtual,
            is_default: false,
        })
    }
}

fn generate_good_display_name(id: &str) -> String {
    let lower = id.to_lowercase();

    if lower.contains("vb-") || lower.contains("loopbe") {
        if lower.contains("16") || lower.contains("hifi") {
            return "VB-Audio HiFi Cable (16ch)".to_string();
        }
        return "VB-Audio Virtual Cable".to_string();
    }
    if lower.contains("hifi") {
        return "HiFi Cable".to_string();
    }

    "Audio Device".to_string()
}

unsafe fn pwstr_to_string(pwstr: PWSTR) -> anyhow::Result<String> {
    if pwstr.is_null() {
        return Ok(String::new());
    }
    let mut len = 0;
    while *pwstr.0.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(pwstr.0, len);
    Ok(OsString::from_wide(slice).to_string_lossy().into_owned())
}

/// Best-effort attempt to get the real friendly name from Windows Property Store.
fn try_get_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;

        let mut prop: PROPVARIANT = store
            .GetValue(&PKEY_Device_FriendlyName as *const _ as _)
            .ok()?;

        match PropVariantToStringAlloc(&prop) {
            Ok(pwsz) => {
                let name = pwstr_to_string(pwsz).ok();
                CoTaskMemFree(Some(pwsz.as_ptr() as _));
                let _ = windows::Win32::System::Com::StructuredStorage::PropVariantClear(&mut prop);
                name
            }
            Err(_) => {
                let _ = windows::Win32::System::Com::StructuredStorage::PropVariantClear(&mut prop);
                None
            }
        }
    }
}

/// Try to find the best device for system audio capture.
///
/// Preference order (driver-free by default):
/// 1. User-specified name match
/// 2. Windows default render endpoint (console / multimedia)
/// 3. First active non-virtual render device
/// 4. Virtual cables only as a last resort (manual preference still wins via #1)
pub fn find_best_capture_device(
    preferred_name: Option<&str>,
) -> anyhow::Result<Option<AudioDevice>> {
    let devices = enumerate_loopback_devices()?;

    if let Some(name) = preferred_name {
        let needle = name.to_lowercase();
        if let Some(d) = devices.iter().find(|d| {
            d.name.to_lowercase().contains(&needle) || d.id.to_lowercase().contains(&needle)
        }) {
            if d.is_virtual_cable {
                tracing::info!(
                    "Using user-requested virtual cable '{}' — pure WASAPI loopback on Speakers is preferred when possible",
                    d.name
                );
            }
            return Ok(Some(d.clone()));
        }
    }

    // Default render endpoint — primary path, no external software required.
    if let Some(d) = devices.iter().find(|d| d.is_default) {
        tracing::info!(
            "Selected default render endpoint for loopback: {} (no virtual cable needed)",
            d.name
        );
        return Ok(Some(d.clone()));
    }

    // Fallback via GetDefaultAudioEndpoint if enum tagging missed it.
    if let Ok(Some(d)) = get_default_render_device() {
        tracing::info!(
            "Selected default render endpoint (GetDefaultAudioEndpoint): {}",
            d.name
        );
        return Ok(Some(d));
    }

    // Prefer physical devices over virtual cables.
    if let Some(d) = devices.iter().find(|d| !d.is_virtual_cable) {
        tracing::info!("Selected first non-virtual render device: {}", d.name);
        return Ok(Some(d.clone()));
    }

    // Last resort: whatever is left (may be a virtual cable if that is all Windows lists).
    if let Some(d) = devices.into_iter().next() {
        tracing::warn!(
            "Only virtual-cable-like devices found; using '{}' — consider selecting Speakers by index instead",
            d.name
        );
        return Ok(Some(d));
    }

    Ok(None)
}
