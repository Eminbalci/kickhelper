use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use chrono::Local;
use cpal::StreamConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use image::ColorType;
use image::codecs::jpeg::JpegEncoder;

use crate::app_audio::{
    AppAudioRule, check_app_rules, poll_active_audio_apps, poll_system_peak,
    start_system_loopback_thread,
};
use crate::voice_triggers::{KeywordSpotter, KeywordTemplate, LaughterDetector};

pub const HOTKEY_OPTIONS: &[(&str, u16)] = &[
    ("F6", 0x75),
    ("F7", 0x76),
    ("F8", 0x77),
    ("F9", 0x78),
    ("F10", 0x79),
    ("V", 0x56),
    ("B", 0x42),
    ("X", 0x58),
];

pub fn hotkey_label(vk: u16) -> &'static str {
    HOTKEY_OPTIONS
        .iter()
        .find(|(_, code)| *code == vk)
        .map(|(label, _)| *label)
        .unwrap_or("F8")
}

#[derive(Debug, Clone)]
pub struct ClipRecorderConfig {
    pub buffer_seconds: u32,
    pub fps: u32,
    pub scale_percent: u8,
    pub jpeg_quality: u8,
    pub hotkey_vk: u16,
    pub output_dir: PathBuf,
    pub record_mic_audio: bool,
    pub record_system_audio: bool,
    pub sound_trigger_enabled: bool,
    pub sound_trigger_threshold: f32,
    pub periodic_auto_clip_secs: u32,
    pub trigger_cooldown_secs: u32,
    pub post_trigger_delay_secs: f32,
    pub laughter_trigger_enabled: bool,
    pub laughter_threshold: f32,
    pub keyword_trigger_enabled: bool,
    pub keyword_max_distance: f32,
    pub keywords: Vec<KeywordTemplate>,
    pub system_audio_enabled: bool,
    pub system_audio_threshold: f32,
    pub app_audio_rules: Vec<AppAudioRule>,
}

