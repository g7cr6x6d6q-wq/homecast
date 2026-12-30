//! App discovery and process-tree capture activation (Windows build 20348+).
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc,
    time::Duration,
};
use windows::core::{implement, Interface, Ref, HRESULT, PWSTR};
use windows::Win32::{
    Foundation::{CloseHandle, E_POINTER, HANDLE},
    Media::Audio::*,
    System::{
        Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0},
        Com::{CoCreateInstance, CoInitializeEx, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED},
        Diagnostics::ToolHelp::*,
        Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        Variant::VT_BLOB,
    },
};

#[derive(Debug, Clone)]
pub struct AudioApplication {
    pub name: String,
    pub executable: String,
    pub process_id: u32,
}

pub(crate) struct OwnedHandle(pub HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub(crate) unsafe fn verify_process_executable(process: HANDLE, expected: &str) -> Result<()> {
    let mut path = [0u16; 32768];
    let mut length = path.len() as u32;
    QueryFullProcessImageNameW(
        process,
        PROCESS_NAME_WIN32,
        PWSTR(path.as_mut_ptr()),
        &mut length,
    )?;
    anyhow::ensure!(
        String::from_utf16_lossy(&path[..length as usize]).eq_ignore_ascii_case(expected),
        "Selected audio app changed. Choose it again in Settings > Capture."
    );
    Ok(())
}

#[repr(C)]
struct OsVersion {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    description: [u16; 128],
}
#[link(name = "ntdll")]
extern "system" {
    fn RtlGetVersion(version: *mut OsVersion) -> i32;
}

pub fn process_capture_supported() -> bool {
    let mut version = OsVersion {
        size: std::mem::size_of::<OsVersion>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        description: [0; 128],
    };
    unsafe { RtlGetVersion(&mut version) == 0 && version.build >= 20348 }
}

fn processes() -> Result<BTreeMap<u32, (u32, String)>> {
    unsafe {
        let snapshot = OwnedHandle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut result = BTreeMap::new();
        if Process32FirstW(snapshot.0, &mut entry).is_ok() {
            loop {
                if let Ok(process) = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    entry.th32ProcessID,
                ) {
                    let process = OwnedHandle(process);
                    let mut path = [0u16; 32768];
                    let mut length = path.len() as u32;
                    if QueryFullProcessImageNameW(
                        process.0,
                        PROCESS_NAME_WIN32,
                        PWSTR(path.as_mut_ptr()),
                        &mut length,
                    )
                    .is_ok()
                    {
                        result.insert(
                            entry.th32ProcessID,
                            (
                                entry.th32ParentProcessID,
                                String::from_utf16_lossy(&path[..length as usize]),
                            ),
                        );
                    }
                }
                if Process32NextW(snapshot.0, &mut entry).is_err() {
                    break;
                }
            }
        }
        Ok(result)
    }
}

fn root_for(pid: u32, processes: &BTreeMap<u32, (u32, String)>) -> Option<u32> {
    let mut current = pid;
    let mut seen = BTreeSet::new();
    while seen.insert(current) {
        let (parent, path) = processes.get(&current)?;
        if let Some((_, parent_path)) = processes.get(parent) {
            if path.eq_ignore_ascii_case(parent_path) {
                current = *parent;
                continue;
            }
        }
        return Some(current);
    }
    None
}

fn app(pid: u32, path: &str) -> AudioApplication {
    let stem = std::path::Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let name = match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome",
        "msedge" => "Microsoft Edge",
        "brave" => "Brave",
        "firefox" => "Firefox",
        "spotify" => "Spotify",
        "itunes" => "iTunes",
        "vlc" => "VLC",
        _ => &stem,
    }
    .to_owned();
    AudioApplication {
        name,
        executable: path.into(),
        process_id: pid,
    }
}

