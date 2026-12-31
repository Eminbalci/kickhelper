use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;

pub const DEFAULT_PUSHER_URL: &str =
    "wss://ws-us2.pusher.com/app/34bf7a0ff419a2a775b9?protocol=7&client=js&version=8.4.0-rc2&flash=false";

#[derive(Debug, Clone, Parser)]
#[command(
    name = "kick-ema-tts",
    about = "Read Kick live chat aloud using EMA Lightning Turkish TTS (ONNX) in Rust"
)]
pub struct AppConfig {
    /// Kick channel slug (e.g. from https://kick.com/<channel>)
    #[arg(long, env = "KICK_CHANNEL", default_value = "")]
    pub channel: String,

    /// Manual Kick chatroom ID (skips Kick v2 API lookup if Cloudflare blocks)
    #[arg(long, env = "KICK_CHATROOM_ID")]
    pub chatroom_id: Option<u64>,

    /// Kick Pusher WebSocket URL
    #[arg(long, env = "KICK_WS_URL", default_value = DEFAULT_PUSHER_URL)]
    pub ws_url: String,

    /// Directory containing meta.json, text.onnx, sound.onnx, decoder.onnx
    #[arg(long, env = "EMA_MODEL_DIR", default_value = "models")]
    pub model_dir: PathBuf,

    /// Use fp16 sound.onnx variant if present (smaller download)
    #[arg(long, env = "EMA_FP16", default_value_t = false)]
    pub fp16: bool,

    /// Speech speed between 0.25 and 4.0
    #[arg(long, env = "TTS_SPEED", default_value_t = 1.0)]
    pub speed: f32,

    /// Output audio device index or name substring (for VB-Cable / OBS)
    #[arg(long, env = "TTS_AUDIO_DEVICE")]
    pub device: Option<String>,

    /// Do not speak sender username before each message
    #[arg(long, env = "TTS_NO_USERNAME", default_value_t = false)]
    pub no_username: bool,

    /// Maximum spoken characters per chat message
    #[arg(long, env = "TTS_MAX_CHARS", default_value_t = 240)]
    pub max_chars: usize,

    /// Maximum queued TTS messages before dropping new ones
    #[arg(long, env = "TTS_MAX_QUEUE_SIZE", default_value_t = 25)]
    pub max_queue_size: usize,

    /// Delay in seconds before speaking a message (cancels if deleted in chat)
    #[arg(long, env = "TTS_DELAY_SECONDS", default_value_t = 3.0)]
    pub delay_seconds: f64,

    /// Per-user cooldown in seconds (0 = read all consecutive messages)
    #[arg(long, env = "TTS_USER_COOLDOWN_SECONDS", default_value_t = 0.0)]
    pub user_cooldown_seconds: f64,

    /// Comma-separated lowercase usernames to ignore
    #[arg(long, env = "TTS_IGNORED_USERS", default_value = "botrix,kickbot")]
    pub ignored_users: String,

    /// Comma-separated command prefixes to ignore
    #[arg(long, env = "TTS_IGNORE_PREFIXES", default_value = "!,/")]
    pub ignore_prefixes: String,

    /// Skip command for broadcasters and moderators
    #[arg(long, env = "TTS_SKIP_COMMAND", default_value = "!skip")]
    pub skip_command: String,

    /// List available audio output devices and exit
    #[arg(long, default_value_t = false)]
    pub list_devices: bool,

    /// Synthesize and play a test Turkish sentence without connecting to Kick
    #[arg(long)]
    pub test_text: Option<String>,

    /// Run headless CLI mode without opening the native desktop window
    #[arg(long, default_value_t = false)]
    pub headless: bool,
}

impl AppConfig {
    pub fn validate(&self) -> Result<()> {
        if !(0.25..=4.0).contains(&self.speed) {
            bail!("speed must be between 0.25 and 4.0, got {}", self.speed);
        }
        if self.max_chars == 0 {
            bail!("max_chars must be >= 1");
        }
        if self.max_queue_size == 0 {
            bail!("max_queue_size must be >= 1");
        }
        if self.user_cooldown_seconds < 0.0 {
            bail!("user_cooldown_seconds must be >= 0");
        }
        if self.delay_seconds < 0.0 {
            bail!("delay_seconds must be >= 0");
        }
        Ok(())
    }

    pub fn normalized_channel(&self) -> String {
        self.channel
            .trim()
            .trim_start_matches('@')
            .to_lowercase()
    }

    pub fn ignored_users_set(&self) -> HashSet<String> {
        self.ignored_users
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn ignore_prefixes_vec(&self) -> Vec<String> {
        self.ignore_prefixes
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn skip_command_normalized(&self) -> Option<String> {
        let cmd = self.skip_command.trim().to_lowercase();
        if cmd.is_empty() { None } else { Some(cmd) }
    }
}
