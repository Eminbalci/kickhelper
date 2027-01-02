use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::app_audio::{ActiveAudioApp, AppAudioRule, AudioDuckGuard, poll_system_peak};
use crate::audio::{AudioPlayer, list_output_devices, play_audio_async};
use crate::clip_recorder::{ClipRecorderConfig, ClipRecorderEngine, is_key_down};
use crate::config::AppConfig;
use crate::ema::{EmaEngine, ensure_models_downloaded};
use crate::features::{
    AlertActionConfig, BannedWordFilter, CustomCommand, FirstTimeGreeter, HypeDetector, MiniGames,
    PollState, StreamReminder, StreamStats,
};
use crate::filter::MessageFilter;
use crate::kick::{KickEvent, fetch_chatroom_id, fetch_followers_count, fetch_is_live, listen_forever};
use crate::kick_bot::{
    ChannelLiveStats, ChannelRewardInfo, OAuthTokens, create_channel_reward,
    delete_channel_reward, dispatch_command_action, fetch_channel_live_stats, list_channel_rewards,
    parse_broadcaster_id, refresh_kick_token, run_kick_oauth_login, send_kick_chat_message,
};
use crate::obs_ws::{send_obs_request, send_obs_request_with_data};
use crate::overlay::{
    AudioStore, OverlayCounters, OverlayEvent, OverlayGoal, OverlayLatest, OverlayPoll,
    OverlayStyle, WebAction, WebAppState, WebhookTemplate, default_webhook_templates,
    encode_wav_i16, match_webhook_template, new_audio_store, push_audio_blob,
    render_webhook_template, run_overlay_server,
};
use crate::shorts_export::{ShortLayout, export_vertical_short, write_clip_sidecar};
use crate::stt::{SttConfig, burn_subtitles_into_video, generate_clip_srt};
use crate::voice_commands::{VoiceCommandRule, match_voice_command};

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
    webhook_templates: Vec<WebhookTemplate>,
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
    StartOverlay(u16, OverlayStyle, HashMap<String, OverlayStyle>),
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
    webhook_templates: Vec<WebhookTemplate>,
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
    overlay_per_widget: HashMap<String, OverlayStyle>,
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
            webhook_templates: default_webhook_templates(),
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
            overlay_per_widget: HashMap::new(),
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
    overlay_per_widget: HashMap<String, OverlayStyle>,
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
    webhook_templates: Vec<WebhookTemplate>,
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
            webhook_templates: if saved.webhook_templates.is_empty() {
                default_webhook_templates()
            } else {
                saved.webhook_templates.clone()
            },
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
        let _ = cmd_tx.send(BackendCmd::StartOverlay(
            saved.overlay_port,
            saved.overlay_style.clone(),
            saved.overlay_per_widget.clone(),
        ));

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
            overlay_per_widget: saved.overlay_per_widget,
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
            webhook_templates: if saved.webhook_templates.is_empty() {
                default_webhook_templates()
            } else {
                saved.webhook_templates
            },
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
            webhook_templates: self.webhook_templates.clone(),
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
            overlay_per_widget: self.overlay_per_widget.clone(),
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
        self.webhook_templates = if s.webhook_templates.is_empty() {
            default_webhook_templates()
        } else {
            s.webhook_templates
        };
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
        ex.insert("webhook_templates".into(), serde_json::json!(self.webhook_templates));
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
        let clips_json: Vec<serde_json::Value> = self
            .clip_engine
            .saved_clips()
            .into_iter()
            .rev()
            .take(10)
            .map(|c| {
                serde_json::json!({
                    "path": c.path.to_string_lossy(),
                    "size_mb": c.size_bytes as f64 / 1_048_576.0,
                    "trigger": c.reason,
                    "duration_secs": c.frames as f64 / (self.clip_cfg.fps.max(1) as f64),
                    "created_at": c.created_at,
                })
            })
            .collect();
        ex.insert("clips".into(), serde_json::Value::Array(clips_json));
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
                    if let Some(v) = obj.get("webhook_templates") {
                        if let Ok(tpls) = serde_json::from_value::<Vec<WebhookTemplate>>(v.clone()) {
                            self.webhook_templates = tpls;
                        }
                    }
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
            "clip_delete" => {
                if let Ok(rev_idx) = act.text.trim().parse::<usize>() {
                    let len = self.clip_engine.saved_clips().len();
                    if rev_idx < len {
                        let actual_idx = len - 1 - rev_idx;
                        self.clip_engine.delete_clip(actual_idx);
                        self.clip_status = "Klip silindi.".to_string();
                        self.clip_status_is_err = false;
                        self.sync_web_state();
                    }
                }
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
            "save_overlay_style" => {
                if let Some(obj) = act.settings.as_object() {
                    let widget = obj
                        .get("widget")
                        .and_then(|v| v.as_str())
                        .unwrap_or("all")
                        .trim()
                        .to_lowercase();
                    let is_reset = obj
                        .get("reset")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if is_reset && !widget.is_empty() && widget != "all" {
                        self.overlay_per_widget.remove(&widget);
                    } else if let Some(sv) = obj.get("style") {
                        if let Ok(style) = serde_json::from_value::<OverlayStyle>(sv.clone()) {
                            if widget.is_empty() || widget == "all" {
                                self.overlay_style = style;
                            } else {
                                self.overlay_per_widget.insert(widget, style);
                            }
                        }
                    }
                    self.persist_session();
                }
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
        s.webhook_templates = self.webhook_templates.clone();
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

                                if msg.is_privileged {
                                    let trimmed = msg.content.trim();
                                    let lower = trimmed.to_lowercase();
                                    if lower == "!show off" || lower == "!show gizle" {
                                        let _ = overlay_ref.send(OverlayEvent::highlight("", "", false));
                                        continue;
                                    } else if let Some(rest) = trimmed.strip_prefix("!show ").or_else(|| trimmed.strip_prefix("!SHOW ")) {
                                        let text = rest.trim();
                                        if !text.is_empty() {
                                            let _ = overlay_ref.send(OverlayEvent::highlight(&msg.username, text, true));
                                            continue;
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
            BackendCmd::StartOverlay(port, init_style, init_per_widget) => {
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
                            | "clip_delete" | "clip_calibrate" | "set_autostart" | "refresh_token"
                            | "costream_sync" | "save_overlay_style" => {
                                let _ = act_ui.send(UiMsg::WebActionPatch(act));
                            }
                            "webhook_dispatch" => {
                                let (templates, sb_dir, sb_vol, sb_dev, out_dev, overlay_audio) = {
                                    let s = act_settings.lock().unwrap();
                                    (
                                        s.webhook_templates.clone(),
                                        s.soundboard_dir.clone(),
                                        s.soundboard_volume,
                                        s.soundboard_device,
                                        s.device.clone(),
                                        s.audio_overlay_only,
                                    )
                                };
                                let Some(matched) = match_webhook_template(&templates, &act.settings) else {
                                    warn!("Webhook payload matched no template: {}", act.settings);
                                    continue;
                                };
                                let spoken = render_webhook_template(&matched.template, &act.settings);
                                let sfx_file = matched.sfx_file.trim().to_string();
                                let sfx_delay = matched.sfx_delay_secs;
                                let ev_name = act
                                    .settings
                                    .get("event")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_lowercase();
                                if matched.show_overlay && ev_name != "donation" && !spoken.is_empty() {
                                    let _ = act_overlay.send(OverlayEvent::new("alert", spoken.clone()));
                                }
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
                    if let Err(err) = run_overlay_server(
                        port,
                        o_tx,
                        act_tx,
                        app_state_arc,
                        srv_audio_store,
                        init_style,
                        init_per_widget,
                        rx,
                    )
                    .await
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