impl Default for ClipRecorderConfig {
    fn default() -> Self {
        Self {
            buffer_seconds: 30,
            fps: 15,
            scale_percent: 50,
            jpeg_quality: 70,
            hotkey_vk: 0x77, // F8
            output_dir: PathBuf::from("clips"),
            record_mic_audio: true,
            record_system_audio: true,
            sound_trigger_enabled: false,
            sound_trigger_threshold: 0.65,
            periodic_auto_clip_secs: 0,
            trigger_cooldown_secs: 15,
            post_trigger_delay_secs: 10.0,
            laughter_trigger_enabled: false,
            laughter_threshold: 0.22,
            keyword_trigger_enabled: false,
            keyword_max_distance: 0.35,
            keywords: Vec::new(),
            system_audio_enabled: false,
            system_audio_threshold: 0.70,
            app_audio_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SavedClipInfo {
    pub path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub game_title: String,
    pub frames: usize,
    pub size_bytes: u64,
    pub created_at: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct CapturedFrame {
    width: u32,
    height: u32,
    jpeg_bytes: Vec<u8>,
    captured_at: Instant,
}

pub struct ClipRecorderEngine {
    config: Arc<Mutex<ClipRecorderConfig>>,
    buffering: Arc<AtomicBool>,
    stop_signal: Arc<AtomicBool>,
    ring_buffer: Arc<Mutex<VecDeque<CapturedFrame>>>,
    audio_ring: Arc<Mutex<VecDeque<i16>>>,
    audio_sample_rate: Arc<AtomicU64>,
    sys_audio_ring: Arc<Mutex<VecDeque<i16>>>,
    sys_audio_sample_rate: Arc<AtomicU64>,
    buffer_secs_atomic: Arc<AtomicU64>,
    loopback_worker: Option<JoinHandle<()>>,
    mic_peak: Arc<Mutex<f32>>,
    pending_trigger_reason: Arc<Mutex<Option<String>>>,
    last_trigger_reason: Arc<Mutex<Option<String>>>,
    enrolling_keyword: Arc<AtomicBool>,
    mic_stream: Option<cpal::Stream>,
    saved_clips: Arc<Mutex<Vec<SavedClipInfo>>>,
    last_error: Arc<Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl ClipRecorderEngine {
    pub fn new(initial: ClipRecorderConfig) -> Self {
        let init_buf_secs = u64::from(initial.buffer_seconds.clamp(5, 60));
        Self {
            config: Arc::new(Mutex::new(initial)),
            buffering: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::new(AtomicBool::new(false)),
            ring_buffer: Arc::new(Mutex::new(VecDeque::new())),
            audio_ring: Arc::new(Mutex::new(VecDeque::new())),
            audio_sample_rate: Arc::new(AtomicU64::new(48_000)),
            sys_audio_ring: Arc::new(Mutex::new(VecDeque::new())),
            sys_audio_sample_rate: Arc::new(AtomicU64::new(48_000)),
            buffer_secs_atomic: Arc::new(AtomicU64::new(init_buf_secs)),
            loopback_worker: None,
            mic_peak: Arc::new(Mutex::new(0.0)),
            pending_trigger_reason: Arc::new(Mutex::new(None)),
            last_trigger_reason: Arc::new(Mutex::new(None)),
            enrolling_keyword: Arc::new(AtomicBool::new(false)),
            mic_stream: None,
            saved_clips: Arc::new(Mutex::new(Vec::new())),
            last_error: Arc::new(Mutex::new(None)),
            worker: None,
        }
    }

    pub fn update_config(&self, next: ClipRecorderConfig) {
        self.buffer_secs_atomic
            .store(u64::from(next.buffer_seconds.clamp(5, 60)), Ordering::Relaxed);
        let mut cfg = self.config.lock().unwrap();
        let keywords = cfg.keywords.clone();
        *cfg = next;
        if cfg.keywords.is_empty() && !keywords.is_empty() {
            cfg.keywords = keywords;
        }
    }

    pub fn is_buffering(&self) -> bool {
        self.buffering.load(Ordering::Relaxed)
    }

    pub fn buffered_frames(&self) -> usize {
        self.ring_buffer.lock().unwrap().len()
    }

    pub fn mic_peak(&self) -> f32 {
        *self.mic_peak.lock().unwrap()
    }

    pub fn last_trigger_reason(&self) -> Option<String> {
        self.last_trigger_reason.lock().unwrap().clone()
    }

    pub fn is_enrolling_keyword(&self) -> bool {
        self.enrolling_keyword.load(Ordering::Relaxed)
    }

    pub fn buffer_ram_bytes(&self) -> usize {
        let video_bytes: usize = self
            .ring_buffer
            .lock()
            .unwrap()
            .iter()
            .map(|f| f.jpeg_bytes.len())
            .sum();
        let audio_bytes = (self.audio_ring.lock().unwrap().len()
            + self.sys_audio_ring.lock().unwrap().len())
            * std::mem::size_of::<i16>();
        video_bytes + audio_bytes
    }

    pub fn saved_clips(&self) -> Vec<SavedClipInfo> {
        self.saved_clips.lock().unwrap().clone()
    }

    pub fn load_recent_clips_from_disk(&self, max_count: usize) {
        let dir = self.config.lock().unwrap().output_dir.clone();
        let mut found: Vec<(std::time::SystemTime, SavedClipInfo)> = Vec::new();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };

        let mut candidate_files = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                candidate_files.push(p);
            } else if p.is_dir() {
                if let Ok(sub) = std::fs::read_dir(&p) {
                    for s in sub.flatten() {
                        let sp = s.path();
                        if sp.is_file() {
                            candidate_files.push(sp);
                        }
                    }
                }
            }
        }

        for path in candidate_files {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if ext != "mp4" && ext != "avi" {
                continue;
            }
            if path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with("_9x16"))
            {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let created_dt: chrono::DateTime<Local> = modified.into();
            let mut game_title = path
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("Klip")
                .to_string();
            let mut reason = "Diskten yuklendi".to_string();

            let json_path = path.with_extension("json");
            if let Ok(raw) = std::fs::read_to_string(&json_path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(gt) = v.get("game_title").and_then(|x| x.as_str()) {
                        game_title = gt.to_string();
                    }
                    if let Some(r) = v.get("reason").and_then(|x| x.as_str()) {
                        reason = r.to_string();
                    }
                }
            }

            let wav = path.with_extension("wav");
            let audio_path = if wav.is_file() { Some(wav) } else { None };
            found.push((
                modified,
                SavedClipInfo {
                    path,
                    audio_path,
                    game_title,
                    frames: 0,
                    size_bytes: meta.len(),
                    created_at: created_dt.format("%d.%m %H:%M").to_string(),
                    reason,
                },
            ));
        }

        found.sort_by(|a, b| b.0.cmp(&a.0));
        let recent: Vec<SavedClipInfo> = found
            .into_iter()
            .take(max_count)
            .map(|(_, info)| info)
            .collect();
        *self.saved_clips.lock().unwrap() = recent;
    }

    pub fn keywords(&self) -> Vec<KeywordTemplate> {
        self.config.lock().unwrap().keywords.clone()
    }

    pub fn remove_keyword(&self, name: &str) {
        self.config.lock().unwrap().keywords.retain(|k| k.name != name);
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    pub fn delete_clip(&self, idx: usize) {
        let mut list = self.saved_clips.lock().unwrap();
        if idx >= list.len() {
            return;
        }
        let info = list.remove(idx);
        let _ = std::fs::remove_file(&info.path);
        if let Some(ref ap) = info.audio_path {
            let _ = std::fs::remove_file(ap);
        }
    }

    pub fn enroll_keyword_async(&self, name: String) -> Result<()> {
        let trimmed = name.trim().to_string();
        if trimmed.is_empty() {
            bail!("Anahtar kelime bos olamaz.");
        }
        if self.enrolling_keyword.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        let enrolling = Arc::clone(&self.enrolling_keyword);
        let config = Arc::clone(&self.config);
        let last_error = Arc::clone(&self.last_error);

        thread::spawn(move || {
            let result = (|| -> Result<KeywordTemplate> {
                let host = cpal::default_host();
                let dev = host
                    .default_input_device()
                    .ok_or_else(|| anyhow!("Mikrofon cihazi bulunamadi."))?;
                let supported = dev.default_input_config()?;
                let sr = supported.sample_rate();
                let ch = supported.channels().min(2);
                let stream_cfg = StreamConfig {
                    channels: ch,
                    sample_rate: sr,
                    buffer_size: cpal::BufferSize::Default,
                };
                let captured = Arc::new(Mutex::new(Vec::<f32>::with_capacity(sr as usize * 2)));
                let cap_in = Arc::clone(&captured);
                let stream = dev.build_input_stream(
                    stream_cfg,
                    move |data: &[f32], _| {
                        let mut buf = cap_in.lock().unwrap();
                        for frame in data.chunks(ch as usize) {
                            let mono = frame.iter().copied().sum::<f32>() / (frame.len() as f32);
                            buf.push(mono);
                        }
                    },
                    |_| {},
                    None,
                )?;
                stream.play()?;
                thread::sleep(Duration::from_millis(1400));
                drop(stream);

                let samples = captured.lock().unwrap().clone();
                KeywordSpotter::enroll_from_pcm(trimmed, &samples, sr as f32).ok_or_else(|| {
                    anyhow!("1.4 sn kayitta net konusma algilanamadi.")
                })
            })();

            match result {
                Ok(tpl) => {
                    let mut cfg = config.lock().unwrap();
                    cfg.keywords.retain(|k| k.name != tpl.name);
                    cfg.keywords.push(tpl);
                }
                Err(err) => {
                    *last_error.lock().unwrap() = Some(err.to_string());
                }
            }
            enrolling.store(false, Ordering::Relaxed);
        });
        Ok(())
    }

    pub fn start_buffering(&mut self) {
        if self.is_buffering() {
            return;
        }
        *self.last_error.lock().unwrap() = None;
        self.stop_signal.store(false, Ordering::Relaxed);
        self.buffering.store(true, Ordering::Relaxed);

        let config = Arc::clone(&self.config);
        let buffering = Arc::clone(&self.buffering);
        let stop = Arc::clone(&self.stop_signal);
        let ring = Arc::clone(&self.ring_buffer);
        let audio_ring = Arc::clone(&self.audio_ring);
        let audio_sr = Arc::clone(&self.audio_sample_rate);
        let sys_ring = Arc::clone(&self.sys_audio_ring);
        let sys_sr = Arc::clone(&self.sys_audio_sample_rate);
        let mic_peak = Arc::clone(&self.mic_peak);
        let pending_reason = Arc::clone(&self.pending_trigger_reason);
        let last_reason = Arc::clone(&self.last_trigger_reason);
        let saved = Arc::clone(&self.saved_clips);
        let last_error = Arc::clone(&self.last_error);

        self.start_audio_ring_stream();
        self.loopback_worker = Some(start_system_loopback_thread(
            Arc::clone(&self.buffering),
            Arc::clone(&self.sys_audio_ring),
            Arc::clone(&self.sys_audio_sample_rate),
            Arc::clone(&self.buffer_secs_atomic),
        ));

        self.worker = Some(thread::spawn(move || {
            let mut prev_hotkey = false;
            let mut last_auto_clip = Instant::now();
            let mut pending_save: Option<(Instant, String)> = None;
            let mut bgra_scratch = Vec::new();
            let mut rgb_scratch = Vec::new();

            while !stop.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let cfg = config.lock().unwrap().clone();
                let fps = cfg.fps.clamp(5, 30);
                let max_frames = (cfg.buffer_seconds.clamp(5, 60) * fps) as usize;

                let hotkey_down = is_key_down(cfg.hotkey_vk);
                let peak = *mic_peak.lock().unwrap();
                let buffered = ring.lock().unwrap().len();

                let voice_reason = if last_auto_clip.elapsed()
                    >= Duration::from_secs(u64::from(cfg.trigger_cooldown_secs.max(3)))
                    && buffered >= 5
                {
                    pending_reason.lock().unwrap().take()
                } else {
                    *pending_reason.lock().unwrap() = None;
                    None
                };

                let sound_triggered = should_trigger_auto_clip(
                    cfg.sound_trigger_enabled,
                    peak,
                    cfg.sound_trigger_threshold,
                    cfg.periodic_auto_clip_secs,
                    last_auto_clip.elapsed(),
                    cfg.trigger_cooldown_secs,
                    buffered,
                );

                let cooldown_ok = last_auto_clip.elapsed()
                    >= Duration::from_secs(u64::from(cfg.trigger_cooldown_secs.max(3)));
                let app_audio_reason = if cooldown_ok && buffered >= 5 {
                    if cfg.system_audio_enabled {
                        let sys_peak = poll_system_peak();
                        if sys_peak >= cfg.system_audio_threshold {
                            Some(format!("Sistem sesi ({:.0}%)", sys_peak * 100.0))
                        } else if !cfg.app_audio_rules.is_empty() {
                            let apps = poll_active_audio_apps();
                            check_app_rules(&apps, &cfg.app_audio_rules)
                        } else {
                            None
                        }
                    } else if !cfg.app_audio_rules.is_empty() {
                        let apps = poll_active_audio_apps();
                        check_app_rules(&apps, &cfg.app_audio_rules)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let auto_reason = voice_reason.or(app_audio_reason).or_else(|| {
                    if sound_triggered {
                        Some("Ses / Periyodik tetikleyici".to_string())
                    } else {
                        None
                    }
                });

                let reason = if hotkey_down && !prev_hotkey {
                    Some(format!("Kisayol ({})", hotkey_label(cfg.hotkey_vk)))
                } else {
                    auto_reason
                };

                if let Some(save_reason) = reason {
                    if cfg.post_trigger_delay_secs <= 0.0 {
                        if let Err(err) = save_buffer_to_avi(
                            &ring,
                            &audio_ring,
                            audio_sr.load(Ordering::Relaxed) as u32,
                            &sys_ring,
                            sys_sr.load(Ordering::Relaxed) as u32,
                            &cfg,
                            &saved,
                            save_reason.clone(),
                        ) {
                            *last_error.lock().unwrap() = Some(err.to_string());
                        } else {
                            last_auto_clip = Instant::now();
                            *last_reason.lock().unwrap() = Some(save_reason);
                        }
                    } else if pending_save.is_none() {
                        last_auto_clip = Instant::now();
                        let due =
                            Instant::now() + Duration::from_secs_f32(cfg.post_trigger_delay_secs);
                        *last_reason.lock().unwrap() =
                            Some(format!("{save_reason} ({:.0}sn bekleniyor...)", cfg.post_trigger_delay_secs));
                        pending_save = Some((due, save_reason));
                    }
                }
                if let Some((due, _)) = pending_save.as_ref() {
                    if Instant::now() >= *due {
                        let (_, save_reason) = pending_save.take().unwrap();
                        if let Err(err) = save_buffer_to_avi(
                            &ring,
                            &audio_ring,
                            audio_sr.load(Ordering::Relaxed) as u32,
                            &sys_ring,
                            sys_sr.load(Ordering::Relaxed) as u32,
                            &cfg,
                            &saved,
                            save_reason.clone(),
                        ) {
                            *last_error.lock().unwrap() = Some(err.to_string());
                        } else {
                            last_auto_clip = Instant::now();
                            *last_reason.lock().unwrap() = Some(save_reason);
                        }
                    }
                }
                prev_hotkey = hotkey_down;

                match capture_primary_screen_jpeg(
                    cfg.scale_percent,
                    cfg.jpeg_quality,
                    &mut bgra_scratch,
                    &mut rgb_scratch,
                ) {
                    Ok(frame) => {
                        let mut guard = ring.lock().unwrap();
                        while guard.len() >= max_frames {
                            guard.pop_front();
                        }
                        guard.push_back(frame);
                    }
                    Err(err) => {
                        *last_error.lock().unwrap() = Some(err.to_string());
                    }
                }

                let frame_budget = Duration::from_secs_f64(1.0 / f64::from(fps));
                let elapsed = tick_start.elapsed();
                if elapsed < frame_budget {
                    thread::sleep(frame_budget - elapsed);
                }
            }
            buffering.store(false, Ordering::Relaxed);
        }));
    }

    pub fn stop_buffering(&mut self) {
        self.stop_signal.store(true, Ordering::Relaxed);
        self.buffering.store(false, Ordering::Relaxed);
        self.mic_stream = None;
        if let Some(handle) = self.loopback_worker.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    pub fn save_instant_replay_with_reason(&self, reason: &str) -> Result<SavedClipInfo> {
        let cfg = self.config.lock().unwrap().clone();
        let sr = self.audio_sample_rate.load(Ordering::Relaxed) as u32;
        let sys_sr = self.sys_audio_sample_rate.load(Ordering::Relaxed) as u32;
        let info = save_buffer_to_avi(
            &self.ring_buffer,
            &self.audio_ring,
            sr,
            &self.sys_audio_ring,
            sys_sr,
            &cfg,
            &self.saved_clips,
            reason.to_string(),
        )?;
        *self.last_trigger_reason.lock().unwrap() = Some(reason.to_string());
        Ok(info)
    }

    fn start_audio_ring_stream(&mut self) {
        let host = cpal::default_host();
        let Some(dev) = host.default_input_device() else {
            return;
        };
        let Ok(supported) = dev.default_input_config() else {
            return;
        };
        let sr = supported.sample_rate();
        let ch = supported.channels().min(2);
        self.audio_sample_rate
            .store(u64::from(sr), Ordering::Relaxed);

        let stream_cfg = StreamConfig {
            channels: ch,
            sample_rate: sr,
            buffer_size: cpal::BufferSize::Default,
        };
        let cfg_ref = Arc::clone(&self.config);
        let audio_ring = Arc::clone(&self.audio_ring);
        let mic_peak = Arc::clone(&self.mic_peak);
        let pending_reason = Arc::clone(&self.pending_trigger_reason);
        let buffering = Arc::clone(&self.buffering);

        let initial_cfg = cfg_ref.lock().unwrap().clone();
        let laughter_det = Arc::new(Mutex::new(LaughterDetector::new(
            sr as f32,
            initial_cfg.laughter_threshold,
        )));
        let keyword_spotter = Arc::new(Mutex::new(KeywordSpotter::new(
            sr as f32,
            initial_cfg.keywords,
        )));
        let last_kw_count = Arc::new(Mutex::new(0usize));

        if let Ok(stream) = dev.build_input_stream(
            stream_cfg,
            move |data: &[f32], _| {
                if !buffering.load(Ordering::Relaxed) {
                    *mic_peak.lock().unwrap() = 0.0;
                    return;
                }
                let cfg = cfg_ref.lock().unwrap().clone();
                let max_samples = (cfg.buffer_seconds.clamp(5, 60) as usize) * (sr as usize);

                let mut mono_chunk = Vec::with_capacity(data.len() / (ch.max(1) as usize) + 1);
                let mut peak = 0.0_f32;
                {
                    let mut ring = audio_ring.lock().unwrap();
                    for frame in data.chunks(ch as usize) {
                        let mono = frame.iter().copied().sum::<f32>() / (frame.len() as f32);
                        peak = peak.max(mono.abs());
                        mono_chunk.push(mono);
                        if cfg.record_mic_audio {
                            let s = (mono.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                            while ring.len() >= max_samples {
                                ring.pop_front();
                            }
                            ring.push_back(s);
                        }
                    }
                }
                *mic_peak.lock().unwrap() = peak;

                if cfg.laughter_trigger_enabled {
                    let mut ld = laughter_det.lock().unwrap();
                    ld.set_threshold(cfg.laughter_threshold);
                    if ld.process_samples(&mono_chunk) {
                        *pending_reason.lock().unwrap() = Some("Kahkaha algilandi".to_string());
                    }
                }

                if cfg.keyword_trigger_enabled {
                    let mut ks = keyword_spotter.lock().unwrap();
                    let mut kw_c = last_kw_count.lock().unwrap();
                    if *kw_c != cfg.keywords.len() {
                        ks.set_templates(cfg.keywords.clone());
                        *kw_c = cfg.keywords.len();
                    }
                    if let Some(word) = ks.process_samples(&mono_chunk, cfg.keyword_max_distance) {
                        *pending_reason.lock().unwrap() = Some(format!("Kelime: '{word}'"));
                    }
                }
            },
            |_| {},
            None,
        ) {
            if stream.play().is_ok() {
                self.mic_stream = Some(stream);
            }
        }
    }
}

impl Drop for ClipRecorderEngine {
    fn drop(&mut self) {
        self.stop_buffering();
    }
}

fn sanitize_folder_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_underscore = false;
    for ch in cleaned.chars() {
        if ch == '_' {
            if !prev_underscore && !out.is_empty() {
                out.push('_');
            }
            prev_underscore = true;
        } else {
            out.push(ch);
            prev_underscore = false;
        }
    }
    let trimmed = out.trim_matches('_').chars().take(48).collect::<String>();
    if trimmed.is_empty() {
        "Genel".to_string()
    } else {
        trimmed
    }
}

fn save_buffer_to_avi(
    ring: &Arc<Mutex<VecDeque<CapturedFrame>>>,
    audio_ring: &Arc<Mutex<VecDeque<i16>>>,
    mic_sample_rate: u32,
    sys_audio_ring: &Arc<Mutex<VecDeque<i16>>>,
    sys_sample_rate: u32,
    cfg: &ClipRecorderConfig,
    saved: &Arc<Mutex<Vec<SavedClipInfo>>>,
    reason: String,
) -> Result<SavedClipInfo> {
    let frames: Vec<CapturedFrame> = ring.lock().unwrap().iter().cloned().collect();
    if frames.is_empty() {
        bail!("Klip bellegi bos — once buffer'i baslat.");
    }

    let now = Local::now();
    let date_time = now.format("%Y-%m-%d_%H-%M-%S").to_string();
    let reason_dir = sanitize_folder_name(&reason);
    let target_dir = cfg.output_dir.join(format!("{date_time}_{reason_dir}"));
    std::fs::create_dir_all(&target_dir)?;

    let timestamp = now.format("%Y%m%d_%H%M%S").to_string();
    let game_title = foreground_window_tag();
    let safe_tag: String = game_title
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(20)
        .collect();
    let prefix = if safe_tag.is_empty() {
        "clip".to_string()
    } else {
        format!("clip_{safe_tag}")
    };
    let path = target_dir.join(format!("{prefix}_{timestamp}.avi"));
    let frame_count = frames.len();
    let width = frames[0].width;
    let height = frames[0].height;
    let video_elapsed = if frame_count >= 2 {
        frames[frame_count - 1]
            .captured_at
            .duration_since(frames[0].captured_at)
            .as_secs_f64()
    } else {
        0.0
    };
    let fps = if frame_count >= 2 && video_elapsed > 0.2 {
        (((frame_count - 1) as f64) / video_elapsed)
            .round()
            .clamp(1.0, 60.0) as u32
    } else {
        cfg.fps.clamp(5, 30)
    };

    let payloads: Vec<&[u8]> = frames.iter().map(|f| f.jpeg_bytes.as_slice()).collect();
    write_mjpeg_avi(&path, width, height, fps, &payloads)?;

    let trim_tail = |samples: Vec<i16>, sr: u32| -> Vec<i16> {
        if video_elapsed > 0.2 {
            let max_s = (video_elapsed * f64::from(sr.max(8000))).round() as usize;
            if samples.len() > max_s {
                samples[samples.len() - max_s..].to_vec()
            } else {
                samples
            }
        } else {
            samples
        }
    };

    let mic_samples: Vec<i16> = if cfg.record_mic_audio {
        trim_tail(
            audio_ring.lock().unwrap().iter().copied().collect(),
            mic_sample_rate,
        )
    } else {
        Vec::new()
    };
    let sys_samples: Vec<i16> = if cfg.record_system_audio {
        trim_tail(
            sys_audio_ring.lock().unwrap().iter().copied().collect(),
            sys_sample_rate,
        )
    } else {
        Vec::new()
    };

    let (audio_samples, out_sr) = match (!mic_samples.is_empty(), !sys_samples.is_empty()) {
        (true, true) => {
            let target_sr = mic_sample_rate.max(8000);
            let resampled_sys = if sys_sample_rate.max(8000) == target_sr {
                sys_samples
            } else {
                let ratio = f64::from(sys_sample_rate.max(8000)) / f64::from(target_sr);
                let out_len = ((sys_samples.len() as f64) / ratio).round() as usize;
                (0..out_len)
                    .map(|i| {
                        let idx = ((i as f64) * ratio).floor() as usize;
                        sys_samples.get(idx).copied().unwrap_or(0)
                    })
                    .collect()
            };
            let len = mic_samples.len().max(resampled_sys.len());
            let mic_offset = len - mic_samples.len();
            let sys_offset = len - resampled_sys.len();
            let mixed: Vec<i16> = (0..len)
                .map(|i| {
                    let m = if i >= mic_offset {
                        i32::from(mic_samples[i - mic_offset])
                    } else {
                        0
                    };
                    let s = if i >= sys_offset {
                        i32::from(resampled_sys[i - sys_offset])
                    } else {
                        0
                    };
                    (m + s).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
                })
                .collect();
            (mixed, target_sr)
        }
        (true, false) => (mic_samples, mic_sample_rate.max(8000)),
        (false, true) => (sys_samples, sys_sample_rate.max(8000)),
        (false, false) => (Vec::new(), 48_000),
    };

    let audio_path = if !audio_samples.is_empty() {
        let wav_path = target_dir.join(format!("clip_{timestamp}.wav"));
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: out_sr,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec)?;
        for s in audio_samples {
            writer.write_sample(s)?;
        }
        writer.finalize()?;
        Some(wav_path)
    } else {
        None
    };

    // Mux video + mic audio into a single playable 16:9 .mp4 when ffmpeg is available
    let mp4_path = target_dir.join(format!("{prefix}_{timestamp}.mp4"));
    let final_path = if mux_to_mp4(&path, audio_path.as_deref(), &mp4_path) {
        let _ = std::fs::remove_file(&path);
        mp4_path
    } else {
        path
    };

    let size_bytes = std::fs::metadata(&final_path)?.len();
    let info = SavedClipInfo {
        path: final_path,
        audio_path,
        game_title,
        frames: frame_count,
        size_bytes,
        created_at: now.format("%H:%M:%S").to_string(),
        reason,
    };
    saved.lock().unwrap().insert(0, info.clone());
    Ok(info)
}

fn mux_to_mp4(avi_path: &Path, audio_path: Option<&Path>, out_mp4: &Path) -> bool {
    let mut cmd = std::process::Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(["-y", "-v", "error", "-i"]).arg(avi_path);
    let has_audio = audio_path.is_some_and(Path::is_file);
    if let Some(ap) = audio_path.filter(|p| p.is_file()) {
        cmd.arg("-i").arg(ap);
    }
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-pix_fmt",
        "yuv420p",
    ]);
    if has_audio {
        cmd.args(["-c:a", "aac", "-b:a", "128k", "-shortest"]);
    }
    cmd.args(["-movflags", "+faststart"]).arg(out_mp4);
    cmd.status().is_ok_and(|s| s.success()) && out_mp4.is_file()
}

#[cfg(windows)]
pub fn is_key_down(vk: u16) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
    (state as u16 & 0x8000) != 0
}

