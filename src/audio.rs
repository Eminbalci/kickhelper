use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};

pub fn list_output_devices() -> Result<Vec<(usize, String)>> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    for (idx, dev) in host.output_devices()?.enumerate() {
        let name = dev.to_string();
        out.push((idx, name));
    }
    Ok(out)
}

pub struct AudioPlayer {
    _stream: Stream,
    buffer: Arc<Mutex<VecDeque<f32>>>,
    device_rate: u32,
}

impl AudioPlayer {
    pub fn open(device_selector: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = if let Some(sel) = device_selector {
            let trimmed = sel.trim();
            if let Ok(target_idx) = trimmed.parse::<usize>() {
                host.output_devices()?
                    .nth(target_idx)
                    .with_context(|| format!("audio output device index {target_idx} not found"))?
            } else {
                let needle = trimmed.to_lowercase();
                let mut matched = None;
                for dev in host.output_devices()? {
                    let name = dev.to_string();
                    if name.to_lowercase().contains(&needle) {
                        matched = Some(dev);
                        break;
                    }
                }
                matched.with_context(|| format!("audio output device matching '{trimmed}' not found"))?
            }
        } else {
            host.default_output_device()
                .context("no default audio output device found")?
        };

        let supported = device
            .default_output_config()
            .context("failed to query default output config")?;
        let device_rate = supported.sample_rate();
        let channels = supported.channels() as usize;
        let config: StreamConfig = supported.into();

        let buffer: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::new()));
        let cb_buf = Arc::clone(&buffer);

        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    let mut q = cb_buf.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let sample = q.pop_front().unwrap_or(0.0);
                        for ch in frame.iter_mut() {
                            *ch = sample;
                        }
                    }
                },
                |err| tracing::error!("Audio output stream error: {err}"),
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    let mut q = cb_buf.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let sample = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                        let val = (sample * i16::MAX as f32) as i16;
                        for ch in frame.iter_mut() {
                            *ch = val;
                        }
                    }
                },
                |err| tracing::error!("Audio output stream error: {err}"),
                None,
            )?,
            other => bail!("unsupported output sample format: {other:?}"),
        };

        stream.play().context("failed to start audio output stream")?;

        Ok(Self {
            _stream: stream,
            buffer,
            device_rate,
        })
    }

    pub fn push_mono(&self, samples: &[f32], src_rate: u32) {
        let mut q = self.buffer.lock().unwrap();
        if src_rate == self.device_rate {
            q.extend(samples.iter().copied());
        } else {
            let ratio = src_rate as f64 / self.device_rate as f64;
            let out_len = ((samples.len() as f64) / ratio).round() as usize;
            for i in 0..out_len {
                let pos = i as f64 * ratio;
                let idx = pos.floor() as usize;
                let frac = (pos - idx as f64) as f32;
                let s0 = samples.get(idx).copied().unwrap_or(0.0);
                let s1 = samples.get(idx + 1).copied().unwrap_or(s0);
                q.push_back(s0 + (s1 - s0) * frac);
            }
        }
    }

    pub fn clear(&self) {
        self.buffer.lock().unwrap().clear();
    }

    /// Waits until the audio callback drains the buffer, returning `true` if the output stream stalled
    /// (so callers can reopen the device instead of deadlocking the TTS worker thread).
    pub fn wait_until_drained(&self, cancel: &AtomicBool) -> bool {
        let started = Instant::now();
        let mut last_progress = started;
        let mut last_len = self.buffer.lock().unwrap().len();
        loop {
            if cancel.load(Ordering::Relaxed) {
                self.clear();
                return false;
            }
            let cur_len = self.buffer.lock().unwrap().len();
            if cur_len == 0 {
                return false;
            }
            if cur_len < last_len {
                last_len = cur_len;
                last_progress = Instant::now();
            } else if last_progress.elapsed() >= Duration::from_millis(600)
                || started.elapsed() >= Duration::from_secs(30)
            {
                tracing::warn!("Audio output stream stalled with {cur_len} samples remaining; resetting device.");
                self.clear();
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Plays a `.wav` (native via `hound`) or `.mp3`/`.ogg`/`.flac`/`.m4a`/`.opus`
/// (decoded via `ffmpeg`) sound effect on a background thread with volume gain and stop flag.
pub fn play_audio_async(
    path: std::path::PathBuf,
    device_selector: Option<String>,
    volume: f32,
    cancel: std::sync::Arc<AtomicBool>,
) {
    cancel.store(false, Ordering::Relaxed);
    std::thread::spawn(move || {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();

        let (mut mono, src_rate) = if ext == "wav" {
            let Ok(mut reader) = hound::WavReader::open(&path) else {
                return;
            };
            let spec = reader.spec();
            let src_rate = spec.sample_rate;
            let channels = spec.channels.max(1) as usize;
            let raw_samples: Vec<f32> = match spec.sample_format {
                hound::SampleFormat::Int => {
                    let max_val = (1i64 << (spec.bits_per_sample.saturating_sub(1).max(1))) as f32;
                    reader
                        .samples::<i32>()
                        .filter_map(Result::ok)
                        .map(|s| s as f32 / max_val)
                        .collect()
                }
                hound::SampleFormat::Float => {
                    reader.samples::<f32>().filter_map(Result::ok).collect()
                }
            };
            let mono: Vec<f32> = raw_samples
                .chunks(channels)
                .map(|frame| frame.iter().copied().sum::<f32>() / (frame.len() as f32))
                .collect();
            (mono, src_rate)
        } else {
            let mut cmd = std::process::Command::new("ffmpeg");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let Ok(output) = cmd
                .args(["-v", "error", "-i"])
                .arg(&path)
                .args(["-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1"])
                .output()
            else {
                return;
            };
            if !output.status.success() || output.stdout.is_empty() {
                return;
            }
            let mono: Vec<f32> = output
                .stdout
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            (mono, 48_000u32)
        };

        if mono.is_empty() || cancel.load(Ordering::Relaxed) {
            return;
        }
        let gain = volume.clamp(0.0, 2.0);
        for s in &mut mono {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
        let Ok(player) = AudioPlayer::open(device_selector.as_deref()) else {
            return;
        };
        player.push_mono(&mono, src_rate);
        player.wait_until_drained(&cancel);
    });
}
