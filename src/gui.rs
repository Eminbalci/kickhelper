use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::app_audio::{
    ActiveAudioApp, AppAudioRule, AudioDuckGuard, poll_active_audio_apps, poll_system_peak,
};
use crate::audio::{AudioPlayer, list_output_devices, play_audio_async};
use crate::clip_recorder::{
    ClipRecorderConfig, ClipRecorderEngine, HOTKEY_OPTIONS, hotkey_label, is_key_down,
};
use crate::config::AppConfig;
use crate::ema::{EmaEngine, ensure_models_downloaded};
use crate::features::{
    AlertActionConfig, BannedWordFilter, CustomCommand, FirstTimeGreeter, HypeDetector, MiniGames,
    PollState, StreamReminder, StreamStats,
};
use crate::filter::MessageFilter;
use crate::kick::{KickEvent, fetch_chatroom_id, fetch_followers_count, fetch_is_live, listen_forever};
use crate::kick_bot::{
    ChannelLiveStats, ChannelRewardInfo, OAUTH_REDIRECT_URI, OAuthTokens, create_channel_reward,
    delete_channel_reward, dispatch_command_action, fetch_channel_live_stats, list_channel_rewards,
    parse_broadcaster_id, refresh_kick_token, run_kick_oauth_login, send_kick_chat_message,
};
use crate::obs_ws::{send_obs_request, send_obs_request_with_data};
use crate::overlay::{
    AudioStore, OverlayCounters, OverlayEvent, OverlayGoal, OverlayLatest, OverlayPoll,
    OverlayStyle, WebAction, WebAppState, encode_wav_i16, new_audio_store, push_audio_blob,
    run_overlay_server,
};
use crate::shorts_export::{
    ShortLayout, export_vertical_short, export_vertical_short_with_options, write_clip_sidecar,
};
use crate::stt::{SttConfig, burn_subtitles_into_video, generate_clip_srt};
use crate::voice_commands::{VoiceCommandRule, default_voice_commands, match_voice_command};

// Palette — refined dark studio look with Kick green accents
const BG: Color32 = Color32::from_rgb(10, 12, 14);
const SIDEBAR_BG: Color32 = Color32::from_rgb(15, 18, 21);
const CARD: Color32 = Color32::from_rgb(19, 23, 27);
const INPUT_BG: Color32 = Color32::from_rgb(26, 31, 36);
const HOVER_BG: Color32 = Color32::from_rgb(35, 42, 49);
const BORDER: Color32 = Color32::from_rgb(42, 50, 58);
const BORDER_STRONG: Color32 = Color32::from_rgb(66, 78, 88);
const TEXT: Color32 = Color32::from_rgb(236, 240, 244);
const MUTED: Color32 = Color32::from_rgb(142, 155, 166);
const ACCENT: Color32 = Color32::from_rgb(83, 252, 24);
const ACCENT_DARK: Color32 = Color32::from_rgb(7, 18, 3);
const ACCENT_DIM: Color32 = Color32::from_rgb(22, 44, 16);
const DANGER: Color32 = Color32::from_rgb(255, 86, 98);
const DANGER_DIM: Color32 = Color32::from_rgb(46, 20, 24);
const WARN: Color32 = Color32::from_rgb(255, 184, 56);
const WARN_DIM: Color32 = Color32::from_rgb(42, 33, 16);

#[derive(Clone)]
enum FeedKind {
    Chat,
    Filtered,
    Deleted,
    System,
    Error,
}

#[derive(Clone)]
struct FeedEntry {
    kind: FeedKind,
    user: String,
    text: String,
    tag: &'static str,
}

struct TtsJob {
    text: String,
    speed_mult: f32,
}

#[derive(Clone)]
enum UiMsg {
    ModelStatus(String, bool),
    KickConnected(u64),
    KickDisconnected,
    ConnError(String),
    Speaking(String),
    Idle,
    Feed(FeedEntry),
    ChatClipTrigger { user: String, reason: String },
    PollUpdated(Option<PollState>),
    OverlayStatus(bool, String),
    ExportStatus(String, bool),
    StreamLive(bool),
    FolderPicked { is_soundboard: bool, path: String },
    ToggleMute,
    ObsStatus(String, bool),
    ChatBotStatus(String, bool),
    KickOAuthDone(std::result::Result<OAuthTokens, String>),
    GoalIncrement { kind: String, amount: u32 },
    FollowersFetched(u32),
    LiveStats(ChannelLiveStats),
    RewardsLoaded(Vec<ChannelRewardInfo>),
    SttTranscript(std::result::Result<String, String>),
    SrtStatus(String, bool),
    TriggerPtt,
    ChatMessageId { key: String, id: String },
    WebSettingsChanged,
    WebStateHandle(Arc<Mutex<WebAppState>>),
    WebActionPatch(WebAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct RolePermissions {
    broadcaster: bool,
    moderator: bool,
    vip: bool,
    subscriber: bool,
    follower: bool,
    everyone: bool,
}

impl Default for RolePermissions {
    fn default() -> Self {
        Self {
            broadcaster: true,
            moderator: true,
            vip: true,
            subscriber: true,
            follower: true,
            everyone: true,
        }
    }
}

impl RolePermissions {
    fn allows(&self, msg: &crate::kick::ChatMessage) -> bool {
        if self.everyone {
            return true;
        }
        (msg.is_broadcaster && self.broadcaster)
            || (msg.is_moderator && self.moderator)
            || (msg.is_vip && self.vip)
            || (msg.is_subscriber && self.subscriber)
            || (msg.is_follower && self.follower)
    }
}

fn role_checkboxes(ui: &mut egui::Ui, label: &str, perms: &mut RolePermissions) -> bool {
    let mut changed = false;
    field_label(ui, label);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        changed |= ui.checkbox(&mut perms.broadcaster, "Yayinci").changed();
        changed |= ui.checkbox(&mut perms.moderator, "Mod").changed();
        changed |= ui.checkbox(&mut perms.vip, "VIP/OG").changed();
        changed |= ui.checkbox(&mut perms.subscriber, "Abone").changed();
        changed |= ui.checkbox(&mut perms.follower, "Takipci").changed();
        changed |= ui.checkbox(&mut perms.everyone, "Herkes").changed();
    });
    changed
}

struct LiveSettings {
    speed: f32,
    tts_volume: f32,
    delay_seconds: f64,
    device: Option<String>,
    read_username: bool,
    tts_msg_template: String,
    muted: bool,
    audio_overlay_only: bool,
    vip_speed_mult: f32,
    tts_perms: RolePermissions,
    ducking_enabled: bool,
    ducking_level: f32,
    alerts_enabled: bool,
    follow_alert: AlertActionConfig,
    sub_alert: AlertActionConfig,
    donation_tts_template: String,
    donation_tts_no_msg_template: String,
    donation_sfx_file: String,
    donation_sfx_delay_secs: f32,
    greeter_enabled: bool,
    minigames_enabled: bool,
    poll_separator: String,
    hype_enabled: bool,
    hype_threshold: usize,
    banned_words_csv: String,
    blacklist_users_csv: String,
    custom_commands: Vec<CustomCommand>,
    chat_bot_enabled: bool,
    chat_bot_token: String,
    chat_bot_broadcaster_id: String,
    chat_bot_reply_clips: bool,
    chat_bot_reply_polls: bool,
    soundboard_dir: String,
    soundboard_volume: f32,
    soundboard_cooldown_secs: u32,
    soundboard_delay_secs: f32,
    soundboard_device: Option<usize>,
    soundboard_chat_enabled: bool,
    soundboard_perms: RolePermissions,
    mute_hotkey_vk: u16,
    skip_hotkey_vk: u16,
    ptt_hotkey_vk: u16,
    oauth_client_id: String,
    oauth_client_secret: String,
    oauth_refresh_token: String,
}

enum BackendCmd {
    Connect {
        channel: String,
        chatroom_id: Option<u64>,
    },
    Disconnect,
    Speak(TtsJob),
    Skip,
    StartOverlay(u16),
    StopOverlay,
    OverlayAlert(OverlayEvent),
    ObsSaveReplay { port: u16, password: String },
    ObsStartReplay { port: u16, password: String },
    SendChatMessage {
        token: String,
        broadcaster_id: u64,
        text: String,
    },
    KickOAuthLogin {
        client_id: String,
        client_secret: String,
    },
    ExecuteBotAction {
        token: String,
        broadcaster_id: u64,
        action: String,
    },
    ObsSetScene {
        port: u16,
        password: String,
        scene: String,
    },
    RefreshToken {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
    PollLiveStats {
        token: String,
        broadcaster_id: u64,
    },
    FetchFollowers {
        slug: String,
        token: String,
        broadcaster_id: Option<u64>,
    },
    FetchRewards {
        token: String,
    },
    CreateReward {
        token: String,
        title: String,
        cost: u64,
        prompt: String,
    },
    DeleteReward {
        token: String,
        reward_id: String,
    },
    RunSttMic {
        cfg: SttConfig,
        stop: Arc<AtomicBool>,
        max_secs: f32,
    },
    GenerateSrt {
        cfg: SttConfig,
        video_path: PathBuf,
    },
    SyncCostream {
        enabled: bool,
        channels_csv: String,
        prefix: bool,
    },
}

fn parse_costream_channels(csv: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in csv.split([',', '\n', ';']) {
        let slug = raw.trim().trim_start_matches('@').to_lowercase();
        if slug.is_empty() || out.contains(&slug) {
            continue;
        }
        out.push(slug);
        if out.len() >= 5 {
            break;
        }
    }
    out
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
struct SavedSession {
    channel: String,
    chatroom_id: String,
    // TTS settings
    speed: f32,
    tts_volume: f32,
    delay_seconds: f32,
    audio_device: Option<usize>,
    read_username: bool,
    tts_msg_template: String,
    muted: bool,
    vip_speed_mult: f32,
    tts_perms: RolePermissions,
    ducking_enabled: bool,
    ducking_level: f32,
    alerts_enabled: bool,
    audio_overlay_only: bool,
    costream_enabled: bool,
    costream_channels: String,
    costream_prefix: bool,
    // Clip settings
    clip_output_dir: String,
    clip_delay_secs: f32,
    clip_hotkey_vk: u16,
    clip_buffer_seconds: u32,
    clip_fps: u32,
    clip_scale_percent: u8,
    clip_jpeg_quality: u8,
    clip_record_mic: bool,
    clip_record_system: bool,
    clip_sound_enabled: bool,
    clip_sound_threshold: f32,
    clip_periodic_secs: u32,
    clip_laughter_enabled: bool,
    clip_laughter_threshold: f32,
    clip_keyword_enabled: bool,
    clip_keywords: Vec<crate::voice_triggers::KeywordTemplate>,
    clip_system_audio_enabled: bool,
    clip_system_audio_threshold: f32,
    app_audio_rules: Vec<AppAudioRule>,
    clip_on_chat_command: bool,
    auto_buffer_on_live: bool,
    // Growth settings
    follow_alert: AlertActionConfig,
    sub_alert: AlertActionConfig,
    donation_tts_template: String,
    donation_tts_no_msg_template: String,
    donation_sfx_file: String,
    donation_sfx_delay_secs: f32,
    greeter_enabled: bool,
    minigames_enabled: bool,
    poll_separator: String,
    hype_enabled: bool,
    hype_threshold: u32,
    banned_words: String,
    blacklist_users: String,
    obs_ws_enabled: bool,
    obs_ws_port: u16,
    obs_ws_password: String,
    obs_scene_name: String,
    obs_watch_dir: String,
    obs_auto_shorts: bool,
    reminders: Vec<StreamReminder>,
    stt_cfg: SttConfig,
    minimize_to_tray: bool,
    short_layout: ShortLayout,
    short_title_text: String,
    custom_commands: Vec<CustomCommand>,
    voice_commands: Vec<VoiceCommandRule>,
    chat_bot_enabled: bool,
    chat_bot_token: String,
    chat_bot_refresh_token: String,
    chat_bot_client_id: String,
    chat_bot_client_secret: String,
    chat_bot_broadcaster_id: String,
    chat_bot_reply_clips: bool,
    chat_bot_reply_polls: bool,
    goal_enabled: bool,
    goal_title: String,
    goal_mode: String,
    goal_current: u32,
    goal_target: u32,
    soundboard_dir: String,
    soundboard_volume: f32,
    soundboard_cooldown_secs: u32,
    soundboard_delay_secs: f32,
    soundboard_device: Option<usize>,
    soundboard_chat_enabled: bool,
    soundboard_perms: RolePermissions,
    overlay_port: u16,
    overlay_style: OverlayStyle,
    mute_hotkey_vk: u16,
    skip_hotkey_vk: u16,
}

impl Default for SavedSession {
    fn default() -> Self {
        let def_clip = ClipRecorderConfig::default();
        Self {
            channel: String::new(),
            chatroom_id: String::new(),
            speed: 1.0,
            tts_volume: 1.0,
            delay_seconds: 3.0,
            audio_device: None,
            read_username: true,
            tts_msg_template: "{user}: {message}".to_string(),
            muted: false,
            vip_speed_mult: 1.15,
            tts_perms: RolePermissions::default(),
            ducking_enabled: false,
            ducking_level: 0.35,
            alerts_enabled: true,
            audio_overlay_only: false,
            costream_enabled: false,
            costream_channels: String::new(),
            costream_prefix: true,
            clip_output_dir: String::new(),
            clip_delay_secs: 10.0,
            clip_hotkey_vk: def_clip.hotkey_vk,
            clip_buffer_seconds: def_clip.buffer_seconds,
            clip_fps: def_clip.fps,
            clip_scale_percent: def_clip.scale_percent,
            clip_jpeg_quality: def_clip.jpeg_quality,
            clip_record_mic: def_clip.record_mic_audio,
            clip_record_system: def_clip.record_system_audio,
            clip_sound_enabled: def_clip.sound_trigger_enabled,
            clip_sound_threshold: def_clip.sound_trigger_threshold,
            clip_periodic_secs: def_clip.periodic_auto_clip_secs,
            clip_laughter_enabled: def_clip.laughter_trigger_enabled,
            clip_laughter_threshold: def_clip.laughter_threshold,
            clip_keyword_enabled: def_clip.keyword_trigger_enabled,
            clip_keywords: Vec::new(),
            clip_system_audio_enabled: false,
            clip_system_audio_threshold: 0.70,
            app_audio_rules: Vec::new(),
            clip_on_chat_command: true,
            auto_buffer_on_live: true,
            follow_alert: AlertActionConfig {
                sfx_file: String::new(),
                tts_template: "Takip için teşekkürler! {text}".to_string(),
                play_mode: "once".to_string(),
                delay_secs: 1.5,
            },
            sub_alert: AlertActionConfig {
                sfx_file: String::new(),
                tts_template: "Abonelik için çok teşekkürler! {text}".to_string(),
                play_mode: "once".to_string(),
                delay_secs: 1.5,
            },
            donation_tts_template: "{sender}, {amount} gönderdi: {message}".to_string(),
            donation_tts_no_msg_template: "{sender}, {amount} gönderdi. Teşekkürler!".to_string(),
            donation_sfx_file: String::new(),
            donation_sfx_delay_secs: 0.0,
            greeter_enabled: true,
            minigames_enabled: true,
            poll_separator: ",,".to_string(),
            hype_enabled: true,
            hype_threshold: 8,
            banned_words: String::new(),
            blacklist_users: String::new(),
            obs_ws_enabled: false,
            obs_ws_port: 4455,
            obs_ws_password: String::new(),
            obs_scene_name: String::new(),
            obs_watch_dir: String::new(),
            obs_auto_shorts: false,
            reminders: Vec::new(),
            stt_cfg: SttConfig::default(),
            minimize_to_tray: true,
            short_layout: ShortLayout::BlurBg,
            short_title_text: String::new(),
            custom_commands: Vec::new(),
            voice_commands: Vec::new(),
            chat_bot_enabled: false,
            chat_bot_token: String::new(),
            chat_bot_refresh_token: String::new(),
            chat_bot_client_id: String::new(),
            chat_bot_client_secret: String::new(),
            chat_bot_broadcaster_id: String::new(),
            chat_bot_reply_clips: true,
            chat_bot_reply_polls: true,
            goal_enabled: false,
            goal_title: "TAKIPCI HEDEFI".to_string(),
            goal_mode: "takip".to_string(),
            goal_current: 0,
            goal_target: 100,
            soundboard_dir: String::new(),
            soundboard_volume: 0.85,
            soundboard_cooldown_secs: 3,
            soundboard_delay_secs: 0.0,
            soundboard_device: None,
            soundboard_chat_enabled: true,
            soundboard_perms: RolePermissions::default(),
            overlay_port: 8790,
            overlay_style: OverlayStyle::default(),
            mute_hotkey_vk: 0x78, // F9
            skip_hotkey_vk: 0x79, // F10
        }
    }
}

fn scan_soundboard_dir(dir: &str) -> Vec<(String, PathBuf)> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(trimmed) else {
        return Vec::new();
    };
    let mut sounds = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "mp3" | "wav" | "ogg" | "flac" | "m4a" | "opus") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let cmd = format!("!{}", stem.trim().to_lowercase());
                if cmd.len() > 1 {
                    sounds.push((cmd, path));
                }
            }
        }
    }
    sounds.sort_by(|a, b| a.0.cmp(&b.0));
    sounds
}

fn default_clips_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("clips")))
        .or_else(|| std::env::current_dir().ok().map(|d| d.join("clips")))
        .unwrap_or_else(|| PathBuf::from("clips"))
}

fn session_file_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("last_session.json")))
        .unwrap_or_else(|| PathBuf::from("last_session.json"))
}

fn profiles_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("profiles")))
        .unwrap_or_else(|| PathBuf::from("profiles"))
}

fn list_profiles() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(profiles_dir()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                p.file_stem().and_then(|s| s.to_str()).map(ToOwned::to_owned)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

fn save_named_profile(name: &str, data: &SavedSession) -> Result<()> {
    let safe: String = name
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .collect();
    let safe = safe.trim();
    if safe.is_empty() {
        anyhow::bail!("Profil adi bos olamaz.");
    }
    let dir = profiles_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{safe}.json")), serde_json::to_string_pretty(data)?)?;
    Ok(())
}

fn load_named_profile(name: &str) -> Option<SavedSession> {
    let path = profiles_dir().join(format!("{name}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn delete_named_profile(name: &str) {
    let _ = std::fs::remove_file(profiles_dir().join(format!("{name}.json")));
}

fn load_saved_session() -> SavedSession {
    std::fs::read_to_string(session_file_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_session(data: &SavedSession) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        let _ = std::fs::write(session_file_path(), json);
    }
}

#[cfg(windows)]
fn spawn_folder_dialog(
    initial: String,
    is_soundboard: bool,
    ui_tx: std::sync::mpsc::Sender<UiMsg>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let escaped = initial.replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $top = New-Object System.Windows.Forms.Form; \
             $top.TopMost = $true; $top.StartPosition = 'CenterScreen'; \
             $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
             $d.Description = 'Klasor sec'; \
             if (Test-Path '{escaped}') {{ $d.SelectedPath = '{escaped}' }}; \
             if ($d.ShowDialog($top) -eq 'OK') {{ Write-Output $d.SelectedPath }}; \
             $top.Dispose()"
        );
        if let Ok(out) = std::process::Command::new("powershell")
            .creation_flags(0x0800_0000)
            .args(["-NoProfile", "-Sta", "-Command", &script])
            .output()
        {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !path.is_empty() {
                let _ = ui_tx.send(UiMsg::FolderPicked {
                    is_soundboard,
                    path,
                });
                ctx.request_repaint();
            }
        }
    });
}

#[cfg(not(windows))]
fn spawn_folder_dialog(
    _initial: String,
    _is_soundboard: bool,
    _ui_tx: std::sync::mpsc::Sender<UiMsg>,
    _ctx: egui::Context,
) {
}

fn is_windows_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "KickHelper",
            ])
            .creation_flags(0x0800_0000)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn set_windows_autostart(enabled: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("reg");
        cmd.creation_flags(0x0800_0000)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if enabled {
            if let Ok(exe) = std::env::current_exe() {
                let quoted = format!("\"{}\"", exe.display());
                let _ = cmd
                    .args([
                        "add",
                        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                        "/v",
                        "KickHelper",
                        "/t",
                        "REG_SZ",
                        "/d",
                        &quoted,
                        "/f",
                    ])
                    .status();
            }
        } else {
            let _ = cmd
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "KickHelper",
                    "/f",
                ])
                .status();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
    }
}

fn open_web_dashboard(port: u16) {
    let url = format!("http://127.0.0.1:{port}/dashboard");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &url])
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
    }
}

fn build_tray_icon() -> (
    Option<tray_icon::TrayIcon>,
    Option<tray_icon::menu::MenuId>,
    Option<tray_icon::menu::MenuId>,
    Option<tray_icon::menu::MenuId>,
) {
    use tray_icon::menu::{Menu, MenuItem};
    use tray_icon::{Icon, TrayIconBuilder};

    let size = 16u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let border = x == 0 || y == 0 || x == size - 1 || y == size - 1;
            if border {
                rgba.extend_from_slice(&[10, 18, 8, 255]);
            } else {
                rgba.extend_from_slice(&[83, 252, 24, 255]);
            }
        }
    }
    let Ok(icon) = Icon::from_rgba(rgba, size, size) else {
        return (None, None, None, None);
    };
    let menu = Menu::new();
    let show_item = MenuItem::new("Web Dashboard Ac", true, None);
    let mute_item = MenuItem::new("TTS Sustur / Ac", true, None);
    let quit_item = MenuItem::new("Cikis", true, None);
    let _ = menu.append(&show_item);
    let _ = menu.append(&mute_item);
    let _ = menu.append(&quit_item);
    let show_id = show_item.id().clone();
    let mute_id = mute_item.id().clone();
    let quit_id = quit_item.id().clone();

    let tray = TrayIconBuilder::new()
        .with_tooltip("KickHelper")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(true)
        .build()
        .ok();
    (tray, Some(show_id), Some(mute_id), Some(quit_id))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    KickTts,
    Clipper,
    Growth,
}

struct KickTtsApp {
    tab: ActiveTab,

    channel: String,
    chatroom_id_text: String,
    connected_room: Option<u64>,
    model_ready: bool,
    model_status: String,
    conn_status: String,
    conn_is_error: bool,

    devices: Vec<(usize, String)>,
    selected_device_idx: Option<usize>,
    speed: f32,
    tts_volume: f32,
    delay_seconds: f32,
    read_username: bool,
    tts_msg_template: String,
    muted: bool,
    tts_perms: RolePermissions,
    ducking_enabled: bool,
    ducking_level: f32,
    alerts_enabled: bool,
    audio_overlay_only: bool,
    costream_enabled: bool,
    costream_channels: String,
    costream_prefix: bool,

    test_text: String,
    now_speaking: Option<String>,
    feed: VecDeque<FeedEntry>,

    clip_cfg: ClipRecorderConfig,
    clip_output_text: String,
    clip_engine: ClipRecorderEngine,
    clip_status: String,
    clip_status_is_err: bool,
    clip_keyword_name: String,
    new_app_exe: String,
    detected_audio_apps: Vec<ActiveAudioApp>,
    last_audio_scan: Option<Instant>,
    clip_on_chat_command: bool,
    clip_delay_secs: f32,
    auto_buffer_on_live: bool,
    stream_is_live: bool,
    last_chat_clip: Option<Instant>,
    pending_clips: Vec<(Instant, String)>,

    // Growth features state
    overlay_port: u16,
    overlay_style: OverlayStyle,
    mute_hotkey_vk: u16,
    skip_hotkey_vk: u16,
    overlay_running: bool,
    overlay_status: String,
    vip_speed_mult: f32,
    follow_alert: AlertActionConfig,
    sub_alert: AlertActionConfig,
    donation_tts_template: String,
    donation_tts_no_msg_template: String,
    donation_sfx_file: String,
    donation_sfx_delay_secs: f32,
    greeter_enabled: bool,
    minigames_enabled: bool,
    poll_separator: String,
    hype_enabled: bool,
    hype_threshold: u32,
    banned_words_csv: String,
    blacklist_users_csv: String,
    obs_ws_enabled: bool,
    obs_ws_port: u16,
    obs_ws_password: String,
    obs_scene_name: String,
    obs_watch_dir: String,
    obs_auto_shorts: bool,
    obs_seen_files: HashSet<PathBuf>,
    last_obs_watch_poll: Instant,
    last_live_stats_poll: Instant,
    live_stats: ChannelLiveStats,
    reminders: Vec<StreamReminder>,
    reminder_last_sent: Vec<Instant>,
    new_reminder_text: String,
    new_reminder_mins: u32,
    rewards: Vec<ChannelRewardInfo>,
    chat_msg_ids: HashMap<String, String>,
    new_reward_title: String,
    new_reward_cost: u64,
    new_reward_prompt: String,
    stt_cfg: SttConfig,
    stt_recording: bool,
    stt_stop: Arc<AtomicBool>,
    calibrating: bool,
    cal_start: Option<Instant>,
    cal_max_mic: f32,
    cal_max_sys: f32,
    minimize_to_tray: bool,
    windows_autostart: bool,
    short_layout: ShortLayout,
    short_title_text: String,
    health_ffmpeg_ok: bool,
    health_obs_ok: Option<bool>,
    custom_commands: Vec<CustomCommand>,
    new_cmd_trigger: String,
    new_cmd_response: String,
    new_cmd_cooldown: u32,
    voice_commands: Vec<VoiceCommandRule>,
    new_vc_pattern: String,
    new_vc_action: String,
    vc_test_input: String,
    vc_status: String,
    vc_status_is_err: bool,
    chat_bot_enabled: bool,
    chat_bot_token: String,
    chat_bot_refresh_token: String,
    chat_bot_client_id: String,
    chat_bot_client_secret: String,
    chat_bot_broadcaster_id: String,
    chat_bot_reply_clips: bool,
    chat_bot_reply_polls: bool,
    chat_bot_test_text: String,
    chat_bot_status: String,
    chat_bot_status_is_err: bool,
    chat_bot_logging_in: bool,
    goal_enabled: bool,
    goal_title: String,
    goal_mode: String,
    goal_current: u32,
    goal_target: u32,
    force_quit: bool,
    tray_icon: Option<tray_icon::TrayIcon>,
    tray_show_id: Option<tray_icon::menu::MenuId>,
    tray_mute_id: Option<tray_icon::menu::MenuId>,
    tray_quit_id: Option<tray_icon::menu::MenuId>,
    soundboard_dir: String,
    soundboard_volume: f32,
    soundboard_cooldown_secs: u32,
    soundboard_delay_secs: f32,
    soundboard_device: Option<usize>,
    soundboard_chat_enabled: bool,
    soundboard_perms: RolePermissions,
    soundboard_items: Vec<(String, PathBuf)>,
    sfx_cancel: Arc<AtomicBool>,
    active_poll: Option<PollState>,
    profile_list: Vec<String>,
    selected_profile: String,
    new_profile_name: String,
    profile_status: String,
    summary_text: String,
    stats: Arc<Mutex<StreamStats>>,

    live_settings: Arc<Mutex<LiveSettings>>,
    web_state: Option<Arc<Mutex<WebAppState>>>,
    last_web_sync: Instant,
    cmd_tx: mpsc::UnboundedSender<BackendCmd>,
    ui_tx: std::sync::mpsc::Sender<UiMsg>,
    ui_rx: std::sync::mpsc::Receiver<UiMsg>,
}