/// Audio sessions include paused apps. Resolve browser audio helpers to their main process.
pub fn enumerate_audio_applications() -> Result<Vec<AudioApplication>> {
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let result = (|| -> Result<_> {
            let processes = processes()?;
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let mut roots = BTreeSet::new();
            for index in 0..devices.GetCount()? {
                let device = devices.Item(index)?;
                let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    continue;
                };
                let Ok(sessions) = manager.GetSessionEnumerator() else {
                    continue;
                };
                for index in 0..sessions.GetCount()? {
                    let Ok(session) = sessions.GetSession(index)?.cast::<IAudioSessionControl2>()
                    else {
                        continue;
                    };
                    let Ok(pid) = session.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 || pid == std::process::id() {
                        continue;
                    }
                    if let Some(root) = root_for(pid, &processes) {
                        roots.insert(root);
                    }
                }
            }
            let mut apps: Vec<_> = roots
                .into_iter()
                .filter_map(|pid| processes.get(&pid).map(|(_, path)| app(pid, path)))
                .collect();
            apps.sort_by_key(|a| (a.name.to_lowercase(), a.process_id));
            Ok(apps)
        })();
        if initialized {
            windows::Win32::System::Com::CoUninitialize();
        }
        result
    }
}

pub(crate) fn resolve_application(
    executable: &str,
    preferred_pid: Option<u32>,
) -> Result<AudioApplication> {
    anyhow::ensure!(
        process_capture_supported(),
        "One-app capture requires Windows build 20348 or later."
    );
    anyhow::ensure!(
        !executable.is_empty(),
        "Choose an audio app in Settings before connecting."
    );
    let processes = processes()?;
    let roots: Vec<_> = processes
        .iter()
        .filter_map(|(&pid, (_, path))| {
            (path.eq_ignore_ascii_case(executable) && root_for(pid, &processes) == Some(pid))
                .then_some(pid)
        })
        .collect();
    let pid = if let Some(pid) = preferred_pid {
        anyhow::ensure!(roots.contains(&pid), "Selected audio app closed. Choose a running instance in Settings > Capture.");
        pid
    } else {
        anyhow::ensure!(
            roots.len() <= 1,
            "Several copies of your audio app are running. Choose one in Settings > Capture."
        );
        *roots
            .first()
            .context("Selected audio app is not running. Open it, then reconnect.")?
    };
    Ok(app(pid, executable))
}

pub fn validate_application(executable: &str, preferred_pid: Option<u32>) -> Result<()> {
    resolve_application(executable, preferred_pid).map(|_| ())
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Completion {
    result: mpsc::Sender<windows::core::Result<MtaAudioClient>>,
}
// The activation callback and capture worker belong to the same multithreaded
// COM apartment. IAudioClient has no registered proxy, but may move within this
// apartment. This private wrapper is never sent to the STA/UI thread.
struct MtaAudioClient(IAudioClient);
unsafe impl Send for MtaAudioClient {}
impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let result = (|| unsafe {
            let operation = operation
                .as_ref()
                .ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?;
            let mut status = HRESULT(0);
            let mut interface = None;
            operation.GetActivateResult(&mut status, &mut interface)?;
            status.ok()?;
            let client: IAudioClient = interface
                .ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?
                .cast()?;
            Ok(MtaAudioClient(client))
        })();
        let _ = self.result.send(result);
        Ok(())
    }
}

pub(crate) unsafe fn activate_process(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // windows-rs PROPVARIANT's destructor frees a BLOB with CoTaskMemFree.
    // This BLOB borrows our stack-owned activation parameters, so never clear it.
    let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of_val(&params) as u32,
                        pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
                    },
                },
                ..Default::default()
            }),
        },
    });
    let (tx, rx) = mpsc::channel();
    // windows-rs implementation objects are agile by default; the callback and
    // capture worker both run in the MTA.
    let completion: IActivateAudioInterfaceCompletionHandler = Completion { result: tx }.into();
    let _operation = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&*variant),
        &completion,
    )
    .context("Could not activate one-app audio capture")?;
    let client = rx
        .recv_timeout(Duration::from_secs(8))
        .context("One-app capture activation timed out")??;
    Ok(client.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_helpers_resolve_only_to_same_executable_tree() {
        let processes = BTreeMap::from([
            (1, (0, "explorer.exe".into())),
            (2, (1, "chrome.exe".into())),
            (3, (2, "chrome.exe".into())),
            (4, (3, "CHROME.EXE".into())),
            (5, (1, "chrome.exe".into())),
        ]);
        assert_eq!(root_for(4, &processes), Some(2));
        assert_eq!(root_for(5, &processes), Some(5));
    }
    #[test]
    fn missing_app_never_falls_back_to_system_capture() {
        assert!(resolve_application("", None).is_err());
        assert!(resolve_application("Z:\\nonexistent-homecast-app.exe", None).is_err());
    }
}