#[cfg(not(windows))]
pub fn is_key_down(_vk: u16) -> bool {
    false
}

#[cfg(windows)]
pub fn foreground_window_tag() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return "Desktop".to_string();
        }
        let mut buf = [0u16; 128];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len <= 0 {
            return "Desktop".to_string();
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        let trimmed = title.trim();
        if trimmed.is_empty() {
            "Desktop".to_string()
        } else {
            trimmed.chars().take(28).collect()
        }
    }
}

#[cfg(not(windows))]
pub fn foreground_window_tag() -> String {
    "Desktop".to_string()
}

#[cfg(windows)]
fn capture_primary_screen_jpeg(
    scale_percent: u8,
    quality: u8,
    bgra_scratch: &mut Vec<u8>,
    rgb_scratch: &mut Vec<u8>,
) -> Result<CapturedFrame> {
    use windows::Win32::Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    unsafe {
        let width = GetSystemMetrics(SM_CXSCREEN);
        let height = GetSystemMetrics(SM_CYSCREEN);
        if width <= 0 || height <= 0 {
            bail!("invalid screen dimensions");
        }

        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            bail!("GetDC failed");
        }
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
        let old_obj = SelectObject(hdc_mem, hbm.into());

        let blt_ok = BitBlt(hdc_mem, 0, 0, width, height, Some(hdc_screen), 0, 0, SRCCOPY);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let needed = (width as usize) * (height as usize) * 4;
        bgra_scratch.resize(needed, 0);
        let lines = GetDIBits(
            hdc_mem,
            hbm,
            0,
            height as u32,
            Some(bgra_scratch.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old_obj);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);

        if blt_ok.is_err() || lines == 0 {
            bail!("screen BitBlt/GetDIBits failed");
        }

        let scale = f32::from(scale_percent.clamp(25, 100)) / 100.0;
        let out_w = ((width as f32 * scale).round() as u32).max(160);
        let out_h = ((height as f32 * scale).round() as u32).max(90);

        rgb_scratch.resize((out_w as usize) * (out_h as usize) * 3, 0);
        let src_w = width as usize;
        let src_h = height as usize;
        let dst_w = out_w as usize;
        let dst_h = out_h as usize;

        for oy in 0..dst_h {
            let sy = (oy * src_h) / dst_h;
            let row_src = sy * src_w;
            let row_dst = oy * dst_w;
            for ox in 0..dst_w {
                let sx = (ox * src_w) / dst_w;
                let si = (row_src + sx) * 4;
                let di = (row_dst + ox) * 3;
                rgb_scratch[di] = bgra_scratch[si + 2];
                rgb_scratch[di + 1] = bgra_scratch[si + 1];
                rgb_scratch[di + 2] = bgra_scratch[si];
            }
        }

        let mut jpeg_bytes = Vec::with_capacity(48 * 1024);
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, quality.clamp(30, 95));
        encoder.encode(rgb_scratch, out_w, out_h, ColorType::Rgb8.into())?;

        Ok(CapturedFrame {
            width: out_w,
            height: out_h,
            jpeg_bytes,
            captured_at: Instant::now(),
        })
    }
}