impl KickTtsApp {
    fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig) -> Self {
        apply_dark_theme(&cc.egui_ctx);

        let devices = list_output_devices().unwrap_or_default();
        let saved = load_saved_session();
        let selected_device_idx = cfg
            .device
            .as_deref()
            .and_then(|sel| {
                if let Ok(idx) = sel.parse::<usize>() {
                    devices.iter().position(|(i, _)| *i == idx).map(|p| devices[p].0)
                } else {
                    let needle = sel.to_lowercase();
                    devices
                        .iter()
                        .find(|(_, name)| name.to_lowercase().contains(&needle))
                        .map(|(i, _)| *i)
                }
            })
            .or_else(|| {
                saved
                    .audio_device
                    .filter(|idx| devices.iter().any(|(i, _)| i == idx))
            });

        let initial_channel = if !cfg.normalized_channel().is_empty() {
            cfg.normalized_channel()
        } else {
            saved.channel.clone()
        };
        let initial_room = cfg
            .chatroom_id
            .or_else(|| saved.chatroom_id.trim().parse::<u64>().ok().filter(|&v| v > 0));
        let initial_room_text = initial_room
            .map(|id| id.to_string())
            .unwrap_or(saved.chatroom_id.clone());

        let init_speed = saved.speed.clamp(0.25, 4.0);
        let init_delay = saved.delay_seconds.clamp(0.0, 30.0);

        let live_settings = Arc::new(Mutex::new(LiveSettings {
            speed: init_speed,
            tts_volume: saved.tts_volume.clamp(0.0, 2.0),
            delay_seconds: init_delay as f64,
            device: selected_device_idx.map(|i| i.to_string()),
            read_username: saved.read_username,
            tts_msg_template: saved.tts_msg_template.clone(),
            muted: saved.muted,
            audio_overlay_only: saved.audio_overlay_only,
            vip_speed_mult: saved.vip_speed_mult.clamp(0.5, 2.0),
            tts_perms: saved.tts_perms,
            ducking_enabled: saved.ducking_enabled,
            ducking_level: saved.ducking_level.clamp(0.05, 0.95),
            alerts_enabled: saved.alerts_enabled,
            follow_alert: saved.follow_alert.clone(),
            sub_alert: saved.sub_alert.clone(),
            donation_tts_template: saved.donation_tts_template.clone(),
            donation_tts_no_msg_template: saved.donation_tts_no_msg_template.clone(),
            donation_sfx_file: saved.donation_sfx_file.clone(),
            donation_sfx_delay_secs: saved.donation_sfx_delay_secs.clamp(0.0, 15.0),
            greeter_enabled: saved.greeter_enabled,
            minigames_enabled: saved.minigames_enabled,
            poll_separator: saved.poll_separator.clone(),
            hype_enabled: saved.hype_enabled,
            hype_threshold: saved.hype_threshold.max(2) as usize,
            banned_words_csv: saved.banned_words.clone(),
            blacklist_users_csv: saved.blacklist_users.clone(),
            custom_commands: saved.custom_commands.clone(),
            chat_bot_enabled: saved.chat_bot_enabled,
            chat_bot_token: saved.chat_bot_token.clone(),
            chat_bot_broadcaster_id: saved.chat_bot_broadcaster_id.clone(),
            chat_bot_reply_clips: saved.chat_bot_reply_clips,
            chat_bot_reply_polls: saved.chat_bot_reply_polls,
            soundboard_dir: saved.soundboard_dir.clone(),
            soundboard_volume: saved.soundboard_volume.clamp(0.0, 2.0),
            soundboard_cooldown_secs: saved.soundboard_cooldown_secs.min(60),
            soundboard_delay_secs: saved.soundboard_delay_secs.clamp(0.0, 10.0),
            soundboard_device: saved.soundboard_device,
            soundboard_chat_enabled: saved.soundboard_chat_enabled,
            soundboard_perms: saved.soundboard_perms,
            mute_hotkey_vk: saved.mute_hotkey_vk,
            skip_hotkey_vk: saved.skip_hotkey_vk,
            ptt_hotkey_vk: saved.stt_cfg.ptt_vk,
            oauth_client_id: saved.chat_bot_client_id.clone(),
            oauth_client_secret: saved.chat_bot_client_secret.clone(),
            oauth_refresh_token: saved.chat_bot_refresh_token.clone(),
        }));
        let stats = Arc::new(Mutex::new(StreamStats::default()));
        let sfx_cancel = Arc::new(AtomicBool::new(false));

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<BackendCmd>();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel::<UiMsg>();
        let backend_ui_tx = ui_tx.clone();
        let ctx = cc.egui_ctx.clone();
        let backend_settings = Arc::clone(&live_settings);
        let backend_stats = Arc::clone(&stats);
        let backend_sfx_cancel = Arc::clone(&sfx_cancel);
        let backend_cfg = cfg.clone();

        let backend_cmd_tx = cmd_tx.clone();
        std::thread::Builder::new()
            .name("kick-tts-backend".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run_backend(
                    backend_cfg,
                    backend_settings,
                    backend_stats,
                    backend_sfx_cancel,
                    backend_cmd_tx,
                    cmd_rx,
                    backend_ui_tx,
                    ctx,
                ));
            })
            .expect("spawn backend thread");

        if !initial_channel.is_empty() || initial_room.is_some() {
            let _ = cmd_tx.send(BackendCmd::Connect {
                channel: initial_channel.clone(),
                chatroom_id: initial_room,
            });
        }
        if saved.costream_enabled && !saved.costream_channels.trim().is_empty() {
            let _ = cmd_tx.send(BackendCmd::SyncCostream {
                enabled: true,
                channels_csv: saved.costream_channels.clone(),
                prefix: saved.costream_prefix,
            });
        }
        let _ = cmd_tx.send(BackendCmd::StartOverlay(saved.overlay_port));
        let launch_port = saved.overlay_port;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            open_web_dashboard(launch_port);
        });

        let clip_cfg = ClipRecorderConfig {
            buffer_seconds: saved.clip_buffer_seconds.clamp(5, 60),
            fps: saved.clip_fps.clamp(5, 30),
            scale_percent: saved.clip_scale_percent.clamp(25, 100),
            jpeg_quality: saved.clip_jpeg_quality.clamp(30, 95),
            hotkey_vk: saved.clip_hotkey_vk,
            output_dir: if !saved.clip_output_dir.trim().is_empty() {
                PathBuf::from(saved.clip_output_dir.trim())
            } else {
                default_clips_dir()
            },
            record_mic_audio: saved.clip_record_mic,
            record_system_audio: saved.clip_record_system,
            sound_trigger_enabled: saved.clip_sound_enabled,
            sound_trigger_threshold: saved.clip_sound_threshold.clamp(0.1, 1.0),
            periodic_auto_clip_secs: saved.clip_periodic_secs,
            trigger_cooldown_secs: 15,
            post_trigger_delay_secs: saved.clip_delay_secs.clamp(0.0, 20.0),
            laughter_trigger_enabled: saved.clip_laughter_enabled,
            laughter_threshold: saved.clip_laughter_threshold.clamp(0.05, 0.5),
            keyword_trigger_enabled: saved.clip_keyword_enabled,
            keyword_max_distance: 0.35,
            keywords: saved.clip_keywords,
            system_audio_enabled: saved.clip_system_audio_enabled,
            system_audio_threshold: saved.clip_system_audio_threshold.clamp(0.1, 1.0),
            app_audio_rules: saved.app_audio_rules,
        };
        let soundboard_device = saved
            .soundboard_device
            .filter(|idx| devices.iter().any(|(i, _)| i == idx));
        let clip_output_text = clip_cfg.output_dir.to_string_lossy().to_string();
        let clip_engine = ClipRecorderEngine::new(clip_cfg.clone());
        clip_engine.load_recent_clips_from_disk(10);
        let (tray_icon, tray_show_id, tray_mute_id, tray_quit_id) = build_tray_icon();

        Self {
            tab: ActiveTab::KickTts,
            channel: initial_channel,
            chatroom_id_text: initial_room_text,
            connected_room: None,
            model_ready: false,
            model_status: "Model yukleniyor...".to_string(),
            conn_status: String::new(),
            conn_is_error: false,
            devices,
            selected_device_idx,
            speed: init_speed,
            tts_volume: saved.tts_volume.clamp(0.0, 2.0),
            delay_seconds: init_delay,
            read_username: saved.read_username,
            tts_msg_template: saved.tts_msg_template,
            muted: saved.muted,
            tts_perms: saved.tts_perms,
            ducking_enabled: saved.ducking_enabled,
            ducking_level: saved.ducking_level.clamp(0.05, 0.95),
            alerts_enabled: saved.alerts_enabled,
            audio_overlay_only: saved.audio_overlay_only,
            costream_enabled: saved.costream_enabled,
            costream_channels: saved.costream_channels,
            costream_prefix: saved.costream_prefix,
            test_text: "Merhaba yayin! EMA Lightning Rust masaustu arayuzunden calisiyor."
                .to_string(),
            now_speaking: None,
            feed: VecDeque::new(),
            clip_cfg,
            clip_output_text,
            clip_engine,
            clip_status: String::new(),
            clip_status_is_err: false,
            clip_keyword_name: String::new(),
            new_app_exe: String::new(),
            detected_audio_apps: Vec::new(),
            last_audio_scan: None,
            clip_on_chat_command: saved.clip_on_chat_command,
            clip_delay_secs: saved.clip_delay_secs.clamp(0.0, 20.0),
            auto_buffer_on_live: saved.auto_buffer_on_live,
            stream_is_live: false,
            last_chat_clip: None,
            pending_clips: Vec::new(),
            overlay_port: saved.overlay_port,
            overlay_style: saved.overlay_style,
            mute_hotkey_vk: saved.mute_hotkey_vk,
            skip_hotkey_vk: saved.skip_hotkey_vk,
            overlay_running: false,
            overlay_status: "Kapali".to_string(),
            vip_speed_mult: saved.vip_speed_mult.clamp(0.5, 2.0),
            follow_alert: saved.follow_alert,
            sub_alert: saved.sub_alert,
            donation_tts_template: saved.donation_tts_template,
            donation_tts_no_msg_template: saved.donation_tts_no_msg_template,
            donation_sfx_file: saved.donation_sfx_file,
            donation_sfx_delay_secs: saved.donation_sfx_delay_secs.clamp(0.0, 15.0),
            greeter_enabled: saved.greeter_enabled,
            minigames_enabled: saved.minigames_enabled,
            poll_separator: saved.poll_separator.clone(),
            hype_enabled: saved.hype_enabled,
            hype_threshold: saved.hype_threshold.clamp(2, 50),
            banned_words_csv: saved.banned_words,
            blacklist_users_csv: saved.blacklist_users,
            obs_ws_enabled: saved.obs_ws_enabled,
            obs_ws_port: saved.obs_ws_port,
            obs_ws_password: saved.obs_ws_password,
            obs_scene_name: saved.obs_scene_name,
            obs_watch_dir: saved.obs_watch_dir,
            obs_auto_shorts: saved.obs_auto_shorts,
            obs_seen_files: HashSet::new(),
            last_obs_watch_poll: Instant::now(),
            last_live_stats_poll: Instant::now() - Duration::from_secs(60),
            live_stats: ChannelLiveStats::default(),
            reminders: saved.reminders,
            reminder_last_sent: Vec::new(),
            new_reminder_text: String::new(),
            new_reminder_mins: 30,
            rewards: Vec::new(),
            chat_msg_ids: HashMap::new(),
            new_reward_title: String::new(),
            new_reward_cost: 500,
            new_reward_prompt: String::new(),
            stt_cfg: saved.stt_cfg,
            stt_recording: false,
            stt_stop: Arc::new(AtomicBool::new(false)),
            calibrating: false,
            cal_start: None,
            cal_max_mic: 0.0,
            cal_max_sys: 0.0,
            minimize_to_tray: saved.minimize_to_tray,
            windows_autostart: is_windows_autostart_enabled(),
            short_layout: saved.short_layout,
            short_title_text: saved.short_title_text,
            health_ffmpeg_ok: {
                let mut cmd = std::process::Command::new("ffmpeg");
                cmd.arg("-version")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x0800_0000);
                }
                cmd.status().is_ok_and(|s| s.success())
            },
            health_obs_ok: None,
            custom_commands: saved.custom_commands,
            new_cmd_trigger: String::new(),
            new_cmd_response: String::new(),
            new_cmd_cooldown: 5,
            voice_commands: saved.voice_commands,
            new_vc_pattern: String::new(),
            new_vc_action: String::new(),
            vc_test_input: String::new(),
            vc_status: String::new(),
            vc_status_is_err: false,
            chat_bot_enabled: saved.chat_bot_enabled,
            chat_bot_token: saved.chat_bot_token,
            chat_bot_refresh_token: saved.chat_bot_refresh_token,
            chat_bot_client_id: saved.chat_bot_client_id,
            chat_bot_client_secret: saved.chat_bot_client_secret,
            chat_bot_broadcaster_id: saved.chat_bot_broadcaster_id,
            chat_bot_reply_clips: saved.chat_bot_reply_clips,
            chat_bot_reply_polls: saved.chat_bot_reply_polls,
            chat_bot_test_text: String::new(),
            chat_bot_status: String::new(),
            chat_bot_status_is_err: false,
            chat_bot_logging_in: false,
            goal_enabled: saved.goal_enabled,
            goal_title: saved.goal_title,
            goal_mode: saved.goal_mode,
            goal_current: saved.goal_current,
            goal_target: saved.goal_target.max(1),
            force_quit: false,
            tray_icon,
            tray_show_id,
            tray_mute_id,
            tray_quit_id,
            soundboard_items: scan_soundboard_dir(&saved.soundboard_dir),
            soundboard_dir: saved.soundboard_dir,
            soundboard_volume: saved.soundboard_volume.clamp(0.0, 2.0),
            soundboard_cooldown_secs: saved.soundboard_cooldown_secs.min(60),
            soundboard_delay_secs: saved.soundboard_delay_secs.clamp(0.0, 10.0),
            soundboard_device,
            soundboard_chat_enabled: saved.soundboard_chat_enabled,
            soundboard_perms: saved.soundboard_perms,
            sfx_cancel,
            web_state: None,
            last_web_sync: Instant::now() - Duration::from_secs(5),
            active_poll: None,
            profile_list: list_profiles(),
            selected_profile: String::new(),
            new_profile_name: String::new(),
            profile_status: String::new(),
            summary_text: String::new(),
            stats,
            live_settings,
            cmd_tx,
            ui_tx,
            ui_rx,
        }
    }

    fn snapshot_session(&self) -> SavedSession {
        SavedSession {
            channel: self.channel.trim().to_string(),
            chatroom_id: self.chatroom_id_text.trim().to_string(),
            speed: self.speed,
            tts_volume: self.tts_volume,
            delay_seconds: self.delay_seconds,
            audio_device: self.selected_device_idx,
            read_username: self.read_username,
            tts_msg_template: self.tts_msg_template.clone(),
            muted: self.muted,
            vip_speed_mult: self.vip_speed_mult,
            tts_perms: self.tts_perms,
            ducking_enabled: self.ducking_enabled,
            ducking_level: self.ducking_level,
            alerts_enabled: self.alerts_enabled,
            audio_overlay_only: self.audio_overlay_only,
            costream_enabled: self.costream_enabled,
            costream_channels: self.costream_channels.trim().to_string(),
            costream_prefix: self.costream_prefix,
            clip_output_dir: self.clip_output_text.trim().to_string(),
            clip_delay_secs: self.clip_delay_secs,
            clip_hotkey_vk: self.clip_cfg.hotkey_vk,
            clip_buffer_seconds: self.clip_cfg.buffer_seconds,
            clip_fps: self.clip_cfg.fps,
            clip_scale_percent: self.clip_cfg.scale_percent,
            clip_jpeg_quality: self.clip_cfg.jpeg_quality,
            clip_record_mic: self.clip_cfg.record_mic_audio,
            clip_record_system: self.clip_cfg.record_system_audio,
            clip_sound_enabled: self.clip_cfg.sound_trigger_enabled,
            clip_sound_threshold: self.clip_cfg.sound_trigger_threshold,
            clip_periodic_secs: self.clip_cfg.periodic_auto_clip_secs,
            clip_laughter_enabled: self.clip_cfg.laughter_trigger_enabled,
            clip_laughter_threshold: self.clip_cfg.laughter_threshold,
            clip_keyword_enabled: self.clip_cfg.keyword_trigger_enabled,
            clip_keywords: self.clip_engine.keywords(),
            clip_system_audio_enabled: self.clip_cfg.system_audio_enabled,
            clip_system_audio_threshold: self.clip_cfg.system_audio_threshold,
            app_audio_rules: self.clip_cfg.app_audio_rules.clone(),
            clip_on_chat_command: self.clip_on_chat_command,
            auto_buffer_on_live: self.auto_buffer_on_live,
            follow_alert: self.follow_alert.clone(),
            sub_alert: self.sub_alert.clone(),
            donation_tts_template: self.donation_tts_template.clone(),
            donation_tts_no_msg_template: self.donation_tts_no_msg_template.clone(),
            donation_sfx_file: self.donation_sfx_file.trim().to_string(),
            donation_sfx_delay_secs: self.donation_sfx_delay_secs,
            greeter_enabled: self.greeter_enabled,
            minigames_enabled: self.minigames_enabled,
            poll_separator: self.poll_separator.trim().to_string(),
            hype_enabled: self.hype_enabled,
            hype_threshold: self.hype_threshold,
            banned_words: self.banned_words_csv.clone(),
            blacklist_users: self.blacklist_users_csv.clone(),
            obs_ws_enabled: self.obs_ws_enabled,
            obs_ws_port: self.obs_ws_port,
            obs_ws_password: self.obs_ws_password.clone(),
            obs_scene_name: self.obs_scene_name.clone(),
            obs_watch_dir: self.obs_watch_dir.trim().to_string(),
            obs_auto_shorts: self.obs_auto_shorts,
            reminders: self.reminders.clone(),
            stt_cfg: self.stt_cfg.clone(),
            minimize_to_tray: self.minimize_to_tray,
            short_layout: self.short_layout,
            short_title_text: self.short_title_text.clone(),
            custom_commands: self.custom_commands.clone(),
            voice_commands: self.voice_commands.clone(),
            chat_bot_enabled: self.chat_bot_enabled,
            chat_bot_token: self.chat_bot_token.clone(),
            chat_bot_refresh_token: self.chat_bot_refresh_token.clone(),
            chat_bot_client_id: self.chat_bot_client_id.trim().to_string(),
            chat_bot_client_secret: self.chat_bot_client_secret.trim().to_string(),
            chat_bot_broadcaster_id: self.chat_bot_broadcaster_id.trim().to_string(),
            chat_bot_reply_clips: self.chat_bot_reply_clips,
            chat_bot_reply_polls: self.chat_bot_reply_polls,
            goal_enabled: self.goal_enabled,
            goal_title: self.goal_title.clone(),
            goal_mode: self.goal_mode.clone(),
            goal_current: self.goal_current,
            goal_target: self.goal_target.max(1),
            soundboard_dir: self.soundboard_dir.trim().to_string(),
            soundboard_volume: self.soundboard_volume,
            soundboard_cooldown_secs: self.soundboard_cooldown_secs,
            soundboard_delay_secs: self.soundboard_delay_secs,
            soundboard_device: self.soundboard_device,
            soundboard_chat_enabled: self.soundboard_chat_enabled,
            soundboard_perms: self.soundboard_perms,
            overlay_port: self.overlay_port,
            overlay_style: self.overlay_style.clone(),
            mute_hotkey_vk: self.mute_hotkey_vk,
            skip_hotkey_vk: self.skip_hotkey_vk,
        }
    }

    fn apply_session(&mut self, s: SavedSession) {
        self.speed = s.speed.clamp(0.25, 4.0);
        self.tts_volume = s.tts_volume.clamp(0.0, 2.0);
        self.delay_seconds = s.delay_seconds.clamp(0.0, 30.0);
        self.selected_device_idx = s
            .audio_device
            .filter(|idx| self.devices.iter().any(|(i, _)| i == idx));
        self.read_username = s.read_username;
        self.tts_msg_template = s.tts_msg_template;
        self.muted = s.muted;
        self.vip_speed_mult = s.vip_speed_mult.clamp(0.5, 2.0);
        self.tts_perms = s.tts_perms;
        self.ducking_enabled = s.ducking_enabled;
        self.ducking_level = s.ducking_level.clamp(0.05, 0.95);
        self.alerts_enabled = s.alerts_enabled;
        if !s.clip_output_dir.trim().is_empty() {
            self.clip_output_text = s.clip_output_dir.trim().to_string();
            self.clip_cfg.output_dir = PathBuf::from(&self.clip_output_text);
            self.clip_engine.load_recent_clips_from_disk(10);
        }
        self.clip_delay_secs = s.clip_delay_secs.clamp(0.0, 20.0);
        self.clip_cfg.post_trigger_delay_secs = self.clip_delay_secs;
        self.clip_cfg.hotkey_vk = s.clip_hotkey_vk;
        self.clip_cfg.buffer_seconds = s.clip_buffer_seconds.clamp(5, 60);
        self.clip_cfg.fps = s.clip_fps.clamp(5, 30);
        self.clip_cfg.scale_percent = s.clip_scale_percent.clamp(25, 100);
        self.clip_cfg.jpeg_quality = s.clip_jpeg_quality.clamp(30, 95);
        self.clip_cfg.record_mic_audio = s.clip_record_mic;
        self.clip_cfg.record_system_audio = s.clip_record_system;
        self.clip_cfg.sound_trigger_enabled = s.clip_sound_enabled;
        self.clip_cfg.sound_trigger_threshold = s.clip_sound_threshold.clamp(0.1, 1.0);
        self.clip_cfg.periodic_auto_clip_secs = s.clip_periodic_secs;
        self.clip_cfg.laughter_trigger_enabled = s.clip_laughter_enabled;
        self.clip_cfg.laughter_threshold = s.clip_laughter_threshold.clamp(0.05, 0.5);
        self.clip_cfg.keyword_trigger_enabled = s.clip_keyword_enabled;
        self.clip_cfg.keywords = s.clip_keywords;
        self.clip_cfg.system_audio_enabled = s.clip_system_audio_enabled;
        self.clip_cfg.system_audio_threshold = s.clip_system_audio_threshold.clamp(0.1, 1.0);
        self.clip_cfg.app_audio_rules = s.app_audio_rules;
        self.clip_on_chat_command = s.clip_on_chat_command;
        self.auto_buffer_on_live = s.auto_buffer_on_live;
        self.follow_alert = s.follow_alert;
        self.sub_alert = s.sub_alert;
        self.donation_tts_template = s.donation_tts_template;
        self.donation_tts_no_msg_template = s.donation_tts_no_msg_template;
        self.donation_sfx_file = s.donation_sfx_file;
        self.donation_sfx_delay_secs = s.donation_sfx_delay_secs.clamp(0.0, 15.0);
        self.greeter_enabled = s.greeter_enabled;
        self.minigames_enabled = s.minigames_enabled;
        self.poll_separator = s.poll_separator;
        self.hype_enabled = s.hype_enabled;
        self.hype_threshold = s.hype_threshold.clamp(2, 50);
        self.banned_words_csv = s.banned_words;
        self.blacklist_users_csv = s.blacklist_users;
        self.obs_ws_enabled = s.obs_ws_enabled;
        self.obs_ws_port = s.obs_ws_port;
        self.obs_ws_password = s.obs_ws_password;
        self.obs_scene_name = s.obs_scene_name;
        self.obs_watch_dir = s.obs_watch_dir;
        self.obs_auto_shorts = s.obs_auto_shorts;
        self.reminders = s.reminders;
        self.stt_cfg = s.stt_cfg;
        self.minimize_to_tray = s.minimize_to_tray;
        self.short_layout = s.short_layout;
        self.short_title_text = s.short_title_text;
        self.custom_commands = s.custom_commands;
        self.voice_commands = s.voice_commands;
        self.chat_bot_enabled = s.chat_bot_enabled;
        self.chat_bot_token = s.chat_bot_token;
        self.chat_bot_refresh_token = s.chat_bot_refresh_token;
        self.chat_bot_client_id = s.chat_bot_client_id;
        self.chat_bot_client_secret = s.chat_bot_client_secret;
        self.chat_bot_broadcaster_id = s.chat_bot_broadcaster_id;
        self.chat_bot_reply_clips = s.chat_bot_reply_clips;
        self.chat_bot_reply_polls = s.chat_bot_reply_polls;
        self.goal_enabled = s.goal_enabled;
        self.goal_title = s.goal_title;
        self.goal_mode = s.goal_mode;
        self.goal_current = s.goal_current;
        self.goal_target = s.goal_target.max(1);
        self.soundboard_dir = s.soundboard_dir;
        self.soundboard_items = scan_soundboard_dir(&self.soundboard_dir);
        self.soundboard_volume = s.soundboard_volume.clamp(0.0, 2.0);
        self.soundboard_cooldown_secs = s.soundboard_cooldown_secs.min(60);
        self.soundboard_delay_secs = s.soundboard_delay_secs.clamp(0.0, 10.0);
        self.soundboard_device = s
            .soundboard_device
            .filter(|idx| self.devices.iter().any(|(i, _)| i == idx));
        self.soundboard_chat_enabled = s.soundboard_chat_enabled;
        self.soundboard_perms = s.soundboard_perms;
        self.overlay_port = s.overlay_port;
        self.overlay_style = s.overlay_style;
        self.mute_hotkey_vk = s.mute_hotkey_vk;
        self.skip_hotkey_vk = s.skip_hotkey_vk;

        self.clip_engine.update_config(self.clip_cfg.clone());
        self.sync_settings();
        self.persist_session();
    }

    fn sync_web_state(&self) {
        let Some(ref handle) = self.web_state else {
            return;
        };
        let mut st = handle.lock().unwrap();
        st.channel = self.channel.clone();
        st.chatroom_id = self.connected_room.or_else(|| self.chatroom_id_text.trim().parse().ok());
        st.speed = self.speed;
        st.tts_volume = self.tts_volume;
        st.delay_seconds = self.delay_seconds;
        st.read_username = self.read_username;
        st.greeter_enabled = self.greeter_enabled;
        st.ducking_enabled = self.ducking_enabled;
        st.muted = self.muted;
        st.obs_ws_port = self.obs_ws_port;
        st.has_oauth = !self.chat_bot_token.trim().is_empty();
        let mut ex = serde_json::Map::new();
        ex.insert("vip_speed_mult".into(), serde_json::json!(self.vip_speed_mult));
        ex.insert("ducking_level".into(), serde_json::json!(self.ducking_level));
        ex.insert("alerts_enabled".into(), serde_json::json!(self.alerts_enabled));
        ex.insert("tts_msg_template".into(), serde_json::json!(self.tts_msg_template));
        ex.insert("audio_overlay_only".into(), serde_json::json!(self.audio_overlay_only));
        ex.insert("costream_enabled".into(), serde_json::json!(self.costream_enabled));
        ex.insert("costream_channels".into(), serde_json::json!(self.costream_channels));
        ex.insert("costream_prefix".into(), serde_json::json!(self.costream_prefix));
        ex.insert("donation_tts_template".into(), serde_json::json!(self.donation_tts_template));
        ex.insert("donation_tts_no_msg_template".into(), serde_json::json!(self.donation_tts_no_msg_template));
        ex.insert("donation_sfx_file".into(), serde_json::json!(self.donation_sfx_file));
        ex.insert("donation_sfx_delay_secs".into(), serde_json::json!(self.donation_sfx_delay_secs));
        ex.insert("follow_alert".into(), serde_json::json!(self.follow_alert));
        ex.insert("sub_alert".into(), serde_json::json!(self.sub_alert));
        ex.insert("tts_perms".into(), serde_json::json!(self.tts_perms));
        ex.insert("banned_words".into(), serde_json::json!(self.banned_words_csv));
        ex.insert("blacklist_users".into(), serde_json::json!(self.blacklist_users_csv));
        ex.insert("clip_buffering".into(), serde_json::json!(self.clip_engine.is_buffering()));
        ex.insert("clip_ram_mb".into(), serde_json::json!(self.clip_engine.buffer_ram_bytes() as f64 / 1_048_576.0));
        ex.insert("clip_frames".into(), serde_json::json!(self.clip_engine.buffered_frames()));
        ex.insert("clip_mic_peak".into(), serde_json::json!(self.clip_engine.mic_peak()));
        ex.insert("clip_status".into(), serde_json::json!(self.clip_status));
        ex.insert("clip_last_trigger".into(), serde_json::json!(self.clip_engine.last_trigger_reason().unwrap_or_default()));
        ex.insert("clip_output_dir".into(), serde_json::json!(self.clip_output_text));
        ex.insert("clip_hotkey_vk".into(), serde_json::json!(self.clip_cfg.hotkey_vk));
        ex.insert("clip_buffer_seconds".into(), serde_json::json!(self.clip_cfg.buffer_seconds));
        ex.insert("clip_fps".into(), serde_json::json!(self.clip_cfg.fps));
        ex.insert("clip_scale_percent".into(), serde_json::json!(self.clip_cfg.scale_percent));
        ex.insert("clip_jpeg_quality".into(), serde_json::json!(self.clip_cfg.jpeg_quality));
        ex.insert("clip_record_mic".into(), serde_json::json!(self.clip_cfg.record_mic_audio));
        ex.insert("clip_record_system".into(), serde_json::json!(self.clip_cfg.record_system_audio));
        ex.insert("clip_sound_enabled".into(), serde_json::json!(self.clip_cfg.sound_trigger_enabled));
        ex.insert("clip_sound_threshold".into(), serde_json::json!(self.clip_cfg.sound_trigger_threshold));
        ex.insert("clip_laughter_enabled".into(), serde_json::json!(self.clip_cfg.laughter_trigger_enabled));
        ex.insert("clip_laughter_threshold".into(), serde_json::json!(self.clip_cfg.laughter_threshold));
        ex.insert("clip_system_audio_enabled".into(), serde_json::json!(self.clip_cfg.system_audio_enabled));
        ex.insert("clip_system_audio_threshold".into(), serde_json::json!(self.clip_cfg.system_audio_threshold));
        ex.insert("clip_delay_secs".into(), serde_json::json!(self.clip_delay_secs));
        ex.insert("clip_periodic_secs".into(), serde_json::json!(self.clip_cfg.periodic_auto_clip_secs));
        ex.insert("clip_on_chat_command".into(), serde_json::json!(self.clip_on_chat_command));
        ex.insert("auto_buffer_on_live".into(), serde_json::json!(self.auto_buffer_on_live));
        ex.insert("stream_is_live".into(), serde_json::json!(self.stream_is_live));
        ex.insert("obs_ws_enabled".into(), serde_json::json!(self.obs_ws_enabled));
        ex.insert("obs_ws_port".into(), serde_json::json!(self.obs_ws_port));
        ex.insert("obs_scene_name".into(), serde_json::json!(self.obs_scene_name));
        ex.insert("obs_auto_shorts".into(), serde_json::json!(self.obs_auto_shorts));
        ex.insert("obs_watch_dir".into(), serde_json::json!(self.obs_watch_dir));
        ex.insert("goal_title".into(), serde_json::json!(self.goal_title));
        ex.insert("goal_current".into(), serde_json::json!(self.goal_current));
        ex.insert("goal_target".into(), serde_json::json!(self.goal_target));
        ex.insert("hype_enabled".into(), serde_json::json!(self.hype_enabled));
        ex.insert("minigames_enabled".into(), serde_json::json!(self.minigames_enabled));
        ex.insert("soundboard_chat_enabled".into(), serde_json::json!(self.soundboard_chat_enabled));
        ex.insert("soundboard_dir".into(), serde_json::json!(self.soundboard_dir));
        ex.insert("soundboard_volume".into(), serde_json::json!(self.soundboard_volume));
        ex.insert("chat_bot_broadcaster_id".into(), serde_json::json!(self.chat_bot_broadcaster_id));
        ex.insert("chat_bot_client_id".into(), serde_json::json!(self.chat_bot_client_id));
        ex.insert("has_client_secret".into(), serde_json::json!(!self.chat_bot_client_secret.trim().is_empty()));
        ex.insert("chat_bot_enabled".into(), serde_json::json!(self.chat_bot_enabled));
        ex.insert("chat_bot_reply_clips".into(), serde_json::json!(self.chat_bot_reply_clips));
        ex.insert("chat_bot_reply_polls".into(), serde_json::json!(self.chat_bot_reply_polls));
        ex.insert("minimize_to_tray".into(), serde_json::json!(self.minimize_to_tray));
        ex.insert("windows_autostart".into(), serde_json::json!(self.windows_autostart));
        st.extra = serde_json::Value::Object(ex);
    }

    fn apply_web_action(&mut self, act: WebAction) {
        match act.action.as_str() {
            "update_settings" => {
                let mut clip_changed = false;
                if let Some(obj) = act.settings.as_object() {
                    if let Some(v) = obj.get("vip_speed_mult").and_then(|x| x.as_f64()) { self.vip_speed_mult = (v as f32).clamp(0.5, 2.0); }
                    if let Some(v) = obj.get("ducking_level").and_then(|x| x.as_f64()) { self.ducking_level = (v as f32).clamp(0.05, 0.95); }
                    if let Some(v) = obj.get("alerts_enabled").and_then(|x| x.as_bool()) { self.alerts_enabled = v; }
                    if let Some(v) = obj.get("tts_msg_template").and_then(|x| x.as_str()) { self.tts_msg_template = v.to_string(); }
                    if let Some(v) = obj.get("audio_overlay_only").and_then(|x| x.as_bool()) { self.audio_overlay_only = v; }
                    if let Some(v) = obj.get("costream_enabled").and_then(|x| x.as_bool()) { self.costream_enabled = v; }
                    if let Some(v) = obj.get("costream_channels").and_then(|x| x.as_str()) { self.costream_channels = v.to_string(); }
                    if let Some(v) = obj.get("costream_prefix").and_then(|x| x.as_bool()) { self.costream_prefix = v; }
                    if let Some(v) = obj.get("donation_tts_template").and_then(|x| x.as_str()) { self.donation_tts_template = v.to_string(); }
                    if let Some(v) = obj.get("donation_tts_no_msg_template").and_then(|x| x.as_str()) { self.donation_tts_no_msg_template = v.to_string(); }
                    if let Some(v) = obj.get("donation_sfx_file").and_then(|x| x.as_str()) { self.donation_sfx_file = v.trim().to_string(); }
                    if let Some(v) = obj.get("donation_sfx_delay_secs").and_then(|x| x.as_f64()) { self.donation_sfx_delay_secs = (v as f32).clamp(0.0, 15.0); }
                    if let Some(v) = obj.get("follow_alert") {
                        if let Ok(fa) = serde_json::from_value::<AlertActionConfig>(v.clone()) {
                            self.follow_alert = fa;
                        }
                    }
                    if let Some(v) = obj.get("sub_alert") {
                        if let Ok(sa) = serde_json::from_value::<AlertActionConfig>(v.clone()) {
                            self.sub_alert = sa;
                        }
                    }
                    if let Some(v) = obj.get("tts_perms") {
                        if let Ok(p) = serde_json::from_value::<RolePermissions>(v.clone()) {
                            self.tts_perms = p;
                        }
                    }
                    if let Some(v) = obj.get("banned_words").and_then(|x| x.as_str()) { self.banned_words_csv = v.to_string(); }
                    if let Some(v) = obj.get("blacklist_users").and_then(|x| x.as_str()) { self.blacklist_users_csv = v.to_string(); }
                    if let Some(v) = obj.get("clip_output_dir").and_then(|x| x.as_str()) {
                        self.clip_output_text = v.trim().to_string();
                        if !self.clip_output_text.is_empty() {
                            self.clip_cfg.output_dir = PathBuf::from(&self.clip_output_text);
                            clip_changed = true;
                        }
                    }
                    if let Some(v) = obj.get("clip_hotkey_vk").and_then(|x| x.as_u64()) { self.clip_cfg.hotkey_vk = v as u16; clip_changed = true; }
                    if let Some(v) = obj.get("clip_buffer_seconds").and_then(|x| x.as_u64()) { self.clip_cfg.buffer_seconds = (v as u32).clamp(5, 60); clip_changed = true; }
                    if let Some(v) = obj.get("clip_fps").and_then(|x| x.as_u64()) { self.clip_cfg.fps = (v as u32).clamp(5, 30); clip_changed = true; }
                    if let Some(v) = obj.get("clip_scale_percent").and_then(|x| x.as_u64()) { self.clip_cfg.scale_percent = (v as u8).clamp(25, 100); clip_changed = true; }
                    if let Some(v) = obj.get("clip_jpeg_quality").and_then(|x| x.as_u64()) { self.clip_cfg.jpeg_quality = (v as u8).clamp(30, 95); clip_changed = true; }
                    if let Some(v) = obj.get("clip_record_mic").and_then(|x| x.as_bool()) { self.clip_cfg.record_mic_audio = v; clip_changed = true; }
                    if let Some(v) = obj.get("clip_record_system").and_then(|x| x.as_bool()) { self.clip_cfg.record_system_audio = v; clip_changed = true; }
                    if let Some(v) = obj.get("clip_sound_enabled").and_then(|x| x.as_bool()) { self.clip_cfg.sound_trigger_enabled = v; clip_changed = true; }
                    if let Some(v) = obj.get("clip_sound_threshold").and_then(|x| x.as_f64()) { self.clip_cfg.sound_trigger_threshold = (v as f32).clamp(0.1, 1.0); clip_changed = true; }
                    if let Some(v) = obj.get("clip_laughter_enabled").and_then(|x| x.as_bool()) { self.clip_cfg.laughter_trigger_enabled = v; clip_changed = true; }
                    if let Some(v) = obj.get("clip_laughter_threshold").and_then(|x| x.as_f64()) { self.clip_cfg.laughter_threshold = (v as f32).clamp(0.05, 0.5); clip_changed = true; }
                    if let Some(v) = obj.get("clip_system_audio_enabled").and_then(|x| x.as_bool()) { self.clip_cfg.system_audio_enabled = v; clip_changed = true; }
                    if let Some(v) = obj.get("clip_system_audio_threshold").and_then(|x| x.as_f64()) { self.clip_cfg.system_audio_threshold = (v as f32).clamp(0.1, 1.0); clip_changed = true; }
                    if let Some(v) = obj.get("clip_delay_secs").and_then(|x| x.as_f64()) { self.clip_delay_secs = (v as f32).clamp(0.0, 20.0); self.clip_cfg.post_trigger_delay_secs = self.clip_delay_secs; clip_changed = true; }
                    if let Some(v) = obj.get("clip_periodic_secs").and_then(|x| x.as_u64()) { self.clip_cfg.periodic_auto_clip_secs = (v as u32).min(300); clip_changed = true; }
                    if let Some(v) = obj.get("clip_on_chat_command").and_then(|x| x.as_bool()) { self.clip_on_chat_command = v; }
                    if let Some(v) = obj.get("auto_buffer_on_live").and_then(|x| x.as_bool()) { self.auto_buffer_on_live = v; }
                    if let Some(v) = obj.get("obs_ws_enabled").and_then(|x| x.as_bool()) { self.obs_ws_enabled = v; }
                    if let Some(v) = obj.get("obs_ws_port").and_then(|x| x.as_u64()) { self.obs_ws_port = (v as u16).max(1); }
                    if let Some(v) = obj.get("obs_ws_password").and_then(|x| x.as_str()) { self.obs_ws_password = v.to_string(); }
                    if let Some(v) = obj.get("obs_scene_name").and_then(|x| x.as_str()) { self.obs_scene_name = v.to_string(); }
                    if let Some(v) = obj.get("obs_auto_shorts").and_then(|x| x.as_bool()) { self.obs_auto_shorts = v; }
                    if let Some(v) = obj.get("obs_watch_dir").and_then(|x| x.as_str()) {
                        self.obs_watch_dir = v.to_string();
                        self.obs_seen_files.clear();
                    }
                    if let Some(v) = obj.get("goal_title").and_then(|x| x.as_str()) { self.goal_title = v.to_string(); }
                    if let Some(v) = obj.get("hype_enabled").and_then(|x| x.as_bool()) { self.hype_enabled = v; }
                    if let Some(v) = obj.get("minigames_enabled").and_then(|x| x.as_bool()) { self.minigames_enabled = v; }
                    if let Some(v) = obj.get("soundboard_chat_enabled").and_then(|x| x.as_bool()) { self.soundboard_chat_enabled = v; }
                    if let Some(v) = obj.get("soundboard_dir").and_then(|x| x.as_str()) {
                        self.soundboard_dir = v.to_string();
                        self.soundboard_items = scan_soundboard_dir(&self.soundboard_dir);
                    }
                    if let Some(v) = obj.get("soundboard_volume").and_then(|x| x.as_f64()) { self.soundboard_volume = (v as f32).clamp(0.0, 2.0); }
                    if let Some(v) = obj.get("chat_bot_broadcaster_id").and_then(|x| x.as_str()) { self.chat_bot_broadcaster_id = v.trim().to_string(); }
                    if let Some(v) = obj.get("chat_bot_client_id").and_then(|x| x.as_str()) { self.chat_bot_client_id = v.trim().to_string(); }
                    if let Some(v) = obj.get("chat_bot_client_secret").and_then(|x| x.as_str()) { self.chat_bot_client_secret = v.trim().to_string(); }
                    if let Some(v) = obj.get("chat_bot_enabled").and_then(|x| x.as_bool()) { self.chat_bot_enabled = v; }
                    if let Some(v) = obj.get("chat_bot_reply_clips").and_then(|x| x.as_bool()) { self.chat_bot_reply_clips = v; }
                    if let Some(v) = obj.get("chat_bot_reply_polls").and_then(|x| x.as_bool()) { self.chat_bot_reply_polls = v; }
                    if let Some(v) = obj.get("minimize_to_tray").and_then(|x| x.as_bool()) { self.minimize_to_tray = v; }
                }
                if clip_changed {
                    self.clip_engine.update_config(self.clip_cfg.clone());
                }
                self.sync_settings();
                self.persist_session();
                self.sync_web_state();
            }
            "clip_start" => {
                if !self.clip_output_text.trim().is_empty() {
                    self.clip_cfg.output_dir = PathBuf::from(self.clip_output_text.trim());
                }
                self.clip_engine.update_config(self.clip_cfg.clone());
                self.clip_engine.start_buffering();
                self.clip_status = "Arka plan kayit basladi.".to_string();
                self.clip_status_is_err = false;
                self.sync_web_state();
            }
            "clip_stop" => {
                self.clip_engine.stop_buffering();
                self.clip_status = "Buffer durduruldu.".to_string();
                self.clip_status_is_err = false;
                self.sync_web_state();
            }
            "clip_save" => {
                match self.save_clip_with_sidecar("Web") {
                    Ok(info) => {
                        self.clip_status = format!("Kaydedildi ({:.2} MB)", info.size_bytes as f64 / 1_048_576.0);
                        self.clip_status_is_err = false;
                    }
                    Err(err) => {
                        if !self.obs_ws_enabled {
                            self.clip_status = err.to_string();
                            self.clip_status_is_err = true;
                        }
                    }
                }
                self.sync_web_state();
            }
            "clip_calibrate" => {
                self.calibrating = true;
                self.cal_start = Some(Instant::now());
                self.cal_max_mic = 0.0;
                self.cal_max_sys = 0.0;
                self.clip_status = "5 sn kalibrasyon basladi...".to_string();
                self.clip_status_is_err = false;
                self.sync_web_state();
            }
            "obs_save_replay" => {
                let _ = self.cmd_tx.send(BackendCmd::ObsSaveReplay {
                    port: self.obs_ws_port,
                    password: self.obs_ws_password.clone(),
                });
            }
            "obs_start_replay" => {
                let _ = self.cmd_tx.send(BackendCmd::ObsStartReplay {
                    port: self.obs_ws_port,
                    password: self.obs_ws_password.clone(),
                });
            }
            "obs_set_scene" => {
                let scene = act.scene.trim().to_string();
                if !scene.is_empty() {
                    self.obs_scene_name = scene.clone();
                    self.persist_session();
                    let _ = self.cmd_tx.send(BackendCmd::ObsSetScene {
                        port: self.obs_ws_port,
                        password: self.obs_ws_password.clone(),
                        scene,
                    });
                }
            }
            "set_autostart" => {
                let enabled = act.muted.unwrap_or(false);
                self.windows_autostart = enabled;
                set_windows_autostart(enabled);
                self.sync_web_state();
            }
            "costream_sync" => {
                if let Some(obj) = act.settings.as_object() {
                    if let Some(v) = obj.get("costream_enabled").and_then(|x| x.as_bool()) { self.costream_enabled = v; }
                    if let Some(v) = obj.get("costream_channels").and_then(|x| x.as_str()) { self.costream_channels = v.to_string(); }
                    if let Some(v) = obj.get("costream_prefix").and_then(|x| x.as_bool()) { self.costream_prefix = v; }
                }
                self.persist_session();
                self.sync_web_state();
                let _ = self.cmd_tx.send(BackendCmd::SyncCostream {
                    enabled: self.costream_enabled,
                    channels_csv: self.costream_channels.clone(),
                    prefix: self.costream_prefix,
                });
            }
            "refresh_token" => {
                if !self.chat_bot_client_id.is_empty()
                    && !self.chat_bot_client_secret.is_empty()
                    && !self.chat_bot_refresh_token.is_empty()
                {
                    let _ = self.cmd_tx.send(BackendCmd::RefreshToken {
                        client_id: self.chat_bot_client_id.clone(),
                        client_secret: self.chat_bot_client_secret.clone(),
                        refresh_token: self.chat_bot_refresh_token.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    fn persist_session(&self) {
        save_session(&self.snapshot_session());
    }

    fn sync_settings(&self) {
        let mut s = self.live_settings.lock().unwrap();
        s.speed = self.speed;
        s.tts_volume = self.tts_volume;
        s.delay_seconds = self.delay_seconds as f64;
        s.device = self.selected_device_idx.map(|i| i.to_string());
        s.read_username = self.read_username;
        s.tts_msg_template = self.tts_msg_template.clone();
        s.muted = self.muted;
        s.audio_overlay_only = self.audio_overlay_only;
        s.vip_speed_mult = self.vip_speed_mult;
        s.tts_perms = self.tts_perms;
        s.ducking_enabled = self.ducking_enabled;
        s.ducking_level = self.ducking_level;
        s.alerts_enabled = self.alerts_enabled;
        s.follow_alert = self.follow_alert.clone();
        s.sub_alert = self.sub_alert.clone();
        s.donation_tts_template = self.donation_tts_template.clone();
        s.donation_tts_no_msg_template = self.donation_tts_no_msg_template.clone();
        s.donation_sfx_file = self.donation_sfx_file.trim().to_string();
        s.donation_sfx_delay_secs = self.donation_sfx_delay_secs;
        s.greeter_enabled = self.greeter_enabled;
        s.minigames_enabled = self.minigames_enabled;
        s.poll_separator = self.poll_separator.trim().to_string();
        s.hype_enabled = self.hype_enabled;
        s.hype_threshold = self.hype_threshold as usize;
        s.banned_words_csv = self.banned_words_csv.clone();
        s.blacklist_users_csv = self.blacklist_users_csv.clone();
        s.custom_commands = self.custom_commands.clone();
        s.chat_bot_enabled = self.chat_bot_enabled;
        s.chat_bot_token = self.chat_bot_token.clone();
        s.chat_bot_broadcaster_id = self.chat_bot_broadcaster_id.trim().to_string();
        s.chat_bot_reply_clips = self.chat_bot_reply_clips;
        s.chat_bot_reply_polls = self.chat_bot_reply_polls;
        s.soundboard_dir = self.soundboard_dir.trim().to_string();
        s.soundboard_volume = self.soundboard_volume;
        s.soundboard_cooldown_secs = self.soundboard_cooldown_secs;
        s.soundboard_delay_secs = self.soundboard_delay_secs;
        s.soundboard_device = self.soundboard_device;
        s.soundboard_chat_enabled = self.soundboard_chat_enabled;
        s.soundboard_perms = self.soundboard_perms;
        s.mute_hotkey_vk = self.mute_hotkey_vk;
        s.skip_hotkey_vk = self.skip_hotkey_vk;
        s.ptt_hotkey_vk = self.stt_cfg.ptt_vk;
        s.oauth_client_id = self.chat_bot_client_id.trim().to_string();
        s.oauth_client_secret = self.chat_bot_client_secret.trim().to_string();
        s.oauth_refresh_token = self.chat_bot_refresh_token.trim().to_string();
    }

    fn push_style_overlay(&self) {
        let _ = self
            .cmd_tx
            .send(BackendCmd::OverlayAlert(OverlayEvent::style_state(
                self.overlay_style.clone(),
            )));
    }

    fn push_goal_overlay(&self) {
        let goal = OverlayGoal {
            title: if self.goal_title.trim().is_empty() {
                "HEDEF".to_string()
            } else {
                self.goal_title.trim().to_string()
            },
            current: self.goal_current,
            target: self.goal_target.max(1),
            visible: self.goal_enabled,
        };
        let _ = self
            .cmd_tx
            .send(BackendCmd::OverlayAlert(OverlayEvent::goal_state(Some(goal))));
    }

    fn push_feed(&mut self, entry: FeedEntry) {
        self.feed.push_front(entry);
        while self.feed.len() > 150 {
            self.feed.pop_back();
        }
    }

    fn handle_stream_live(&mut self, live: bool) {
        let was_live = self.stream_is_live;
        self.stream_is_live = live;
        if live && self.auto_buffer_on_live {
            if self.obs_ws_enabled {
                if !was_live {
                    let _ = self.cmd_tx.send(BackendCmd::ObsStartReplay {
                        port: self.obs_ws_port,
                        password: self.obs_ws_password.clone(),
                    });
                    self.clip_status = "Yayin canli — OBS Replay Buffer baslatiliyor...".to_string();
                    self.clip_status_is_err = false;
                }
            } else if !self.clip_engine.is_buffering() {
                self.clip_cfg.output_dir = PathBuf::from(self.clip_output_text.trim());
                self.clip_engine.update_config(self.clip_cfg.clone());
                self.clip_engine.start_buffering();
                self.clip_status = "Yayin canli — buffer otomatik baslatildi.".to_string();
                self.clip_status_is_err = false;
                self.push_feed(FeedEntry {
                    kind: FeedKind::System,
                    user: "Klip".to_string(),
                    text: "Yayin basladi, klip buffer otomatik acildi.".to_string(),
                    tag: "canli",
                });
            }
        } else if !live && was_live && self.clip_engine.is_buffering() {
            self.push_feed(FeedEntry {
                kind: FeedKind::System,
                user: "Klip".to_string(),
                text: "Yayin kapandi (buffer manuel kapatilabilir).".to_string(),
                tag: "bilgi",
            });
        }
    }

    fn save_clip_with_sidecar(&mut self, reason: &str) -> Result<crate::clip_recorder::SavedClipInfo> {
        if self.obs_ws_enabled {
            let _ = self.cmd_tx.send(BackendCmd::ObsSaveReplay {
                port: self.obs_ws_port,
                password: self.obs_ws_password.clone(),
            });
            self.clip_status = format!("OBS Replay Buffer kaydediliyor ({reason})...");
            self.clip_status_is_err = false;
            self.push_feed(FeedEntry {
                kind: FeedKind::System,
                user: "OBS".to_string(),
                text: format!("Replay Buffer komutu gonderildi ({reason})."),
                tag: "klip",
            });
            return Err(anyhow::anyhow!("OBS Replay Buffer kullaniliyor"));
        }
        let info = self.clip_engine.save_instant_replay_with_reason(reason)?;
        let recent_chat: Vec<_> = {
            let mut st = self.stats.lock().unwrap();
            st.record_clip(&info.game_title, reason);
            st.recent_chat.iter().cloned().collect()
        };
        let _ = write_clip_sidecar(&info.path, &info.game_title, reason, &recent_chat);
        let _ = self.cmd_tx.send(BackendCmd::OverlayAlert(OverlayEvent::new(
            "clip",
            format!("{} ({})", info.game_title, reason),
        )));
        Ok(info)
    }

    fn drain_ui_events(&mut self) {
        let now = Instant::now();

        // 5-second smart audio threshold calibration
        if self.calibrating {
            self.cal_max_mic = self.cal_max_mic.max(self.clip_engine.mic_peak());
            self.cal_max_sys = self.cal_max_sys.max(poll_system_peak());
            if let Some(start) = self.cal_start {
                if start.elapsed() >= Duration::from_secs(5) {
                    self.calibrating = false;
                    self.cal_start = None;
                    let rec_mic = (self.cal_max_mic * 1.15).clamp(0.15, 0.95);
                    let rec_sys = (self.cal_max_sys * 1.15).clamp(0.15, 0.95);
                    self.clip_cfg.sound_trigger_threshold = rec_mic;
                    self.clip_cfg.system_audio_threshold = rec_sys;
                    self.clip_engine.update_config(self.clip_cfg.clone());
                    self.persist_session();
                    self.clip_status = format!(
                        "Kalibrasyon tamam: Mic esigi {:.2}, Sistem esigi {:.0}%",
                        rec_mic,
                        rec_sys * 100.0
                    );
                    self.clip_status_is_err = false;
                }
            }
        }

        // Sync live telemetry/settings to Web Dashboard every 500ms
        if self.last_web_sync.elapsed() >= Duration::from_millis(500) {
            self.last_web_sync = now;
            self.sync_web_state();
        }

        // Poll Kick live stats every 25s when logged in
        if !self.chat_bot_token.trim().is_empty()
            && self.last_live_stats_poll.elapsed() >= Duration::from_secs(25)
        {
            if let Ok(bid) = parse_broadcaster_id(&self.chat_bot_broadcaster_id) {
                self.last_live_stats_poll = now;
                let _ = self.cmd_tx.send(BackendCmd::PollLiveStats {
                    token: self.chat_bot_token.clone(),
                    broadcaster_id: bid,
                });
            }
        }

        // Watch OBS Replay Buffer folder for new videos and auto-export 9:16 Shorts
        if self.obs_auto_shorts
            && !self.obs_watch_dir.trim().is_empty()
            && self.last_obs_watch_poll.elapsed() >= Duration::from_secs(3)
        {
            self.last_obs_watch_poll = now;
            let watch_path = PathBuf::from(self.obs_watch_dir.trim());
            if let Ok(entries) = std::fs::read_dir(&watch_path) {
                let first_scan = self.obs_seen_files.is_empty();
                for entry in entries.flatten() {
                    let p = entry.path();
                    let ext = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default()
                        .to_lowercase();
                    if !matches!(ext.as_str(), "mp4" | "mkv" | "mov" | "flv") {
                        continue;
                    }
                    if self.obs_seen_files.insert(p.clone()) && !first_scan {
                        let cmd_tx = self.cmd_tx.clone();
                        let stt_cfg = self.stt_cfg.clone();
                        self.clip_status = format!("Yeni OBS klibi algilandi: {}", p.display());
                        self.clip_status_is_err = false;
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(2));
                            let msg = match export_vertical_short(&p, None) {
                                Ok(out) => {
                                    if stt_cfg.is_configured() {
                                        if let Ok(rt) = tokio::runtime::Runtime::new() {
                                            let _ = rt.block_on(generate_clip_srt(&stt_cfg, &out));
                                        }
                                    }
                                    OverlayEvent::new("alert", format!("9:16 hazir: {}", out.display()))
                                }
                                Err(err) => OverlayEvent::new("alert", format!("9:16 hata: {err}")),
                            };
                            let _ = cmd_tx.send(BackendCmd::OverlayAlert(msg));
                        });
                    }
                }
            }
        }

        // Periodic stream reminders
        if self.reminder_last_sent.len() != self.reminders.len() {
            self.reminder_last_sent.resize(self.reminders.len(), now);
        }
        for (i, rem) in self.reminders.iter().enumerate() {
            if !rem.enabled || rem.text.trim().is_empty() || rem.interval_mins == 0 {
                continue;
            }
            if self.reminder_last_sent[i].elapsed()
                >= Duration::from_secs(u64::from(rem.interval_mins) * 60)
            {
                self.reminder_last_sent[i] = now;
                let text = rem.text.clone();
                if rem.speak_tts {
                    let _ = self.cmd_tx.send(BackendCmd::Speak(TtsJob {
                        text: text.clone(),
                        speed_mult: 1.0,
                    }));
                }
                let _ = self
                    .cmd_tx
                    .send(BackendCmd::OverlayAlert(OverlayEvent::new("alert", text.clone())));
                if rem.send_chat && self.chat_bot_enabled {
                    if let Ok(bid) = parse_broadcaster_id(&self.chat_bot_broadcaster_id) {
                        let _ = self.cmd_tx.send(BackendCmd::SendChatMessage {
                            token: self.chat_bot_token.clone(),
                            broadcaster_id: bid,
                            text,
                        });
                    }
                }
            }
        }
        let mut due_clips = Vec::new();
        self.pending_clips.retain(|(when, reason)| {
            if now >= *when {
                due_clips.push(reason.clone());
                false
            } else {
                true
            }
        });
        for reason in due_clips {
            if !self.clip_engine.is_buffering() {
                continue;
            }
            match self.save_clip_with_sidecar(&reason) {
                Ok(info) => {
                    self.clip_status = format!(
                        "Gecikmeli klip ({reason}): {}",
                        info.path.display()
                    );
                    self.clip_status_is_err = false;
                    self.push_feed(FeedEntry {
                        kind: FeedKind::System,
                        user: "Klip".to_string(),
                        text: format!("{reason} -> {}", info.path.display()),
                        tag: "klip",
                    });
                }
                Err(err) => {
                    if !self.obs_ws_enabled {
                        self.clip_status = format!("Klip hatasi: {err}");
                        self.clip_status_is_err = true;
                    }
                }
            }
        }
        while let Ok(msg) = self.ui_rx.try_recv() {
            match msg {
                UiMsg::ModelStatus(status, ready) => {
                    self.model_status = status.clone();
                    self.model_ready = ready;
                    if ready {
                        self.push_feed(FeedEntry {
                            kind: FeedKind::System,
                            user: "Sistem".to_string(),
                            text: status,
                            tag: "model",
                        });
                    }
                }
                UiMsg::KickConnected(room_id) => {
                    self.connected_room = Some(room_id);
                    self.chatroom_id_text = room_id.to_string();
                    self.conn_status = format!("Baglandi (#{room_id})");
                    self.conn_is_error = false;
                    self.persist_session();
                }
                UiMsg::KickDisconnected => {
                    self.connected_room = None;
                    self.conn_status = "Baglanti kesildi.".to_string();
                    self.conn_is_error = false;
                }
                UiMsg::ConnError(err) => {
                    self.connected_room = None;
                    self.conn_status = err.clone();
                    self.conn_is_error = true;
                    self.push_feed(FeedEntry {
                        kind: FeedKind::Error,
                        user: "Hata".to_string(),
                        text: err,
                        tag: "hata",
                    });
                }
                UiMsg::Speaking(text) => {
                    self.now_speaking = Some(text);
                }
                UiMsg::Idle => {
                    self.now_speaking = None;
                }
                UiMsg::Feed(entry) => {
                    self.push_feed(entry);
                }
                UiMsg::PollUpdated(poll) => {
                    self.active_poll = poll;
                }
                UiMsg::OverlayStatus(running, status) => {
                    self.overlay_running = running;
                    self.overlay_status = status;
                }
                UiMsg::FolderPicked {
                    is_soundboard,
                    path,
                } => {
                    if is_soundboard {
                        self.soundboard_dir = path;
                        self.soundboard_items = scan_soundboard_dir(&self.soundboard_dir);
                        self.sync_settings();
                    } else {
                        self.clip_output_text = path.clone();
                        self.clip_cfg.output_dir = PathBuf::from(&path);
                        self.clip_engine.update_config(self.clip_cfg.clone());
                        self.clip_engine.load_recent_clips_from_disk(10);
                    }
                    self.persist_session();
                }
                UiMsg::ToggleMute => {
                    self.muted = !self.muted;
                    self.sync_settings();
                    self.persist_session();
                    if self.muted {
                        let _ = self.cmd_tx.send(BackendCmd::Skip);
                    }
                    self.push_feed(FeedEntry {
                        kind: FeedKind::System,
                        user: "Kisayol".to_string(),
                        text: if self.muted {
                            "TTS susturuldu.".to_string()
                        } else {
                            "TTS sesi acildi.".to_string()
                        },
                        tag: "tus",
                    });
                }
                UiMsg::ObsStatus(status, is_err) => {
                    self.clip_status = status.clone();
                    self.clip_status_is_err = is_err;
                    self.push_feed(FeedEntry {
                        kind: if is_err {
                            FeedKind::Error
                        } else {
                            FeedKind::System
                        },
                        user: "OBS".to_string(),
                        text: status,
                        tag: "obs",
                    });
                }
                UiMsg::ChatBotStatus(status, is_err) => {
                    self.chat_bot_status = status.clone();
                    self.chat_bot_status_is_err = is_err;
                    self.push_feed(FeedEntry {
                        kind: if is_err {
                            FeedKind::Error
                        } else {
                            FeedKind::System
                        },
                        user: "Bot".to_string(),
                        text: status,
                        tag: "bot",
                    });
                }
                UiMsg::KickOAuthDone(res) => {
                    self.chat_bot_logging_in = false;
                    match res {
                        Ok(tokens) => {
                            self.chat_bot_token = tokens.access_token;
                            if !tokens.refresh_token.is_empty() {
                                self.chat_bot_refresh_token = tokens.refresh_token;
                            }
                            if let Some(uid) = tokens.user_id {
                                self.chat_bot_broadcaster_id = uid.to_string();
                            }
                            if let Some(name) = tokens.username {
                                self.channel = name;
                            }
                            self.chat_bot_enabled = true;
                            self.chat_bot_status = "Kick hesabi baglandi!".to_string();
                            self.chat_bot_status_is_err = false;
                            self.sync_settings();
                            self.persist_session();
                            self.push_feed(FeedEntry {
                                kind: FeedKind::System,
                                user: "Bot".to_string(),
                                text: "Kick hesabi ile giris basarili, yanit botu aktif.".to_string(),
                                tag: "oauth",
                            });
                            if !self.channel.trim().is_empty() {
                                let chatroom_id = self
                                    .chatroom_id_text
                                    .trim()
                                    .parse::<u64>()
                                    .ok()
                                    .filter(|&id| id > 0);
                                let _ = self.cmd_tx.send(BackendCmd::Connect {
                                    channel: self.channel.trim().to_string(),
                                    chatroom_id,
                                });
                            }
                        }
                        Err(err) => {
                            self.chat_bot_status = format!("Giris hatasi: {err}");
                            self.chat_bot_status_is_err = true;
                            self.push_feed(FeedEntry {
                                kind: FeedKind::Error,
                                user: "Bot".to_string(),
                                text: format!("Kick giris hatasi: {err}"),
                                tag: "oauth",
                            });
                        }
                    }
                }
                UiMsg::GoalIncrement { kind, amount } => {
                    let matches_mode = self.goal_mode == "ikisi"
                        || (self.goal_mode == "takip" && kind == "takip")
                        || (self.goal_mode == "abone" && (kind == "abone" || kind == "hediye"));
                    if self.goal_enabled && matches_mode {
                        self.goal_current = self.goal_current.saturating_add(amount);
                        self.push_goal_overlay();
                        self.persist_session();
                    }
                }
                UiMsg::FollowersFetched(count) => {
                    if self.goal_mode == "takip" || self.goal_mode == "ikisi" {
                        self.goal_current = count;
                        self.push_goal_overlay();
                        self.persist_session();
                        self.push_feed(FeedEntry {
                            kind: FeedKind::System,
                            user: "Hedef".to_string(),
                            text: format!("Takipci sayisi kanaldan guncellendi: {count}"),
                            tag: "hedef",
                        });
                    }
                }
                UiMsg::LiveStats(st) => {
                    let is_live = st.is_live;
                    if let Some(fc) = st.followers_count {
                        if self.goal_mode == "takip" && (fc as u32) != self.goal_current {
                            self.goal_current = fc as u32;
                            self.push_goal_overlay();
                            self.persist_session();
                        }
                    }
                    self.live_stats = st;
                    if is_live != self.stream_is_live {
                        self.handle_stream_live(is_live);
                    }
                }
                UiMsg::RewardsLoaded(list) => {
                    self.rewards = list;
                }
                UiMsg::SttTranscript(res) => {
                    self.stt_recording = false;
                    match res {
                        Ok(text) => {
                            self.vc_test_input = text.clone();
                            if let Some((_, expanded)) =
                                match_voice_command(&self.voice_commands, &text)
                            {
                                if expanded.to_lowercase().starts_with("/sahne ")
                                    || expanded.to_lowercase().starts_with("/scene ")
                                {
                                    let scene = expanded
                                        .splitn(2, ' ')
                                        .nth(1)
                                        .unwrap_or_default()
                                        .trim()
                                        .to_string();
                                    let _ = self.cmd_tx.send(BackendCmd::ObsSetScene {
                                        port: self.obs_ws_port,
                                        password: self.obs_ws_password.clone(),
                                        scene: scene.clone(),
                                    });
                                    self.vc_status = format!("OBS sahne: {scene}");
                                    self.vc_status_is_err = false;
                                } else if let Ok(bid) =
                                    parse_broadcaster_id(&self.chat_bot_broadcaster_id)
                                {
                                    let _ = self.cmd_tx.send(BackendCmd::ExecuteBotAction {
                                        token: self.chat_bot_token.clone(),
                                        broadcaster_id: bid,
                                        action: expanded.clone(),
                                    });
                                    self.vc_status = format!("Sesli komut: {text} -> {expanded}");
                                    self.vc_status_is_err = false;
                                }
                            } else {
                                self.vc_status = format!("Algilandi (eslesmedi): '{text}'");
                                self.vc_status_is_err = true;
                            }
                        }
                        Err(err) => {
                            self.vc_status = format!("STT hatasi: {err}");
                            self.vc_status_is_err = true;
                        }
                    }
                }
                UiMsg::SrtStatus(status, is_err) => {
                    self.clip_status = status.clone();
                    self.clip_status_is_err = is_err;
                    self.push_feed(FeedEntry {
                        kind: if is_err {
                            FeedKind::Error
                        } else {
                            FeedKind::System
                        },
                        user: "Altyazi".to_string(),
                        text: status,
                        tag: "srt",
                    });
                }
                UiMsg::TriggerPtt => {}
                UiMsg::ChatMessageId { key, id } => {
                    if self.chat_msg_ids.len() > 400 {
                        self.chat_msg_ids.clear();
                    }
                    self.chat_msg_ids.insert(key, id);
                }
                UiMsg::WebSettingsChanged => {
                    let (speed, vol, delay, read_u, greet, duck, muted) = {
                        let s = self.live_settings.lock().unwrap();
                        (
                            s.speed,
                            s.tts_volume,
                            s.delay_seconds as f32,
                            s.read_username,
                            s.greeter_enabled,
                            s.ducking_enabled,
                            s.muted,
                        )
                    };
                    self.speed = speed;
                    self.tts_volume = vol;
                    self.delay_seconds = delay;
                    self.read_username = read_u;
                    self.greeter_enabled = greet;
                    self.ducking_enabled = duck;
                    self.muted = muted;
                    self.persist_session();
                    self.sync_web_state();
                }
                UiMsg::WebStateHandle(handle) => {
                    self.web_state = Some(handle);
                    self.sync_web_state();
                }
                UiMsg::WebActionPatch(act) => {
                    self.apply_web_action(act);
                }
                UiMsg::ExportStatus(status, is_err) => {
                    self.clip_status = status;
                    self.clip_status_is_err = is_err;
                }
                UiMsg::StreamLive(live) => {
                    self.handle_stream_live(live);
                }
                UiMsg::ChatClipTrigger { user, reason } => {
                    let is_hype = reason.starts_with("Chat hype");
                    if is_hype && !self.hype_enabled {
                        continue;
                    }
                    if !is_hype && !self.clip_on_chat_command {
                        continue;
                    }
                    let cooldown_ok = self
                        .last_chat_clip
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
                    if !cooldown_ok {
                        continue;
                    }
                    if !self.clip_engine.is_buffering() {
                        if !is_hype {
                            self.push_feed(FeedEntry {
                                kind: FeedKind::System,
                                user: "Klip".to_string(),
                                text: format!("{user} 'klip al' yazdi ama buffer kapali."),
                                tag: "klip",
                            });
                        }
                        continue;
                    }
                    let delay_secs = self.clip_delay_secs;
                    if delay_secs <= 0.0 {
                        match self.save_clip_with_sidecar(&reason) {
                            Ok(info) => {
                                self.last_chat_clip = Some(Instant::now());
                                self.clip_status = format!(
                                    "Otomatik klip ({reason}): {}",
                                    info.path.display()
                                );
                                self.clip_status_is_err = false;
                                self.push_feed(FeedEntry {
                                    kind: FeedKind::System,
                                    user: "Klip".to_string(),
                                    text: format!("{reason} -> {}", info.path.display()),
                                    tag: "klip",
                                });
                            }
                            Err(err) => {
                                if !self.obs_ws_enabled {
                                    self.clip_status = format!("Klip hatasi: {err}");
                                    self.clip_status_is_err = true;
                                } else {
                                    self.last_chat_clip = Some(Instant::now());
                                }
                            }
                        }
                    } else {
                        self.last_chat_clip = Some(Instant::now());
                        self.pending_clips
                            .push((Instant::now() + Duration::from_secs_f32(delay_secs), reason));
                    }
                }
            }
        }
    }
}

impl eframe::App for KickTtsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_ui_events();
        let ctx = ui.ctx().clone();

        // System tray menu & click events (web-only mode: always open browser dashboard)
        while let Ok(ev) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            if self.tray_show_id.as_ref() == Some(&ev.id) {
                open_web_dashboard(self.overlay_port);
            } else if self.tray_mute_id.as_ref() == Some(&ev.id) {
                self.muted = !self.muted;
                self.sync_settings();
                self.persist_session();
            } else if self.tray_quit_id.as_ref() == Some(&ev.id) {
                self.force_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
            if matches!(
                ev,
                tray_icon::TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            ) {
                open_web_dashboard(self.overlay_port);
            }
        }

        // Minimize to tray on close request
        if ctx.input(|i| i.viewport().close_requested()) && self.minimize_to_tray && !self.force_quit
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // Headless web-only mode: keep native viewport permanently hidden and render no UI.
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if self.clip_engine.is_buffering()
            || self.clip_engine.is_enrolling_keyword()
            || !self.pending_clips.is_empty()
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl KickTtsApp {
    fn render_tts_sidebar(&mut self, ui: &mut egui::Ui) -> bool {
        let mut settings_changed = false;

        card_frame().show(ui, |ui| {
            section_title(ui, "KICK BAGLANTISI");
            field_label(ui, "Kanal Adi (slug)");
            ui.add(
                egui::TextEdit::singleline(&mut self.channel)
                    .hint_text("ornek: baygorunmez")
                    .margin(Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(6.0);
            field_label_with_hint(ui, "Chatroom ID", "Cloudflare 403 olursa");
            ui.add(
                egui::TextEdit::singleline(&mut self.chatroom_id_text)
                    .hint_text("ornek: 30633950")
                    .margin(Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if primary_button(ui, "Baglan", 140.0).clicked() {
                    self.persist_session();
                    let parsed_id = self
                        .chatroom_id_text
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|&v| v > 0);
                    self.conn_status = "Baglaniliyor...".to_string();
                    self.conn_is_error = false;
                    let _ = self.cmd_tx.send(BackendCmd::Connect {
                        channel: self.channel.trim().to_string(),
                        chatroom_id: parsed_id,
                    });
                }
                if danger_button(ui, "Kes", 88.0).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::Disconnect);
                }
            });
            ui.add_space(6.0);
            let login_text = if self.chat_bot_logging_in {
                "Tarayicida giris bekleniyor..."
            } else if !self.chat_bot_token.trim().is_empty() {
                "Kick Hesabi Yeniden Bagla"
            } else {
                "Kick ile Giris Yap ve Baglan"
            };
            if ui
                .add_enabled(
                    !self.chat_bot_logging_in,
                    egui::Button::new(RichText::new(login_text).size(12.0).color(TEXT))
                        .fill(INPUT_BG)
                        .stroke(Stroke::new(1.0, ACCENT))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(ui.available_width(), 30.0)),
                )
                .clicked()
            {
                if self.chat_bot_client_id.trim().is_empty()
                    || self.chat_bot_client_secret.trim().is_empty()
                {
                    self.chat_bot_status =
                        "Once Yayin sekmesinde Client ID ve Secret gir.".to_string();
                    self.chat_bot_status_is_err = true;
                    self.tab = ActiveTab::Growth;
                } else {
                    self.chat_bot_logging_in = true;
                    self.chat_bot_status = "Tarayici aciliyor, lutfen izin ver...".to_string();
                    self.chat_bot_status_is_err = false;
                    self.persist_session();
                    let _ = self.cmd_tx.send(BackendCmd::KickOAuthLogin {
                        client_id: self.chat_bot_client_id.trim().to_string(),
                        client_secret: self.chat_bot_client_secret.trim().to_string(),
                    });
                }
            }
            if !self.chat_bot_status.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.chat_bot_status)
                        .size(11.0)
                        .color(if self.chat_bot_status_is_err {
                            DANGER
                        } else {
                            ACCENT
                        }),
                );
            }
            if !self.conn_status.is_empty() {
                ui.add_space(6.0);
                let c = if self.conn_is_error {
                    DANGER
                } else if self.connected_room.is_some() {
                    ACCENT
                } else {
                    MUTED
                };
                ui.label(RichText::new(&self.conn_status).size(12.0).color(c));
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "SES AYARLARI");
            field_label(ui, "Cikis Cihazi");
            let selected_label = self
                .selected_device_idx
                .and_then(|idx| {
                    self.devices
                        .iter()
                        .find(|(i, _)| *i == idx)
                        .map(|(i, name)| format!("[{i}] {name}"))
                })
                .unwrap_or_else(|| "Varsayilan Sistem Cihazi".to_string());

            egui::ComboBox::from_id_salt("audio_device_combo")
                .width(ui.available_width())
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_value(
                            &mut self.selected_device_idx,
                            None,
                            "Varsayilan Sistem Cihazi",
                        )
                        .clicked()
                    {
                        settings_changed = true;
                    }
                    for (idx, name) in &self.devices {
                        if ui
                            .selectable_value(
                                &mut self.selected_device_idx,
                                Some(*idx),
                                format!("[{idx}] {name}"),
                            )
                            .clicked()
                        {
                            settings_changed = true;
                        }
                    }
                });

            ui.add_space(8.0);
            if labeled_slider(
                ui,
                "TTS Ses Seviyesi",
                format!("{:.0}%", self.tts_volume * 100.0),
                &mut self.tts_volume,
                0.0..=2.0,
                Some(0.05),
            ) {
                settings_changed = true;
            }

            ui.add_space(6.0);
            if labeled_slider(
                ui,
                "Konusma Hizi",
                format!("{:.2}x", self.speed),
                &mut self.speed,
                0.5..=2.0,
                Some(0.05),
            ) {
                settings_changed = true;
            }

            ui.add_space(6.0);
            if labeled_slider(
                ui,
                "Silinme Kontrol Gecikmesi",
                format!("{:.1}s", self.delay_seconds),
                &mut self.delay_seconds,
                0.0..=10.0,
                Some(0.5),
            ) {
                settings_changed = true;
            }

            ui.add_space(6.0);
            if role_checkboxes(ui, "Kimler Okuyabilsin (TTS)", &mut self.tts_perms) {
                settings_changed = true;
            }

            ui.add_space(8.0);
            if ui
                .checkbox(&mut self.read_username, "Gonderen kullanici adini oku")
                .changed()
            {
                settings_changed = true;
            }
            if ui
                .checkbox(
                    &mut self.greeter_enabled,
                    "Yeni izleyiciye 'Hos geldin!' de (1 kez)",
                )
                .changed()
            {
                settings_changed = true;
            }
            if ui
                .checkbox(
                    &mut self.ducking_enabled,
                    "Auto-Ducking (TTS konusurken diger sesleri kis)",
                )
                .changed()
            {
                settings_changed = true;
            }
            if self.ducking_enabled {
                ui.add_space(4.0);
                if labeled_slider(
                    ui,
                    "Ducking Seviyesi (Diger sesler)",
                    format!("{:.0}%", self.ducking_level * 100.0),
                    &mut self.ducking_level,
                    0.05..=0.95,
                    Some(0.05),
                ) {
                    settings_changed = true;
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if danger_button(ui, "Atla (!skip)", 110.0).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::Skip);
                }
                let mute_label = if self.muted { "Sesi Ac" } else { "TTS Sustur" };
                let btn = if self.muted {
                    primary_button(ui, mute_label, 110.0)
                } else {
                    secondary_button(ui, mute_label, 110.0)
                };
                if btn.clicked() {
                    self.muted = !self.muted;
                    settings_changed = true;
                    if self.muted {
                        let _ = self.cmd_tx.send(BackendCmd::Skip);
                    }
                }
            });
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "HIZLI SES TESTI");
            ui.add(
                egui::TextEdit::multiline(&mut self.test_text)
                    .desired_rows(2)
                    .margin(Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(6.0);
            if primary_button(ui, "Simdi Oku", ui.available_width()).clicked() {
                let txt = self.test_text.trim().to_string();
                if !txt.is_empty() {
                    let _ = self.cmd_tx.send(BackendCmd::Speak(TtsJob {
                        text: txt,
                        speed_mult: 1.0,
                    }));
                }
            }
        });

        settings_changed
    }

    fn render_tts_main(&mut self, ui: &mut egui::Ui) {
        let (fill, stroke, label_text) = match &self.now_speaking {
            Some(t) => (ACCENT_DIM, Stroke::new(1.0, ACCENT), t.as_str()),
            None if self.muted => (DANGER_DIM, Stroke::new(1.0, DANGER), "TTS susturuldu"),
            None => (CARD, Stroke::new(1.0, BORDER), "Sessiz — mesaj bekleniyor"),
        };
        egui::Frame::NONE
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("SU AN OKUNAN").size(10.5).strong().color(MUTED));
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(label_text)
                                .size(14.5)
                                .color(if self.now_speaking.is_some() { TEXT } else { MUTED }),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if danger_button(ui, "Atla", 78.0).clicked() {
                            let _ = self.cmd_tx.send(BackendCmd::Skip);
                        }
                    });
                });
            });

        ui.add_space(14.0);
        ui.horizontal(|ui| {
            section_title(ui, "CANLI CHAT VE TTS AKISI");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} kayit", self.feed.len()))
                        .size(11.0)
                        .color(MUTED),
                );
            });
        });

        egui::ScrollArea::vertical()
            .id_salt("tts_main_feed_scroll")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .show(ui, |ui| {
                if self.feed.is_empty() {
                    empty_state(
                        ui,
                        "Henuz mesaj yok",
                        "Sol panelden Kick kanalina baglan veya 'Hizli Ses Testi' ile EMA Lightning'i dene.",
                    );
                }
                let mut mute_user_req: Option<String> = None;
                for item in &self.feed {
                    let (user_color, tag_bg, bg_color) = match item.kind {
                        FeedKind::Chat => (ACCENT, ACCENT_DIM, CARD),
                        FeedKind::Filtered => (MUTED, INPUT_BG, SIDEBAR_BG),
                        FeedKind::Deleted => (WARN, WARN_DIM, SIDEBAR_BG),
                        FeedKind::System => (WARN, WARN_DIM, CARD),
                        FeedKind::Error => (DANGER, DANGER_DIM, CARD),
                    };
                    egui::Frame::NONE
                        .fill(bg_color)
                        .stroke(Stroke::new(1.0, BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&item.user)
                                        .strong()
                                        .size(12.5)
                                        .color(user_color),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        egui::Frame::NONE
                                            .fill(tag_bg)
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::symmetric(7, 2))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(item.tag)
                                                        .size(10.0)
                                                        .strong()
                                                        .color(user_color),
                                                );
                                            });
                                        if matches!(item.kind, FeedKind::Chat) {
                                            ui.add_space(4.0);
                                            if ui.small_button("Sustur").clicked() {
                                                mute_user_req = Some(item.user.clone());
                                            }
                                            if !self.chat_bot_token.trim().is_empty() {
                                                if let Ok(bid) = parse_broadcaster_id(
                                                    &self.chat_bot_broadcaster_id,
                                                ) {
                                                    if ui.small_button("TO 5dk").clicked() {
                                                        let _ = self.cmd_tx.send(
                                                            BackendCmd::ExecuteBotAction {
                                                                token: self.chat_bot_token.clone(),
                                                                broadcaster_id: bid,
                                                                action: format!(
                                                                    "/timeout {} 5",
                                                                    item.user
                                                                ),
                                                            },
                                                        );
                                                    }
                                                    if ui.small_button("Ban").clicked() {
                                                        let _ = self.cmd_tx.send(
                                                            BackendCmd::ExecuteBotAction {
                                                                token: self.chat_bot_token.clone(),
                                                                broadcaster_id: bid,
                                                                action: format!(
                                                                    "/ban {}",
                                                                    item.user
                                                                ),
                                                            },
                                                        );
                                                    }
                                                    let msg_key = format!("{}|{}", item.user, item.text);
                                                    if let Some(mid) = self.chat_msg_ids.get(&msg_key) {
                                                        if ui.small_button("Sil").clicked() {
                                                            let _ = self.cmd_tx.send(
                                                                BackendCmd::ExecuteBotAction {
                                                                    token: self.chat_bot_token.clone(),
                                                                    broadcaster_id: bid,
                                                                    action: format!("/sil {mid}"),
                                                                },
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    },
                                );
                            });
                            ui.add_space(2.0);
                            ui.label(RichText::new(&item.text).size(13.0).color(TEXT));
                        });
                    ui.add_space(6.0);
                }
                if let Some(target_user) = mute_user_req {
                    let needle = target_user.trim().to_lowercase();
                    if !needle.is_empty() {
                        let exists = self
                            .blacklist_users_csv
                            .split(',')
                            .any(|u| u.trim().to_lowercase() == needle);
                        if !exists {
                            if self.blacklist_users_csv.trim().is_empty() {
                                self.blacklist_users_csv = needle.clone();
                            } else {
                                self.blacklist_users_csv =
                                    format!("{}, {}", self.blacklist_users_csv.trim(), needle);
                            }
                            self.sync_settings();
                            self.persist_session();
                            self.push_feed(FeedEntry {
                                kind: FeedKind::System,
                                user: "Kara Liste".to_string(),
                                text: format!("{target_user} susturuldu (TTS + Soundboard)."),
                                tag: "engel",
                            });
                        }
                    }
                }
            });
    }

    fn render_clipper_sidebar(&mut self, ui: &mut egui::Ui) {
        let mut cfg_changed = false;
        let buffering = self.clip_engine.is_buffering();
        let ram_mb = self.clip_engine.buffer_ram_bytes() as f64 / 1_048_576.0;
        let frames = self.clip_engine.buffered_frames();
        let peak = self.clip_engine.mic_peak();

        card_frame().show(ui, |ui| {
            section_title(ui, "KLIP BUFFER");

            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 8.0) * 0.5;
                if buffering {
                    if danger_button(ui, "Buffer Durdur", half_w).clicked() {
                        self.clip_engine.stop_buffering();
                        self.clip_status = "Buffer durduruldu.".to_string();
                        self.clip_status_is_err = false;
                    }
                    if primary_button(ui, "Anlik Klip Al", half_w).clicked() {
                        match self.save_clip_with_sidecar("Manuel") {
                            Ok(info) => {
                                self.clip_status = format!(
                                    "Kaydedildi ({:.2} MB) + chat baglami",
                                    info.size_bytes as f64 / 1_048_576.0
                                );
                                self.clip_status_is_err = false;
                            }
                            Err(err) => {
                                if !self.obs_ws_enabled {
                                    self.clip_status = err.to_string();
                                    self.clip_status_is_err = true;
                                }
                            }
                        }
                    }
                } else {
                    if primary_button(ui, "Buffer Baslat", half_w).clicked() {
                        self.clip_cfg.output_dir = PathBuf::from(self.clip_output_text.trim());
                        self.clip_engine.update_config(self.clip_cfg.clone());
                        self.clip_engine.start_buffering();
                        self.clip_status = "Arka plan kayit basladi.".to_string();
                        self.clip_status_is_err = false;
                    }
                    if secondary_button(ui, "Anlik Klip Al", half_w).clicked() {
                        match self.save_clip_with_sidecar("Manuel") {
                            Ok(info) => {
                                self.clip_status = format!(
                                    "Kaydedildi ({:.2} MB)",
                                    info.size_bytes as f64 / 1_048_576.0
                                );
                                self.clip_status_is_err = false;
                            }
                            Err(err) => {
                                if !self.obs_ws_enabled {
                                    self.clip_status = err.to_string();
                                    self.clip_status_is_err = true;
                                }
                            }
                        }
                    }
                }
            });

            ui.add_space(10.0);

            ui.horizontal(|ui| {
                mini_stat(ui, "RAM", &format!("{ram_mb:.1} MB"));
                ui.add_space(6.0);
                mini_stat(ui, "KARE", &format!("{frames}"));
                ui.add_space(6.0);
                mini_stat(ui, "DURUM", if buffering { "KAYITTA" } else { "KAPALI" });
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mikrofon").size(11.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0}%", (peak * 100.0).min(100.0)))
                            .size(11.0)
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(2.0);
            let bar_w = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 6.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::same(3), INPUT_BG);
            let fill_w = rect.width() * peak.clamp(0.0, 1.0);
            if fill_w > 1.0 {
                let mut frect = rect;
                frect.max.x = rect.min.x + fill_w;
                let color = if peak > 0.75 {
                    DANGER
                } else if peak > 0.45 {
                    WARN
                } else {
                    ACCENT
                };
                ui.painter().rect_filled(frect, CornerRadius::same(3), color);
            }

            if let Some(reason) = self.clip_engine.last_trigger_reason() {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("Son tetik: {reason}")).size(11.5).color(ACCENT));
            }
            if let Some(err) = self.clip_engine.last_error() {
                ui.add_space(4.0);
                ui.label(RichText::new(err).size(11.5).color(DANGER));
            }
            if !self.clip_status.is_empty() {
                ui.add_space(4.0);
                let c = if self.clip_status_is_err { DANGER } else { ACCENT };
                ui.label(RichText::new(&self.clip_status).size(11.5).color(c));
            }

            ui.add_space(10.0);
            field_label_with_hint(ui, "Kayit Klasoru (Tam Yol)", "Otomatik kaydedilir");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.clip_output_text)
                        .hint_text(r"ornek: D:\Videolar\Klipler")
                        .margin(Margin::symmetric(10, 6))
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                let trimmed = self.clip_output_text.trim();
                if !trimmed.is_empty() {
                    self.clip_cfg.output_dir = PathBuf::from(trimmed);
                    self.persist_session();
                    cfg_changed = true;
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 8.0) * 0.5;
                if secondary_button(ui, "Klasor Sec...", half_w).clicked() {
                    spawn_folder_dialog(
                        self.clip_output_text.trim().to_string(),
                        false,
                        self.ui_tx.clone(),
                        ui.ctx().clone(),
                    );
                }
                if secondary_button(ui, "Klasoru Ac", half_w).clicked() {
                    let target = self.clip_output_text.trim();
                    if !target.is_empty() {
                        let _ = std::fs::create_dir_all(target);
                        #[cfg(windows)]
                        {
                            let _ = std::process::Command::new("explorer").arg(target).spawn();
                        }
                    }
                }
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Global Kisayol").size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("clip_hotkey_combo")
                        .width(100.0)
                        .selected_text(hotkey_label(self.clip_cfg.hotkey_vk))
                        .show_ui(ui, |ui| {
                            for &(label, vk) in HOTKEY_OPTIONS {
                                if ui
                                    .selectable_value(&mut self.clip_cfg.hotkey_vk, vk, label)
                                    .clicked()
                                {
                                    cfg_changed = true;
                                }
                            }
                        });
                });
            });

            ui.add_space(8.0);
            if labeled_slider_u32(
                ui,
                "Tampon Suresi",
                format!("{} sn", self.clip_cfg.buffer_seconds),
                &mut self.clip_cfg.buffer_seconds,
                5..=60,
            ) {
                cfg_changed = true;
            }
            ui.add_space(6.0);
            if labeled_slider_u32(
                ui,
                "Kare Hizi (FPS)",
                format!("{} fps", self.clip_cfg.fps),
                &mut self.clip_cfg.fps,
                5..=30,
            ) {
                cfg_changed = true;
            }
            ui.add_space(6.0);
            let mut scale_u32 = u32::from(self.clip_cfg.scale_percent);
            if labeled_slider_u32(
                ui,
                "Cozunurluk Olcegi",
                format!("{}%", scale_u32),
                &mut scale_u32,
                25..=100,
            ) {
                self.clip_cfg.scale_percent = scale_u32 as u8;
                cfg_changed = true;
            }
            ui.add_space(6.0);
            let mut q_u32 = u32::from(self.clip_cfg.jpeg_quality);
            if labeled_slider_u32(ui, "JPEG Kalite", format!("{q_u32}"), &mut q_u32, 30..=95) {
                self.clip_cfg.jpeg_quality = q_u32 as u8;
                cfg_changed = true;
            }

            ui.add_space(8.0);
            if ui
                .checkbox(
                    &mut self.auto_buffer_on_live,
                    "Yayin aciksa buffer'i otomatik baslat",
                )
                .changed()
            {
                self.persist_session();
            }
            if ui
                .checkbox(
                    &mut self.clip_cfg.record_mic_audio,
                    "Mikrofon sesini (.wav) kaydet",
                )
                .changed()
            {
                cfg_changed = true;
            }
            if ui
                .checkbox(
                    &mut self.clip_cfg.record_system_audio,
                    "Oyun + Discord sesini (Loopback) kaydet",
                )
                .changed()
            {
                cfg_changed = true;
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "OTOMATIK TETIKLEYICILER");

            if ui
                .checkbox(
                    &mut self.clip_on_chat_command,
                    "Chate 'klip al' / '!klip' yazilinca klip al",
                )
                .changed()
            {
                self.persist_session();
            }
            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.clip_cfg.sound_trigger_enabled,
                    "Yuksek seste otomatik klip al",
                )
                .changed()
            {
                cfg_changed = true;
            }
            if self.clip_cfg.sound_trigger_enabled {
                ui.add_space(4.0);
                if labeled_slider(
                    ui,
                    "Ses Esigi",
                    format!("{:.2}", self.clip_cfg.sound_trigger_threshold),
                    &mut self.clip_cfg.sound_trigger_threshold,
                    0.1..=1.0,
                    Some(0.05),
                ) {
                    cfg_changed = true;
                }
            }

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.clip_cfg.laughter_trigger_enabled,
                    "Kahkaha algilayinca klip al",
                )
                .changed()
            {
                cfg_changed = true;
            }
            if self.clip_cfg.laughter_trigger_enabled {
                ui.add_space(4.0);
                if labeled_slider(
                    ui,
                    "Kahkaha Hassasiyeti",
                    format!("{:.2}", self.clip_cfg.laughter_threshold),
                    &mut self.clip_cfg.laughter_threshold,
                    0.05..=0.5,
                    Some(0.01),
                ) {
                    cfg_changed = true;
                }
            }

            ui.add_space(6.0);
            if labeled_slider(
                ui,
                "Klip Gecikmesi (Sonrasini yakala)",
                format!("{:.1}s", self.clip_delay_secs),
                &mut self.clip_delay_secs,
                0.0..=20.0,
                Some(0.5),
            ) {
                self.clip_cfg.post_trigger_delay_secs = self.clip_delay_secs;
                cfg_changed = true;
                self.persist_session();
            }
            ui.add_space(6.0);
            let per_label = if self.clip_cfg.periodic_auto_clip_secs == 0 {
                "Kapali".to_string()
            } else {
                format!("{} sn", self.clip_cfg.periodic_auto_clip_secs)
            };
            if labeled_slider_u32(
                ui,
                "Periyodik Klip",
                per_label,
                &mut self.clip_cfg.periodic_auto_clip_secs,
                0..=300,
            ) {
                cfg_changed = true;
            }

            ui.add_space(8.0);
            if ui
                .checkbox(
                    &mut self.clip_cfg.keyword_trigger_enabled,
                    "Anahtar kelime soylenince klip al",
                )
                .changed()
            {
                cfg_changed = true;
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.clip_keyword_name)
                        .hint_text("ornek: klip al")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(ui.available_width() - 128.0),
                );
                let enrolling = self.clip_engine.is_enrolling_keyword();
                let label = if enrolling { "Dinleniyor..." } else { "Kaydet (1.4s)" };
                if ui
                    .add_enabled(
                        !enrolling,
                        egui::Button::new(RichText::new(label).size(12.0).color(TEXT))
                            .fill(INPUT_BG)
                            .stroke(Stroke::new(1.0, BORDER_STRONG))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(118.0, 28.0)),
                    )
                    .clicked()
                {
                    let name = self.clip_keyword_name.trim().to_string();
                    if let Err(err) = self.clip_engine.enroll_keyword_async(name) {
                        self.clip_status = err.to_string();
                        self.clip_status_is_err = true;
                    } else {
                        self.clip_keyword_name.clear();
                    }
                }
            });
            for kw in self.clip_engine.keywords() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&kw.name).size(12.0).color(ACCENT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Sil").clicked() {
                            self.clip_engine.remove_keyword(&kw.name);
                            self.persist_session();
                        }
                    });
                });
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "OBS REPLAY BUFFER (WEBSOCKET)");
            if ui
                .checkbox(
                    &mut self.obs_ws_enabled,
                    "Klipleri dogrudan OBS Replay Buffer ile kaydet",
                )
                .changed()
            {
                self.persist_session();
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Port").size(12.0).color(MUTED));
                let mut port_val = self.obs_ws_port as u32;
                if ui
                    .add(egui::DragValue::new(&mut port_val).range(1..=65535))
                    .changed()
                {
                    self.obs_ws_port = port_val as u16;
                    self.persist_session();
                }
                ui.add_space(8.0);
                ui.label(RichText::new("Sifre").size(12.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.obs_ws_password)
                            .password(true)
                            .hint_text("opsiyonel")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    self.persist_session();
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 8.0) * 0.5;
                if primary_button(ui, "Replay Kaydet", half_w).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::ObsSaveReplay {
                        port: self.obs_ws_port,
                        password: self.obs_ws_password.clone(),
                    });
                }
                if secondary_button(ui, "Replay Baslat", half_w).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::ObsStartReplay {
                        port: self.obs_ws_port,
                        password: self.obs_ws_password.clone(),
                    });
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Sahne").size(12.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.obs_scene_name)
                        .hint_text("Oyun / Sohbet")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(ui.available_width() - 68.0),
                );
                if secondary_button(ui, "Gecis", 60.0).clicked() {
                    let scene = self.obs_scene_name.trim().to_string();
                    if !scene.is_empty() {
                        let _ = self.cmd_tx.send(BackendCmd::ObsSetScene {
                            port: self.obs_ws_port,
                            password: self.obs_ws_password.clone(),
                            scene,
                        });
                        self.persist_session();
                    }
                }
            });
            ui.add_space(6.0);
            if ui
                .checkbox(&mut self.obs_auto_shorts, "Yeni OBS kliplerini otomatik 9:16 yap")
                .changed()
            {
                self.persist_session();
            }
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.obs_watch_dir)
                        .hint_text(r"OBS Replay klasoru (ornek: D:\Videos)")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                self.obs_seen_files.clear();
                self.persist_session();
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "SISTEM VE UYGULAMA SESI (DISCORD / OYUN)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cal_label = if self.calibrating { "Olculuyor..." } else { "5sn Kalibre" };
                    if ui
                        .add_enabled(
                            !self.calibrating,
                            egui::Button::new(RichText::new(cal_label).size(11.0).color(TEXT))
                                .fill(INPUT_BG)
                                .stroke(Stroke::new(1.0, BORDER_STRONG))
                                .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        self.calibrating = true;
                        self.cal_start = Some(Instant::now());
                        self.cal_max_mic = 0.0;
                        self.cal_max_sys = 0.0;
                        self.clip_status = "5 sn boyunca konus/ses cal...".to_string();
                        self.clip_status_is_err = false;
                    }
                });
            });
            let sys_peak = poll_system_peak();
            if ui
                .checkbox(
                    &mut self.clip_cfg.system_audio_enabled,
                    format!("Tum sistem sesi (Discord+Oyun) [{:.0}%]", sys_peak * 100.0),
                )
                .changed()
            {
                cfg_changed = true;
            }
            if self.clip_cfg.system_audio_enabled {
                ui.add_space(4.0);
                if labeled_slider(
                    ui,
                    "Sistem Sesi Esigi",
                    format!("{:.0}%", self.clip_cfg.system_audio_threshold * 100.0),
                    &mut self.clip_cfg.system_audio_threshold,
                    0.1..=1.0,
                    Some(0.05),
                ) {
                    cfg_changed = true;
                }
            }
            ui.add_space(8.0);
            if self
                .last_audio_scan
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                self.detected_audio_apps = poll_active_audio_apps();
                self.last_audio_scan = Some(Instant::now());
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_app_exe)
                        .hint_text("ornek: Discord.exe")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(ui.available_width() - 82.0),
                );
                if secondary_button(ui, "Ekle", 74.0).clicked() {
                    let exe = self.new_app_exe.trim().to_string();
                    if !exe.is_empty()
                        && !self
                            .clip_cfg
                            .app_audio_rules
                            .iter()
                            .any(|r| r.exe_name.eq_ignore_ascii_case(&exe))
                    {
                        self.clip_cfg.app_audio_rules.push(AppAudioRule {
                            exe_name: exe,
                            threshold: 0.65,
                            enabled: true,
                        });
                        self.new_app_exe.clear();
                        cfg_changed = true;
                    }
                }
            });

            if !self.detected_audio_apps.is_empty() {
                ui.add_space(6.0);
                field_label(ui, "Acik ses uygulamalari:");
                ui.horizontal_wrapped(|ui| {
                    for app in &self.detected_audio_apps {
                        let label = format!("+ {} ({:.0}%)", app.exe_name, app.peak * 100.0);
                        if ui.small_button(label).clicked()
                            && !self
                                .clip_cfg
                                .app_audio_rules
                                .iter()
                                .any(|r| r.exe_name.eq_ignore_ascii_case(&app.exe_name))
                        {
                            self.clip_cfg.app_audio_rules.push(AppAudioRule {
                                exe_name: app.exe_name.clone(),
                                threshold: 0.65,
                                enabled: true,
                            });
                            cfg_changed = true;
                        }
                    }
                });
            }

            let mut rm_rule = None;
            for (idx, rule) in self.clip_cfg.app_audio_rules.iter_mut().enumerate() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut rule.enabled, &rule.exe_name).changed() {
                        cfg_changed = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Sil").clicked() {
                            rm_rule = Some(idx);
                        }
                    });
                });
                if labeled_slider(
                    ui,
                    "Ses Esigi",
                    format!("{:.0}%", rule.threshold * 100.0),
                    &mut rule.threshold,
                    0.1..=1.0,
                    Some(0.05),
                ) {
                    cfg_changed = true;
                }
            }
            if let Some(i) = rm_rule {
                self.clip_cfg.app_audio_rules.remove(i);
                cfg_changed = true;
            }
        });

        if cfg_changed {
            self.clip_engine.update_config(self.clip_cfg.clone());
            self.persist_session();
        }
    }

    fn render_clipper_main(&mut self, ui: &mut egui::Ui) {
        let clips: Vec<_> = self.clip_engine.saved_clips().into_iter().take(10).collect();
        let mut delete_idx: Option<usize> = None;

        ui.horizontal(|ui| {
            section_title(ui, "SON 10 KLIP");
            ui.add_space(10.0);
            egui::ComboBox::from_id_salt("short_layout_combo")
                .selected_text(self.short_layout.label())
                .width(155.0)
                .show_ui(ui, |ui| {
                    for mode in [
                        ShortLayout::BlurBg,
                        ShortLayout::CropCenter,
                        ShortLayout::SplitCamTop,
                    ] {
                        if ui
                            .selectable_value(&mut self.short_layout, mode, mode.label())
                            .changed()
                        {
                            self.persist_session();
                        }
                    }
                });
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.short_title_text)
                        .hint_text("9:16 baslik bandi (opsiyonel)")
                        .margin(Margin::symmetric(8, 3))
                        .desired_width(180.0),
                )
                .changed()
            {
                self.persist_session();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} klip", clips.len()))
                        .size(11.0)
                        .color(MUTED),
                );
            });
        });

        egui::ScrollArea::vertical()
            .id_salt("clip_main_list_scroll")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .show(ui, |ui| {
                if clips.is_empty() {
                    empty_state(
                        ui,
                        "Henuz klip kaydedilmedi",
                        &format!(
                            "Sol panelden 'Buffer Baslat'a bas. Ardindan {} tusuna basabilir, 'Anlik Klip Al' diyebilir veya chate 'klip al' yazabilirsin.",
                            hotkey_label(self.clip_cfg.hotkey_vk)
                        ),
                    );
                }
                for (idx, clip) in clips.iter().enumerate() {
                    egui::Frame::NONE
                        .fill(CARD)
                        .stroke(Stroke::new(1.0, BORDER))
                        .corner_radius(CornerRadius::same(11))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&clip.game_title)
                                        .strong()
                                        .size(14.0)
                                        .color(ACCENT),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(&clip.created_at)
                                                .size(11.5)
                                                .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(format!(
                                    "{} kare  |  {:.2} MB  |  {}",
                                    clip.frames,
                                    clip.size_bytes as f64 / 1_048_576.0,
                                    clip.reason
                                ))
                                .size(12.0)
                                .color(MUTED),
                            );
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(clip.path.to_string_lossy().as_ref())
                                    .size(11.0)
                                    .color(TEXT),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if secondary_button(ui, "Ac", 62.0).clicked() {
                                    #[cfg(windows)]
                                    {
                                        let _ = std::process::Command::new("cmd")
                                            .args([
                                                "/C",
                                                "start",
                                                "",
                                                &clip.path.to_string_lossy(),
                                            ])
                                            .spawn();
                                    }
                                }
                                if secondary_button(ui, "Klasor", 72.0).clicked() {
                                    #[cfg(windows)]
                                    {
                                        let _ = std::process::Command::new("explorer")
                                            .arg(format!(
                                                "/select,{}",
                                                clip.path.to_string_lossy()
                                            ))
                                            .spawn();
                                    }
                                }
                                if primary_button(ui, "9:16 MP4", 94.0).clicked() {
                                    let avi = clip.path.clone();
                                    let wav = clip.audio_path.clone();
                                    let layout = self.short_layout;
                                    let title = if self.short_title_text.trim().is_empty() {
                                        None
                                    } else {
                                        Some(self.short_title_text.trim().to_string())
                                    };
                                    self.clip_status = "9:16 Shorts MP4 uretiliyor...".to_string();
                                    self.clip_status_is_err = false;
                                    let cmd_tx = self.cmd_tx.clone();
                                    std::thread::spawn(move || {
                                        let msg = match export_vertical_short_with_options(
                                            &avi,
                                            wav.as_deref(),
                                            layout,
                                            title.as_deref(),
                                        ) {
                                            Ok(out) => OverlayEvent::new(
                                                "alert",
                                                format!("9:16 hazir: {}", out.display()),
                                            ),
                                            Err(err) => OverlayEvent::new(
                                                "alert",
                                                format!("9:16 hata: {err}"),
                                            ),
                                        };
                                        let _ = cmd_tx.send(BackendCmd::OverlayAlert(msg));
                                    });
                                }
                                if secondary_button(ui, "SRT", 52.0).clicked() {
                                    let _ = self.cmd_tx.send(BackendCmd::GenerateSrt {
                                        cfg: self.stt_cfg.clone(),
                                        video_path: clip.path.clone(),
                                    });
                                    self.clip_status = "Turkce altyazi (.srt) uretiliyor...".to_string();
                                    self.clip_status_is_err = false;
                                }
                                if danger_button(ui, "Sil", 62.0).clicked() {
                                    delete_idx = Some(idx);
                                }
                            });
                        });
                    ui.add_space(8.0);
                }
            });

        if let Some(idx) = delete_idx {
            self.clip_engine.delete_clip(idx);
        }
    }

    fn render_growth_sidebar(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;

        card_frame().show(ui, |ui| {
            section_title(ui, "PROFILLER (OYUN / SOHBET)");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .hint_text("ornek: Oyun, Sohbet")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(ui.available_width() - 94.0),
                );
                if primary_button(ui, "Kaydet", 86.0).clicked() {
                    let snap = self.snapshot_session();
                    let target = if !self.new_profile_name.trim().is_empty() {
                        self.new_profile_name.trim().to_string()
                    } else {
                        self.selected_profile.clone()
                    };
                    match save_named_profile(&target, &snap) {
                        Ok(()) => {
                            self.selected_profile = target.clone();
                            self.new_profile_name.clear();
                            self.profile_list = list_profiles();
                            self.profile_status = format!("Kaydedildi: {target}");
                        }
                        Err(err) => {
                            self.profile_status = err.to_string();
                        }
                    }
                }
            });
            if !self.profile_list.is_empty() {
                ui.add_space(6.0);
                let sel_label = if self.selected_profile.is_empty() {
                    "Profil sec..."
                } else {
                    self.selected_profile.as_str()
                };
                egui::ComboBox::from_id_salt("profile_select_combo")
                    .width(ui.available_width())
                    .selected_text(sel_label)
                    .show_ui(ui, |ui| {
                        for name in &self.profile_list {
                            ui.selectable_value(
                                &mut self.selected_profile,
                                name.clone(),
                                name,
                            );
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let half_w = (ui.available_width() - 8.0) * 0.5;
                    if secondary_button(ui, "Yukle", half_w).clicked()
                        && !self.selected_profile.is_empty()
                    {
                        if let Some(data) = load_named_profile(&self.selected_profile) {
                            let name = self.selected_profile.clone();
                            self.apply_session(data);
                            self.profile_status = format!("Yuklendi: {name}");
                            changed = true;
                        }
                    }
                    if danger_button(ui, "Sil", half_w).clicked()
                        && !self.selected_profile.is_empty()
                    {
                        delete_named_profile(&self.selected_profile);
                        self.profile_status = format!("Silindi: {}", self.selected_profile);
                        self.selected_profile.clear();
                        self.profile_list = list_profiles();
                    }
                });
            }
            if !self.profile_status.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&self.profile_status).size(11.5).color(ACCENT));
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "GLOBAL KISAYOLLAR");
            ui.horizontal(|ui| {
                ui.label(RichText::new("TTS Sustur / Ac").size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("mute_hotkey_combo")
                        .width(96.0)
                        .selected_text(hotkey_label(self.mute_hotkey_vk))
                        .show_ui(ui, |ui| {
                            for &(label, vk) in HOTKEY_OPTIONS {
                                if ui
                                    .selectable_value(&mut self.mute_hotkey_vk, vk, label)
                                    .clicked()
                                {
                                    changed = true;
                                }
                            }
                        });
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mesaji Atla (!skip)").size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("skip_hotkey_combo")
                        .width(96.0)
                        .selected_text(hotkey_label(self.skip_hotkey_vk))
                        .show_ui(ui, |ui| {
                            for &(label, vk) in HOTKEY_OPTIONS {
                                if ui
                                    .selectable_value(&mut self.skip_hotkey_vk, vk, label)
                                    .clicked()
                                {
                                    changed = true;
                                }
                            }
                        });
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "Anlik klip tusu: {} (Klip Alici sekmesinden degistirilir)",
                    hotkey_label(self.clip_cfg.hotkey_vk)
                ))
                .size(11.0)
                .color(MUTED),
            );
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "OBS CANLI OVERLAY & WEB STUDIO");
            let base = format!("http://127.0.0.1:{}", self.overlay_port);
            if primary_button(ui, "Web Studio Ac (Tarayici)", ui.available_width()).clicked() {
                if !self.overlay_running {
                    let _ = self.cmd_tx.send(BackendCmd::StartOverlay(self.overlay_port));
                    self.push_goal_overlay();
                    self.push_style_overlay();
                }
                let url = format!("{base}/studio");
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new("rundll32.exe")
                        .args(["url.dll,FileProtocolHandler", &url])
                        .creation_flags(0x0800_0000)
                        .spawn();
                }
            }
            ui.add_space(6.0);
            for (lbl, url) in [
                ("Tumu", base.clone()),
                ("TTS", format!("{base}/tts")),
                ("Bildirim", format!("{base}/alert")),
                ("Anket", format!("{base}/poll")),
                ("Hedef", format!("{base}/goal")),
                ("Chat", format!("{base}/chat")),
                ("Son Etkilesim", format!("{base}/latest")),
                ("Olay Listesi", format!("{base}/feed")),
                ("Kayan Bant", format!("{base}/ticker")),
                ("Sayaclar (W/L)", format!("{base}/counter")),
                ("Sayac/Subathon", format!("{base}/timer")),
                ("Emote Wall", format!("{base}/emote-wall")),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{lbl}:")).strong().size(11.0).color(ACCENT));
                    ui.label(RichText::new(&url).size(10.5).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Kopyala").clicked() {
                            ui.ctx().copy_text(url);
                        }
                    });
                });
            }
            ui.add_space(6.0);
            let mut style_chg = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Renk").size(11.5).color(MUTED));
                for (name, hex) in [
                    ("Yesil", "#53fc18"),
                    ("Mor", "#a855f7"),
                    ("Mavi", "#38bdf8"),
                    ("Turuncu", "#fb923c"),
                    ("Kirmizi", "#f43f5e"),
                ] {
                    if ui
                        .selectable_label(self.overlay_style.accent == hex, name)
                        .clicked()
                    {
                        self.overlay_style.accent = hex.to_string();
                        style_chg = true;
                    }
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Konum").size(11.5).color(MUTED));
                egui::ComboBox::from_id_salt("overlay_pos_combo")
                    .selected_text(match self.overlay_style.position.as_str() {
                        "bottom-right" => "Sag Alt",
                        "top-left" => "Sol Ust",
                        "top-right" => "Sag Ust",
                        "center" => "Orta",
                        _ => "Sol Alt",
                    })
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for (val, lbl) in [
                            ("bottom-left", "Sol Alt"),
                            ("bottom-right", "Sag Alt"),
                            ("top-left", "Sol Ust"),
                            ("top-right", "Sag Ust"),
                            ("center", "Orta"),
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.overlay_style.position,
                                    val.to_string(),
                                    lbl,
                                )
                                .changed()
                            {
                                style_chg = true;
                            }
                        }
                    });
            });
            if labeled_slider(
                ui,
                "Arka Plan Opaklik",
                format!("{:.0}%", self.overlay_style.bg_opacity * 100.0),
                &mut self.overlay_style.bg_opacity,
                0.0..=1.0,
                Some(0.05),
            ) {
                style_chg = true;
            }
            if labeled_slider_u32(
                ui,
                "Yazi Boyutu",
                format!("{} px", self.overlay_style.font_size),
                &mut self.overlay_style.font_size,
                12..=34,
            ) {
                style_chg = true;
            }
            if labeled_slider_u32(
                ui,
                "Kose Yuvarlaklik",
                format!("{} px", self.overlay_style.radius),
                &mut self.overlay_style.radius,
                0..=28,
            ) {
                style_chg = true;
            }
            if style_chg {
                self.push_style_overlay();
                self.persist_session();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 8.0) * 0.5;
                if self.overlay_running {
                    if danger_button(ui, "Overlay Durdur", half_w).clicked() {
                        let _ = self.cmd_tx.send(BackendCmd::StopOverlay);
                    }
                } else if primary_button(ui, "Overlay Baslat", half_w).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::StartOverlay(self.overlay_port));
                    self.push_goal_overlay();
                    self.push_style_overlay();
                }
                if secondary_button(ui, "Test Bildirim", half_w).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::OverlayAlert(OverlayEvent::new(
                        "alert",
                        "OBS Overlay baglantisi calisiyor!",
                    )));
                }
            });
            ui.add_space(4.0);
            ui.label(RichText::new(&self.overlay_status).size(11.5).color(MUTED));
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "HEDEF CUBUGU (OBS)");
            let mut goal_changed = false;
            if ui
                .checkbox(&mut self.goal_enabled, "Overlay'de hedef cubugunu goster")
                .changed()
            {
                goal_changed = true;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Baslik").size(12.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.goal_title)
                            .hint_text("TAKIPCI HEDEFI")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    goal_changed = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Tur").size(12.0).color(MUTED));
                egui::ComboBox::from_id_salt("goal_mode_combo")
                    .selected_text(match self.goal_mode.as_str() {
                        "abone" => "Abone / Hediye",
                        "ikisi" => "Ikisi de",
                        _ => "Takipci",
                    })
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_value(&mut self.goal_mode, "takip".to_string(), "Takipci")
                            .changed()
                        {
                            goal_changed = true;
                        }
                        if ui
                            .selectable_value(
                                &mut self.goal_mode,
                                "abone".to_string(),
                                "Abone / Hediye",
                            )
                            .changed()
                        {
                            goal_changed = true;
                        }
                        if ui
                            .selectable_value(&mut self.goal_mode, "ikisi".to_string(), "Ikisi de")
                            .changed()
                        {
                            goal_changed = true;
                        }
                    });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mevcut").size(12.0).color(MUTED));
                if ui
                    .add(egui::DragValue::new(&mut self.goal_current).range(0..=1_000_000))
                    .changed()
                {
                    goal_changed = true;
                }
                ui.add_space(8.0);
                ui.label(RichText::new("Hedef").size(12.0).color(MUTED));
                if ui
                    .add(egui::DragValue::new(&mut self.goal_target).range(1..=1_000_000))
                    .changed()
                {
                    goal_changed = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Guncelle").clicked() {
                        goal_changed = true;
                    }
                    if ui.small_button("Kanaldan Cek").clicked() {
                        let _ = self.cmd_tx.send(BackendCmd::FetchFollowers {
                            slug: self.channel.trim().to_string(),
                            token: self.chat_bot_token.clone(),
                            broadcaster_id: parse_broadcaster_id(&self.chat_bot_broadcaster_id).ok(),
                        });
                    }
                });
            });
            if goal_changed {
                self.push_goal_overlay();
                self.persist_session();
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "KICK CHAT YANIT BOTU");
            if ui
                .checkbox(&mut self.chat_bot_enabled, "Chate otomatik yanit yaz (OAuth)")
                .changed()
            {
                changed = true;
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("Redirect URI: {OAUTH_REDIRECT_URI}"))
                    .size(10.5)
                    .color(MUTED),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Client ID").size(11.5).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.chat_bot_client_id)
                            .hint_text("kick.com/settings/developer")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Secret").size(11.5).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.chat_bot_client_secret)
                            .password(true)
                            .hint_text("Client Secret")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(6.0);
            let login_label = if self.chat_bot_logging_in {
                "Tarayicida giris bekleniyor..."
            } else {
                "Kick ile Giris Yap"
            };
            if ui
                .add_enabled(
                    !self.chat_bot_logging_in,
                    egui::Button::new(RichText::new(login_label).strong().color(BG))
                        .fill(ACCENT)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(ui.available_width(), 30.0)),
                )
                .clicked()
            {
                self.chat_bot_logging_in = true;
                self.chat_bot_status = "Tarayici aciliyor, lutfen izin ver...".to_string();
                self.chat_bot_status_is_err = false;
                self.persist_session();
                let _ = self.cmd_tx.send(BackendCmd::KickOAuthLogin {
                    client_id: self.chat_bot_client_id.trim().to_string(),
                    client_secret: self.chat_bot_client_secret.trim().to_string(),
                });
            }
            if !self.chat_bot_refresh_token.trim().is_empty() {
                ui.add_space(4.0);
                if secondary_button(ui, "Token Yenile", ui.available_width()).clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::RefreshToken {
                        client_id: self.chat_bot_client_id.trim().to_string(),
                        client_secret: self.chat_bot_client_secret.trim().to_string(),
                        refresh_token: self.chat_bot_refresh_token.trim().to_string(),
                    });
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("User ID").size(12.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.chat_bot_broadcaster_id)
                            .hint_text("ornek: 31973038")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Token").size(12.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.chat_bot_token)
                            .password(true)
                            .hint_text("Bearer OAuth token (chat:write)")
                            .margin(Margin::symmetric(8, 4))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(4.0);
            if ui
                .checkbox(&mut self.chat_bot_reply_clips, "Klip alinca chate yaz")
                .changed()
            {
                changed = true;
            }
            if ui
                .checkbox(&mut self.chat_bot_reply_polls, "Anket sonucunu chate yaz")
                .changed()
            {
                changed = true;
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.chat_bot_test_text)
                        .hint_text("Test mesaji...")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(ui.available_width() - 78.0),
                );
                if primary_button(ui, "Gonder", 70.0).clicked() {
                    match parse_broadcaster_id(&self.chat_bot_broadcaster_id) {
                        Ok(bid) => {
                            let text = self.chat_bot_test_text.trim().to_string();
                            let _ = self.cmd_tx.send(BackendCmd::SendChatMessage {
                                token: self.chat_bot_token.clone(),
                                broadcaster_id: bid,
                                text,
                            });
                            self.chat_bot_test_text.clear();
                        }
                        Err(err) => {
                            self.chat_bot_status = err.to_string();
                            self.chat_bot_status_is_err = true;
                        }
                    }
                }
            });
            if !self.chat_bot_status.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.chat_bot_status)
                        .size(11.0)
                        .color(if self.chat_bot_status_is_err {
                            DANGER
                        } else {
                            ACCENT
                        }),
                );
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "ETKILESIM VE KORUMA");
            if ui
                .checkbox(
                    &mut self.hype_enabled,
                    "Chat Hype (W/L/HAHA/OHA) ile otomatik klip",
                )
                .changed()
            {
                changed = true;
            }
            if self.hype_enabled {
                ui.add_space(4.0);
                if labeled_slider_u32(
                    ui,
                    "Hype Esigi (10 sn)",
                    format!("{}", self.hype_threshold),
                    &mut self.hype_threshold,
                    3..=25,
                ) {
                    changed = true;
                }
            }
            ui.add_space(6.0);
            if ui
                .checkbox(
                    &mut self.alerts_enabled,
                    "Takip / Abone / Hediye / Raid bildirimi (TTS + OBS)",
                )
                .changed()
            {
                changed = true;
            }
            if ui
                .checkbox(
                    &mut self.greeter_enabled,
                    "Yeni izleyiciye 'Hos geldin!' de (1 kez)",
                )
                .changed()
            {
                changed = true;
            }
            if ui
                .checkbox(
                    &mut self.minigames_enabled,
                    "Mini oyunlar (!zar !duello !8ball !anket)",
                )
                .changed()
            {
                changed = true;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Anket Ayirici").size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.poll_separator)
                                .hint_text(",,")
                                .desired_width(64.0)
                                .margin(Margin::symmetric(8, 4)),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                });
            });
            ui.add_space(6.0);
            if labeled_slider(
                ui,
                "Abone / Mod Hiz Carpani",
                format!("{:.2}x", self.vip_speed_mult),
                &mut self.vip_speed_mult,
                0.8..=1.5,
                Some(0.05),
            ) {
                changed = true;
            }
            ui.add_space(8.0);
            field_label_with_hint(ui, "Yasakli Kelimeler", "Virgulle ayir");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.banned_words_csv)
                        .hint_text("ornek: reklam, spam")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                changed = true;
                self.persist_session();
            }
            ui.add_space(8.0);
            field_label_with_hint(ui, "Kara Liste (Susturulanlar)", "Virgulle ayir");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.blacklist_users_csv)
                        .hint_text("ornek: spammer1, troll2")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                changed = true;
                self.persist_session();
            }
            ui.add_space(6.0);
            if ui
                .checkbox(
                    &mut self.minimize_to_tray,
                    "Kapatinca sistem tepsisine kucult",
                )
                .changed()
            {
                self.persist_session();
            }
            if ui
                .checkbox(
                    &mut self.windows_autostart,
                    "Windows acilisinda otomatik baslat",
                )
                .changed()
            {
                set_windows_autostart(self.windows_autostart);
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "SOUNDBOARD KLASORU (!dosya)");
            field_label_with_hint(ui, "Klasor Yolu", "mp3 / wav / ogg");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.soundboard_dir)
                        .hint_text(r"ornek: D:\Sesler\Soundboard")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                self.soundboard_items = scan_soundboard_dir(&self.soundboard_dir);
                changed = true;
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let third_w = (ui.available_width() - 12.0) / 3.0;
                if secondary_button(ui, "Sec...", third_w).clicked() {
                    spawn_folder_dialog(
                        self.soundboard_dir.trim().to_string(),
                        true,
                        self.ui_tx.clone(),
                        ui.ctx().clone(),
                    );
                }
                if secondary_button(ui, "Yenile", third_w).clicked() {
                    self.soundboard_items = scan_soundboard_dir(&self.soundboard_dir);
                }
                if secondary_button(ui, "Ac", third_w).clicked() {
                    let target = self.soundboard_dir.trim();
                    if !target.is_empty() {
                        let _ = std::fs::create_dir_all(target);
                        #[cfg(windows)]
                        {
                            let _ = std::process::Command::new("explorer").arg(target).spawn();
                        }
                    }
                }
            });
            ui.add_space(8.0);
            if labeled_slider(
                ui,
                "Ses Seviyesi",
                format!("{:.0}%", self.soundboard_volume * 100.0),
                &mut self.soundboard_volume,
                0.0..=2.0,
                Some(0.05),
            ) {
                changed = true;
            }
            ui.add_space(6.0);
            if labeled_slider_u32(
                ui,
                "Bekleme Suresi (Cooldown)",
                format!("{} sn", self.soundboard_cooldown_secs),
                &mut self.soundboard_cooldown_secs,
                0..=30,
            ) {
                changed = true;
            }
            ui.add_space(6.0);
            if labeled_slider(
                ui,
                "Soundboard Gecikmesi (Delay)",
                format!("{:.1}s", self.soundboard_delay_secs),
                &mut self.soundboard_delay_secs,
                0.0..=10.0,
                Some(0.5),
            ) {
                changed = true;
            }
            ui.add_space(6.0);
            if role_checkboxes(
                ui,
                "Kimler Kullanabilsin (Soundboard)",
                &mut self.soundboard_perms,
            ) {
                changed = true;
            }
            ui.add_space(6.0);
            field_label(ui, "Soundboard Cikis Cihazi");
            let sb_dev_label = self
                .soundboard_device
                .and_then(|idx| {
                    self.devices
                        .iter()
                        .find(|(i, _)| *i == idx)
                        .map(|(i, name)| format!("[{i}] {name}"))
                })
                .unwrap_or_else(|| "TTS ile ayni".to_string());
            egui::ComboBox::from_id_salt("soundboard_device_combo")
                .width(ui.available_width())
                .selected_text(sb_dev_label)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_value(&mut self.soundboard_device, None, "TTS ile ayni")
                        .clicked()
                    {
                        changed = true;
                    }
                    for (idx, name) in &self.devices {
                        if ui
                            .selectable_value(
                                &mut self.soundboard_device,
                                Some(*idx),
                                format!("[{idx}] {name}"),
                            )
                            .clicked()
                        {
                            changed = true;
                        }
                    }
                });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut self.soundboard_chat_enabled, "Chatten !komut ile cal")
                    .changed()
                {
                    changed = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if danger_button(ui, "Durdur", 78.0).clicked() {
                        self.sfx_cancel.store(true, Ordering::Relaxed);
                    }
                });
            });
            ui.add_space(8.0);
            if self.soundboard_items.is_empty() {
                ui.label(
                    RichText::new("Klasorde ses dosyasi yok. ornek: alkis.mp3 -> chatte !alkis")
                        .size(11.5)
                        .color(MUTED),
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    for (cmd, path) in &self.soundboard_items {
                        if primary_button(ui, cmd, 76.0).clicked() {
                            let dev = self
                                .soundboard_device
                                .or(self.selected_device_idx)
                                .map(|i| i.to_string());
                            play_audio_async(
                                path.clone(),
                                dev,
                                self.soundboard_volume,
                                Arc::clone(&self.sfx_cancel),
                            );
                        }
                    }
                });
            }
        });

        changed
    }

    fn render_growth_main(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "SISTEM DURUMU");
                ui.add_space(10.0);
                let kick_ok = !self.chat_bot_token.trim().is_empty();
                let whisper_ok = if !self.stt_cfg.local_bin.trim().is_empty()
                    && !self.stt_cfg.local_model.trim().is_empty()
                {
                    PathBuf::from(self.stt_cfg.local_bin.trim()).is_file()
                        && PathBuf::from(self.stt_cfg.local_model.trim()).is_file()
                } else {
                    !self.stt_cfg.api_key.trim().is_empty()
                };
                status_pill(
                    ui,
                    if kick_ok { "Kick OAuth OK" } else { "Kick OAuth Yok" },
                    if kick_ok { ACCENT } else { WARN },
                    if kick_ok { ACCENT_DIM } else { WARN_DIM },
                );
                ui.add_space(4.0);
                status_pill(
                    ui,
                    if self.health_ffmpeg_ok { "ffmpeg OK" } else { "ffmpeg Yok" },
                    if self.health_ffmpeg_ok { ACCENT } else { DANGER },
                    if self.health_ffmpeg_ok { ACCENT_DIM } else { DANGER_DIM },
                );
                ui.add_space(4.0);
                status_pill(
                    ui,
                    if whisper_ok { "Whisper OK" } else { "Whisper Yok" },
                    if whisper_ok { ACCENT } else { WARN },
                    if whisper_ok { ACCENT_DIM } else { WARN_DIM },
                );
                ui.add_space(4.0);
                let (obs_lbl, obs_fg, obs_bg) = match self.health_obs_ok {
                    Some(true) => ("OBS OK", ACCENT, ACCENT_DIM),
                    Some(false) => ("OBS Kapali", DANGER, DANGER_DIM),
                    None => ("OBS ?", MUTED, INPUT_BG),
                };
                status_pill(ui, obs_lbl, obs_fg, obs_bg);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "Kontrol Et", 88.0).clicked() {
                        let addr = format!("127.0.0.1:{}", self.obs_ws_port);
                        let ok = addr
                            .parse::<std::net::SocketAddr>()
                            .ok()
                            .is_some_and(|sa| {
                                std::net::TcpStream::connect_timeout(
                                    &sa,
                                    Duration::from_millis(120),
                                )
                                .is_ok()
                            });
                        self.health_obs_ok = Some(ok);
                    }
                });
            });
        });

        ui.add_space(12.0);

        let (total_msgs, clips_saved, peak, top_chatters) = {
            let st = self.stats.lock().unwrap();
            (
                st.total_messages,
                st.clips_saved,
                st.peak_minute(),
                st.top_chatters(5),
            )
        };

        card_frame().show(ui, |ui| {
            section_title(ui, "YAYIN ISTATISTIKLERI");
            ui.horizontal(|ui| {
                mini_stat(ui, "MESAJ", &total_msgs.to_string());
                ui.add_space(8.0);
                mini_stat(ui, "KLIP", &clips_saved.to_string());
                ui.add_space(8.0);
                let peak_label = peak
                    .map(|(m, c)| format!("{m} ({c})"))
                    .unwrap_or_else(|| "-".to_string());
                mini_stat(ui, "PEAK DK", &peak_label);
            });
            if !top_chatters.is_empty() {
                ui.add_space(10.0);
                let top_line = top_chatters
                    .iter()
                    .map(|(u, c)| format!("{u} ({c})"))
                    .collect::<Vec<_>>()
                    .join("  •  ");
                ui.label(RichText::new(format!("En aktif: {top_line}")).size(12.5).color(TEXT));
            }
        });

        ui.add_space(12.0);

        if let Some(ref poll) = self.active_poll {
            card_frame().show(ui, |ui| {
                section_title(
                    ui,
                    if poll.active {
                        "AKTIF ANKET"
                    } else {
                        "SON ANKET"
                    },
                );
                ui.label(RichText::new(&poll.question).strong().size(14.0).color(TEXT));
                ui.add_space(6.0);
                let total = poll.total_votes().max(1) as f32;
                for (i, (opt, &votes)) in poll.options.iter().zip(poll.votes.iter()).enumerate() {
                    let pct = (votes as f32 / total) * 100.0;
                    ui.label(
                        RichText::new(format!("!oy {}  /  !oy {}  ({votes} oy, {pct:.0}%)", i + 1, opt))
                            .size(12.5)
                            .color(ACCENT),
                    );
                }
            });
            ui.add_space(12.0);
        }

        card_frame().show(ui, |ui| {
            section_title(ui, "OZEL KOMUTLAR (!dc, !steam, !sosyal)");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_cmd_trigger)
                        .hint_text("!dc")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(90.0),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_cmd_response)
                        .hint_text("Discord: https://discord.gg/...")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width((ui.available_width() - 150.0).max(120.0)),
                );
                ui.add(
                    egui::DragValue::new(&mut self.new_cmd_cooldown)
                        .range(0..=120)
                        .suffix("s"),
                );
                if primary_button(ui, "Ekle", 62.0).clicked() {
                    let mut trig = self.new_cmd_trigger.trim().to_lowercase();
                    if !trig.is_empty() && !trig.starts_with('!') {
                        trig = format!("!{trig}");
                    }
                    let resp = self.new_cmd_response.trim().to_string();
                    if !trig.is_empty() && !resp.is_empty() {
                        if let Some(existing) = self
                            .custom_commands
                            .iter_mut()
                            .find(|c| c.trigger.to_lowercase() == trig)
                        {
                            existing.response = resp;
                            existing.cooldown_secs = self.new_cmd_cooldown;
                        } else {
                            self.custom_commands.push(CustomCommand {
                                trigger: trig,
                                response: resp,
                                cooldown_secs: self.new_cmd_cooldown,
                                speak_tts: true,
                                send_chat: true,
                            });
                        }
                        self.new_cmd_trigger.clear();
                        self.new_cmd_response.clear();
                        self.sync_settings();
                        self.persist_session();
                    }
                }
            });
            if !self.custom_commands.is_empty() {
                ui.add_space(6.0);
                let mut remove_idx: Option<usize> = None;
                let mut cmds_changed = false;
                for (i, cmd) in self.custom_commands.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&cmd.trigger).strong().size(12.5).color(ACCENT));
                        ui.label(RichText::new(&cmd.response).size(12.0).color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Sil").clicked() {
                                remove_idx = Some(i);
                            }
                            if ui.checkbox(&mut cmd.send_chat, "Chat").changed() {
                                cmds_changed = true;
                            }
                            if ui.checkbox(&mut cmd.speak_tts, "TTS").changed() {
                                cmds_changed = true;
                            }
                            ui.label(
                                RichText::new(format!("{}s", cmd.cooldown_secs))
                                    .size(11.0)
                                    .color(MUTED),
                            );
                        });
                    });
                }
                if let Some(i) = remove_idx {
                    self.custom_commands.remove(i);
                    cmds_changed = true;
                }
                if cmds_changed {
                    self.sync_settings();
                    self.persist_session();
                }
            }
        });

        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "OZEL SES KOMUTLARI (YAYIN & MODERASYON)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "Varsayilanlari Ekle", 142.0).clicked() {
                        for def in default_voice_commands() {
                            if !self
                                .voice_commands
                                .iter()
                                .any(|r| r.pattern.eq_ignore_ascii_case(&def.pattern))
                            {
                                self.voice_commands.push(def);
                            }
                        }
                        self.persist_session();
                    }
                });
            });
            ui.label(
                RichText::new("Ornekler: oyunu {oyun} yap -> /oyun {oyun}  |  basligi {baslik} yap -> /baslik {baslik}  |  banla {username} -> /ban {username}  |  sustur {username} {sure} -> /timeout {username} {sure}. Alttaki kutuda Win+H ile konusup Enter'a basabilirsin.")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_vc_pattern)
                        .hint_text("banla {username} {sure}")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width((ui.available_width() - 74.0) * 0.5),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_vc_action)
                        .hint_text("/ban {username} {sure}")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(ui.available_width() - 70.0),
                );
                if primary_button(ui, "Ekle", 62.0).clicked() {
                    let pat = self.new_vc_pattern.trim().to_string();
                    let act = self.new_vc_action.trim().to_string();
                    if !pat.is_empty() && !act.is_empty() {
                        self.voice_commands.push(VoiceCommandRule {
                            pattern: pat,
                            action: act,
                            enabled: true,
                        });
                        self.new_vc_pattern.clear();
                        self.new_vc_action.clear();
                        self.persist_session();
                    }
                }
            });
            if !self.voice_commands.is_empty() {
                ui.add_space(6.0);
                let mut remove_vc: Option<usize> = None;
                let mut vc_changed = false;
                for (i, vc) in self.voice_commands.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut vc.enabled, "").changed() {
                            vc_changed = true;
                        }
                        ui.label(RichText::new(&vc.pattern).strong().size(12.0).color(ACCENT));
                        ui.label(RichText::new("->").size(12.0).color(MUTED));
                        ui.label(RichText::new(&vc.action).size(12.0).color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Sil").clicked() {
                                remove_vc = Some(i);
                            }
                        });
                    });
                }
                if let Some(i) = remove_vc {
                    self.voice_commands.remove(i);
                    vc_changed = true;
                }
                if vc_changed {
                    self.persist_session();
                }
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Yerel whisper-cli").size(11.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.stt_cfg.local_bin)
                            .hint_text(r"C:\whisper\whisper-cli.exe")
                            .margin(Margin::symmetric(8, 3))
                            .desired_width(ui.available_width() * 0.45),
                    )
                    .changed()
                {
                    self.persist_session();
                }
                ui.label(RichText::new("Model .bin").size(11.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.stt_cfg.local_model)
                            .hint_text(r"C:\whisper\ggml-small.bin")
                            .margin(Margin::symmetric(8, 3))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    self.persist_session();
                }
            });
            ui.add_space(4.0);
            let mode_text = if !self.stt_cfg.local_bin.trim().is_empty()
                && !self.stt_cfg.local_model.trim().is_empty()
            {
                "Mod: Yerel whisper-cli (offline)"
            } else if !self.stt_cfg.api_key.trim().is_empty() {
                "Mod: Bulut Whisper API"
            } else {
                "Mod: Yapilandirilmadi (yerel whisper-cli veya API key gir)"
            };
            ui.label(RichText::new(mode_text).size(10.5).color(MUTED));
            ui.add_space(6.0);
            let mut run_vc = false;
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.vc_test_input)
                        .hint_text("Sesli/yazili komut gir (ornek: banla ahmet 10)")
                        .margin(Margin::symmetric(8, 5))
                        .desired_width(ui.available_width() - 188.0),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    run_vc = true;
                }
                if primary_button(ui, "Calistir", 76.0).clicked() {
                    run_vc = true;
                }
                let stt_btn = if self.stt_recording { "Dinleniyor..." } else { "Dinle (4s)" };
                if ui
                    .add_enabled(
                        !self.stt_recording,
                        egui::Button::new(RichText::new(stt_btn).size(12.0).color(TEXT))
                            .fill(INPUT_BG)
                            .stroke(Stroke::new(1.0, ACCENT))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(98.0, 28.0)),
                    )
                    .clicked()
                {
                    self.stt_recording = true;
                    self.stt_stop.store(false, Ordering::Relaxed);
                    self.vc_status = "Mikrofon dinleniyor (4 sn)...".to_string();
                    self.vc_status_is_err = false;
                    let _ = self.cmd_tx.send(BackendCmd::RunSttMic {
                        cfg: self.stt_cfg.clone(),
                        stop: Arc::clone(&self.stt_stop),
                        max_secs: 4.0,
                    });
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Whisper API Key").size(11.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.stt_cfg.api_key)
                            .password(true)
                            .hint_text("Groq/OpenAI API key (opsiyonel)")
                            .margin(Margin::symmetric(8, 3))
                            .desired_width(ui.available_width() * 0.45),
                    )
                    .changed()
                {
                    self.persist_session();
                }
                ui.label(RichText::new("PTT").size(11.0).color(MUTED));
                egui::ComboBox::from_id_salt("ptt_hotkey_combo")
                    .selected_text(hotkey_label(self.stt_cfg.ptt_vk))
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        for &(label, vk) in HOTKEY_OPTIONS {
                            if ui
                                .selectable_value(&mut self.stt_cfg.ptt_vk, vk, label)
                                .changed()
                            {
                                self.sync_settings();
                                self.persist_session();
                            }
                        }
                    });
                ui.label(RichText::new("Model").size(11.0).color(MUTED));
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.stt_cfg.model)
                            .margin(Margin::symmetric(8, 3))
                            .desired_width(ui.available_width()),
                    )
                    .changed()
                {
                    self.persist_session();
                }
            });
            if run_vc {
                let spoken = self.vc_test_input.trim().to_string();
                if let Some((_, expanded)) = match_voice_command(&self.voice_commands, &spoken) {
                    if expanded.to_lowercase().starts_with("/sahne ")
                        || expanded.to_lowercase().starts_with("/scene ")
                    {
                        let scene = expanded
                            .splitn(2, ' ')
                            .nth(1)
                            .unwrap_or_default()
                            .trim()
                            .to_string();
                        let _ = self.cmd_tx.send(BackendCmd::ObsSetScene {
                            port: self.obs_ws_port,
                            password: self.obs_ws_password.clone(),
                            scene: scene.clone(),
                        });
                        self.vc_status = format!("OBS sahne: {scene}");
                        self.vc_status_is_err = false;
                        self.vc_test_input.clear();
                    } else {
                        match parse_broadcaster_id(&self.chat_bot_broadcaster_id) {
                            Ok(bid) if !self.chat_bot_token.trim().is_empty() => {
                                let _ = self.cmd_tx.send(BackendCmd::ExecuteBotAction {
                                    token: self.chat_bot_token.clone(),
                                    broadcaster_id: bid,
                                    action: expanded.clone(),
                                });
                                self.vc_status = format!("Calistiriliyor: {expanded}");
                                self.vc_status_is_err = false;
                                self.vc_test_input.clear();
                            }
                            _ => {
                                self.vc_status = format!(
                                    "Eslesme: '{expanded}' — gondermek icin Kick ile giris yap."
                                );
                                self.vc_status_is_err = true;
                            }
                        }
                    }
                } else {
                    self.vc_status = format!("Eslesen ses komutu bulunamadi: '{spoken}'");
                    self.vc_status_is_err = true;
                }
            }
            if !self.vc_status.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.vc_status)
                        .size(11.5)
                        .color(if self.vc_status_is_err {
                            DANGER
                        } else {
                            ACCENT
                        }),
                );
            }
        });

        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "PERIYODIK YAYIN HATIRLATICILARI");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_reminder_text)
                        .hint_text("Su icmeyi unutma! / Discord'a gelin")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width(ui.available_width() - 160.0),
                );
                ui.add(
                    egui::DragValue::new(&mut self.new_reminder_mins)
                        .range(1..=240)
                        .suffix(" dk"),
                );
                if primary_button(ui, "Ekle", 62.0).clicked() {
                    let t = self.new_reminder_text.trim().to_string();
                    if !t.is_empty() {
                        self.reminders.push(StreamReminder {
                            text: t,
                            interval_mins: self.new_reminder_mins.max(1),
                            send_chat: true,
                            speak_tts: true,
                            enabled: true,
                        });
                        self.new_reminder_text.clear();
                        self.persist_session();
                    }
                }
            });
            if !self.reminders.is_empty() {
                ui.add_space(6.0);
                let mut rem_del: Option<usize> = None;
                let mut rem_chg = false;
                for (i, r) in self.reminders.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut r.enabled, "").changed() {
                            rem_chg = true;
                        }
                        ui.label(
                            RichText::new(format!("[{} dk]", r.interval_mins))
                                .size(11.5)
                                .color(ACCENT),
                        );
                        ui.label(RichText::new(&r.text).size(12.0).color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Sil").clicked() {
                                rem_del = Some(i);
                            }
                            if ui.checkbox(&mut r.send_chat, "Chat").changed() {
                                rem_chg = true;
                            }
                            if ui.checkbox(&mut r.speak_tts, "TTS").changed() {
                                rem_chg = true;
                            }
                        });
                    });
                }
                if let Some(i) = rem_del {
                    self.reminders.remove(i);
                    rem_chg = true;
                }
                if rem_chg {
                    self.persist_session();
                }
            }
        });

        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "KANAL PUANI ODULLERI (KICK API)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "Listele", 78.0).clicked()
                        && !self.chat_bot_token.trim().is_empty()
                    {
                        let _ = self.cmd_tx.send(BackendCmd::FetchRewards {
                            token: self.chat_bot_token.clone(),
                        });
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_reward_title)
                        .hint_text("Odul adi (ornek: TTS Okut)")
                        .margin(Margin::symmetric(8, 4))
                        .desired_width((ui.available_width() - 180.0).max(120.0)),
                );
                ui.add(
                    egui::DragValue::new(&mut self.new_reward_cost)
                        .range(1..=1_000_000)
                        .suffix(" p"),
                );
                if primary_button(ui, "Olustur", 78.0).clicked() {
                    let title = self.new_reward_title.trim().to_string();
                    if !title.is_empty() && !self.chat_bot_token.trim().is_empty() {
                        let _ = self.cmd_tx.send(BackendCmd::CreateReward {
                            token: self.chat_bot_token.clone(),
                            title,
                            cost: self.new_reward_cost,
                            prompt: self.new_reward_prompt.clone(),
                        });
                        self.new_reward_title.clear();
                    }
                }
            });
            let mut del_reward_id: Option<String> = None;
            for r in &self.rewards {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("• {} ({} puan)", r.title, r.cost))
                            .size(12.0)
                            .color(TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Sil").clicked() {
                            del_reward_id = Some(r.id.clone());
                        }
                    });
                });
            }
            if let Some(rid) = del_reward_id {
                let _ = self.cmd_tx.send(BackendCmd::DeleteReward {
                    token: self.chat_bot_token.clone(),
                    reward_id: rid,
                });
            }
        });

        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            section_title(ui, "TAKIP & ABONE SES + TTS BILDIRIM AYARI");
            let mut alert_changed = false;
            let sb_items = self.soundboard_items.clone();
            let sb_dir = self.soundboard_dir.clone();
            let sb_dev = self
                .soundboard_device
                .or(self.selected_device_idx)
                .map(|i| i.to_string());
            let sb_vol = self.soundboard_volume;
            let sfx_cancel = Arc::clone(&self.sfx_cancel);
            let cmd_tx = self.cmd_tx.clone();

            let mut render_alert_row =
                |ui: &mut egui::Ui, label: &str, id_salt: &str, cfg: &mut AlertActionConfig, sample: &str| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).strong().size(12.5).color(ACCENT));
                        egui::ComboBox::from_id_salt(format!("{id_salt}_sfx"))
                            .selected_text(if cfg.sfx_file.is_empty() {
                                "Ses: Yok".to_string()
                            } else {
                                format!("Ses: {}", cfg.sfx_file)
                            })
                            .width(135.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(&mut cfg.sfx_file, String::new(), "Yok")
                                    .changed()
                                {
                                    alert_changed = true;
                                }
                                for (cmd, _) in &sb_items {
                                    if ui
                                        .selectable_value(&mut cfg.sfx_file, cmd.clone(), cmd)
                                        .changed()
                                    {
                                        alert_changed = true;
                                    }
                                }
                            });
                        egui::ComboBox::from_id_salt(format!("{id_salt}_mode"))
                            .selected_text(if cfg.play_mode == "ayni_anda" {
                                "Ayni Anda"
                            } else {
                                "Once Ses"
                            })
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(
                                        &mut cfg.play_mode,
                                        "once".to_string(),
                                        "Once Ses",
                                    )
                                    .changed()
                                {
                                    alert_changed = true;
                                }
                                if ui
                                    .selectable_value(
                                        &mut cfg.play_mode,
                                        "ayni_anda".to_string(),
                                        "Ayni Anda",
                                    )
                                    .changed()
                                {
                                    alert_changed = true;
                                }
                            });
                        if cfg.play_mode != "ayni_anda" {
                            if ui
                                .add(
                                    egui::DragValue::new(&mut cfg.delay_secs)
                                        .range(0.0..=15.0)
                                        .speed(0.1)
                                        .suffix("s"),
                                )
                                .changed()
                            {
                                alert_changed = true;
                            }
                        }
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.tts_template)
                                    .hint_text("Takip icin tesekkurler! {text}")
                                    .margin(Margin::symmetric(8, 3))
                                    .desired_width((ui.available_width() - 68.0).max(120.0)),
                            )
                            .changed()
                        {
                            alert_changed = true;
                        }
                        if secondary_button(ui, "Test", 58.0).clicked() {
                            let mut played_sfx = false;
                            if !cfg.sfx_file.is_empty() && !sb_dir.is_empty() {
                                if let Some((_, p)) =
                                    sb_items.iter().find(|(c, _)| c == &cfg.sfx_file)
                                {
                                    play_audio_async(
                                        p.clone(),
                                        sb_dev.clone(),
                                        sb_vol,
                                        Arc::clone(&sfx_cancel),
                                    );
                                    played_sfx = true;
                                }
                            }
                            let spoken = cfg.tts_template.replace("{text}", sample).trim().to_string();
                            if !spoken.is_empty() {
                                let delay = if cfg.play_mode == "once" && played_sfx {
                                    cfg.delay_secs.max(0.0)
                                } else {
                                    0.0
                                };
                                if delay <= 0.0 {
                                    let _ = cmd_tx.send(BackendCmd::Speak(TtsJob {
                                        text: spoken,
                                        speed_mult: 1.0,
                                    }));
                                } else {
                                    let tx = cmd_tx.clone();
                                    std::thread::spawn(move || {
                                        std::thread::sleep(Duration::from_secs_f32(delay));
                                        let _ = tx.send(BackendCmd::Speak(TtsJob {
                                            text: spoken,
                                            speed_mult: 1.0,
                                        }));
                                    });
                                }
                            }
                        }
                    });
                };

            render_alert_row(
                ui,
                "Takip",
                "alert_follow",
                &mut self.follow_alert,
                "Yeni takipçi katıldı!",
            );
            ui.add_space(6.0);
            render_alert_row(
                ui,
                "Abone",
                "alert_sub",
                &mut self.sub_alert,
                "Yeni abone geldi!",
            );
            if alert_changed {
                self.sync_settings();
                self.persist_session();
            }
        });

        ui.add_space(12.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "YAYIN OZETI, BASLIK VE HASHTAG URETICI");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button(ui, "Ozet Olustur", 120.0).clicked() {
                        let summary = self.stats.lock().unwrap().generate_summary(&self.channel);
                        self.summary_text = summary;
                    }
                    if !self.summary_text.is_empty()
                        && secondary_button(ui, "Dosyaya Kaydet", 124.0).clicked()
                    {
                        let out_dir = PathBuf::from(self.clip_output_text.trim());
                        let _ = std::fs::create_dir_all(&out_dir);
                        let path = out_dir.join(format!(
                            "yayin_ozeti_{}.txt",
                            chrono::Local::now().format("%Y%m%d_%H%M%S")
                        ));
                        let _ = std::fs::write(&path, &self.summary_text);
                    }
                });
            });
            ui.add_space(6.0);
            if self.summary_text.is_empty() {
                ui.label(
                    RichText::new(
                        "Yayin sonunda 'Ozet Olustur'a basarak en yogun dakikalari, aktif izleyicileri ve hazir TikTok/YouTube baslik + hashtag onerilerini cikarabilirsin.",
                    )
                    .size(12.5)
                    .color(MUTED),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("summary_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.summary_text)
                                .desired_rows(12)
                                .desired_width(f32::INFINITY),
                        );
                    });
            }
        });
    }
}

