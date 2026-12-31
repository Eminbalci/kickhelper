use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Configuration for Turkish speech-to-text (used by voice commands and clip subtitles).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    /// OpenAI/Groq-compatible `/audio/transcriptions` endpoint URL.
    pub api_url: String,
    /// Bearer API key for the transcription endpoint.
    pub api_key: String,
    /// Model name (e.g. `whisper-large-v3-turbo` or `whisper-1`).
    pub model: String,
    /// Optional local `whisper-cli` executable path (preferred when both bin & model are set).
    pub local_bin: String,
    /// Optional local GGML Whisper model path (`.bin`).
    pub local_model: String,
    /// Push-to-talk virtual key code (default F7 = 0x76).
    pub ptt_vk: u16,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.groq.com/openai/v1/audio/transcriptions".to_string(),
            api_key: String::new(),
            model: "whisper-large-v3-turbo".to_string(),
            local_bin: String::new(),
            local_model: String::new(),
            ptt_vk: 0x76, // F7
        }
    }
}

impl SttConfig {
    pub fn is_configured(&self) -> bool {
        (!self.local_bin.trim().is_empty() && !self.local_model.trim().is_empty())
            || (!self.api_url.trim().is_empty() && !self.api_key.trim().is_empty())
    }
}

/// Records mono 16 kHz PCM samples from the default microphone until `stop` becomes true or `max_secs` elapses.
pub fn record_mic_wav(stop: Arc<AtomicBool>, max_secs: f32) -> Result<PathBuf> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("Varsayilan mikrofon bulunamadi")?;
    let supported = device
        .default_input_config()
        .context("Mikrofon yapilandirmasi alinamadi")?;
    let in_rate = supported.sample_rate();
    let channels = supported.channels() as usize;

    let samples = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
    let s_ref = Arc::clone(&samples);

    let stream = device.build_input_stream(
        supported.into(),
        move |data: &[f32], _| {
            let mut guard = s_ref.lock().unwrap();
            for chunk in data.chunks(channels.max(1)) {
                let avg = chunk.iter().copied().sum::<f32>() / chunk.len().max(1) as f32;
                guard.push(avg);
            }
        },
        |err| tracing::warn!("STT mic error: {err}"),
        None,
    )?;
    stream.play()?;

    let start = std::time::Instant::now();
    let limit = Duration::from_secs_f32(max_secs.clamp(0.5, 20.0));
    while start.elapsed() < limit && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(40));
    }
    drop(stream);

    let raw = samples.lock().unwrap().clone();
    if raw.is_empty() {
        bail!("Mikrofondan ses verisi alinamadi.");
    }

    let out_path = std::env::temp_dir().join(format!(
        "kickhelper_stt_{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    ));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: in_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&out_path, spec)?;
    for &s in &raw {
        let pcm = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        writer.write_sample(pcm)?;
    }
    writer.finalize()?;
    Ok(out_path)
}

/// Transcribes an audio/video file to Turkish plain text or SRT.
pub async fn transcribe_file(cfg: &SttConfig, path: &Path, want_srt: bool) -> Result<String> {
    if !cfg.is_configured() {
        bail!("STT yapilandirilmamis: Groq/OpenAI API key veya yerel whisper-cli gir.");
    }

    // Prefer local whisper-cli when both binary & model are configured
    if !cfg.local_bin.trim().is_empty() && !cfg.local_model.trim().is_empty() {
        let mut cmd = Command::new(cfg.local_bin.trim());
        let vocab_prompt = "Oyunu Minecraft yap. Kategoriyi Counter-Strike 2 yap. Başlığı Valorant oynuyoruz yap. Banla, sustur, timeout, banını kaldır, sahneyi sohbet yap. Oyunlar: Minecraft, Valorant, CS2, League of Legends, PEAK, R.E.P.O., Just Chatting.";
        cmd.args(["-m", cfg.local_model.trim(), "-f"])
            .arg(path)
            .args(["-l", "tr", "--no-timestamps", "--prompt", vocab_prompt]);
        if want_srt {
            cmd.arg("-osrt");
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd.output().context("whisper-cli calistirilamadi")?;
        if !out.status.success() {
            bail!(
                "whisper-cli hatasi: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        if want_srt {
            let srt_path = PathBuf::from(format!("{}.srt", path.display()));
            if srt_path.exists() {
                return Ok(std::fs::read_to_string(srt_path)?);
            }
        }
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }

    // OpenAI/Groq-compatible multipart/form-data upload (manual builder, zero extra crates)
    let file_bytes = std::fs::read(path).with_context(|| format!("Dosya okunamadi: {}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.wav");
    let boundary = format!(
        "----KickHelperBoundary{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let mut body = Vec::with_capacity(file_bytes.len() + 1024);
    let push_field = |buf: &mut Vec<u8>, name: &str, val: &str| {
        buf.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n")
                .as_bytes(),
        );
    };
    push_field(&mut body, "model", cfg.model.trim());
    push_field(&mut body, "language", "tr");
    push_field(
        &mut body,
        "prompt",
        "Oyunu Minecraft yap. Kategoriyi Counter-Strike 2 yap. Başlığı Valorant oynuyoruz yap. Banla, sustur, timeout, sahneyi sohbet yap.",
    );
    push_field(
        &mut body,
        "response_format",
        if want_srt { "srt" } else { "json" },
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let resp = client
        .post(cfg.api_url.trim())
        .bearer_auth(cfg.api_key.trim())
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .context("STT API istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("STT API hatasi (HTTP {status}): {text}");
    }
    let text = resp.text().await?;
    if want_srt {
        return Ok(text);
    }
    let json: Value = serde_json::from_str(&text).context("Gecersiz STT JSON yaniti")?;
    Ok(json
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string())
}

/// Extracts audio from a video clip with `ffmpeg`, generates a Turkish `.srt` file next to it, and returns the `.srt` path.
pub async fn generate_clip_srt(cfg: &SttConfig, video_path: &Path) -> Result<PathBuf> {
    let wav_path = std::env::temp_dir().join(format!(
        "kickhelper_clip_stt_{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    ));
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-i"])
        .arg(video_path)
        .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "wav"])
        .arg(&wav_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd.status().context("ffmpeg bulunamadi (altyazi ses cikarma)")?;
    if !status.success() {
        bail!("ffmpeg ses cikarma hatasi.");
    }
    let srt_text = transcribe_file(cfg, &wav_path, true).await;
    let _ = std::fs::remove_file(&wav_path);
    let srt_text = srt_text?;
    let srt_path = video_path.with_extension("srt");
    std::fs::write(&srt_path, srt_text)?;
    Ok(srt_path)
}

/// Burns an `.srt` subtitle file into a video using `ffmpeg` and returns the output path.
pub fn burn_subtitles_into_video(video_path: &Path, srt_path: &Path) -> Result<PathBuf> {
    let stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let out_path = video_path.with_file_name(format!("{stem}_sub.mp4"));
    // ffmpeg subtitles filter requires forward slashes and escaped colons on Windows
    let escaped_srt = srt_path
        .to_string_lossy()
        .replace('\\', "/")
        .replace(':', "\\:");
    let vf = format!(
        "subtitles='{escaped_srt}':force_style='Fontsize=20,PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,BorderStyle=1,Outline=2,Alignment=2,MarginV=40'"
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-i"])
        .arg(video_path)
        .args(["-vf", &vf, "-c:a", "copy"])
        .arg(&out_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().context("ffmpeg hardsub calistirilamadi")?;
    if !out.status.success() {
        bail!(
            "ffmpeg hardsub hatasi: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out_path)
}

#[cfg(test)]
mod tests {
    use super::SttConfig;

    #[test]
    fn detects_when_stt_is_configured() {
        let mut cfg = SttConfig::default();
        assert!(!cfg.is_configured());
        cfg.api_key = "gsk_test".to_string();
        assert!(cfg.is_configured());
        cfg.api_key.clear();
        cfg.local_bin = "whisper-cli.exe".to_string();
        cfg.local_model = "ggml-base.bin".to_string();
        assert!(cfg.is_configured());
    }
}
