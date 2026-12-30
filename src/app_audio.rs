use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppAudioRule {
    pub exe_name: String,
    pub threshold: f32,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct ActiveAudioApp {
    pub exe_name: String,
    pub peak: f32,
}

/// Lists active Windows audio sessions (grouped by `.exe` name with max peak 0.0..=1.0).
#[cfg(windows)]
pub fn poll_active_audio_apps() -> Vec<ActiveAudioApp> {
    use std::collections::HashMap;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IAudioSessionControl2, IAudioSessionEnumerator,
        IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::Interface;

    let mut map: HashMap<String, f32> = HashMap::new();

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Vec::new();
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
            return Vec::new();
        };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return Vec::new();
        };
        let Ok(session_enum): Result<IAudioSessionEnumerator, _> = manager.GetSessionEnumerator()
        else {
            return Vec::new();
        };
        let Ok(count) = session_enum.GetCount() else {
            return Vec::new();
        };

        for i in 0..count {
            let Ok(ctrl) = session_enum.GetSession(i) else {
                continue;
            };
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = ctrl2.GetProcessId() else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let peak = ctrl
                .cast::<IAudioMeterInformation>()
                .ok()
                .and_then(|m| m.GetPeakValue().ok())
                .unwrap_or(0.0);

            let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_handle);
            if !ok || len == 0 {
                continue;
            }
            let full_path = String::from_utf16_lossy(&buf[..len as usize]);
            let exe = std::path::Path::new(&full_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&full_path)
                .to_string();
            let entry = map.entry(exe).or_insert(0.0);
            if peak > *entry {
                *entry = peak;
            }
        }
    }

    let mut out: Vec<ActiveAudioApp> = map
        .into_iter()
        .map(|(exe_name, peak)| ActiveAudioApp { exe_name, peak })
        .collect();
    out.sort_by(|a, b| a.exe_name.to_lowercase().cmp(&b.exe_name.to_lowercase()));
    out
}

#[cfg(not(windows))]
pub fn poll_active_audio_apps() -> Vec<ActiveAudioApp> {
    Vec::new()
}

/// Returns the overall master peak (0.0..=1.0) of the default Windows output device.
#[cfg(windows)]
pub fn poll_system_peak() -> f32 {
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return 0.0;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
            return 0.0;
        };
        device
            .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
            .ok()
            .and_then(|m| m.GetPeakValue().ok())
            .unwrap_or(0.0)
    }
}

#[cfg(not(windows))]
pub fn poll_system_peak() -> f32 {
    0.0
}

pub fn check_app_rules(apps: &[ActiveAudioApp], rules: &[AppAudioRule]) -> Option<String> {
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        let needle = rule.exe_name.trim().to_lowercase();
        if needle.is_empty() {
            continue;
        }
        for app in apps {
            if app.exe_name.to_lowercase() == needle && app.peak >= rule.threshold {
                return Some(format!("Uygulama sesi: {} ({:.0}%)", app.exe_name, app.peak * 100.0));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_rule_triggers_when_peak_exceeds_threshold() {
        let apps = vec![
            ActiveAudioApp {
                exe_name: "Discord.exe".to_string(),
                peak: 0.72,
            },
            ActiveAudioApp {
                exe_name: "cs2.exe".to_string(),
                peak: 0.25,
            },
        ];
        let rules = vec![
            AppAudioRule {
                exe_name: "discord.exe".to_string(),
                threshold: 0.65,
                enabled: true,
            },
            AppAudioRule {
                exe_name: "cs2.exe".to_string(),
                threshold: 0.50,
                enabled: true,
            },
        ];
        assert!(check_app_rules(&apps, &rules).unwrap().contains("Discord.exe"));
    }
}