impl Drop for KickTtsApp {
    fn drop(&mut self) {
        self.persist_session();
    }
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG;
    visuals.panel_fill = BG;
    visuals.extreme_bg_color = INPUT_BG;
    visuals.faint_bg_color = CARD;

    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(7);

    visuals.widgets.inactive.bg_fill = INPUT_BG;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.5, TEXT);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);

    visuals.widgets.hovered.bg_fill = HOVER_BG;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.linear_multiply(0.7));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, TEXT);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);

    visuals.widgets.active.bg_fill = ACCENT_DIM;
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(2.0, ACCENT);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);

    visuals.selection.bg_fill = ACCENT_DIM;
    visuals.selection.stroke = Stroke::new(1.5, ACCENT);

    ctx.set_visuals(visuals);
}

fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(12, 11))
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).strong().color(MUTED));
    ui.add_space(5.0);
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(MUTED));
    ui.add_space(4.0);
}

fn field_label_with_hint(ui: &mut egui::Ui, text: &str, hint: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(text).size(12.0).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(hint).size(10.5).color(MUTED));
        });
    });
    ui.add_space(4.0);
}

fn labeled_slider(
    ui: &mut egui::Ui,
    label: &str,
    value_text: String,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: Option<f64>,
) -> bool {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value_text).size(12.0).strong().color(ACCENT));
        });
    });
    let mut slider = egui::Slider::new(value, range).show_value(false);
    if let Some(s) = step {
        slider = slider.step_by(s);
    }
    ui.spacing_mut().slider_width = ui.available_width();
    ui.add(slider).changed()
}

