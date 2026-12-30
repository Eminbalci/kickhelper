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

/// Captures Windows default render device audio (game + Discord + system) via
/// WASAPI Loopback into a mono `i16` ring buffer synchronized with wall-clock time.
#[cfg(windows)]
pub fn start_system_loopback_thread(
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    out_ring: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<i16>>>,
    out_sample_rate: std::sync::Arc<std::sync::atomic::AtomicU64>,
    buffer_seconds: std::sync::Arc<std::sync::atomic::AtomicU64>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
        IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia,
        eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    };

    std::thread::Builder::new()
        .name("wasapi-loopback".to_string())
        .spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return;
            };
            let Ok(audio_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                return;
            };
            let Ok(pwfx) = audio_client.GetMixFormat() else {
                return;
            };
            let sr = (*pwfx).nSamplesPerSec.max(8000);
            let channels = (*pwfx).nChannels.max(1) as usize;
            let bits = (*pwfx).wBitsPerSample;
            let is_float = bits == 32;
            out_sample_rate.store(u64::from(sr), Ordering::Relaxed);

            let init_res = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                10_000_000, // 1 second buffer
                0,
                pwfx,
                None,
            );
            CoTaskMemFree(Some(pwfx as *const _));
            if init_res.is_err() {
                return;
            }
            let Ok(capture) = audio_client.GetService::<IAudioCaptureClient>() else {
                return;
            };
            if audio_client.Start().is_err() {
                return;
            }

            while running.load(Ordering::Relaxed) {
                let mut packet_len = capture.GetNextPacketSize().unwrap_or(0);
                if packet_len == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                while packet_len > 0 && running.load(Ordering::Relaxed) {
                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    if capture
                        .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                    let max_samples =
                        (buffer_seconds.load(Ordering::Relaxed).clamp(5, 60) as usize)
                            * (sr as usize);

                    let mut ring = out_ring.lock().unwrap();
                    if silent || data_ptr.is_null() {
                        for _ in 0..frames {
                            while ring.len() >= max_samples {
                                ring.pop_front();
                            }
                            ring.push_back(0);
                        }
                    } else if is_float {
                        let slice = std::slice::from_raw_parts(
                            data_ptr as *const f32,
                            (frames as usize) * channels,
                        );
                        for frame in slice.chunks(channels) {
                            let mono =
                                frame.iter().copied().sum::<f32>() / (frame.len() as f32);
                            let s = (mono.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                            while ring.len() >= max_samples {
                                ring.pop_front();
                            }
                            ring.push_back(s);
                        }
                    } else if bits == 16 {
                        let slice = std::slice::from_raw_parts(
                            data_ptr as *const i16,
                            (frames as usize) * channels,
                        );
                        for frame in slice.chunks(channels) {
                            let sum: i32 = frame.iter().map(|&v| i32::from(v)).sum();
                            let mono = (sum / (frame.len() as i32))
                                .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                as i16;
                            while ring.len() >= max_samples {
                                ring.pop_front();
                            }
                            ring.push_back(mono);
                        }
                    }
                    drop(ring);
                    let _ = capture.ReleaseBuffer(frames);
                    packet_len = capture.GetNextPacketSize().unwrap_or(0);
                }
            }
            let _ = audio_client.Stop();
        })
        .expect("spawn wasapi loopback thread")
}

#[cfg(not(windows))]
pub fn start_system_loopback_thread(
    _running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _out_ring: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<i16>>>,
    _out_sample_rate: std::sync::Arc<std::sync::atomic::AtomicU64>,
    _buffer_seconds: std::sync::Arc<std::sync::atomic::AtomicU64>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(|| {})
}

/// Temporarily lowers the volume of all other audio sessions (game, browser, Discord)
/// to `factor` (0.0..=1.0) and restores their exact original volumes when dropped.
pub struct AudioDuckGuard {
    #[cfg(windows)]
    saved: Vec<(u32, f32)>,
}

#[cfg(windows)]
impl AudioDuckGuard {
    pub fn engage(factor: f32) -> Self {
        let mut saved = Vec::new();
        let target_factor = factor.clamp(0.05, 1.0);
        let my_pid = std::process::id();

        unsafe {
            use windows::Win32::Media::Audio::{
                IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2,
                IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eMultimedia, eRender,
            };
            use windows::Win32::System::Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            };
            use windows::core::Interface;

            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return Self { saved };
            };
            let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return Self { saved };
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                return Self { saved };
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> =
                manager.GetSessionEnumerator()
            else {
                return Self { saved };
            };
            let Ok(count) = session_enum.GetCount() else {
                return Self { saved };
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
                if pid == 0 || pid == my_pid {
                    continue;
                }
                let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                let Ok(orig) = vol.GetMasterVolume() else {
                    continue;
                };
                let new_vol = (orig * target_factor).clamp(0.0, 1.0);
                if vol.SetMasterVolume(new_vol, std::ptr::null()).is_ok() {
                    saved.push((pid, orig));
                }
            }
        }
        Self { saved }
    }
}

#[cfg(windows)]
impl Drop for AudioDuckGuard {
    fn drop(&mut self) {
        if self.saved.is_empty() {
            return;
        }
        unsafe {
            use windows::Win32::Media::Audio::{
                IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2,
                IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eMultimedia, eRender,
            };
            use windows::Win32::System::Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            };
            use windows::core::Interface;

            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return;
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                return;
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> =
                manager.GetSessionEnumerator()
            else {
                return;
            };
            let Ok(count) = session_enum.GetCount() else {
                return;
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
                if let Some(&(_, orig)) = self.saved.iter().find(|(p, _)| *p == pid) {
                    if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                        let _ = vol.SetMasterVolume(orig.clamp(0.0, 1.0), std::ptr::null());
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
impl AudioDuckGuard {
    pub fn engage(_factor: f32) -> Self {
        Self {}
    }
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