#[cfg(not(windows))]
fn capture_primary_screen_jpeg(
    _scale_percent: u8,
    _quality: u8,
    _bgra_scratch: &mut Vec<u8>,
    _rgb_scratch: &mut Vec<u8>,
) -> Result<CapturedFrame> {
    bail!("screen capture requires Windows GDI")
}

pub fn write_mjpeg_avi(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    jpeg_frames: &[&[u8]],
) -> Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);

    let frame_count = jpeg_frames.len() as u32;
    let usec_per_frame = 1_000_000u32 / fps.max(1);

    let mut movi_payload_size: u32 = 4;
    for frame in jpeg_frames {
        let padded = (frame.len() + (frame.len() & 1)) as u32;
        movi_payload_size += 8 + padded;
    }

    let idx1_size = frame_count * 16;
    let hdrl_size: u32 = 4 + (8 + 56) + (4 + 8 + 56 + 8 + 40);
    let riff_size: u32 = 4 + (8 + hdrl_size) + (8 + movi_payload_size) + (8 + idx1_size);

    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
    w.write_all(b"AVI ")?;

    w.write_all(b"LIST")?;
    w.write_all(&hdrl_size.to_le_bytes())?;
    w.write_all(b"hdrl")?;

    w.write_all(b"avih")?;
    w.write_all(&56u32.to_le_bytes())?;
    w.write_all(&usec_per_frame.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0x10u32.to_le_bytes())?;
    w.write_all(&frame_count.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&1u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    w.write_all(&[0u8; 16])?;

    let strl_size: u32 = 4 + (8 + 56) + (8 + 40);
    w.write_all(b"LIST")?;
    w.write_all(&strl_size.to_le_bytes())?;
    w.write_all(b"strl")?;

    w.write_all(b"strh")?;
    w.write_all(&56u32.to_le_bytes())?;
    w.write_all(b"vids")?;
    w.write_all(b"MJPG")?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&1u32.to_le_bytes())?;
    w.write_all(&fps.max(1).to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&frame_count.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&0u16.to_le_bytes())?;
    w.write_all(&(width as u16).to_le_bytes())?;
    w.write_all(&(height as u16).to_le_bytes())?;

    w.write_all(b"strf")?;
    w.write_all(&40u32.to_le_bytes())?;
    w.write_all(&40u32.to_le_bytes())?;
    w.write_all(&(width as i32).to_le_bytes())?;
    w.write_all(&(height as i32).to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;
    w.write_all(&24u16.to_le_bytes())?;
    w.write_all(b"MJPG")?;
    w.write_all(&(width * height * 3).to_le_bytes())?;
    w.write_all(&[0u8; 16])?;

    w.write_all(b"LIST")?;
    w.write_all(&movi_payload_size.to_le_bytes())?;
    w.write_all(b"movi")?;

    let mut offsets = Vec::with_capacity(jpeg_frames.len());
    let mut current_offset: u32 = 4;
    for frame in jpeg_frames {
        let len = frame.len() as u32;
        offsets.push((current_offset, len));
        w.write_all(b"00dc")?;
        w.write_all(&len.to_le_bytes())?;
        w.write_all(frame)?;
        if frame.len() % 2 == 1 {
            w.write_all(&[0])?;
        }
        current_offset += 8 + len + (len & 1);
    }

    w.write_all(b"idx1")?;
    w.write_all(&idx1_size.to_le_bytes())?;
    for (offset, len) in offsets {
        w.write_all(b"00dc")?;
        w.write_all(&0x10u32.to_le_bytes())?;
        w.write_all(&offset.to_le_bytes())?;
        w.write_all(&len.to_le_bytes())?;
    }

    w.flush()?;
    Ok(())
}

pub fn should_trigger_auto_clip(
    sound_enabled: bool,
    mic_peak: f32,
    threshold: f32,
    periodic_secs: u32,
    elapsed_since_last: Duration,
    cooldown_secs: u32,
    buffered_frames: usize,
) -> bool {
    if buffered_frames < 5 {
        return false;
    }
    let cooldown_ok = elapsed_since_last >= Duration::from_secs(u64::from(cooldown_secs.max(3)));
    let sound_hit = sound_enabled && cooldown_ok && mic_peak >= threshold;
    let periodic_hit =
        periodic_secs > 0 && elapsed_since_last >= Duration::from_secs(u64::from(periodic_secs));
    sound_hit || periodic_hit
}