fn labeled_slider_u32(
    ui: &mut egui::Ui,
    label: &str,
    value_text: String,
    value: &mut u32,
    range: std::ops::RangeInclusive<u32>,
) -> bool {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value_text).size(12.0).strong().color(ACCENT));
        });
    });
    ui.spacing_mut().slider_width = ui.available_width();
    ui.add(egui::Slider::new(value, range).show_value(false))
        .changed()
}

fn mini_stat(ui: &mut egui::Ui, label: &str, value: &str) {
    let w = (ui.available_width() - 12.0).max(60.0) / 3.0;
    egui::Frame::NONE
        .fill(INPUT_BG)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_min_width(w - 16.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(RichText::new(label).size(9.5).strong().color(MUTED));
                ui.label(RichText::new(value).size(12.0).strong().color(TEXT));
            });
        });
}

fn empty_state(ui: &mut egui::Ui, title: &str, body: &str) {
    ui.add_space(48.0);
    ui.vertical_centered(|ui| {
        egui::Frame::NONE
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(28, 24))
            .show(ui, |ui| {
                ui.set_max_width(420.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(title).size(15.0).strong().color(TEXT));
                    ui.add_space(6.0);
                    ui.label(RichText::new(body).size(12.5).color(MUTED));
                });
            });
    });
}

fn status_pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0, fg.linear_multiply(0.38)))
        .corner_radius(CornerRadius::same(99))
        .inner_margin(Margin::symmetric(11, 5))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(fg));
        });
}

fn tab_button(ui: &mut egui::Ui, label: &str, active: bool, rec: bool) -> egui::Response {
    let (fill, fg) = if active {
        (ACCENT_DIM, ACCENT)
    } else if rec {
        (DANGER_DIM, DANGER)
    } else {
        (Color32::TRANSPARENT, MUTED)
    };
    let stroke = if active {
        Stroke::new(1.0, ACCENT.linear_multiply(0.5))
    } else {
        Stroke::NONE
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.5).strong().color(fg))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(7))
            .min_size(Vec2::new(98.0, 28.0)),
    )
}

fn primary_button(ui: &mut egui::Ui, text: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.5).strong().color(ACCENT_DARK))
            .fill(ACCENT)
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(min_w, 33.0)),
    )
}

fn secondary_button(ui: &mut egui::Ui, text: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.5).strong().color(TEXT))
            .fill(INPUT_BG)
            .stroke(Stroke::new(1.0, BORDER_STRONG))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(min_w, 33.0)),
    )
}

fn danger_button(ui: &mut egui::Ui, text: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.5).strong().color(DANGER))
            .fill(DANGER_DIM)
            .stroke(Stroke::new(1.0, DANGER.linear_multiply(0.45)))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(min_w, 33.0)),
    )
}

async fn run_backend(
    cfg: AppConfig,
    live_settings: Arc<Mutex<LiveSettings>>,
    stats: Arc<Mutex<StreamStats>>,
    sfx_cancel: Arc<AtomicBool>,
    self_cmd_tx: mpsc::UnboundedSender<BackendCmd>,
    mut cmd_rx: mpsc::UnboundedReceiver<BackendCmd>,
    ui_tx: std::sync::mpsc::Sender<UiMsg>,
    ctx: egui::Context,
) {
    let send_ui = |msg: UiMsg| {
        let _ = ui_tx.send(msg);
        ctx.request_repaint();
    };

    let (tts_tx, mut tts_rx) = mpsc::channel::<TtsJob>(cfg.max_queue_size);
    let (overlay_tx, _) = broadcast::channel::<OverlayEvent>(64);
    let cancel_flag = Arc::new(AtomicBool::new(false));

    // Global hotkey listener for TTS Mute/Unmute and Skip
    let hk_settings = Arc::clone(&live_settings);
    let hk_cancel = Arc::clone(&cancel_flag);
    let hk_overlay = overlay_tx.clone();
    let hk_ui = ui_tx.clone();
    let hk_ctx = ctx.clone();
    std::thread::Builder::new()
        .name("global-hotkeys".to_string())
        .spawn(move || {
            let mut prev_mute = false;
            let mut prev_skip = false;
            let prev_ptt = false;
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let (mute_vk, skip_vk) = {
                    let s = hk_settings.lock().unwrap();
                    (s.mute_hotkey_vk, s.skip_hotkey_vk)
                };
                let mute_now = is_key_down(mute_vk);
                let skip_now = is_key_down(skip_vk);
                if mute_now && !prev_mute {
                    let _ = hk_ui.send(UiMsg::ToggleMute);
                    hk_ctx.request_repaint();
                }
                if skip_now && !prev_skip {
                    hk_cancel.store(true, Ordering::Relaxed);
                    let _ = hk_ui.send(UiMsg::Idle);
                    let _ = hk_overlay.send(OverlayEvent::new("stop_audio", ""));
                    let _ = hk_overlay.send(OverlayEvent::new("idle", ""));
                    hk_ctx.request_repaint();
                }
                prev_mute = mute_now;
                prev_skip = skip_now;
                let _ = prev_ptt;
            }
        })
        .ok();

    let model_dir = cfg.model_dir.clone();
    let fp16 = cfg.fp16;
    let worker_settings = Arc::clone(&live_settings);
    let worker_cancel = Arc::clone(&cancel_flag);
    let audio_store: AudioStore = new_audio_store();
    let worker_audio_store = Arc::clone(&audio_store);
    let worker_overlay = overlay_tx.clone();
    let worker_ui = ui_tx.clone();
    let worker_ctx = ctx.clone();

    tokio::spawn(async move {
        let emit = |msg: UiMsg| {
            let _ = worker_ui.send(msg);
            worker_ctx.request_repaint();
        };
        emit(UiMsg::ModelStatus("Model indiriliyor...".to_string(), false));
        if let Err(err) = ensure_models_downloaded(&model_dir, fp16).await {
            error!("Model download failed: {err:#}");
            emit(UiMsg::ModelStatus("Model hatasi".to_string(), false));
            emit(UiMsg::Feed(FeedEntry {
                kind: FeedKind::Error,
                user: "Hata".to_string(),
                text: format!("Model indirilemedi: {err:#}"),
                tag: "hata",
            }));
            return;
        }

        let _ = std::thread::Builder::new()
            .name("ema-tts-gui-worker".to_string())
            .spawn(move || {
                let emit = |msg: UiMsg| {
                    let _ = worker_ui.send(msg);
                    worker_ctx.request_repaint();
                };
                let mut engine = match EmaEngine::load(&model_dir) {
                    Ok(e) => e,
                    Err(err) => {
                        error!("EMA load failed: {err:#}");
                        emit(UiMsg::ModelStatus("Model yuklenemedi".to_string(), false));
                        return;
                    }
                };
                emit(UiMsg::ModelStatus("EMA Lightning modeli hazir.".to_string(), true));

                let mut active_device: Option<String> = None;
                let mut player: Option<AudioPlayer> = None;
                let mut seed = 0u32;
                let rate = engine.sample_rate();

                while let Some(job) = tts_rx.blocking_recv() {
                    let (base_speed, tts_vol, duck_on, duck_lvl, want_device, muted, overlay_audio) = {
                        let s = worker_settings.lock().unwrap();
                        (
                            s.speed,
                            s.tts_volume,
                            s.ducking_enabled,
                            s.ducking_level,
                            s.device.clone(),
                            s.muted,
                            s.audio_overlay_only,
                        )
                    };
                    if muted {
                        continue;
                    }
                    let eff_speed = (base_speed * job.speed_mult).clamp(0.25, 4.0);
                    if overlay_audio {
                        worker_cancel.store(false, Ordering::Relaxed);
                        info!("TTS (overlay /audio) start: {}", job.text);
                        emit(UiMsg::Speaking(job.text.clone()));
                        let _ = worker_overlay.send(OverlayEvent::new("tts", job.text.clone()));
                        let mut pcm = Vec::new();
                        let gain = tts_vol.clamp(0.0, 2.0);
                        if let Err(err) = engine.synthesize_stream(
                            &job.text,
                            eff_speed,
                            seed,
                            &worker_cancel,
                            |chunk| {
                                for &x in chunk {
                                    pcm.push((x * gain).clamp(-1.0, 1.0));
                                }
                            },
                        ) {
                            warn!("Synthesis failed: {err:#}");
                            emit(UiMsg::Feed(FeedEntry {
                                kind: FeedKind::Error,
                                user: "TTS".to_string(),
                                text: format!("Ses uretilemedi: {err:#}"),
                                tag: "hata",
                            }));
                        } else if !pcm.is_empty() && !worker_cancel.load(Ordering::Relaxed) {
                            let wav = encode_wav_i16(&pcm, rate);
                            let wav_len = wav.len();
                            let url = push_audio_blob(&worker_audio_store, wav, "audio/wav");
                            info!("TTS (overlay /audio) queued: {url} ({wav_len} bytes)");
                            let _ = worker_overlay.send(OverlayEvent::new("audio", url));
                        }
                        worker_cancel.store(false, Ordering::Relaxed);
                        emit(UiMsg::Idle);
                        let _ = worker_overlay.send(OverlayEvent::new("idle", ""));
                        seed = seed.wrapping_add(1);
                        continue;
                    }
                    if player.is_none() || active_device != want_device {
                        match AudioPlayer::open(want_device.as_deref()) {
                            Ok(p) => {
                                active_device = want_device;
                                player = Some(p);
                            }
                            Err(err) => {
                                emit(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::Error,
                                    user: "Ses".to_string(),
                                    text: format!("Cihaz acilamadi: {err:#}"),
                                    tag: "hata",
                                }));
                                continue;
                            }
                        }
                    }

                    let _duck_guard = if duck_on {
                        Some(AudioDuckGuard::engage(duck_lvl))
                    } else {
                        None
                    };
                    worker_cancel.store(false, Ordering::Relaxed);
                    info!("TTS start: {}", job.text);
                    emit(UiMsg::Speaking(job.text.clone()));
                    let _ = worker_overlay.send(OverlayEvent::new("tts", job.text.clone()));
                    if let Some(ref p) = player {
                        if let Err(err) = engine.synthesize_stream(
                            &job.text,
                            eff_speed,
                            seed,
                            &worker_cancel,
                            |chunk| {
                                let gain = tts_vol.clamp(0.0, 2.0);
                                if (gain - 1.0).abs() < 0.001 {
                                    p.push_mono(chunk, rate);
                                } else {
                                    let scaled: Vec<f32> = chunk
                                        .iter()
                                        .map(|&x| (x * gain).clamp(-1.0, 1.0))
                                        .collect();
                                    p.push_mono(&scaled, rate);
                                }
                            },
                        ) {
                            warn!("Synthesis failed: {err:#}");
                            emit(UiMsg::Feed(FeedEntry {
                                kind: FeedKind::Error,
                                user: "TTS".to_string(),
                                text: format!("Ses uretilemedi: {err:#}"),
                                tag: "hata",
                            }));
                        }
                        let stalled = p.wait_until_drained(&worker_cancel);
                        info!("TTS done (stalled={stalled}): {}", job.text);
                        if stalled {
                            // Reopen audio device on the next message after a stream stall.
                            player = None;
                        }
                    }
                    worker_cancel.store(false, Ordering::Relaxed);
                    emit(UiMsg::Idle);
                    let _ = worker_overlay.send(OverlayEvent::new("idle", ""));
                    seed = seed.wrapping_add(1);
                }
            });
    });

    let mut ws_shutdown: Option<watch::Sender<bool>> = None;
    let mut ws_task: Option<JoinHandle<()>> = None;
    let mut chat_task: Option<JoinHandle<()>> = None;
    let mut costream_tasks: Vec<(watch::Sender<bool>, JoinHandle<()>, JoinHandle<()>)> = Vec::new();
    let mut overlay_shutdown: Option<watch::Sender<bool>> = None;

    let stop_connection = |ws_shutdown: &mut Option<watch::Sender<bool>>,
                           ws_task: &mut Option<JoinHandle<()>>,
                           chat_task: &mut Option<JoinHandle<()>>| {
        if let Some(tx) = ws_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(t) = ws_task.take() {
            t.abort();
        }
        if let Some(t) = chat_task.take() {
            t.abort();
        }
    };

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            BackendCmd::Connect {
                channel,
                chatroom_id,
            } => {
                let slug = channel.trim().trim_start_matches('@').to_lowercase();
                let room_id = match chatroom_id {
                    Some(id) if id > 0 => id,
                    _ => {
                        if slug.is_empty() {
                            send_ui(UiMsg::ConnError(
                                "Kanal adi veya Chatroom ID gerekli.".to_string(),
                            ));
                            continue;
                        }
                        match fetch_chatroom_id(&slug).await {
                            Ok(id) => id,
                            Err(err) => {
                                send_ui(UiMsg::ConnError(format!("{err:#}")));
                                continue;
                            }
                        }
                    }
                };

                stop_connection(&mut ws_shutdown, &mut ws_task, &mut chat_task);

                let (chat_tx, mut chat_rx) = mpsc::channel::<KickEvent>(128);
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let ws_url = cfg.ws_url.clone();

                ws_task = Some(tokio::spawn(async move {
                    listen_forever(room_id, &ws_url, chat_tx, shutdown_rx).await;
                }));
                ws_shutdown = Some(shutdown_tx);

                let skip_cmd = cfg.skip_command_normalized();
                let ignored_users = cfg.ignored_users_set();
                let ignore_prefixes = cfg.ignore_prefixes_vec();
                let max_chars = cfg.max_chars;
                let cooldown = cfg.user_cooldown_seconds;
                let settings_ref = Arc::clone(&live_settings);
                let stats_ref = Arc::clone(&stats);
                let sfx_cancel_ref = Arc::clone(&sfx_cancel);
                let tts_ref = tts_tx.clone();
                let overlay_ref = overlay_tx.clone();
                let cancel_ref = Arc::clone(&cancel_flag);
                let chat_ui = ui_tx.clone();
                let chat_ctx = ctx.clone();

                chat_task = Some(tokio::spawn(async move {
                    let deleted_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
                    let clear_epoch = Arc::new(AtomicU64::new(0));
                    let mut last_read_user = settings_ref.lock().unwrap().read_username;
                    let mut msg_filter = MessageFilter::new(
                        last_read_user,
                        max_chars,
                        cooldown,
                        ignored_users.clone(),
                        ignore_prefixes.clone(),
                    );
                    let mut hype = HypeDetector::new(10, 8, 20);
                    let mut greeter = FirstTimeGreeter::new(10);
                    let minigames = Arc::new(Mutex::new(MiniGames::new()));
                    let mut last_sfx: Option<Instant> = None;
                    let mut custom_cmd_last: HashMap<String, Instant> = HashMap::new();
                    let mut ov_counters = OverlayCounters::default();
                    let mut ov_latest = OverlayLatest::default();
                    let mut poll_epoch: u64 = 0;

                    let emit = |msg: UiMsg| {
                        if let UiMsg::Feed(ref e) = msg {
                            info!("FEED [{}] {}: {}", e.tag, e.user, e.text);
                        }
                        let _ = chat_ui.send(msg);
                        chat_ctx.request_repaint();
                    };

                    while let Some(ev) = chat_rx.recv().await {
                        match ev {
                            KickEvent::StreamAlert { kind, text } => {
                                let (
                                    alerts_on,
                                    follow_cfg,
                                    sub_cfg,
                                    sb_dir,
                                    sb_vol,
                                    sb_dev,
                                    out_dev,
                                ) = {
                                    let s = settings_ref.lock().unwrap();
                                    (
                                        s.alerts_enabled,
                                        s.follow_alert.clone(),
                                        s.sub_alert.clone(),
                                        s.soundboard_dir.clone(),
                                        s.soundboard_volume,
                                        s.soundboard_device,
                                        s.device.clone(),
                                    )
                                };
                                emit(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::System,
                                    user: kind.to_uppercase(),
                                    text: text.clone(),
                                    tag: kind,
                                }));
                                if alerts_on {
                                    let _ = overlay_ref
                                        .send(OverlayEvent::new("alert", text.clone()));
                                    let alert_cfg = if kind == "takip" {
                                        Some(follow_cfg)
                                    } else if matches!(kind, "abone" | "hediye") {
                                        Some(sub_cfg)
                                    } else {
                                        None
                                    };
                                    if let Some(cfg) = alert_cfg {
                                        let mut played_sfx = false;
                                        if !cfg.sfx_file.is_empty() && !sb_dir.is_empty() {
                                            if let Some((_, p)) = scan_soundboard_dir(&sb_dir)
                                                .into_iter()
                                                .find(|(c, _)| c == &cfg.sfx_file)
                                            {
                                                let dev = sb_dev
                                                    .map(|i| i.to_string())
                                                    .or(out_dev);
                                                play_audio_async(
                                                    p,
                                                    dev,
                                                    sb_vol,
                                                    Arc::clone(&sfx_cancel_ref),
                                                );
                                                played_sfx = true;
                                            }
                                        }
                                        let spoken = cfg
                                            .tts_template
                                            .replace("{text}", &text)
                                            .trim()
                                            .to_string();
                                        if !spoken.is_empty() {
                                            let delay = if cfg.play_mode == "once" && played_sfx {
                                                cfg.delay_secs.max(0.0)
                                            } else {
                                                0.0
                                            };
                                            if delay <= 0.0 {
                                                let _ = tts_ref.try_send(TtsJob {
                                                    text: spoken,
                                                    speed_mult: 1.0,
                                                });
                                            } else {
                                                let t_ref = tts_ref.clone();
                                                tokio::spawn(async move {
                                                    tokio::time::sleep(Duration::from_secs_f32(
                                                        delay,
                                                    ))
                                                    .await;
                                                    let _ = t_ref.try_send(TtsJob {
                                                        text: spoken,
                                                        speed_mult: 1.0,
                                                    });
                                                });
                                            }
                                        }
                                    } else {
                                        let _ = tts_ref.try_send(TtsJob {
                                            text: text.clone(),
                                            speed_mult: 1.0,
                                        });
                                    }
                                }
                                if matches!(kind, "takip" | "abone" | "hediye") {
                                    let who = text.split_whitespace().next().unwrap_or("Izleyici").to_string();
                                    if kind == "takip" {
                                        ov_latest.follower = who;
                                        ov_counters.followers = ov_counters.followers.saturating_add(1);
                                    } else if kind == "abone" {
                                        ov_latest.sub = who;
                                        ov_counters.subs = ov_counters.subs.saturating_add(1);
                                    } else {
                                        ov_latest.gifter = who;
                                        ov_counters.subs = ov_counters.subs.saturating_add(1);
                                    }
                                    let _ = overlay_ref.send(OverlayEvent::latest_state(ov_latest.clone()));
                                    let _ = overlay_ref.send(OverlayEvent::counters_state(ov_counters.clone()));
                                    emit(UiMsg::GoalIncrement {
                                        kind: kind.to_string(),
                                        amount: 1,
                                    });
                                }
                            }
                            KickEvent::StreamLive(live) => {
                                emit(UiMsg::StreamLive(live));
                            }
                            KickEvent::MessageDeleted { message_id } => {
                                let mut ids = deleted_ids.lock().unwrap();
                                if ids.len() > 500 {
                                    ids.clear();
                                }
                                ids.insert(message_id);
                                emit(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::System,
                                    user: "Sistem".to_string(),
                                    text: "Bir mesaj silindi.".to_string(),
                                    tag: "silme",
                                }));
                            }
                            KickEvent::ChatroomClear => {
                                clear_epoch.fetch_add(1, Ordering::Relaxed);
                                cancel_ref.store(true, Ordering::Relaxed);
                                emit(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::System,
                                    user: "Sistem".to_string(),
                                    text: "Sohbet temizlendi, bekleyen mesajlar iptal edildi."
                                        .to_string(),
                                    tag: "bilgi",
                                }));
                            }
                            KickEvent::Chat(msg) => {
                                stats_ref
                                    .lock()
                                    .unwrap()
                                    .record_message(&msg.username, &msg.content);
                                let _ = overlay_ref.send(OverlayEvent::chat_msg(
                                    msg.username.clone(),
                                    msg.content.clone(),
                                    if msg.is_broadcaster {
                                        "broadcaster"
                                    } else if msg.is_moderator {
                                        "mod"
                                    } else if msg.is_vip {
                                        "vip"
                                    } else if msg.is_subscriber {
                                        "sub"
                                    } else {
                                        "viewer"
                                    },
                                ));
                                {
                                    let lw = msg.content.trim().to_lowercase();
                                    if matches!(lw.as_str(), "w" | "l" | "gg" | "pog" | "kekw" | "haha" | "oha") {
                                        let _ = overlay_ref.send(OverlayEvent::emote(msg.content.trim().to_uppercase()));
                                    }
                                    if msg.is_privileged {
                                        let mut cnt_changed = false;
                                        if lw == "!death" || lw == "!olum" {
                                            ov_counters.deaths += 1;
                                            cnt_changed = true;
                                        } else if lw == "!win" {
                                            ov_counters.wins += 1;
                                            cnt_changed = true;
                                        } else if lw == "!loss" {
                                            ov_counters.losses += 1;
                                            cnt_changed = true;
                                        } else if lw == "!wl reset" {
                                            ov_counters.wins = 0;
                                            ov_counters.losses = 0;
                                            cnt_changed = true;
                                        }
                                        if cnt_changed {
                                            let _ = overlay_ref.send(OverlayEvent::counters_state(ov_counters.clone()));
                                        }
                                    }
                                }

                                let (
                                    current_read_user,
                                    delay,
                                    vip_mult,
                                    tts_perms,
                                    greeter_on,
                                    games_on,
                                    poll_sep,
                                    hype_on,
                                    hype_thresh,
                                    banned_csv,
                                    blacklist_csv,
                                    custom_cmds,
                                    bot_on,
                                    bot_token,
                                    bot_bid_str,
                                    bot_reply_clips,
                                    bot_reply_polls,
                                    sb_dir,
                                    sb_vol,
                                    sb_cooldown,
                                    sb_delay,
                                    sb_dev,
                                    sb_chat_on,
                                    sb_perms,
                                    out_dev,
                                ) = {
                                    let s = settings_ref.lock().unwrap();
                                    (
                                        s.read_username,
                                        s.delay_seconds,
                                        s.vip_speed_mult,
                                        s.tts_perms,
                                        s.greeter_enabled,
                                        s.minigames_enabled,
                                        s.poll_separator.clone(),
                                        s.hype_enabled,
                                        s.hype_threshold,
                                        s.banned_words_csv.clone(),
                                        s.blacklist_users_csv.clone(),
                                        s.custom_commands.clone(),
                                        s.chat_bot_enabled,
                                        s.chat_bot_token.clone(),
                                        s.chat_bot_broadcaster_id.clone(),
                                        s.chat_bot_reply_clips,
                                        s.chat_bot_reply_polls,
                                        s.soundboard_dir.clone(),
                                        s.soundboard_volume,
                                        s.soundboard_cooldown_secs,
                                        s.soundboard_delay_secs,
                                        s.soundboard_device,
                                        s.soundboard_chat_enabled,
                                        s.soundboard_perms,
                                        s.device.clone(),
                                    )
                                };

                                if hype_on {
                                    hype.set_min_messages(hype_thresh);
                                    if let Some(reason) =
                                        hype.push_message(&msg.content, Instant::now())
                                    {
                                        emit(UiMsg::ChatClipTrigger {
                                            user: msg.username.clone(),
                                            reason,
                                        });
                                    }
                                }

                                if current_read_user != last_read_user {
                                    last_read_user = current_read_user;
                                    msg_filter = MessageFilter::new(
                                        last_read_user,
                                        max_chars,
                                        cooldown,
                                        ignored_users.clone(),
                                        ignore_prefixes.clone(),
                                    );
                                }

                                let sender_lc = msg.username.trim().to_lowercase();
                                let is_blacklisted = blacklist_csv
                                    .split(',')
                                    .map(|u| u.trim().to_lowercase())
                                    .any(|u| !u.is_empty() && u == sender_lc);
                                if is_blacklisted {
                                    emit(UiMsg::Feed(FeedEntry {
                                        kind: FeedKind::Filtered,
                                        user: msg.username,
                                        text: msg.content,
                                        tag: "kara liste",
                                    }));
                                    continue;
                                }

                                let banned = BannedWordFilter::from_csv(&banned_csv);
                                if banned.is_blocked(&msg.content) {
                                    emit(UiMsg::Feed(FeedEntry {
                                        kind: FeedKind::Filtered,
                                        user: msg.username,
                                        text: msg.content,
                                        tag: "yasakli",
                                    }));
                                    continue;
                                }

                                if let Some(ref cmd) = skip_cmd {
                                    if msg.is_privileged
                                        && msg.content.trim().to_lowercase() == *cmd
                                    {
                                        cancel_ref.store(true, Ordering::Relaxed);
                                        emit(UiMsg::Feed(FeedEntry {
                                            kind: FeedKind::System,
                                            user: msg.username,
                                            text: "Atlama komutu gonderildi.".to_string(),
                                            tag: "skip",
                                        }));
                                        continue;
                                    }
                                }

                                {
                                    let lowered = msg.content.trim().to_lowercase();
                                    if lowered == "klip al" || lowered == "!klip" {
                                        emit(UiMsg::ChatClipTrigger {
                                            user: msg.username.clone(),
                                            reason: format!("Chat: {}", msg.username),
                                        });
                                        if bot_on && bot_reply_clips {
                                            if let Ok(bid) = parse_broadcaster_id(&bot_bid_str) {
                                                let tok = bot_token.clone();
                                                let reply = format!(
                                                    "@{} klip tetiklendi!",
                                                    msg.username
                                                );
                                                tokio::spawn(async move {
                                                    let _ = send_kick_chat_message(&tok, bid, &reply).await;
                                                });
                                            }
                                        }
                                    } else if let Some(cmd) = custom_cmds.iter().find(|c| {
                                        let trig = c.trigger.trim().to_lowercase();
                                        !trig.is_empty()
                                            && (lowered == trig
                                                || lowered
                                                    .split_whitespace()
                                                    .next()
                                                    == Some(trig.as_str()))
                                    }) {
                                        let trig_key = cmd.trigger.trim().to_lowercase();
                                        let cd_ok = custom_cmd_last.get(&trig_key).is_none_or(|t| {
                                            t.elapsed()
                                                >= Duration::from_secs(u64::from(cmd.cooldown_secs))
                                        });
                                        if cd_ok {
                                            custom_cmd_last.insert(trig_key, Instant::now());
                                            let resp = cmd.response.clone();
                                            emit(UiMsg::Feed(FeedEntry {
                                                kind: FeedKind::System,
                                                user: msg.username.clone(),
                                                text: format!("{} -> {resp}", cmd.trigger),
                                                tag: "komut",
                                            }));
                                            let _ = overlay_ref
                                                .send(OverlayEvent::new("alert", resp.clone()));
                                            if cmd.speak_tts {
                                                let _ = tts_ref.try_send(TtsJob {
                                                    text: resp.clone(),
                                                    speed_mult: 1.0,
                                                });
                                            }
                                            if cmd.send_chat && bot_on {
                                                if let Ok(bid) = parse_broadcaster_id(&bot_bid_str) {
                                                    let tok = bot_token.clone();
                                                    tokio::spawn(async move {
                                                        let _ = send_kick_chat_message(&tok, bid, &resp).await;
                                                    });
                                                }
                                            }
                                            continue;
                                        }
                                    } else if sb_chat_on && lowered.starts_with('!') && !sb_dir.is_empty() {
                                        if !sb_perms.allows(&msg) {
                                            emit(UiMsg::Feed(FeedEntry {
                                                kind: FeedKind::Filtered,
                                                user: msg.username.clone(),
                                                text: format!("{lowered} (yetki yetersiz)"),
                                                tag: "yetki",
                                            }));
                                            continue;
                                        }
                                        let cooldown_ok = last_sfx.is_none_or(|t| {
                                            t.elapsed()
                                                >= Duration::from_secs(u64::from(sb_cooldown))
                                        });
                                        if cooldown_ok {
                                            if let Some((_, sfx_path)) =
                                                scan_soundboard_dir(&sb_dir)
                                                    .into_iter()
                                                    .find(|(cmd, _)| cmd == &lowered)
                                            {
                                                last_sfx = Some(Instant::now());
                                                let target_dev = sb_dev
                                                    .map(|i| i.to_string())
                                                    .or(out_dev);
                                                let cancel_ref = Arc::clone(&sfx_cancel_ref);
                                                if sb_delay <= 0.0 {
                                                    play_audio_async(
                                                        sfx_path,
                                                        target_dev,
                                                        sb_vol,
                                                        cancel_ref,
                                                    );
                                                } else {
                                                    tokio::spawn(async move {
                                                        tokio::time::sleep(Duration::from_secs_f32(
                                                            sb_delay,
                                                        ))
                                                        .await;
                                                        play_audio_async(
                                                            sfx_path,
                                                            target_dev,
                                                            sb_vol,
                                                            cancel_ref,
                                                        );
                                                    });
                                                }
                                                emit(UiMsg::Feed(FeedEntry {
                                                    kind: FeedKind::System,
                                                    user: msg.username.clone(),
                                                    text: format!("Ses efekti: {lowered}"),
                                                    tag: "ses",
                                                }));
                                                continue;
                                            }
                                        }
                                    }
                                }

                                if games_on {
                                    let maybe_announce = minigames.lock().unwrap().handle_command(
                                        &msg.username,
                                        &msg.content,
                                        msg.is_privileged,
                                        &poll_sep,
                                    );
                                    if let Some(announce) = maybe_announce {
                                        let poll_snap = minigames.lock().unwrap().poll.clone();
                                        let auto_close_secs = if msg
                                            .content
                                            .trim()
                                            .to_lowercase()
                                            .starts_with("!anket ")
                                        {
                                            poll_snap.as_ref().and_then(|p| p.duration_secs)
                                        } else {
                                            None
                                        };
                                        emit(UiMsg::PollUpdated(poll_snap.clone()));
                                        let _ = overlay_ref.send(OverlayEvent::poll_state(
                                            poll_snap.as_ref().map(|p| OverlayPoll {
                                                question: p.question.clone(),
                                                options: p.options.clone(),
                                                votes: p.votes.clone(),
                                                active: p.active,
                                                remaining_secs: p.duration_secs,
                                            }),
                                        ));
                                        let _ = overlay_ref
                                            .send(OverlayEvent::new("poll", announce.clone()));
                                        let _ = tts_ref.try_send(TtsJob {
                                            text: announce.clone(),
                                            speed_mult: 1.0,
                                        });
                                        emit(UiMsg::Feed(FeedEntry {
                                            kind: FeedKind::System,
                                            user: "Oyun".to_string(),
                                            text: announce.clone(),
                                            tag: "komut",
                                        }));
                                        if bot_on && bot_reply_polls {
                                            if let Ok(bid) = parse_broadcaster_id(&bot_bid_str) {
                                                let tok = bot_token.clone();
                                                let reply = announce;
                                                tokio::spawn(async move {
                                                    let _ = send_kick_chat_message(&tok, bid, &reply).await;
                                                });
                                            }
                                        }
                                        if let Some(secs) = auto_close_secs {
                                            poll_epoch += 1;
                                            let mg_ref = Arc::clone(&minigames);
                                            let o_ref = overlay_ref.clone();
                                            let t_ref = tts_ref.clone();
                                            let p_ui = chat_ui.clone();
                                            let p_ctx = chat_ctx.clone();
                                            tokio::spawn(async move {
                                                tokio::time::sleep(Duration::from_secs(secs)).await;
                                                let closed = mg_ref.lock().unwrap().close_poll();
                                                if let Some(text) = closed {
                                                    let snap = mg_ref.lock().unwrap().poll.clone();
                                                    let _ = o_ref.send(OverlayEvent::poll_state(
                                                        snap.as_ref().map(|p| OverlayPoll {
                                                            question: p.question.clone(),
                                                            options: p.options.clone(),
                                                            votes: p.votes.clone(),
                                                            active: p.active,
                                                            remaining_secs: Some(0),
                                                        }),
                                                    ));
                                                    let _ = p_ui.send(UiMsg::PollUpdated(snap));
                                                    let _ = p_ui.send(UiMsg::Feed(FeedEntry {
                                                        kind: FeedKind::System,
                                                        user: "Anket".to_string(),
                                                        text: text.clone(),
                                                        tag: "anket",
                                                    }));
                                                    let _ = o_ref.send(OverlayEvent::new(
                                                        "poll",
                                                        text.clone(),
                                                    ));
                                                    let _ = t_ref.try_send(TtsJob {
                                                        text,
                                                        speed_mult: 1.0,
                                                    });
                                                    p_ctx.request_repaint();
                                                }
                                            });
                                        }
                                        let _ = poll_epoch;
                                        continue;
                                    }
                                    if msg.content.trim().to_lowercase().starts_with("!oy") {
                                        let snap = minigames.lock().unwrap().poll.clone();
                                        let _ = overlay_ref.send(OverlayEvent::poll_state(
                                            snap.as_ref().map(|p| OverlayPoll {
                                                question: p.question.clone(),
                                                options: p.options.clone(),
                                                votes: p.votes.clone(),
                                                active: p.active,
                                                remaining_secs: None,
                                            }),
                                        ));
                                        emit(UiMsg::PollUpdated(snap));
                                    }
                                }

                                let pending_greet = if greeter_on {
                                    greeter.maybe_greet(&msg.username, Instant::now())
                                } else {
                                    None
                                };

                                if !tts_perms.allows(&msg) {
                                    emit(UiMsg::Feed(FeedEntry {
                                        kind: FeedKind::Filtered,
                                        user: msg.username,
                                        text: msg.content,
                                        tag: "yetki",
                                    }));
                                    continue;
                                }

                                let speed_mult = if msg.is_privileged || msg.is_subscriber {
                                    vip_mult
                                } else {
                                    1.0
                                };

                                if let Some(raw_spoken) =
                                    msg_filter.process(&msg.username, &msg.content)
                                {
                                    let custom_tpl = settings_ref.lock().unwrap().tts_msg_template.trim().to_string();
                                    let spoken = if current_read_user && !custom_tpl.is_empty() {
                                        let clean_body = msg
                                            .content
                                            .trim()
                                            .to_string();
                                        let _ = raw_spoken;
                                        custom_tpl
                                            .replace("{user}", &msg.username)
                                            .replace("{message}", &clean_body)
                                    } else {
                                        raw_spoken
                                    };
                                    if delay <= 0.0 {
                                        if let Some(greet) = pending_greet {
                                            let _ = tts_ref.try_send(TtsJob {
                                                text: greet,
                                                speed_mult: 1.0,
                                            });
                                        }
                                        if let Some(ref mid) = msg.id {
                                            emit(UiMsg::ChatMessageId {
                                                key: format!("{}|{}", msg.username, msg.content),
                                                id: mid.clone(),
                                            });
                                        }
                                        emit(UiMsg::Feed(FeedEntry {
                                            kind: FeedKind::Chat,
                                            user: msg.username,
                                            text: msg.content,
                                            tag: "okunacak",
                                        }));
                                        if let Err(err) = tts_ref.try_send(TtsJob {
                                            text: spoken,
                                            speed_mult,
                                        }) {
                                            emit(UiMsg::Feed(FeedEntry {
                                                kind: FeedKind::Error,
                                                user: "TTS".to_string(),
                                                text: format!("TTS kuyrugu hatasi: {err}"),
                                                tag: "hata",
                                            }));
                                        }
                                    } else {
                                        let deleted_ids = Arc::clone(&deleted_ids);
                                        let clear_epoch = Arc::clone(&clear_epoch);
                                        let epoch = clear_epoch.load(Ordering::Relaxed);
                                        let msg_id = msg.id.clone();
                                        let user = msg.username.clone();
                                        let raw_content = msg.content.clone();
                                        let tts_ref = tts_ref.clone();
                                        let chat_ui = chat_ui.clone();
                                        let chat_ctx = chat_ctx.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(Duration::from_secs_f64(delay))
                                                .await;
                                            let send = |m: UiMsg| {
                                                if let UiMsg::Feed(ref e) = m {
                                                    info!("FEED [{}] {}: {}", e.tag, e.user, e.text);
                                                }
                                                let _ = chat_ui.send(m);
                                                chat_ctx.request_repaint();
                                            };
                                            if clear_epoch.load(Ordering::Relaxed) != epoch {
                                                send(UiMsg::Feed(FeedEntry {
                                                    kind: FeedKind::Deleted,
                                                    user,
                                                    text: raw_content,
                                                    tag: "silindi",
                                                }));
                                                return;
                                            }
                                            if let Some(ref id) = msg_id {
                                                if deleted_ids.lock().unwrap().remove(id) {
                                                    send(UiMsg::Feed(FeedEntry {
                                                        kind: FeedKind::Deleted,
                                                        user,
                                                        text: raw_content,
                                                        tag: "silindi",
                                                    }));
                                                    return;
                                                }
                                            }
                                            let (final_raw, final_spoken) = (raw_content, spoken);
                                            if let Some(ref mid) = msg_id {
                                                send(UiMsg::ChatMessageId {
                                                    key: format!("{user}|{final_raw}"),
                                                    id: mid.clone(),
                                                });
                                            }
                                            send(UiMsg::Feed(FeedEntry {
                                                kind: FeedKind::Chat,
                                                user,
                                                text: final_raw,
                                                tag: "okunacak",
                                            }));
                                            if let Some(greet) = pending_greet {
                                                let _ = tts_ref.try_send(TtsJob {
                                                    text: greet,
                                                    speed_mult: 1.0,
                                                });
                                            }
                                            if let Err(err) = tts_ref.try_send(TtsJob {
                                                text: final_spoken,
                                                speed_mult,
                                            }) {
                                                send(UiMsg::Feed(FeedEntry {
                                                    kind: FeedKind::Error,
                                                    user: "TTS".to_string(),
                                                    text: format!("TTS kuyrugu hatasi: {err}"),
                                                    tag: "hata",
                                                }));
                                            }
                                        });
                                    }
                                } else {
                                    emit(UiMsg::Feed(FeedEntry {
                                        kind: FeedKind::Filtered,
                                        user: msg.username,
                                        text: msg.content,
                                        tag: "filtrelendi",
                                    }));
                                }
                            }
                        }
                    }
                    warn!("chat_task loop exited for room {room_id}");
                }));

                info!("GUI connected to Kick chatroom {room_id}");
                send_ui(UiMsg::KickConnected(room_id));
                let live_ui = ui_tx.clone();
                let live_ctx = ctx.clone();
                let live_slug = slug.clone();
                tokio::spawn(async move {
                    if let Ok(true) = fetch_is_live(&live_slug).await {
                        let _ = live_ui.send(UiMsg::StreamLive(true));
                        live_ctx.request_repaint();
                    }
                });
                send_ui(UiMsg::Feed(FeedEntry {
                    kind: FeedKind::System,
                    user: "Sistem".to_string(),
                    text: format!("Kick baglantisi baslatildi (chatroom #{room_id})."),
                    tag: "bilgi",
                }));
            }
            BackendCmd::SyncCostream {
                enabled,
                channels_csv,
                prefix,
            } => {
                for (tx, ws_t, msg_t) in costream_tasks.drain(..) {
                    let _ = tx.send(true);
                    ws_t.abort();
                    msg_t.abort();
                }
                if !enabled {
                    send_ui(UiMsg::Feed(FeedEntry {
                        kind: FeedKind::System,
                        user: "Ortak".to_string(),
                        text: "Ortak yayin TTS kapatildi.".to_string(),
                        tag: "ortak",
                    }));
                    continue;
                }
                let partners = parse_costream_channels(&channels_csv);
                if partners.is_empty() {
                    continue;
                }
                for partner in partners {
                    let room_id = match partner.parse::<u64>() {
                        Ok(id) => id,
                        Err(_) => match fetch_chatroom_id(&partner).await {
                            Ok(id) => id,
                            Err(err) => {
                                send_ui(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::Error,
                                    user: "Ortak".to_string(),
                                    text: format!("{partner} chatroom bulunamadi: {err}"),
                                    tag: "hata",
                                }));
                                continue;
                            }
                        },
                    };
                    let (sh_tx, sh_rx) = watch::channel(false);
                    let (ev_tx, mut ev_rx) = mpsc::channel::<KickEvent>(64);
                    let ws_url = cfg.ws_url.clone();
                    let ws_t = tokio::spawn(async move {
                        listen_forever(room_id, &ws_url, ev_tx, sh_rx).await;
                    });
                    let c_settings = Arc::clone(&live_settings);
                    let c_tts = tts_tx.clone();
                    let c_overlay = overlay_tx.clone();
                    let c_ui = ui_tx.clone();
                    let c_ctx = ctx.clone();
                    let c_label = partner.clone();
                    let msg_t = tokio::spawn(async move {
                        while let Some(ev) = ev_rx.recv().await {
                            if let KickEvent::Chat(msg) = ev {
                                let (muted, perms, read_u, vip_mult, banned_csv, black_csv, msg_tpl) = {
                                    let s = c_settings.lock().unwrap();
                                    (
                                        s.muted,
                                        s.tts_perms,
                                        s.read_username,
                                        s.vip_speed_mult,
                                        s.banned_words_csv.clone(),
                                        s.blacklist_users_csv.clone(),
                                        s.tts_msg_template.trim().to_string(),
                                    )
                                };
                                let user_l = msg.username.to_lowercase();
                                let blacklisted = black_csv
                                    .split(',')
                                    .map(|u| u.trim().to_lowercase())
                                    .any(|u| !u.is_empty() && u == user_l);
                                if blacklisted || BannedWordFilter::from_csv(&banned_csv).is_blocked(&msg.content) {
                                    continue;
                                }
                                let display_user = format!("[{c_label}] {}", msg.username);
                                let _ = c_overlay.send(OverlayEvent::chat_msg(
                                    display_user.clone(),
                                    msg.content.clone(),
                                    "ortak",
                                ));
                                let _ = c_ui.send(UiMsg::Feed(FeedEntry {
                                    kind: FeedKind::Chat,
                                    user: display_user,
                                    text: msg.content.clone(),
                                    tag: "ortak",
                                }));
                                c_ctx.request_repaint();
                                if muted || !perms.allows(&msg) || msg.content.trim().starts_with('!') {
                                    continue;
                                }
                                let spoken = if read_u && !msg_tpl.is_empty() {
                                    let body = msg_tpl
                                        .replace("{user}", &msg.username)
                                        .replace("{message}", msg.content.trim());
                                    if prefix {
                                        format!("{c_label} kanalindan {body}")
                                    } else {
                                        body
                                    }
                                } else {
                                    match (prefix, read_u) {
                                        (true, true) => format!("{c_label} kanalindan {}: {}", msg.username, msg.content.trim()),
                                        (true, false) => format!("{c_label}: {}", msg.content.trim()),
                                        (false, true) => format!("{}: {}", msg.username, msg.content.trim()),
                                        (false, false) => msg.content.trim().to_string(),
                                    }
                                };
                                let mult = if msg.is_vip || msg.is_moderator || msg.is_broadcaster {
                                    vip_mult
                                } else {
                                    1.0
                                };
                                let _ = c_tts.try_send(TtsJob {
                                    text: spoken,
                                    speed_mult: mult,
                                });
                            }
                        }
                    });
                    costream_tasks.push((sh_tx, ws_t, msg_t));
                    send_ui(UiMsg::Feed(FeedEntry {
                        kind: FeedKind::System,
                        user: "Ortak".to_string(),
                        text: format!("Ortak yayin baglandi: {partner} (#{room_id})"),
                        tag: "ortak",
                    }));
                }
            }
            BackendCmd::Disconnect => {
                stop_connection(&mut ws_shutdown, &mut ws_task, &mut chat_task);
                send_ui(UiMsg::KickDisconnected);
                send_ui(UiMsg::Feed(FeedEntry {
                    kind: FeedKind::System,
                    user: "Sistem".to_string(),
                    text: "Kick baglantisi kesildi.".to_string(),
                    tag: "bilgi",
                }));
            }
            BackendCmd::Speak(job) => {
                let _ = tts_tx.try_send(job);
            }
            BackendCmd::Skip => {
                cancel_flag.store(true, Ordering::Relaxed);
                send_ui(UiMsg::Idle);
                let _ = overlay_tx.send(OverlayEvent::new("stop_audio", ""));
                let _ = overlay_tx.send(OverlayEvent::new("idle", ""));
            }
            BackendCmd::StartOverlay(port) => {
                if let Some(tx) = overlay_shutdown.take() {
                    let _ = tx.send(true);
                }
                let (tx, rx) = watch::channel(false);
                overlay_shutdown = Some(tx);
                let o_tx = overlay_tx.clone();
                let o_ui = ui_tx.clone();
                let o_ctx = ctx.clone();

                let (act_tx, mut act_rx) = mpsc::unbounded_channel::<WebAction>();
                let app_state_arc = Arc::new(Mutex::new({
                    let s = live_settings.lock().unwrap();
                    WebAppState {
                        channel: cfg.channel.clone(),
                        chatroom_id: cfg.chatroom_id,
                        speed: s.speed,
                        tts_volume: s.tts_volume,
                        delay_seconds: s.delay_seconds as f32,
                        read_username: s.read_username,
                        greeter_enabled: s.greeter_enabled,
                        ducking_enabled: s.ducking_enabled,
                        muted: s.muted,
                        obs_ws_port: 4455,
                        has_oauth: !s.chat_bot_token.trim().is_empty(),
                        extra: serde_json::Value::Null,
                    }
                }));
                let _ = ui_tx.send(UiMsg::WebStateHandle(Arc::clone(&app_state_arc)));
                let act_settings = Arc::clone(&live_settings);
                let act_cmd = self_cmd_tx.clone();
                let act_tts = tts_tx.clone();
                let act_sfx_cancel = Arc::clone(&sfx_cancel);
                let act_cancel = Arc::clone(&cancel_flag);
                let act_overlay = overlay_tx.clone();
                let act_audio_store = Arc::clone(&audio_store);
                let srv_audio_store = Arc::clone(&audio_store);
                let act_ui = ui_tx.clone();
                let act_ctx = ctx.clone();
                let act_state = Arc::clone(&app_state_arc);
                tokio::spawn(async move {
                    while let Some(act) = act_rx.recv().await {
                        match act.action.as_str() {
                            "connect" => {
                                let ch = act.channel.trim().to_string();
                                act_state.lock().unwrap().channel = ch.clone();
                                act_state.lock().unwrap().chatroom_id = act.chatroom_id;
                                let _ = act_cmd.send(BackendCmd::Connect {
                                    channel: ch,
                                    chatroom_id: act.chatroom_id,
                                });
                            }
                            "disconnect" => {
                                let _ = act_cmd.send(BackendCmd::Disconnect);
                            }
                            "speak" => {
                                if !act.text.trim().is_empty() {
                                    let _ = act_tts.try_send(TtsJob {
                                        text: act.text,
                                        speed_mult: 1.0,
                                    });
                                }
                            }
                            "skip" => {
                                act_cancel.store(true, Ordering::Relaxed);
                                let _ = act_ui.send(UiMsg::Idle);
                                let _ = act_overlay.send(OverlayEvent::new("stop_audio", ""));
                                let _ = act_overlay.send(OverlayEvent::new("idle", ""));
                            }
                            "mute" => {
                                let m = act.muted.unwrap_or(false);
                                act_settings.lock().unwrap().muted = m;
                                act_state.lock().unwrap().muted = m;
                                if m {
                                    act_cancel.store(true, Ordering::Relaxed);
                                    let _ = act_overlay.send(OverlayEvent::new("stop_audio", ""));
                                }
                                let _ = act_ui.send(UiMsg::WebSettingsChanged);
                            }
                            "set_tts" => {
                                {
                                    let mut s = act_settings.lock().unwrap();
                                    let mut st = act_state.lock().unwrap();
                                    if let Some(v) = act.speed {
                                        s.speed = v.clamp(0.25, 4.0);
                                        st.speed = s.speed;
                                    }
                                    if let Some(v) = act.tts_volume {
                                        s.tts_volume = v.clamp(0.0, 2.0);
                                        st.tts_volume = s.tts_volume;
                                    }
                                    if let Some(v) = act.delay_seconds {
                                        s.delay_seconds = (v.clamp(0.0, 30.0)) as f64;
                                        st.delay_seconds = s.delay_seconds as f32;
                                    }
                                    if let Some(v) = act.read_username {
                                        s.read_username = v;
                                        st.read_username = v;
                                    }
                                    if let Some(v) = act.greeter_enabled {
                                        s.greeter_enabled = v;
                                        st.greeter_enabled = v;
                                    }
                                    if let Some(v) = act.ducking_enabled {
                                        s.ducking_enabled = v;
                                        st.ducking_enabled = v;
                                    }
                                }
                                let _ = act_ui.send(UiMsg::WebSettingsChanged);
                            }
                            "obs_save_replay" | "obs_start_replay" | "obs_set_scene"
                            | "update_settings" | "clip_start" | "clip_stop" | "clip_save"
                            | "clip_calibrate" | "set_autostart" | "refresh_token"
                            | "costream_sync" => {
                                let _ = act_ui.send(UiMsg::WebActionPatch(act));
                            }
                            "donation_tts" => {
                                let (tpl_msg, tpl_empty, sfx_file, sfx_delay, sb_dir, sb_vol, sb_dev, out_dev) = {
                                    let s = act_settings.lock().unwrap();
                                    (
                                        s.donation_tts_template.clone(),
                                        s.donation_tts_no_msg_template.clone(),
                                        s.donation_sfx_file.trim().to_string(),
                                        s.donation_sfx_delay_secs,
                                        s.soundboard_dir.clone(),
                                        s.soundboard_volume,
                                        s.soundboard_device,
                                        s.device.clone(),
                                    )
                                };
                                let mut played_sfx = false;
                                if !sfx_file.is_empty() {
                                    let direct = PathBuf::from(&sfx_file);
                                    let target = if direct.is_file() {
                                        Some(direct)
                                    } else if !sb_dir.is_empty() {
                                        let key = if sfx_file.starts_with('!') {
                                            sfx_file.to_lowercase()
                                        } else {
                                            format!("!{}", sfx_file.to_lowercase())
                                        };
                                        scan_soundboard_dir(&sb_dir)
                                            .into_iter()
                                            .find(|(c, _)| c == &key)
                                            .map(|(_, p)| p)
                                    } else {
                                        None
                                    };
                                    if let Some(path) = target {
                                        let overlay_audio = act_settings.lock().unwrap().audio_overlay_only;
                                        if overlay_audio {
                                            if let Ok(bytes) = std::fs::read(&path) {
                                                let mime = match path
                                                    .extension()
                                                    .and_then(|e| e.to_str())
                                                    .map(|s| s.to_lowercase())
                                                    .as_deref()
                                                {
                                                    Some("mp3") => "audio/mpeg",
                                                    Some("ogg") | Some("opus") => "audio/ogg",
                                                    Some("flac") => "audio/flac",
                                                    Some("m4a") => "audio/mp4",
                                                    _ => "audio/wav",
                                                };
                                                let url = push_audio_blob(&act_audio_store, bytes, mime);
                                                let _ = act_overlay.send(OverlayEvent::new("audio", url));
                                                played_sfx = true;
                                            }
                                        } else {
                                            let dev = sb_dev.map(|i| i.to_string()).or(out_dev);
                                            play_audio_async(path, dev, sb_vol, Arc::clone(&act_sfx_cancel));
                                            played_sfx = true;
                                        }
                                    }
                                }
                                let spoken = if let Some(obj) = act.settings.as_object() {
                                    let sender = obj.get("sender").and_then(|v| v.as_str()).unwrap_or("Bir izleyici");
                                    let amount = obj.get("amount").and_then(|v| v.as_str()).unwrap_or("");
                                    let message = obj.get("message").and_then(|v| v.as_str()).unwrap_or("").trim();
                                    let tpl = if message.is_empty() { &tpl_empty } else { &tpl_msg };
                                    tpl.replace("{sender}", sender)
                                        .replace("{amount}", amount)
                                        .replace("{message}", message)
                                } else {
                                    act.text.clone()
                                };
                                if !spoken.trim().is_empty() {
                                    let tts_clone = act_tts.clone();
                                    if played_sfx && sfx_delay > 0.05 {
                                        let delay = Duration::from_secs_f32(sfx_delay);
                                        tokio::spawn(async move {
                                            tokio::time::sleep(delay).await;
                                            let _ = tts_clone.try_send(TtsJob {
                                                text: spoken,
                                                speed_mult: 1.0,
                                            });
                                        });
                                    } else {
                                        let _ = tts_clone.try_send(TtsJob {
                                            text: spoken,
                                            speed_mult: 1.0,
                                        });
                                    }
                                }
                            }
                            "bot_action" => {
                                let (tok, bid_s) = {
                                    let s = act_settings.lock().unwrap();
                                    (s.chat_bot_token.clone(), s.chat_bot_broadcaster_id.clone())
                                };
                                if let Ok(bid) = parse_broadcaster_id(&bid_s) {
                                    if !tok.trim().is_empty() {
                                        let res = dispatch_command_action(&tok, bid, &act.text).await;
                                        match res {
                                            Ok(msg) => {
                                                let _ = act_tts.try_send(TtsJob {
                                                    text: msg.clone(),
                                                    speed_mult: 1.0,
                                                });
                                                let _ = act_ui.send(UiMsg::ChatBotStatus(msg, false));
                                            }
                                            Err(err) => {
                                                let _ = act_ui
                                                    .send(UiMsg::ChatBotStatus(format!("{err}"), true));
                                            }
                                        }
                                    }
                                }
                            }
                            "oauth_login" => {
                                let (cid, csec) = {
                                    let s = act_settings.lock().unwrap();
                                    (s.oauth_client_id.clone(), s.oauth_client_secret.clone())
                                };
                                if !cid.is_empty() && !csec.is_empty() {
                                    let res = run_kick_oauth_login(&cid, &csec)
                                        .await
                                        .map_err(|e| format!("{e}"));
                                    let _ = act_ui.send(UiMsg::KickOAuthDone(res));
                                }
                            }
                            "fetch_followers" => {
                                let ch = act_state.lock().unwrap().channel.clone();
                                if let Ok(fc) = fetch_followers_count(&ch).await {
                                    let _ = act_ui.send(UiMsg::FollowersFetched(fc as u32));
                                }
                            }
                            _ => {}
                        }
                        act_ctx.request_repaint();
                    }
                });

                tokio::spawn(async move {
                    if let Err(err) =
                        run_overlay_server(port, o_tx, act_tx, app_state_arc, srv_audio_store, rx).await
                    {
                        let _ = o_ui.send(UiMsg::OverlayStatus(false, format!("Hata: {err}")));
                        o_ctx.request_repaint();
                    }
                });
                send_ui(UiMsg::OverlayStatus(
                    true,
                    format!("Calisiyor: http://127.0.0.1:{port}/dashboard"),
                ));
            }
            BackendCmd::StopOverlay => {
                if let Some(tx) = overlay_shutdown.take() {
                    let _ = tx.send(true);
                }
                send_ui(UiMsg::OverlayStatus(false, "Kapali".to_string()));
            }
            BackendCmd::OverlayAlert(ev) => {
                let is_err = ev.text.starts_with("9:16 hata:");
                if ev.text.starts_with("9:16 ") {
                    send_ui(UiMsg::ExportStatus(ev.text.clone(), is_err));
                }
                let _ = overlay_tx.send(ev);
            }
            BackendCmd::ObsSaveReplay { port, password } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match send_obs_request(port, &password, "SaveReplayBuffer").await {
                        Ok(()) => {
                            let _ = ui.send(UiMsg::ObsStatus(
                                "OBS Replay Buffer kaydedildi.".to_string(),
                                false,
                            ));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ObsStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::ObsStartReplay { port, password } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match send_obs_request(port, &password, "StartReplayBuffer").await {
                        Ok(()) => {
                            let _ = ui.send(UiMsg::ObsStatus(
                                "OBS Replay Buffer baslatildi.".to_string(),
                                false,
                            ));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ObsStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::SendChatMessage {
                token,
                broadcaster_id,
                text,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match send_kick_chat_message(&token, broadcaster_id, &text).await {
                        Ok(()) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(
                                format!("Gonderildi: {text}"),
                                false,
                            ));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::KickOAuthLogin {
                client_id,
                client_secret,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let res = run_kick_oauth_login(&client_id, &client_secret)
                        .await
                        .map_err(|e| format!("{e}"));
                    let _ = ui.send(UiMsg::KickOAuthDone(res));
                    ctx.request_repaint();
                });
            }
            BackendCmd::ExecuteBotAction {
                token,
                broadcaster_id,
                action,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                let tts_ref = tts_tx.clone();
                let settings_for_refresh = Arc::clone(&live_settings);
                tokio::spawn(async move {
                    let mut result = dispatch_command_action(&token, broadcaster_id, &action).await;
                    if let Err(ref err) = result {
                        if err.to_string().contains("401") {
                            let (cid, csec, rt) = {
                                let s = settings_for_refresh.lock().unwrap();
                                (
                                    s.oauth_client_id.clone(),
                                    s.oauth_client_secret.clone(),
                                    s.oauth_refresh_token.clone(),
                                )
                            };
                            if !cid.is_empty() && !csec.is_empty() && !rt.is_empty() {
                                if let Ok(tokens) = refresh_kick_token(&cid, &csec, &rt).await {
                                    let new_tok = tokens.access_token.clone();
                                    let _ = ui.send(UiMsg::KickOAuthDone(Ok(tokens)));
                                    result =
                                        dispatch_command_action(&new_tok, broadcaster_id, &action)
                                            .await;
                                }
                            }
                        }
                    }
                    match result {
                        Ok(msg) => {
                            let _ = tts_ref.try_send(TtsJob {
                                text: msg.clone(),
                                speed_mult: 1.0,
                            });
                            let _ = ui.send(UiMsg::ChatBotStatus(msg, false));
                        }
                        Err(err) => {
                            let _ = tts_ref.try_send(TtsJob {
                                text: "İşlem başarısız oldu.".to_string(),
                                speed_mult: 1.0,
                            });
                            let _ = ui.send(UiMsg::ChatBotStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::ObsSetScene {
                port,
                password,
                scene,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                let tts_ref = tts_tx.clone();
                tokio::spawn(async move {
                    let data = serde_json::json!({ "sceneName": scene });
                    match send_obs_request_with_data(
                        port,
                        &password,
                        "SetCurrentProgramScene",
                        Some(data),
                    )
                    .await
                    {
                        Ok(()) => {
                            let msg = format!("Sahne değişti: {scene}");
                            let _ = tts_ref.try_send(TtsJob {
                                text: msg.clone(),
                                speed_mult: 1.0,
                            });
                            let _ = ui.send(UiMsg::ObsStatus(msg, false));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ObsStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::RefreshToken {
                client_id,
                client_secret,
                refresh_token,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let res = refresh_kick_token(&client_id, &client_secret, &refresh_token)
                        .await
                        .map_err(|e| format!("{e}"));
                    let _ = ui.send(UiMsg::KickOAuthDone(res));
                    ctx.request_repaint();
                });
            }
            BackendCmd::PollLiveStats {
                token,
                broadcaster_id,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Ok(st) = fetch_channel_live_stats(&token, broadcaster_id).await {
                        let _ = ui.send(UiMsg::LiveStats(st));
                        ctx.request_repaint();
                    }
                });
            }
            BackendCmd::FetchFollowers {
                slug,
                token,
                broadcaster_id,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let mut count: Option<u64> = None;
                    if let Some(bid) = broadcaster_id {
                        if !token.trim().is_empty() {
                            if let Ok(st) = fetch_channel_live_stats(&token, bid).await {
                                count = st.followers_count;
                            }
                        }
                    }
                    if count.is_none() && !slug.is_empty() {
                        if let Ok(fc) = fetch_followers_count(&slug).await {
                            count = Some(fc);
                        }
                    }
                    if let Some(fc) = count {
                        let _ = ui.send(UiMsg::FollowersFetched(fc as u32));
                    } else {
                        let _ = ui.send(UiMsg::Feed(FeedEntry {
                            kind: FeedKind::Error,
                            user: "Hedef".to_string(),
                            text: "Takipci sayisi kanaldan cekilemedi (Cloudflare 403 olabilir)."
                                .to_string(),
                            tag: "hata",
                        }));
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::FetchRewards { token } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match list_channel_rewards(&token).await {
                        Ok(list) => {
                            let _ = ui.send(UiMsg::RewardsLoaded(list));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::CreateReward {
                token,
                title,
                cost,
                prompt,
            } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match create_channel_reward(&token, &title, cost, &prompt).await {
                        Ok(()) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(
                                format!("Odul olusturuldu: {title}"),
                                false,
                            ));
                            if let Ok(list) = list_channel_rewards(&token).await {
                                let _ = ui.send(UiMsg::RewardsLoaded(list));
                            }
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::RunSttMic { .. } => {}
            BackendCmd::DeleteReward { token, reward_id } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match delete_channel_reward(&token, &reward_id).await {
                        Ok(()) => {
                            let _ = ui.send(UiMsg::ChatBotStatus("Odul silindi.".to_string(), false));
                            if let Ok(list) = list_channel_rewards(&token).await {
                                let _ = ui.send(UiMsg::RewardsLoaded(list));
                            }
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::ChatBotStatus(format!("{err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
            BackendCmd::GenerateSrt { cfg, video_path } => {
                let ui = ui_tx.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    match generate_clip_srt(&cfg, &video_path).await {
                        Ok(srt) => {
                            let msg = match burn_subtitles_into_video(&video_path, &srt) {
                                Ok(sub_mp4) => format!(
                                    "Altyazi + gomulu MP4 hazir: {}",
                                    sub_mp4.display()
                                ),
                                Err(_) => format!("Altyazi hazir: {}", srt.display()),
                            };
                            let _ = ui.send(UiMsg::SrtStatus(msg, false));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::SrtStatus(format!("SRT hatasi: {err}"), true));
                        }
                    }
                    ctx.request_repaint();
                });
            }
        }
    }

    stop_connection(&mut ws_shutdown, &mut ws_task, &mut chat_task);
    if let Some(tx) = overlay_shutdown.take() {
        let _ = tx.send(true);
    }
}

pub fn run_gui(cfg: AppConfig) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("KickHelper")
            .with_inner_size([1.0, 1.0])
            .with_taskbar(false)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "KickHelper",
        options,
        Box::new(move |cc| Ok(Box::new(KickTtsApp::new(cc, cfg)))),
    )
    .map_err(|e| anyhow::anyhow!("failed to run native GUI: {e}"))?;
    Ok(())
}
