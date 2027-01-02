use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookTemplate {
    pub name: String,
    pub event: String,
    pub required_fields: String,
    pub template: String,
    pub sfx_file: String,
    pub sfx_delay_secs: f32,
    pub show_overlay: bool,
}

impl Default for WebhookTemplate {
    fn default() -> Self {
        Self {
            name: "Genel TTS".to_string(),
            event: "*".to_string(),
            required_fields: "text".to_string(),
            template: "{text}".to_string(),
            sfx_file: String::new(),
            sfx_delay_secs: 0.0,
            show_overlay: true,
        }
    }
}

pub fn default_webhook_templates() -> Vec<WebhookTemplate> {
    vec![
        WebhookTemplate {
            name: "Bagis (Mesajli)".to_string(),
            event: "donation".to_string(),
            required_fields: "sender, amount, message".to_string(),
            template: "{sender}, {amount} gönderdi: {message}".to_string(),
            sfx_file: String::new(),
            sfx_delay_secs: 0.0,
            show_overlay: true,
        },
        WebhookTemplate {
            name: "Bagis (Mesajsiz)".to_string(),
            event: "donation".to_string(),
            required_fields: "sender, amount".to_string(),
            template: "{sender}, {amount} gönderdi. Teşekkürler!".to_string(),
            sfx_file: String::new(),
            sfx_delay_secs: 0.0,
            show_overlay: true,
        },
        WebhookTemplate {
            name: "Genel TTS".to_string(),
            event: "*".to_string(),
            required_fields: "text".to_string(),
            template: "{text}".to_string(),
            sfx_file: String::new(),
            sfx_delay_secs: 0.0,
            show_overlay: false,
        },
    ]
}

fn json_field_str(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Finds the most specific matching template (exact `event` > `"*"`, more `required_fields` > fewer).
pub fn match_webhook_template<'a>(
    templates: &'a [WebhookTemplate],
    payload: &serde_json::Value,
) -> Option<&'a WebhookTemplate> {
    let obj = payload.as_object()?;
    let ev = obj
        .get("event")
        .and_then(json_field_str)
        .unwrap_or_default()
        .to_lowercase();

    let mut best: Option<(usize, &'a WebhookTemplate)> = None;
    for tpl in templates {
        let tpl_ev = tpl.event.trim().to_lowercase();
        let exact = !tpl_ev.is_empty() && tpl_ev != "*" && tpl_ev == ev;
        let wildcard = tpl_ev.is_empty() || tpl_ev == "*";
        if !exact && !wildcard {
            continue;
        }
        let reqs: Vec<&str> = tpl
            .required_fields
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let all_ok = reqs
            .iter()
            .all(|k| obj.get(*k).and_then(json_field_str).is_some());
        if !all_ok {
            continue;
        }
        let score = if exact { 1000 } else { 0 } + reqs.len();
        if best.is_none_or(|(b, _)| score > b) {
            best = Some((score, tpl));
        }
    }
    best.map(|(_, t)| t)
}

pub fn render_webhook_template(template: &str, payload: &serde_json::Value) -> String {
    let mut out = template.to_string();
    if let Some(obj) = payload.as_object() {
        for (k, v) in obj {
            let rep = json_field_str(v).unwrap_or_default();
            out = out.replace(&format!("{{{k}}}"), &rep);
        }
    }
    out.trim().to_string()
}

pub type AudioStore = Arc<Mutex<VecDeque<(String, Vec<u8>, &'static str)>>>;

pub fn new_audio_store() -> AudioStore {
    Arc::new(Mutex::new(VecDeque::new()))
}

pub fn push_audio_blob(store: &AudioStore, bytes: Vec<u8>, content_type: &'static str) -> String {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ext = match content_type {
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        _ => "wav",
    };
    let key = format!("{id}.{ext}");
    let mut guard = store.lock().unwrap();
    guard.push_back((key.clone(), bytes, content_type));
    while guard.len() > 16 {
        guard.pop_front();
    }
    format!("/audio-data/{key}")
}

pub fn encode_wav_i16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(44 + samples.len() * 2);
    let data_len = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * 2;
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayPoll {
    pub question: String,
    pub options: Vec<String>,
    pub votes: Vec<u32>,
    pub active: bool,
    pub remaining_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayGoal {
    pub title: String,
    pub current: u32,
    pub target: u32,
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayStyle {
    /// `"clean"`, `"glass"`, `"bare"`, `"block"`, `"pill"`, `"outline"`, `"minimal"`.
    pub preset: String,
    pub accent: String,
    pub text_color: String,
    pub bg_color: String,
    pub bg_opacity: f32,
    pub border_width: u32,
    pub blur_px: u32,
    pub shadow: bool,
    pub font: String,
    pub font_size: u32,
    pub font_weight: u32,
    pub uppercase: bool,
    pub radius: u32,
    pub padding_px: u32,
    pub max_width_px: u32,
    pub size_pct: u32,
    /// 9-grid: `"top-left"`, `"top-center"`, `"top-right"`, `"center-left"`, `"center"`,
    /// `"center-right"`, `"bottom-left"`, `"bottom-center"`, `"bottom-right"`.
    pub position: String,
    pub offset_x: i32,
    pub offset_y: i32,
    /// `"on"`, `"calm"`, `"off"`.
    pub animation: String,
    /// `"fade"`, `"up"`, `"down"`, `"left"`, `"right"`.
    pub anim_dir: String,
    // Alerts & Donation
    pub alert_duration_secs: u32,
    pub show_popup: bool,
    pub alert_show_label: bool,
    pub donation_title: String,
    pub donation_show_amount: bool,
    pub donation_show_message: bool,
    // Alert Banner
    pub banner_full_width: bool,
    pub banner_show_pill: bool,
    // Chat Highlight
    pub highlight_badge_text: String,
    pub highlight_show_user: bool,
    pub highlight_auto_hide_secs: u32,
    // TTS
    pub tts_title: String,
    pub tts_show_header: bool,
    pub tts_auto_hide_secs: u32,
    // Chat
    pub chat_title: String,
    pub chat_show_header: bool,
    pub chat_hide_secs: u32,
    pub chat_max_msgs: u32,
    pub chat_show_time: bool,
    // Poll
    pub poll_title: String,
    pub poll_show_votes: bool,
    pub poll_show_timer: bool,
    // Goal
    pub goal_auto_raise: bool,
    pub goal_show_percent: bool,
    pub goal_show_title: bool,
    pub goal_bar_height: u32,
    // Latest
    pub latest_title: String,
    pub latest_show_follower: bool,
    pub latest_show_sub: bool,
    pub latest_show_gifter: bool,
    pub latest_layout: String,
    // Feed
    pub feed_title: String,
    pub feed_show_header: bool,
    pub feed_max_items: u32,
    // Ticker
    pub ticker_speed_secs: u32,
    pub ticker_separator: String,
    // Counter
    pub counter_title: String,
    pub counter_show_viewers: bool,
    pub counter_show_followers: bool,
    pub counter_show_subs: bool,
    pub counter_show_deaths: bool,
    pub counter_show_wl: bool,
    // Timer
    pub timer_show_label: bool,
    pub timer_show_badge: bool,
    pub timer_font_scale: f32,
    // Emote Wall
    pub emote_size_px: u32,
    pub emote_speed_secs: f32,
    pub emote_max_count: u32,
}

impl Default for OverlayStyle {
    fn default() -> Self {
        Self {
            preset: "clean".to_string(),
            accent: "#E07A4F".to_string(),
            text_color: "#F2EFE9".to_string(),
            bg_color: "#171715".to_string(),
            bg_opacity: 0.92,
            border_width: 1,
            blur_px: 14,
            shadow: true,
            font: "Plus Jakarta Sans".to_string(),
            font_size: 18,
            font_weight: 500,
            uppercase: false,
            radius: 18,
            padding_px: 18,
            max_width_px: 0,
            size_pct: 100,
            position: "bottom-left".to_string(),
            offset_x: 0,
            offset_y: 0,
            animation: "on".to_string(),
            anim_dir: "up".to_string(),
            alert_duration_secs: 5,
            show_popup: true,
            alert_show_label: true,
            donation_title: "BAGIS".to_string(),
            donation_show_amount: true,
            donation_show_message: true,
            banner_full_width: false,
            banner_show_pill: true,
            highlight_badge_text: "ONE CIKAN MESAJ".to_string(),
            highlight_show_user: true,
            highlight_auto_hide_secs: 0,
            tts_title: "CANLI TTS".to_string(),
            tts_show_header: true,
            tts_auto_hide_secs: 0,
            chat_title: "SOHBET".to_string(),
            chat_show_header: true,
            chat_hide_secs: 25,
            chat_max_msgs: 12,
            chat_show_time: false,
            poll_title: "CANLI ANKET".to_string(),
            poll_show_votes: true,
            poll_show_timer: true,
            goal_auto_raise: false,
            goal_show_percent: true,
            goal_show_title: true,
            goal_bar_height: 8,
            latest_title: "SON ETKILESIMLER".to_string(),
            latest_show_follower: true,
            latest_show_sub: true,
            latest_show_gifter: true,
            latest_layout: "stack".to_string(),
            feed_title: "SON OLAYLAR".to_string(),
            feed_show_header: true,
            feed_max_items: 8,
            ticker_speed_secs: 24,
            ticker_separator: "•".to_string(),
            counter_title: "SAYACLAR".to_string(),
            counter_show_viewers: true,
            counter_show_followers: true,
            counter_show_subs: true,
            counter_show_deaths: true,
            counter_show_wl: true,
            timer_show_label: true,
            timer_show_badge: true,
            timer_font_scale: 1.0,
            emote_size_px: 40,
            emote_speed_secs: 3.6,
            emote_max_count: 18,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OverlayCounters {
    pub viewers: u64,
    pub followers: u32,
    pub subs: u32,
    pub deaths: u32,
    pub wins: u32,
    pub losses: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OverlayLatest {
    pub follower: String,
    pub sub: String,
    pub gifter: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayTimer {
    pub label: String,
    pub remaining_secs: i64,
    pub running: bool,
}

impl Default for OverlayTimer {
    fn default() -> Self {
        Self {
            label: "YAYIN SAYACI".to_string(),
            remaining_secs: 3600,
            running: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayEvent {
    pub kind: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<OverlayPoll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<OverlayGoal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<OverlayStyle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counters: Option<OverlayCounters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<OverlayLatest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timer: Option<OverlayTimer>,
}

impl OverlayEvent {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            user: None,
            tag: None,
            poll: None,
            goal: None,
            style: None,
            counters: None,
            latest: None,
            timer: None,
        }
    }

    pub fn chat_msg(user: impl Into<String>, text: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            kind: "chat",
            text: text.into(),
            user: Some(user.into()),
            tag: Some(tag.into()),
            poll: None,
            goal: None,
            style: None,
            counters: None,
            latest: None,
            timer: None,
        }
    }

    pub fn emote(text: impl Into<String>) -> Self {
        Self::new("emote", text)
    }

    pub fn poll_state(poll: Option<OverlayPoll>) -> Self {
        Self {
            kind: "poll_state",
            text: String::new(),
            user: None,
            tag: None,
            poll,
            goal: None,
            style: None,
            counters: None,
            latest: None,
            timer: None,
        }
    }

    pub fn goal_state(goal: Option<OverlayGoal>) -> Self {
        Self {
            kind: "goal_state",
            text: String::new(),
            user: None,
            tag: None,
            poll: None,
            goal,
            style: None,
            counters: None,
            latest: None,
            timer: None,
        }
    }

    pub fn style_state(style: OverlayStyle) -> Self {
        Self {
            kind: "style",
            text: String::new(),
            user: None,
            tag: None,
            poll: None,
            goal: None,
            style: Some(style),
            counters: None,
            latest: None,
            timer: None,
        }
    }

    pub fn counters_state(counters: OverlayCounters) -> Self {
        Self {
            kind: "counters",
            text: String::new(),
            user: None,
            tag: None,
            poll: None,
            goal: None,
            style: None,
            counters: Some(counters),
            latest: None,
            timer: None,
        }
    }

    pub fn latest_state(latest: OverlayLatest) -> Self {
        Self {
            kind: "latest",
            text: String::new(),
            user: None,
            tag: None,
            poll: None,
            goal: None,
            style: None,
            counters: None,
            latest: Some(latest),
            timer: None,
        }
    }

    pub fn timer_state(timer: OverlayTimer) -> Self {
        Self {
            kind: "timer",
            text: String::new(),
            user: None,
            tag: None,
            poll: None,
            goal: None,
            style: None,
            counters: None,
            latest: None,
            timer: Some(timer),
        }
    }

    pub fn highlight(user: impl Into<String>, text: impl Into<String>, visible: bool) -> Self {
        Self {
            kind: "highlight",
            text: text.into(),
            user: Some(user.into()),
            tag: Some(if visible { "show" } else { "hide" }.to_string()),
            poll: None,
            goal: None,
            style: None,
            counters: None,
            latest: None,
            timer: None,
        }
    }
}

/// Action sent from the Web Dashboard (`POST /api/action`) to the Rust backend.
#[derive(Debug, Clone, Deserialize)]
pub struct WebAction {
    pub action: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub chatroom_id: Option<u64>,
    #[serde(default)]
    pub scene: String,
    #[serde(default)]
    pub muted: Option<bool>,
    #[serde(default)]
    pub speed: Option<f32>,
    #[serde(default)]
    pub tts_volume: Option<f32>,
    #[serde(default)]
    pub delay_seconds: Option<f32>,
    #[serde(default)]
    pub read_username: Option<bool>,
    #[serde(default)]
    pub greeter_enabled: Option<bool>,
    #[serde(default)]
    pub ducking_enabled: Option<bool>,
    #[serde(default)]
    pub settings: serde_json::Value,
}

/// Live application state snapshot exposed at `GET /api/app`.
#[derive(Debug, Clone, Serialize, Default)]
pub struct WebAppState {
    pub channel: String,
    pub chatroom_id: Option<u64>,
    pub speed: f32,
    pub tts_volume: f32,
    pub delay_seconds: f32,
    pub read_username: bool,
    pub greeter_enabled: bool,
    pub ducking_enabled: bool,
    pub muted: bool,
    pub obs_ws_port: u16,
    pub has_oauth: bool,
    pub extra: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Default)]
struct OverlaySnapshot {
    style: OverlayStyle,
    per_widget: std::collections::HashMap<String, OverlayStyle>,
    goal: Option<OverlayGoal>,
    poll: Option<OverlayPoll>,
    counters: OverlayCounters,
    latest: OverlayLatest,
    timer: OverlayTimer,
    highlight: Option<(String, String)>,
    recent_events: VecDeque<String>,
    #[serde(skip_serializing)]
    webhook_log: VecDeque<serde_json::Value>,
}

const WIDGET_HTML: &str = r##"<!doctype html>
<html lang="tr">
<head>
<meta charset="utf-8" />
<title>KickHelper Overlay</title>
<link rel="preconnect" href="https://fonts.googleapis.com" />
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
<link href="https://fonts.googleapis.com/css2?family=Bebas+Neue&family=Instrument+Serif:ital@0;1&family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500;600&family=Montserrat:wght@500;700&family=Orbitron:wght@600;800&family=Plus+Jakarta+Sans:wght@400;500;600;700&family=Poppins:wght@500;700&family=Press+Start+2P&family=Rubik:wght@500;700&display=swap" rel="stylesheet" />
<style>
  :root {
    --accent: #E07A4F;
    --text: #F2EFE9;
    --muted: #8A847D;
    --bg: #171715;
    --bg-alpha: 0.92;
    --radius: 18px;
    --font: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    --serif: "Instrument Serif", Georgia, "Times New Roman", serif;
    --mono: "JetBrains Mono", ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    --hairline: rgba(242, 239, 233, 0.12);
    --fs: 18px;
    --scale: 1;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; background: transparent; overflow: hidden;
    font-family: var(--font); color: var(--text);
    -webkit-font-smoothing: antialiased;
  }
  .hud {
    position: fixed; left: 28px; bottom: 28px;
    display: flex; flex-direction: column; gap: 10px;
    width: 430px; max-width: calc(100vw - 56px);
    transform: scale(var(--scale)); transform-origin: bottom left;
  }
  .card {
    position: relative; overflow: hidden;
    background: rgba(23, 23, 21, var(--bg-alpha));
    backdrop-filter: blur(14px);
    -webkit-backdrop-filter: blur(14px);
    border: 1px solid var(--hairline);
    border-radius: var(--radius);
    padding: 16px 20px;
    box-shadow: 0 12px 32px -10px rgba(0, 0, 0, 0.55);
    display: none;
  }
  .card.show { display: block; }
  .card.alert { border-color: color-mix(in srgb, var(--accent) 45%, transparent); }
  .card.preset-clean { backdrop-filter: blur(14px); }
  .card.preset-glass {
    background: rgba(23, 23, 21, 0.55) !important;
    border: 1px solid rgba(242, 239, 233, 0.18);
    backdrop-filter: blur(22px) saturate(120%);
  }
  .card.preset-bare {
    background: transparent !important; border: none !important;
    box-shadow: none !important; backdrop-filter: none !important;
    padding: 4px 6px;
    text-shadow: 0 2px 12px rgba(0, 0, 0, 0.85);
  }
  .card.preset-block {
    border-radius: 6px;
    border-left: 3px solid var(--accent);
    background: rgba(14, 14, 13, 0.94) !important;
  }
  .card.preset-pill { border-radius: 999px; padding: 12px 24px; }

  .anim-on.show { animation: riseIn 0.36s cubic-bezier(0.22, 1, 0.36, 1) both; }
  .anim-calm.show { animation: fadeOnly 0.42s ease both; }
  .dir-left.anim-on.show { animation: slideLeft 0.34s cubic-bezier(0.22, 1, 0.36, 1) both; }
  .dir-right.anim-on.show { animation: slideRight 0.34s cubic-bezier(0.22, 1, 0.36, 1) both; }
  .dir-down.anim-on.show { animation: slideDown 0.34s cubic-bezier(0.22, 1, 0.36, 1) both; }
  @keyframes fadeOnly { from { opacity: 0; } to { opacity: 1; } }
  @keyframes riseIn { from { opacity: 0; transform: translateY(14px); } to { opacity: 1; transform: translateY(0); } }
  @keyframes slideDown { from { opacity: 0; transform: translateY(-14px); } to { opacity: 1; transform: translateY(0); } }
  @keyframes slideLeft { from { opacity: 0; transform: translateX(-18px); } to { opacity: 1; transform: translateX(0); } }
  @keyframes slideRight { from { opacity: 0; transform: translateX(18px); } to { opacity: 1; transform: translateX(0); } }

  .hdr { display: flex; justify-content: space-between; align-items: center; margin-bottom: 6px; gap: 10px; }
  .label {
    font-family: var(--mono);
    font-size: 10px; font-weight: 600; letter-spacing: 0.12em;
    text-transform: uppercase; color: var(--accent);
  }
  .timer-pill {
    font-family: var(--mono);
    font-size: 10px; font-weight: 600; letter-spacing: 0.06em;
    color: var(--text);
    background: rgba(242, 239, 233, 0.08);
    border: 1px solid var(--hairline);
    padding: 3px 9px; border-radius: 999px;
    font-variant-numeric: tabular-nums;
  }
  .text {
    font-size: var(--fs); font-weight: 500; line-height: 1.4;
    letter-spacing: -0.01em; word-break: break-word; color: var(--text);
  }
  #alertText { font-family: var(--serif); font-size: calc(var(--fs) * 1.42); font-weight: 400; line-height: 1.15; letter-spacing: -0.01em; }
  #timerVal { font-family: var(--serif) !important; font-size: 44px !important; font-weight: 400 !important; line-height: 1.05; letter-spacing: 0.01em !important; font-variant-numeric: tabular-nums; }
  .q {
    font-family: var(--serif); font-size: 24px; font-weight: 400;
    margin-bottom: 12px; line-height: 1.18; letter-spacing: -0.01em;
  }
  .opt {
    position: relative;
    background: rgba(242, 239, 233, 0.04);
    border: 1px solid var(--hairline);
    border-radius: 10px; overflow: hidden; margin-bottom: 7px;
    padding: 8px 12px; display: flex; justify-content: space-between; align-items: center;
    font-size: 13px; font-weight: 500;
  }
  .opt:last-child { margin-bottom: 0; }
  .bar {
    position: absolute; left: 0; top: 0; bottom: 0;
    background: color-mix(in srgb, var(--accent) 26%, transparent);
    transition: width 0.38s cubic-bezier(0.22, 1, 0.36, 1); z-index: 0;
  }
  .opt span { position: relative; z-index: 1; font-variant-numeric: tabular-nums; }
  .opt span:last-child { font-family: var(--mono); font-size: 11px; color: var(--muted); }

  .goal-track {
    position: relative; height: 6px;
    background: rgba(242, 239, 233, 0.10);
    border-radius: 999px; overflow: hidden; margin-top: 10px;
  }
  .goal-fill {
    height: 100%; background: var(--accent); border-radius: 999px;
    transition: width 0.55s cubic-bezier(0.22, 1, 0.36, 1);
  }
  .goal-meta {
    display: flex; justify-content: space-between; align-items: baseline; gap: 10px;
    font-variant-numeric: tabular-nums;
  }
  #goalTitle { font-family: var(--mono); font-size: 10px; font-weight: 600; letter-spacing: 0.11em; text-transform: uppercase; color: var(--accent); }
  #goalCounts { font-family: var(--mono); font-size: 11.5px; color: var(--text); }

  .popup {
    position: fixed; right: 28px; top: 28px;
    background: var(--text); color: #0E0E0D;
    font-family: var(--mono); font-weight: 600;
    padding: 6px 14px; border-radius: 999px;
    font-size: 10.5px; letter-spacing: 0.1em; text-transform: uppercase;
    box-shadow: 0 8px 22px -6px rgba(0, 0, 0, 0.5);
    display: none; animation: riseIn 0.28s cubic-bezier(0.22, 1, 0.36, 1) both;
  }
  .chat-list { display: flex; flex-direction: column; gap: 6px; max-height: 520px; overflow: hidden; }
  .chat-row {
    font-size: calc(var(--fs) * 0.78); line-height: 1.42;
    background: transparent;
    border-left: 2px solid color-mix(in srgb, var(--accent) 55%, transparent);
    padding: 3px 0 3px 10px;
    animation: riseIn 0.22s ease both;
  }
  .chat-user { color: var(--accent); font-weight: 600; margin-right: 7px; }
  .counter-grid { display: flex; gap: 8px; flex-wrap: wrap; font-family: var(--mono); font-size: 12.5px; font-weight: 500; font-variant-numeric: tabular-nums; }
  .counter-grid span {
    background: rgba(242, 239, 233, 0.04);
    border: 1px solid var(--hairline);
    padding: 5px 10px; border-radius: 999px;
  }
  .counter-grid b { color: var(--accent); font-size: 9.5px; letter-spacing: 0.1em; margin-right: 6px; font-weight: 600; }
  .ticker-wrap {
    position: fixed; left: 0; right: 0; bottom: 0;
    background: rgba(14, 14, 13, var(--bg-alpha));
    backdrop-filter: blur(12px);
    border-top: 1px solid var(--hairline);
    padding: 9px 0; overflow: hidden; white-space: nowrap; display: none;
  }
  .ticker-wrap.show { display: block; }
  .ticker-inner { display: inline-block; padding-left: 100%; animation: marquee 24s linear infinite; font-weight: 700; font-size: 13.5px; letter-spacing: 0.02em; }
  @keyframes marquee { from { transform: translateX(0); } to { transform: translateX(-100%); } }
  .emote-stage { position: fixed; inset: 0; pointer-events: none; overflow: hidden; }
  .emote-pop { position: fixed; bottom: -40px; font-size: 40px; font-weight: 900; color: var(--accent); text-shadow: 0 4px 18px rgba(0, 0, 0, 0.85); animation: rise 3.6s cubic-bezier(0.16, 1, 0.3, 1) forwards; }
  @keyframes rise { 0% { opacity: 0; transform: translateY(0) scale(0.65); } 15% { opacity: 1; transform: translateY(-90px) scale(1.12); } 100% { opacity: 0; transform: translateY(-92vh) scale(0.95); } }
</style>
</head>
<body>
  <div id="emoteStage" class="emote-stage"></div>
  <div id="popup" class="popup"></div>
  <div id="ticker" class="ticker-wrap"><div id="tickerInner" class="ticker-inner"></div></div>
  <div id="hud" class="hud">
    <div id="timerCard" class="card">
      <div class="hdr"><div class="label" id="timerLabel">YAYIN SAYACI</div><div class="timer-pill" id="timerBadge">HAZIR</div></div>
      <div class="text" id="timerVal" style="font-size:32px;font-weight:800;letter-spacing:0.04em;">01:00:00</div>
    </div>
    <div id="counterCard" class="card">
      <div class="label" style="margin-bottom:4px">SAYACLAR</div>
      <div class="counter-grid" id="counterGrid"></div>
    </div>
    <div id="latestCard" class="card">
      <div class="label" style="margin-bottom:4px">SON ETKILESIMLER</div>
      <div id="latestBody" style="font-size:14px;line-height:1.5;font-weight:600;"></div>
    </div>
    <div id="feedCard" class="card">
      <div class="label" style="margin-bottom:4px">SON OLAYLAR</div>
      <div id="feedBody" class="chat-list"></div>
    </div>
    <div id="goalCard" class="card goal">
      <div class="goal-meta"><span id="goalTitle">TAKIPCI HEDEFI</span><span id="goalCounts">0 / 100 (0%)</span></div>
      <div class="goal-track"><div id="goalFill" class="goal-fill" style="width:0%"></div></div>
    </div>
    <div id="pollCard" class="card poll">
      <div class="hdr"><div class="label" id="pollLabel">CANLI ANKET</div><div class="timer-pill" id="pollTimer" style="display:none"></div></div>
      <div class="q" id="pollQuestion"></div>
      <div id="pollOptions"></div>
    </div>
    <div id="chatCard" class="card">
      <div class="label" style="margin-bottom:6px">SOHBET</div>
      <div id="chatList" class="chat-list"></div>
    </div>
    <div id="donationCard" class="card alert">
      <div class="hdr"><div class="label" id="donLabel">BAGIS</div><div class="timer-pill" id="donAmount"></div></div>
      <div class="text" id="donSender" style="font-family:var(--serif);font-size:calc(var(--fs) * 1.55);font-weight:400;line-height:1.12"></div>
      <div class="text" id="donMsg" style="font-size:calc(var(--fs) * 0.92);color:var(--muted);margin-top:6px;display:none"></div>
    </div>
    <div id="alertCard" class="card alert"><div class="label" id="alertLabel">BILDIRIM</div><div class="text" id="alertText"></div></div>
    <div id="alertBannerCard" class="card" style="max-width:1100px;min-width:520px;padding:12px 22px;display:none;align-items:center;gap:14px;border-radius:999px">
      <span class="timer-pill" id="abLabel">BILDIRIM</span>
      <span id="abText" style="font-size:calc(var(--fs) * 0.92);font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis"></span>
    </div>
    <div id="highlightCard" class="card" style="max-width:760px;min-width:420px;padding:24px 28px;border-left:4px solid var(--accent)">
      <div class="hdr"><div class="label" id="hlUser">IZLEYICI</div><div class="timer-pill">ONE CIKAN MESAJ</div></div>
      <div id="hlText" style="font-family:var(--serif);font-size:calc(var(--fs) * 1.65);line-height:1.18;color:var(--text);word-break:break-word"></div>
    </div>
    <div id="ttsCard" class="card"><div class="label">CANLI TTS</div><div class="text" id="ttsText"></div></div>
  </div>
<script>
  const ONLY = window.location.pathname.replace(/^\/+|\/+$/g, "").toLowerCase();
  const ALLOW = (name) => !ONLY || ONLY === name;
  if (ONLY === "audio") {
    const hudEl = document.getElementById("hud");
    if (hudEl) hudEl.style.display = "none";
    // Keep the OBS Browser Source audio stream permanently warm/open with an inaudible gain node.
    const startKeepalive = () => {
      try {
        const Ctx = window.AudioContext || window.webkitAudioContext;
        if (!Ctx || window._khKeepaliveCtx) return;
        const ctx = new Ctx();
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        gain.gain.value = 0.00001;
        osc.connect(gain);
        gain.connect(ctx.destination);
        osc.start();
        if (ctx.state === "suspended") ctx.resume().catch(() => {});
        window._khKeepaliveCtx = ctx;
      } catch {}
    };
    startKeepalive();
    window.addEventListener("pointerdown", () => {
      startKeepalive();
      if (window._khKeepaliveCtx && window._khKeepaliveCtx.state === "suspended") {
        window._khKeepaliveCtx.resume().catch(() => {});
      }
    });
  }
  const audioQueue = [];
  let activeAudio = null;
  function playNextAudio() {
    if (activeAudio || audioQueue.length === 0) return;
    const url = audioQueue[0];
    const a = new Audio(url);
    a.preload = "auto";
    activeAudio = a;
    a.onended = () => { audioQueue.shift(); activeAudio = null; playNextAudio(); };
    a.onerror = () => { audioQueue.shift(); activeAudio = null; playNextAudio(); };
    const p = a.play();
    if (p && typeof p.catch === "function") {
      p.catch(() => {
        activeAudio = null;
      });
    }
  }
  window.addEventListener("pointerdown", () => { if (!activeAudio && audioQueue.length > 0) playNextAudio(); });
  function stopAllAudio() {
    audioQueue.length = 0;
    if (activeAudio) {
      try { activeAudio.pause(); activeAudio.src = ""; } catch {}
      activeAudio = null;
    }
  }
  let STYLE = { preset: "clean", accent: "#E07A4F", text_color: "#F2EFE9", bg_color: "#171715", bg_opacity: 0.92, border_width: 1, blur_px: 14, shadow: true, font: "Plus Jakarta Sans", font_size: 18, font_weight: 500, uppercase: false, radius: 18, padding_px: 18, max_width_px: 0, size_pct: 100, position: "bottom-left", offset_x: 0, offset_y: 0, animation: "on", anim_dir: "up", alert_duration_secs: 5, show_popup: true, alert_show_label: true, donation_title: "BAGIS", donation_show_amount: true, donation_show_message: true, banner_full_width: false, banner_show_pill: true, highlight_badge_text: "ONE CIKAN MESAJ", highlight_show_user: true, highlight_auto_hide_secs: 0, tts_title: "CANLI TTS", tts_show_header: true, tts_auto_hide_secs: 0, chat_title: "SOHBET", chat_show_header: true, chat_hide_secs: 25, chat_max_msgs: 12, chat_show_time: false, poll_title: "CANLI ANKET", poll_show_votes: true, poll_show_timer: true, goal_auto_raise: false, goal_show_percent: true, goal_show_title: true, goal_bar_height: 8, latest_title: "SON ETKILESIMLER", latest_show_follower: true, latest_show_sub: true, latest_show_gifter: true, latest_layout: "stack", feed_title: "SON OLAYLAR", feed_show_header: true, feed_max_items: 8, ticker_speed_secs: 24, ticker_separator: "•", counter_title: "SAYACLAR", counter_show_viewers: true, counter_show_followers: true, counter_show_subs: true, counter_show_deaths: true, counter_show_wl: true, timer_show_label: true, timer_show_badge: true, timer_font_scale: 1.0, emote_size_px: 40, emote_speed_secs: 3.6, emote_max_count: 18 };
  let alertTimer = null, pollHideTimer = null, pollTick = null, pollRemaining = null, ttsHideTimer = null, hlHideTimer = null;
  let timerState = { label: "YAYIN SAYACI", remaining_secs: 3600, running: false };
  let recentEvents = [];
  let chatMsgs = [];

  function hexToRgb(h) {
    const clean = (h || "#171715").replace("#", "");
    if (clean.length !== 6) return "23,23,21";
    return `${parseInt(clean.slice(0,2),16)},${parseInt(clean.slice(2,4),16)},${parseInt(clean.slice(4,6),16)}`;
  }

  function applyStyle(s) {
    if (!s) return;
    STYLE = { ...STYLE, ...s };
    const r = document.documentElement.style;
    r.setProperty("--accent", STYLE.accent || "#E07A4F");
    r.setProperty("--text", STYLE.text_color || "#F2EFE9");
    r.setProperty("--bg-alpha", String(STYLE.bg_opacity ?? 0.92));
    r.setProperty("--radius", `${STYLE.radius ?? 18}px`);
    r.setProperty("--fs", `${STYLE.font_size ?? 18}px`);
    r.setProperty("--scale", String((STYLE.size_pct || 100) / 100));
    r.setProperty("--font", `"${STYLE.font || "Plus Jakarta Sans"}", "Segoe UI", system-ui, sans-serif`);
    const rgb = hexToRgb(STYLE.bg_color);
    const hud = document.getElementById("hud");
    const ox = Number(STYLE.offset_x || 0);
    const oy = Number(STYLE.offset_y || 0);
    hud.style.left = "auto"; hud.style.right = "auto"; hud.style.top = "auto"; hud.style.bottom = "auto";
    hud.style.width = (STYLE.max_width_px && STYLE.max_width_px > 0) ? `${STYLE.max_width_px}px` : "430px";
    hud.style.transform = `translate(${ox}px, ${oy}px) scale(${(STYLE.size_pct || 100)/100})`;
    const p = STYLE.position || "bottom-left";
    const [vy, vx] = p.includes("-") ? p.split("-") : ["center", "center"];
    if (vy === "top") hud.style.top = "24px";
    else if (vy === "bottom") hud.style.bottom = "24px";
    else { hud.style.top = "50%"; }
    if (vx === "left") hud.style.left = "24px";
    else if (vx === "right") hud.style.right = "24px";
    else { hud.style.left = "50%"; hud.style.transform = `translate(calc(-50% + ${ox}px), calc(${vy==="center"?"-50%":"0px"} + ${oy}px)) scale(${(STYLE.size_pct || 100)/100})`; }
    hud.style.transformOrigin = `${vy === "top" ? "top" : "bottom"} ${vx === "right" ? "right" : "left"}`;
    const bw = Number(STYLE.border_width ?? 1);
    const blur = Number(STYLE.blur_px ?? 14);
    const pad = Number(STYLE.padding_px ?? 16);
    const fw = Number(STYLE.font_weight ?? 500);
    document.querySelectorAll(".card").forEach((c) => {
      c.style.background = STYLE.preset === "bare" ? "transparent" : `rgba(${rgb},${(STYLE.bg_opacity ?? 0.92).toFixed(2)})`;
      c.style.borderWidth = `${STYLE.preset === "bare" ? 0 : bw}px`;
      c.style.borderStyle = bw > 0 && STYLE.preset !== "bare" ? "solid" : "none";
      c.style.backdropFilter = blur > 0 && STYLE.preset !== "bare" ? `blur(${blur}px)` : "none";
      c.style.webkitBackdropFilter = c.style.backdropFilter;
      c.style.boxShadow = STYLE.shadow !== false && STYLE.preset !== "bare" ? "0 12px 32px -10px rgba(0,0,0,0.55)" : "none";
      c.style.padding = `${Math.max(4, Math.round(pad * 0.85))}px ${pad}px`;
      c.style.fontWeight = String(fw);
      c.style.textTransform = STYLE.uppercase ? "uppercase" : "none";
      c.classList.remove("preset-clean","preset-glass","preset-bare","preset-block","preset-pill","preset-outline","preset-minimal","anim-on","anim-calm","anim-off","dir-up","dir-down","dir-left","dir-right","dir-fade");
      c.classList.add(`preset-${STYLE.preset || "clean"}`, `anim-${STYLE.animation || "on"}`, `dir-${STYLE.anim_dir || "up"}`);
    });
    // Per-widget live style hooks
    const tLabel = document.querySelector("#ttsCard .label");
    if (tLabel) { tLabel.textContent = STYLE.tts_title || "CANLI TTS"; tLabel.style.display = STYLE.tts_show_header !== false ? "" : "none"; }
    const cLabel = document.querySelector("#chatCard .label");
    if (cLabel) { cLabel.textContent = STYLE.chat_title || "SOHBET"; cLabel.style.display = STYLE.chat_show_header !== false ? "" : "none"; }
    const dLabel = document.getElementById("donLabel");
    if (dLabel) dLabel.textContent = STYLE.donation_title || "BAGIS";
    const aLabel = document.getElementById("alertLabel");
    if (aLabel) aLabel.style.display = STYLE.alert_show_label !== false ? "" : "none";
    const ab = document.getElementById("alertBannerCard");
    if (ab) ab.style.width = STYLE.banner_full_width ? "calc(100vw - 48px)" : "";
    const abPill = document.getElementById("abLabel");
    if (abPill) abPill.style.display = STYLE.banner_show_pill !== false ? "" : "none";
    const hlUser = document.getElementById("hlUser");
    if (hlUser) hlUser.style.display = STYLE.highlight_show_user !== false ? "" : "none";
    const hlBadge = document.querySelector("#highlightCard .timer-pill");
    if (hlBadge) hlBadge.textContent = STYLE.highlight_badge_text || "ONE CIKAN MESAJ";
    const fLabel = document.querySelector("#feedCard .label");
    if (fLabel) { fLabel.textContent = STYLE.feed_title || "SON OLAYLAR"; fLabel.style.display = STYLE.feed_show_header !== false ? "" : "none"; }
    const lLabel = document.querySelector("#latestCard .label");
    if (lLabel) lLabel.textContent = STYLE.latest_title || "SON ETKILESIMLER";
    const ctLabel = document.querySelector("#counterCard .label");
    if (ctLabel) ctLabel.textContent = STYLE.counter_title || "SAYACLAR";
    const gTitle = document.getElementById("goalTitle");
    if (gTitle) gTitle.style.display = STYLE.goal_show_title !== false ? "" : "none";
    const gTrack = document.querySelector(".goal-track");
    if (gTrack) gTrack.style.height = `${Math.max(4, STYLE.goal_bar_height || 8)}px`;
    const tiLabel = document.getElementById("timerLabel");
    if (tiLabel) tiLabel.style.display = STYLE.timer_show_label !== false ? "" : "none";
    const tiBadge = document.getElementById("timerBadge");
    if (tiBadge) tiBadge.style.display = STYLE.timer_show_badge !== false ? "" : "none";
    const tiVal = document.getElementById("timerVal");
    if (tiVal) tiVal.style.setProperty("font-size", `${Math.round(44 * (STYLE.timer_font_scale || 1.0))}px`, "important");
    const tkInner = document.getElementById("tickerInner");
    if (tkInner) tkInner.style.animationDuration = `${Math.max(8, STYLE.ticker_speed_secs || 24)}s`;
    renderChatList();
  }

  function showPopup(txt) {
    if (!STYLE.show_popup) return;
    const p = document.getElementById("popup");
    p.textContent = txt;
    p.style.display = "block";
    clearTimeout(p._t);
    p._t = setTimeout(() => { p.style.display = "none"; }, 2200);
  }

  function showDonation(sender, amount, message) {
    if (!ALLOW("donation")) return;
    document.getElementById("donSender").textContent = sender || "Bir izleyici";
    const am = document.getElementById("donAmount");
    if (amount && STYLE.donation_show_amount !== false) { am.textContent = amount; am.style.display = "inline-block"; } else { am.style.display = "none"; }
    const dm = document.getElementById("donMsg");
    if (message && STYLE.donation_show_message !== false) { dm.textContent = message; dm.style.display = "block"; } else { dm.style.display = "none"; }
    const c = document.getElementById("donationCard");
    c.classList.add("show");
    clearTimeout(c._t);
    c._t = setTimeout(() => c.classList.remove("show"), (STYLE.alert_duration_secs || 5) * 1000);
    if (STYLE.show_popup) showPopup(amount ? `BAGIS • ${amount}` : "BAGIS");
    pushEventItem(`BAGIS: ${sender} ${amount || ""}${message ? " — " + message : ""}`);
  }

  function showAlert(label, text) {
    if (ALLOW("alert-banner")) {
      const b = document.getElementById("alertBannerCard");
      if (b) {
        document.getElementById("abLabel").textContent = label;
        document.getElementById("abText").textContent = text;
        b.style.display = "flex";
        b.classList.add("show");
        clearTimeout(b._t);
        b._t = setTimeout(() => { b.classList.remove("show"); b.style.display = "none"; }, (STYLE.alert_duration_secs || 5) * 1000);
      }
    }
    if (!ALLOW("alert")) return;
    document.getElementById("alertLabel").textContent = label;
    document.getElementById("alertText").textContent = text;
    const c = document.getElementById("alertCard");
    c.classList.add("show");
    clearTimeout(alertTimer);
    alertTimer = setTimeout(() => c.classList.remove("show"), (STYLE.alert_duration_secs || 5) * 1000);
    if (STYLE.show_popup) showPopup(label);
    pushEventItem(`${label}: ${text}`);
  }

  function renderHighlight(user, text, visible) {
    if (!ALLOW("chat-highlight")) return;
    const c = document.getElementById("highlightCard");
    if (!c) return;
    clearTimeout(hlHideTimer);
    if (!visible || !text) { c.classList.remove("show"); return; }
    document.getElementById("hlUser").textContent = user || "IZLEYICI";
    document.getElementById("hlText").textContent = text;
    c.classList.add("show");
    const ah = Number(STYLE.highlight_auto_hide_secs || 0);
    if (ah > 0) hlHideTimer = setTimeout(() => c.classList.remove("show"), ah * 1000);
  }

  function pushEventItem(txt) {
    const maxF = Math.max(2, Math.min(20, STYLE.feed_max_items || 8));
    recentEvents.unshift(txt);
    recentEvents = recentEvents.slice(0, maxF);
    if (ALLOW("feed")) {
      document.getElementById("feedCard").classList.add("show");
      const fb = document.getElementById("feedBody");
      fb.innerHTML = recentEvents.map((e) => `<div class="chat-row">${e}</div>`).join("");
    }
    if (ALLOW("ticker")) {
      const sep = STYLE.ticker_separator || "•";
      document.getElementById("ticker").classList.add("show");
      document.getElementById("tickerInner").textContent = recentEvents.join(`   ${sep}   `);
    }
  }

  function renderGoal(g) {
    if (!ALLOW("goal")) return;
    const card = document.getElementById("goalCard");
    if (!g || !g.visible) { card.classList.remove("show"); return; }
    let target = Math.max(1, g.target || 1);
    const current = Math.max(0, g.current || 0);
    if (STYLE.goal_auto_raise && current >= target) target = Math.ceil((current + 1) / 50) * 50;
    const pct = Math.min(100, Math.round((current / target) * 100));
    document.getElementById("goalTitle").textContent = g.title || "HEDEF";
    document.getElementById("goalCounts").textContent = STYLE.goal_show_percent !== false ? `${current} / ${target} (${pct}%)` : `${current} / ${target}`;
    document.getElementById("goalFill").style.width = pct + "%";
    card.classList.add("show");
  }

  function renderPoll(p) {
    if (!ALLOW("poll")) return;
    const card = document.getElementById("pollCard");
    const label = document.getElementById("pollLabel");
    clearTimeout(pollHideTimer); clearInterval(pollTick);
    if (!p) { card.classList.remove("show"); return; }
    label.textContent = p.active ? (STYLE.poll_title || "CANLI ANKET") : "ANKET BITTI";
    document.getElementById("pollQuestion").textContent = p.question;
    const total = p.votes.reduce((a, b) => a + b, 0);
    const box = document.getElementById("pollOptions");
    box.innerHTML = "";
    p.options.forEach((opt, i) => {
      const v = p.votes[i] || 0;
      const pct = total > 0 ? Math.round((v / total) * 100) : 0;
      const row = document.createElement("div"); row.className = "opt";
      const bar = document.createElement("div"); bar.className = "bar"; bar.style.width = pct + "%";
      const left = document.createElement("span"); left.textContent = `${i + 1}. ${opt}`;
      const right = document.createElement("span"); right.textContent = STYLE.poll_show_votes !== false ? `${v} oy (${pct}%)` : `${pct}%`;
      row.append(bar, left, right); box.appendChild(row);
    });
    card.classList.add("show");
    const t = document.getElementById("pollTimer");
    if (p.active && typeof p.remaining_secs === "number" && STYLE.poll_show_timer !== false) {
      pollRemaining = p.remaining_secs;
      t.style.display = "inline-block"; t.textContent = pollRemaining + "s";
      pollTick = setInterval(() => { if (pollRemaining > 0) { pollRemaining -= 1; t.textContent = pollRemaining + "s"; } else clearInterval(pollTick); }, 1000);
    } else if (t) {
      t.style.display = "none";
    }
    if (!p.active) pollHideTimer = setTimeout(() => card.classList.remove("show"), 6000);
  }

  function renderCounters(c) {
    if (!ALLOW("counter") || !c) return;
    document.getElementById("counterCard").classList.add("show");
    const items = [];
    if (STYLE.counter_show_viewers !== false) items.push(`<span><b>IZLEYICI</b>${c.viewers}</span>`);
    if (STYLE.counter_show_followers !== false) items.push(`<span><b>TAKIP</b>${c.followers}</span>`);
    if (STYLE.counter_show_subs !== false) items.push(`<span><b>ABONE</b>${c.subs}</span>`);
    if (STYLE.counter_show_deaths !== false) items.push(`<span><b>OLUM</b>${c.deaths}</span>`);
    if (STYLE.counter_show_wl !== false) items.push(`<span><b>W/L</b>${c.wins}-${c.losses}</span>`);
    document.getElementById("counterGrid").innerHTML = items.join("");
  }

  function renderLatest(l) {
    if (!ALLOW("latest") || !l) return;
    const card = document.getElementById("latestCard");
    card.classList.add("show");
    const rows = [];
    if (STYLE.latest_show_follower !== false) rows.push(`<div><span style="color:var(--accent)">Son Takipci:</span> ${l.follower || "-"}</div>`);
    if (STYLE.latest_show_sub !== false) rows.push(`<div><span style="color:var(--accent)">Son Abone:</span> ${l.sub || "-"}</div>`);
    if (STYLE.latest_show_gifter !== false) rows.push(`<div><span style="color:var(--accent)">Son Hediye:</span> ${l.gifter || "-"}</div>`);
    const body = document.getElementById("latestBody");
    body.style.display = STYLE.latest_layout === "row" ? "flex" : "block";
    body.style.gap = STYLE.latest_layout === "row" ? "14px" : "";
    body.innerHTML = rows.join("");
  }

  function fmtSec(sec) {
    const s = Math.max(0, Math.floor(sec));
    const h = String(Math.floor(s / 3600)).padStart(2, "0");
    const m = String(Math.floor((s % 3600) / 60)).padStart(2, "0");
    const x = String(s % 60).padStart(2, "0");
    return `${h}:${m}:${x}`;
  }
  function renderTimer(t) {
    if (!ALLOW("timer") || !t) return;
    timerState = { ...t };
    document.getElementById("timerCard").classList.add("show");
    document.getElementById("timerLabel").textContent = t.label || "YAYIN SAYACI";
    document.getElementById("timerBadge").textContent = t.running ? "AKTIF" : "DURAKLATILDI";
    document.getElementById("timerVal").textContent = fmtSec(t.remaining_secs);
  }
  setInterval(() => {
    if (timerState.running && timerState.remaining_secs > 0) {
      timerState.remaining_secs -= 1;
      document.getElementById("timerVal").textContent = fmtSec(timerState.remaining_secs);
    }
  }, 1000);

  function spawnEmote(txt) {
    if (!ALLOW("emote-wall")) return;
    const stage = document.getElementById("emoteStage");
    const maxC = Math.max(3, Number(STYLE.emote_max_count || 18));
    while (stage.children.length >= maxC) stage.firstChild.remove();
    const el = document.createElement("div");
    el.className = "emote-pop";
    el.textContent = txt;
    el.style.left = `${8 + Math.random() * 84}%`;
    el.style.fontSize = `${Math.max(18, Number(STYLE.emote_size_px || 40))}px`;
    const spd = Math.max(1.2, Number(STYLE.emote_speed_secs || 3.6));
    el.style.animationDuration = `${spd}s`;
    stage.appendChild(el);
    setTimeout(() => el.remove(), spd * 1000 + 200);
  }

  function renderChatList() {
    const card = document.getElementById("chatCard");
    const list = document.getElementById("chatList");
    if (chatMsgs.length === 0) {
      card.classList.remove("show");
      list.innerHTML = "";
      return;
    }
    card.classList.add("show");
    list.innerHTML = chatMsgs.map((m) => {
      const ts = STYLE.chat_show_time && m.time ? `<span style="font-family:var(--mono);font-size:10px;color:var(--muted);margin-right:6px">${m.time}</span>` : "";
      return `<div class="chat-row">${ts}<span class="chat-user">${m.user}</span>${m.text}</div>`;
    }).join("");
  }

  function pushChat(user, text) {
    if (!ALLOW("chat")) return;
    const maxMsgs = Math.max(1, Math.min(50, STYLE.chat_max_msgs || 12));
    const d = new Date();
    const time = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
    const entry = { user, text, ts: Date.now(), time };
    chatMsgs.push(entry);
    while (chatMsgs.length > maxMsgs) chatMsgs.shift();
    renderChatList();
    const hideSecs = Number(STYLE.chat_hide_secs ?? 25);
    if (hideSecs > 0) {
      setTimeout(() => {
        const idx = chatMsgs.indexOf(entry);
        if (idx !== -1) {
          chatMsgs.splice(idx, 1);
          renderChatList();
        }
      }, hideSecs * 1000);
    }
  }

  function handleEvent(e) {
    if (e.kind === "style") {
      if (!e.tag || e.tag === "all" || e.tag === ONLY) applyStyle(e.style);
    }
    else if (e.kind === "audio") { if (ONLY === "audio") { audioQueue.push(e.text); playNextAudio(); } }
    else if (e.kind === "stop_audio") { if (ONLY === "audio") stopAllAudio(); }
    else if (e.kind === "tts") {
      if (ALLOW("tts")) {
        document.getElementById("ttsText").textContent = e.text;
        const c = document.getElementById("ttsCard");
        c.classList.add("show");
        clearTimeout(ttsHideTimer);
        const ah = Number(STYLE.tts_auto_hide_secs || 0);
        if (ah > 0) ttsHideTimer = setTimeout(() => c.classList.remove("show"), ah * 1000);
      }
    }
    else if (e.kind === "idle") { document.getElementById("ttsCard").classList.remove("show"); }
    else if (e.kind === "clip") showAlert("KLIP ALINDI", e.text);
    else if (e.kind === "poll_state") renderPoll(e.poll);
    else if (e.kind === "goal_state") renderGoal(e.goal);
    else if (e.kind === "poll") showAlert("ANKET", e.text);
    else if (e.kind === "donation") {
      showDonation(e.user || "Bir izleyici", e.tag || "", e.text || "");
      if (ALLOW("alert-banner") && ONLY === "alert-banner") {
        showAlert("BAGIS", `${e.user || "Bir izleyici"} ${e.tag || ""}${e.text ? " — " + e.text : ""}`);
      }
    }
    else if (e.kind === "highlight") renderHighlight(e.user || "IZLEYICI", e.text || "", e.tag !== "hide");
    else if (e.kind === "alert") showAlert("BILDIRIM", e.text);
    else if (e.kind === "counters") renderCounters(e.counters);
    else if (e.kind === "latest") renderLatest(e.latest);
    else if (e.kind === "timer") renderTimer(e.timer);
    else if (e.kind === "emote") spawnEmote(e.text);
    else if (e.kind === "chat") pushChat(e.user || "Izleyici", e.text);
  }

  // Hydrate immediately from latest snapshot
  fetch("/api/state").then((r) => r.json()).then((st) => {
    const ov = (st.per_widget && ONLY && st.per_widget[ONLY]) ? st.per_widget[ONLY] : st.style;
    applyStyle({ ...(st.style || {}), ...(ov || {}) });
    if (st.goal) renderGoal(st.goal);
    if (st.poll) renderPoll(st.poll);
    if (ONLY === "counter") renderCounters(st.counters);
    if (ONLY === "latest") renderLatest(st.latest);
    if (ONLY === "timer") renderTimer(st.timer);
    if (ONLY === "chat-highlight" && Array.isArray(st.highlight) && st.highlight.length === 2) {
      renderHighlight(st.highlight[0], st.highlight[1], true);
    }
  }).catch(() => {});

  function connect() {
    const es = new EventSource("/events");
    es.onmessage = (ev) => { try { handleEvent(JSON.parse(ev.data)); } catch {} };
    es.onerror = () => { es.close(); setTimeout(connect, 2000); };
  }
  connect();
</script>
</body>
</html>
"##;

const STUDIO_HTML: &str = r##"<!doctype html>
<html lang="tr" data-theme="dark">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>KickHelper — Studio</title>
<link rel="preconnect" href="https://fonts.googleapis.com" />
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
<link href="https://fonts.googleapis.com/css2?family=Instrument+Serif:ital@0;1&family=JetBrains+Mono:wght@400;500;600&family=Plus+Jakarta+Sans:wght@400;500;600;700&display=swap" rel="stylesheet" />
<style>
  :root {
    color-scheme: light;
    --bg-canvas: #F8F7F4;
    --bg-surface: #FFFFFF;
    --bg-subtle: #EFECE6;
    --bg-hover: #E7E3DB;
    --accent: #C2572B;
    --accent-hover: #A34520;
    --accent-soft: rgba(194, 87, 43, 0.11);
    --accent-ink: #FFFFFF;
    --success: #1F6F4A;
    --danger: #B42318;
    --danger-soft: rgba(180, 35, 24, 0.10);
    --text-primary: #141413;
    --text-secondary: #57534E;
    --text-muted: #78716C;
    --border-hairline: rgba(20, 20, 19, 0.10);
    --border-strong: rgba(20, 20, 19, 0.22);
    --shadow-sm: 0 1px 2px rgba(20, 20, 19, 0.04);
    --shadow-md: 0 8px 24px -8px rgba(20, 20, 19, 0.08);
    --font-serif: "Instrument Serif", Georgia, "Times New Roman", serif;
    --font-sans: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    --font-mono: "JetBrains Mono", ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    --radius-sm: 10px;
    --radius-lg: 18px;
    --radius-pill: 999px;
  }
  [data-theme="dark"] {
    color-scheme: dark;
    --bg-canvas: #0E0E0D;
    --bg-surface: #171715;
    --bg-subtle: #20201D;
    --bg-hover: #292925;
    --accent: #E07A4F;
    --accent-hover: #EE8C62;
    --accent-soft: rgba(224, 122, 79, 0.15);
    --accent-ink: #141413;
    --success: #45B07F;
    --danger: #F06D65;
    --danger-soft: rgba(240, 109, 101, 0.14);
    --text-primary: #F2EFE9;
    --text-secondary: #B5AFA7;
    --text-muted: #8A847D;
    --border-hairline: rgba(242, 239, 233, 0.10);
    --border-strong: rgba(242, 239, 233, 0.24);
    --shadow-sm: 0 1px 2px rgba(0, 0, 0, 0.25);
    --shadow-md: 0 10px 28px -8px rgba(0, 0, 0, 0.45);
  }
  * { box-sizing: border-box; }
  html, body { height: 100%; }
  body {
    margin: 0;
    font-family: var(--font-sans);
    background: var(--bg-canvas);
    color: var(--text-primary);
    display: grid;
    grid-template-columns: 256px 1fr;
    height: 100vh;
    -webkit-font-smoothing: antialiased;
    transition: background-color 180ms ease, color 180ms ease;
  }
  nav {
    background: var(--bg-surface);
    border-right: 1px solid var(--border-hairline);
    padding: 22px 16px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .brand-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 0 6px;
    margin-bottom: 2px;
  }
  .brand-wrap { display: flex; align-items: center; gap: 10px; }
  .brand-mark {
    width: 28px; height: 28px; border-radius: 7px;
    background: var(--accent-soft);
    border: 1px solid var(--accent);
    color: var(--accent);
    display: grid; place-items: center;
    font-family: var(--font-mono); font-size: 11px; font-weight: 600;
  }
  .brand {
    font-family: var(--font-serif);
    font-size: 27px; font-weight: 400; line-height: 1;
    letter-spacing: -0.02em; color: var(--text-primary);
  }
  .sub {
    font-family: var(--font-mono);
    font-size: 10.5px; letter-spacing: 0.08em; text-transform: uppercase;
    color: var(--text-muted); margin-bottom: 18px; padding: 0 6px;
  }
  nav button {
    text-align: left;
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid transparent;
    padding: 9px 14px;
    border-radius: var(--radius-pill);
    cursor: pointer;
    font-family: var(--font-sans);
    font-weight: 500; font-size: 13px;
    transition: background-color 160ms ease, color 160ms ease, border-color 160ms ease;
  }
  nav button:hover { background: var(--bg-subtle); color: var(--text-primary); }
  nav button.active {
    background: var(--text-primary);
    color: var(--bg-canvas);
    font-weight: 600;
  }
  .nav-meta {
    margin-top: auto;
    padding: 12px 12px 4px;
    border-top: 1px solid var(--border-hairline);
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    display: flex; flex-direction: column; gap: 6px;
    font-variant-numeric: tabular-nums;
  }
  .theme-btn {
    border: 1px solid var(--border-hairline);
    background: var(--bg-subtle);
    color: var(--text-secondary);
    border-radius: var(--radius-pill);
    padding: 5px 10px;
    font-family: var(--font-mono); font-size: 10.5px; font-weight: 500;
    cursor: pointer;
    transition: border-color 160ms ease, color 160ms ease, background-color 160ms ease;
  }
  .theme-btn:hover { border-color: var(--border-strong); color: var(--text-primary); }

  main {
    padding: 26px 32px;
    overflow-y: auto;
    display: flex; flex-direction: column; gap: 18px;
    max-width: 1440px; width: 100%; margin: 0 auto;
  }
  .page { display: none; flex-direction: column; gap: 18px; }
  .page.active { display: flex; }
  .grid2 { display: grid; grid-template-columns: 390px 1fr; gap: 18px; align-items: start; }
  .gridEq { display: grid; grid-template-columns: repeat(auto-fit, minmax(340px, 1fr)); gap: 18px; align-items: start; }
  .card {
    background: var(--bg-surface);
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-lg);
    padding: 20px 22px;
    box-shadow: var(--shadow-sm);
    transition: border-color 180ms ease-out, box-shadow 180ms ease-out, transform 180ms ease-out;
  }
  .card:hover { border-color: var(--border-strong); box-shadow: var(--shadow-md); }
  h2 {
    font-family: var(--font-mono);
    font-size: 10.5px; font-weight: 600;
    letter-spacing: 0.1em; text-transform: uppercase;
    color: var(--accent);
    margin: 0 0 12px;
  }
  label {
    display: flex; justify-content: space-between; align-items: center;
    font-size: 12px; font-weight: 500;
    color: var(--text-secondary);
    margin: 10px 0 5px;
  }
  label span {
    font-family: var(--font-mono);
    font-size: 11px; color: var(--text-muted);
    font-variant-numeric: tabular-nums;
  }
  input[type=text], input[type=password], input[type=number], select, input[type=color], textarea {
    width: 100%;
    background: var(--bg-subtle);
    color: var(--text-primary);
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-sm);
    padding: 8px 11px;
    font-family: var(--font-sans); font-size: 13px;
    transition: border-color 150ms ease, background-color 150ms ease;
  }
  input[type=text]:focus, input[type=password]:focus, input[type=number]:focus, select:focus, textarea:focus {
    outline: 2px solid var(--accent); outline-offset: 1px;
    border-color: var(--accent);
    background: var(--bg-surface);
  }
  input[type=color] { padding: 3px; height: 36px; cursor: pointer; }
  input[type=range] { width: 100%; margin: 2px 0; accent-color: var(--accent); cursor: pointer; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  button.btn {
    background: var(--bg-subtle);
    color: var(--text-primary);
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-pill);
    padding: 8px 15px;
    cursor: pointer;
    font-family: var(--font-sans); font-weight: 600; font-size: 12px;
    transition: background-color 150ms ease, border-color 150ms ease, transform 120ms ease;
  }
  button.btn:hover { background: var(--bg-hover); border-color: var(--border-strong); }
  button.btn:active { transform: scale(0.97); }
  button.primary {
    background: var(--accent); color: var(--accent-ink);
    border-color: var(--accent);
  }
  button.primary:hover { background: var(--accent-hover); border-color: var(--accent-hover); }
  button.danger {
    background: var(--danger-soft); color: var(--danger);
    border-color: transparent;
  }
  button.danger:hover { border-color: var(--danger); }
  .chk {
    display: flex; justify-content: flex-start; gap: 9px; align-items: center;
    font-size: 12.5px; color: var(--text-secondary);
    margin: 7px 0; cursor: pointer;
  }
  .chk input { accent-color: var(--accent); width: 15px; height: 15px; flex-shrink: 0; cursor: pointer; }
  .chks { display: flex; gap: 10px; flex-wrap: wrap; margin: 4px 0; }
  .chks label { margin: 0; gap: 5px; align-items: center; font-size: 12px; cursor: pointer; }
  .chks input { accent-color: var(--accent); width: 15px; height: 15px; flex-shrink: 0; cursor: pointer; }
  .feed { display: flex; flex-direction: column; gap: 8px; max-height: 540px; overflow-y: auto; }
  .fmsg {
    background: var(--bg-subtle);
    border: 1px solid var(--border-hairline);
    border-radius: 12px;
    padding: 10px 14px; font-size: 13px; line-height: 1.45;
  }
  .fmsg b { color: var(--accent); margin-right: 7px; font-weight: 600; }
  .preview {
    width: 100%; aspect-ratio: 16 / 9;
    background: var(--bg-canvas);
    border: 1px solid var(--border-hairline);
    border-radius: 14px; overflow: hidden;
  }
  .preview iframe { width: 100%; height: 100%; border: 0; background: transparent; }
  .widgets { display: grid; grid-template-columns: repeat(auto-fill, minmax(225px, 1fr)); gap: 12px; }
  .wcard {
    background: var(--bg-surface);
    border: 1px solid var(--border-hairline);
    border-radius: 14px; padding: 13px 15px;
    display: flex; flex-direction: column; gap: 7px;
    transition: border-color 160ms ease, transform 160ms ease, box-shadow 160ms ease;
  }
  .wcard:hover { border-color: var(--border-strong); transform: translateY(-2px); box-shadow: var(--shadow-md); }
  .wcard b { font-family: var(--font-serif); font-size: 20px; font-weight: 400; color: var(--text-primary); }
  .wcard small { font-family: var(--font-mono); color: var(--text-muted); font-size: 10.5px; word-break: break-all; }
  .pill {
    font-family: var(--font-mono);
    font-size: 10.5px; font-weight: 600;
    padding: 4px 10px; border-radius: var(--radius-pill);
    background: var(--accent-soft); color: var(--accent);
    letter-spacing: 0.04em;
    font-variant-numeric: tabular-nums;
  }
  .stats { display: grid; grid-template-columns: repeat(3, 1fr); gap: 8px; margin: 12px 0; }
  .stat {
    background: var(--bg-subtle);
    border: 1px solid var(--border-hairline);
    border-radius: 12px; padding: 10px 10px; text-align: center;
  }
  .stat small {
    display: block; font-family: var(--font-mono);
    font-size: 9.5px; color: var(--text-muted);
    letter-spacing: 0.08em; margin-bottom: 3px;
  }
  .stat b {
    font-family: var(--font-mono); font-size: 13.5px;
    color: var(--text-primary); font-variant-numeric: tabular-nums;
  }
  .meter { height: 6px; background: var(--bg-subtle); border-radius: var(--radius-pill); overflow: hidden; margin-top: 4px; }
  .meter > div { height: 100%; background: var(--accent); width: 0%; transition: width 0.15s; border-radius: var(--radius-pill); }
  .status { font-family: var(--font-mono); font-size: 11px; color: var(--accent); min-height: 16px; }
  .hint { font-size: 11.5px; color: var(--text-muted); line-height: 1.45; margin: -6px 0 12px; }
  .hint-top { font-size: 11.5px; color: var(--text-muted); line-height: 1.45; margin: 2px 0 10px; }
  @media (max-width: 960px) {
    body { grid-template-columns: 1fr; height: auto; }
    nav { border-right: 0; border-bottom: 1px solid var(--border-hairline); }
    .grid2 { grid-template-columns: 1fr; }
    main { padding: 18px 16px; }
  }
</style>
</head>
<body>
  <nav>
    <div class="brand-row">
      <div class="brand-wrap">
        <div class="brand-mark">KH</div>
        <div class="brand">KickHelper</div>
      </div>
      <button class="theme-btn" id="themeToggle" onclick="toggleTheme()" title="Tema degistir">Acik</button>
    </div>
    <div class="sub">Yayın &amp; Overlay Stüdyosu</div>
    <button class="active" onclick="showTab('tts', this)">TTS &amp; Canli Chat</button>
    <button onclick="showTab('clip', this)">Klip &amp; OBS</button>
    <button onclick="showTab('studio', this)">Overlay Studio</button>
    <button onclick="showTab('mod', this)">Yayin, Bot &amp; Sistem</button>
    <div class="nav-meta">
      <div id="navOauth">OAuth: yukleniyor...</div>
      <div id="navLive">Yayin: -</div>
      <div id="navBuf">Buffer: -</div>
    </div>
  </nav>
  <main>
    <!-- PAGE 1: TTS & CHAT -->
    <section id="tab-tts" class="page active">
      <div class="grid2">
        <div style="display:flex;flex-direction:column;gap:12px">
          <div class="card">
            <h2>Kick Baglantisi</h2>
            <p class="hint">Sohbetini dinleyecegin ana Kick kanalini bagla. Cloudflare engeli olursa Chatroom ID gir.</p>
            <label>Kanal Adi (slug)</label>
            <input id="chSlug" type="text" placeholder="baygorunmez" />
            <label>Chatroom ID</label>
            <input id="chRoom" type="text" placeholder="30633950" />
            <div class="row" style="margin-top:10px">
              <button class="btn primary" onclick="doConnect()">Baglan</button>
              <button class="btn danger" onclick="apiAction({action:'disconnect'})">Kes</button>
              <button class="btn" onclick="apiAction({action:'oauth_login'})">Kick Giris</button>
              <button class="btn" onclick="apiAction({action:'refresh_token'})">Token Yenile</button>
            </div>
          </div>
          <div class="card">
            <div class="row" style="justify-content:space-between;margin-bottom:6px">
              <h2 style="margin:0">Ortak Yayin TTS (Coklu Kanal)</h2>
              <span class="pill" id="costreamBadge">Kapali</span>
            </div>
            <p class="hint-top">Birlikte yayin yaptigin arkadaslarinin Kick chat mesajlarini da ayni sesle okutur (en fazla 5 kanal).</p>
            <label class="chk"><input id="chkCostream" type="checkbox" /> Ortak yayin TTS aktif (en fazla 5 kanal)</label>
            <label class="chk"><input id="chkCostreamPrefix" type="checkbox" checked /> Okurken kanal adini soyle</label>
            <label>Partner Kick Kanallari (virgulle slug veya ID)</label>
            <input id="costreamChannels" type="text" placeholder="arkadas1, arkadas2" />
            <div class="row" style="margin-top:8px">
              <button class="btn primary" style="width:100%" onclick="syncCostream()">Ortak Yayini Uygula</button>
            </div>
            <div id="costreamStatus" class="status" style="margin-top:4px"></div>
          </div>
          <div class="card">
            <h2>TTS &amp; Ses Ayarlari</h2>
            <p class="hint">Konusma hizini, ses seviyesini, silinen mesaj bekleme suresini ve hangi rollerin okunacagini ayarla.</p>
            <label>Ses Seviyesi <span id="volVal">100%</span></label>
            <input id="ttsVol" type="range" min="0" max="2" step="0.05" value="1" oninput="syncTts()" />
            <label>Konusma Hizi <span id="spdVal">1.00x</span></label>
            <input id="ttsSpd" type="range" min="0.5" max="2.0" step="0.05" value="1" oninput="syncTts()" />
            <label>VIP Hiz Carpani <span id="vipVal">1.15x</span></label>
            <input id="vipSpd" type="range" min="0.5" max="2.0" step="0.05" value="1.15" oninput="pushPatch({vip_speed_mult:parseFloat(this.value)});document.getElementById('vipVal').textContent=parseFloat(this.value).toFixed(2)+'x'" />
            <label>Silinme Kontrol Gecikmesi <span id="dlyVal">3.0s</span></label>
            <input id="ttsDly" type="range" min="0" max="15" step="0.5" value="3" oninput="syncTts()" />
            <label class="chk"><input id="chkUser" type="checkbox" checked onchange="syncTts()" /> Gonderen kullanici adini oku</label>
            <label>Mesaj Okuma Sablonu</label>
            <input id="ttsMsgTpl" type="text" value="{user}: {message}" placeholder="{user}: {message}" onchange="pushPatch({tts_msg_template:this.value})" />
            <div class="hint-top" style="margin-bottom:4px">Degiskenler: {user} (kullanici adi), {message} (mesaj). Ornek: {user} dedi ki, {message}</div>
            <label class="chk"><input id="chkGreet" type="checkbox" checked onchange="syncTts()" /> Yeni izleyiciye 'Hos geldin!' de</label>
            <label class="chk"><input id="chkAlerts" type="checkbox" checked onchange="pushPatch({alerts_enabled:this.checked})" /> Takip/Abone sesli bildirimleri</label>
            <label class="chk"><input id="chkDuck" type="checkbox" onchange="syncTts()" /> Auto-Ducking</label>
            <label class="chk"><input id="chkAudioOverlay" type="checkbox" onchange="pushPatch({audio_overlay_only:this.checked})" /> Sesleri sadece OBS /audio overlay'inde cal (PC'de calma)</label>
            <label>Ducking Seviyesi <span id="duckLvlVal">35%</span></label>
            <input id="duckLvl" type="range" min="0.05" max="0.95" step="0.05" value="0.35" oninput="pushPatch({ducking_level:parseFloat(this.value)});document.getElementById('duckLvlVal').textContent=Math.round(this.value*100)+'%'" />
            <label style="margin-top:8px">Kimler Okuyabilsin (TTS)</label>
            <div class="hint-top" style="margin-bottom:4px">Herkes seciliyse tum mesajlar okunur; kapaliysa sadece isaretli roller okunur.</div>
            <div class="chks">
              <label><input id="pBroad" type="checkbox" checked onchange="syncPerms()" /> Yayinci</label>
              <label><input id="pMod" type="checkbox" checked onchange="syncPerms()" /> Mod</label>
              <label><input id="pVip" type="checkbox" checked onchange="syncPerms()" /> VIP/OG</label>
              <label><input id="pSub" type="checkbox" checked onchange="syncPerms()" /> Abone</label>
              <label><input id="pFol" type="checkbox" checked onchange="syncPerms()" /> Takipci</label>
              <label><input id="pAll" type="checkbox" checked onchange="syncPerms()" /> Herkes</label>
            </div>
            <div class="row" style="margin-top:8px">
              <button class="btn danger" onclick="apiAction({action:'skip'})">Atla (!skip)</button>
              <button class="btn" id="muteBtn" onclick="toggleMute()">TTS Sustur</button>
            </div>
          </div>
          <div class="card">
            <h2>Filtreler &amp; Hizli Test</h2>
            <p class="hint">Istenmeyen kelimeleri veya bot/troll kullanicilari sessize al, asagidan anlik ses testi yap.</p>
            <label>Yasakli Kelimeler (virgulle)</label>
            <input id="bannedWords" type="text" placeholder="kelime1, kelime2" onchange="pushPatch({banned_words:this.value})" />
            <label>Kara Liste Kullanicilar (virgulle)</label>
            <input id="blacklistUsers" type="text" placeholder="bot1, troll2" onchange="pushPatch({blacklist_users:this.value})" />
            <label style="margin-top:10px">Hizli Ses Testi</label>
            <textarea id="speakBox" rows="2" placeholder="Merhaba yayin!"></textarea>
            <button class="btn primary" style="width:100%;margin-top:8px" onclick="doSpeak()">Simdi Oku</button>
          </div>
        </div>
        <div class="card" style="display:flex;flex-direction:column">
          <div class="row" style="justify-content:space-between;margin-bottom:8px">
            <h2 style="margin:0">Canli Chat &amp; TTS Akisi</h2>
            <div class="row">
              <button class="btn" style="padding:4px 10px;font-size:11px" onclick="document.getElementById('chatFeed').innerHTML=''">Akisi Temizle</button>
              <span class="pill" id="liveBadge">Hazir</span>
            </div>
          </div>
          <p class="hint-top">Su an okunan mesaji ve Kick sohbetinden (ana + ortak yayin) dusen canli akisi gosterir.</p>
          <div id="nowSpeaking" class="fmsg" style="border-color:var(--accent);margin-bottom:10px">Sessiz — mesaj bekleniyor</div>
          <div id="chatFeed" class="feed"></div>
        </div>
      </div>
    </section>

    <!-- PAGE 2: KLIP & OBS -->
    <section id="tab-clip" class="page">
      <div class="gridEq">
        <div class="card">
          <h2>Klip Buffer &amp; Kayit</h2>
          <p class="hint">Son X saniyeyi RAM'de surekli tutar; tusla, chat komutuyla veya sesle aninda klip kaydeder.</p>
          <div class="row">
            <button class="btn primary" id="btnBufStart" onclick="apiAction({action:'clip_start'})">Buffer Baslat</button>
            <button class="btn danger" id="btnBufStop" onclick="apiAction({action:'clip_stop'})">Buffer Durdur</button>
            <button class="btn primary" onclick="apiAction({action:'clip_save'})">Anlik Klip Al</button>
            <button class="btn" onclick="apiAction({action:'clip_calibrate'})">5sn Kalibre</button>
          </div>
          <div class="stats">
            <div class="stat"><small>RAM</small><b id="clipRam">0.0 MB</b></div>
            <div class="stat"><small>KARE</small><b id="clipFrames">0</b></div>
            <div class="stat"><small>DURUM</small><b id="clipBufState">KAPALI</b></div>
          </div>
          <label>Mikrofon Seviyesi <span id="clipPeakTxt">0%</span></label>
          <div class="meter"><div id="clipPeakBar"></div></div>
          <div id="clipStatus" class="status" style="margin-top:6px"></div>
          <label>Kayit Klasoru</label>
          <input id="clipDir" type="text" placeholder="D:\Videolar\Klipler" onchange="pushPatch({clip_output_dir:this.value})" />
          <label>Global Kisayol</label>
          <select id="clipHotkey" onchange="pushPatch({clip_hotkey_vk:parseInt(this.value,10)})">
            <option value="117">F6</option><option value="118">F7</option><option value="119">F8</option>
            <option value="120">F9</option><option value="121">F10</option><option value="86">V</option><option value="66">B</option><option value="88">X</option>
          </select>
          <label>Tampon Suresi <span id="bufSecVal">30 sn</span></label>
          <input id="clipBufSec" type="range" min="5" max="60" value="30" oninput="document.getElementById('bufSecVal').textContent=this.value+' sn'" onchange="pushPatch({clip_buffer_seconds:parseInt(this.value,10)})" />
          <label>FPS <span id="fpsVal">15 fps</span></label>
          <input id="clipFps" type="range" min="5" max="30" value="15" oninput="document.getElementById('fpsVal').textContent=this.value+' fps'" onchange="pushPatch({clip_fps:parseInt(this.value,10)})" />
          <label>Cozunurluk Olcegi <span id="scaleVal">50%</span></label>
          <input id="clipScale" type="range" min="25" max="100" value="50" oninput="document.getElementById('scaleVal').textContent=this.value+'%'" onchange="pushPatch({clip_scale_percent:parseInt(this.value,10)})" />
          <label>JPEG Kalite <span id="jpgVal">70</span></label>
          <input id="clipJpg" type="range" min="30" max="95" value="70" oninput="document.getElementById('jpgVal').textContent=this.value" onchange="pushPatch({clip_jpeg_quality:parseInt(this.value,10)})" />
          <label class="chk"><input id="chkAutoBuf" type="checkbox" onchange="pushPatch({auto_buffer_on_live:this.checked})" /> Yayin aciksa buffer'i otomatik baslat</label>
          <label class="chk"><input id="chkRecMic" type="checkbox" onchange="pushPatch({clip_record_mic:this.checked})" /> Mikrofon sesini (.wav) kaydet</label>
          <label class="chk"><input id="chkRecSys" type="checkbox" onchange="pushPatch({clip_record_system:this.checked})" /> Oyun + Discord sesini (Loopback) kaydet</label>
        </div>
        <div style="display:flex;flex-direction:column;gap:14px">
          <div class="card">
            <h2>Otomatik Klip Tetikleyicileri</h2>
            <p class="hint">Yuksek ses, kahkaha, oyun/Discord sesi, !klip komutu veya belirli araliklarla otomatik klip alir.</p>
            <label class="chk"><input id="chkChatClip" type="checkbox" onchange="pushPatch({clip_on_chat_command:this.checked})" /> Chate 'klip al' / '!klip' yazilinca klip al</label>
            <label class="chk"><input id="chkSndClip" type="checkbox" onchange="pushPatch({clip_sound_enabled:this.checked})" /> Yuksek seste otomatik klip al</label>
            <label>Ses Esigi <span id="sndThrVal">0.65</span></label>
            <input id="clipSndThr" type="range" min="0.1" max="1.0" step="0.05" value="0.65" oninput="document.getElementById('sndThrVal').textContent=parseFloat(this.value).toFixed(2)" onchange="pushPatch({clip_sound_threshold:parseFloat(this.value)})" />
            <label class="chk"><input id="chkLaughClip" type="checkbox" onchange="pushPatch({clip_laughter_enabled:this.checked})" /> Kahkaha algilayinca klip al</label>
            <label>Kahkaha Hassasiyeti <span id="laughThrVal">0.22</span></label>
            <input id="clipLaughThr" type="range" min="0.05" max="0.5" step="0.01" value="0.22" oninput="document.getElementById('laughThrVal').textContent=parseFloat(this.value).toFixed(2)" onchange="pushPatch({clip_laughter_threshold:parseFloat(this.value)})" />
            <label class="chk"><input id="chkSysClip" type="checkbox" onchange="pushPatch({clip_system_audio_enabled:this.checked})" /> Sistem sesinde (Discord/Oyun) otomatik klip al</label>
            <label>Sistem Ses Esigi <span id="sysThrVal">70%</span></label>
            <input id="clipSysThr" type="range" min="0.1" max="1.0" step="0.05" value="0.7" oninput="document.getElementById('sysThrVal').textContent=Math.round(this.value*100)+'%'" onchange="pushPatch({clip_system_audio_threshold:parseFloat(this.value)})" />
            <label>Klip Gecikmesi (Sonrasini yakala) <span id="clipDlyVal">10.0s</span></label>
            <input id="clipDly" type="range" min="0" max="20" step="0.5" value="10" oninput="document.getElementById('clipDlyVal').textContent=parseFloat(this.value).toFixed(1)+'s'" onchange="pushPatch({clip_delay_secs:parseFloat(this.value)})" />
            <label>Periyodik Klip (sn, 0=kapali) <span id="perVal">0 sn</span></label>
            <input id="clipPer" type="range" min="0" max="300" step="10" value="0" oninput="document.getElementById('perVal').textContent=this.value+' sn'" onchange="pushPatch({clip_periodic_secs:parseInt(this.value,10)})" />
          </div>
          <div class="card">
            <h2>OBS WebSocket &amp; Replay Buffer</h2>
            <p class="hint">OBS'e baglanip Replay Buffer kaydi alir, sahne degistirir ve yeni klipleri otomatik 9:16 Shorts yapar.</p>
            <label class="chk"><input id="chkObsEn" type="checkbox" onchange="pushPatch({obs_ws_enabled:this.checked})" /> Klipleri dogrudan OBS Replay Buffer ile kaydet</label>
            <div class="row">
              <div style="width:110px"><label>Port</label><input id="obsPort" type="number" value="4455" onchange="pushPatch({obs_ws_port:parseInt(this.value,10)||4455})" /></div>
              <div style="flex:1"><label>Sifre</label><input id="obsPass" type="password" placeholder="opsiyonel" onchange="pushPatch({obs_ws_password:this.value})" /></div>
            </div>
            <div class="row" style="margin-top:10px">
              <button class="btn primary" onclick="apiAction({action:'obs_save_replay'})">Replay Kaydet</button>
              <button class="btn" onclick="apiAction({action:'obs_start_replay'})">Replay Baslat</button>
            </div>
            <label>Sahne Adi</label>
            <div class="row">
              <input id="obsScene" type="text" placeholder="Oyun / Sohbet" style="flex:1" onchange="pushPatch({obs_scene_name:this.value})" />
              <button class="btn primary" onclick="apiAction({action:'obs_set_scene',scene:document.getElementById('obsScene').value})">Gecis Yap</button>
            </div>
            <label class="chk"><input id="chkObsShorts" type="checkbox" onchange="pushPatch({obs_auto_shorts:this.checked})" /> Yeni OBS kliplerini otomatik 9:16 yap</label>
            <label>OBS Replay Klasoru</label>
            <input id="obsWatchDir" type="text" placeholder="D:\Videos" onchange="pushPatch({obs_watch_dir:this.value})" />
          </div>
          <div class="card">
            <div class="row" style="justify-content:space-between;margin-bottom:6px">
              <h2 style="margin:0">Son Kaydedilen Klipler</h2>
              <span class="pill" id="clipListCount">0 klip</span>
            </div>
            <p class="hint-top">Bu oturumda kaydedilen son klipleri goruntule veya sil.</p>
            <div id="clipListBox" style="display:flex;flex-direction:column;gap:6px;max-height:220px;overflow-y:auto"></div>
          </div>
        </div>
      </div>
    </section>

    <!-- PAGE 3: OVERLAY STUDIO -->
    <section id="tab-studio" class="page">
      <div class="grid2">
        <div class="card">
          <div class="row" style="justify-content:space-between;margin-bottom:4px">
            <h2 style="margin:0">Overlay Ayarlari</h2>
            <span class="pill" id="ovStatusPill">Genel</span>
          </div>
          <p class="hint">Her overlay icin bagimsiz gorunum, konum, renk ve kendine ozel davranis ayarlari.</p>
          <label>Duzenlenen Overlay</label>
          <select id="editTarget" onchange="onSelectEditTarget()">
            <option value="all">Tumu (Genel Varsayilan)</option>
            <option value="tts">Canli TTS (/tts)</option>
            <option value="chat">Chat Overlay (/chat)</option>
            <option value="donation">Bagis Overlay (/donation)</option>
            <option value="alert">Stream Alerts (/alert)</option>
            <option value="alert-banner">Alert Banner (/alert-banner)</option>
            <option value="chat-highlight">Chat Highlight (/chat-highlight)</option>
            <option value="poll">Anket (/poll)</option>
            <option value="goal">Hedef (/goal)</option>
            <option value="latest">Latest Follow/Sub (/latest)</option>
            <option value="feed">Event List (/feed)</option>
            <option value="ticker">Event Ticker (/ticker)</option>
            <option value="counter">Sayaclar (/counter)</option>
            <option value="timer">Subathon / Sayac (/timer)</option>
            <option value="emote-wall">Emote Wall (/emote-wall)</option>
          </select>
          <div class="row" style="margin-top:8px">
            <button class="btn" style="flex:1" onclick="resetWidgetStyle()">Varsayilana Sifirla</button>
          </div>

          <h2 style="margin-top:14px">Gorunum &amp; Renk</h2>
          <label>Stil Sablonu</label>
          <select id="preset">
            <option value="clean">Clean</option><option value="glass">Glass</option><option value="bare">Bare (Arka Plansiz)</option><option value="block">Block</option><option value="pill">Pill</option>
          </select>
          <div class="row" style="gap:8px;margin-top:6px">
            <div style="flex:1"><label>Vurgu <span id="accentVal">#E07A4F</span></label><input id="accent" type="color" value="#E07A4F" /></div>
            <div style="flex:1"><label>Yazi</label><input id="text_color" type="color" value="#F2EFE9" /></div>
            <div style="flex:1"><label>Arka Plan</label><input id="bg_color" type="color" value="#171715" /></div>
          </div>
          <label>Arka Plan Opaklik <span id="opVal">92%</span></label>
          <input id="bg_opacity" type="range" min="0" max="1" step="0.05" value="0.92" />
          <label>Cerceve Kalinligi <span id="bwVal">1px</span></label>
          <input id="border_width" type="range" min="0" max="6" value="1" />
          <label>Arka Plan Bulanikligi (Blur) <span id="blurVal">14px</span></label>
          <input id="blur_px" type="range" min="0" max="24" value="14" />
          <label class="chk"><input id="shadow" type="checkbox" checked onchange="saveStyle()" /> Golge efekti</label>

          <h2 style="margin-top:14px">Yazi &amp; Boyut</h2>
          <label>Yazi Tipi</label>
          <select id="font">
            <option selected>Plus Jakarta Sans</option><option>Instrument Serif</option><option>JetBrains Mono</option><option>Inter</option><option>Montserrat</option><option>Poppins</option><option>Rubik</option><option>Orbitron</option><option>Bebas Neue</option><option>Press Start 2P</option>
          </select>
          <div class="row" style="gap:8px">
            <div style="flex:1"><label>Boyut <span id="fsVal">18px</span></label><input id="font_size" type="range" min="12" max="36" value="18" /></div>
            <div style="width:110px"><label>Kalinlik</label><select id="font_weight"><option value="400">Normal</option><option value="500" selected>Orta</option><option value="600">Yari</option><option value="700">Kalin</option><option value="800">Ekstra</option></select></div>
          </div>
          <label class="chk"><input id="uppercase" type="checkbox" onchange="saveStyle()" /> Tum metni BUYUK HARF yap</label>
          <label>Olcek (%) <span id="szVal">100%</span></label>
          <input id="size_pct" type="range" min="60" max="160" value="100" />
          <div class="row" style="gap:8px">
            <div style="flex:1"><label>Kose <span id="radVal">18px</span></label><input id="radius" type="range" min="0" max="28" value="18" /></div>
            <div style="flex:1"><label>Ic Bosluk <span id="padVal">18px</span></label><input id="padding_px" type="range" min="4" max="40" value="18" /></div>
          </div>
          <label>Genislik (0=oto) <span id="mwVal">Oto</span></label>
          <input id="max_width_px" type="range" min="0" max="1200" step="20" value="0" />

          <h2 style="margin-top:14px">Konum &amp; Animasyon</h2>
          <label>Konum (9'lu Izgara)</label>
          <select id="position">
            <option value="top-left">Sol Ust</option><option value="top-center">Orta Ust</option><option value="top-right">Sag Ust</option>
            <option value="center-left">Sol Orta</option><option value="center">Tam Orta</option><option value="center-right">Sag Orta</option>
            <option value="bottom-left" selected>Sol Alt</option><option value="bottom-center">Orta Alt</option><option value="bottom-right">Sag Alt</option>
          </select>
          <div class="row" style="gap:8px">
            <div style="flex:1"><label>Kaydirma X <span id="oxVal">0px</span></label><input id="offset_x" type="range" min="-250" max="250" step="5" value="0" /></div>
            <div style="flex:1"><label>Kaydirma Y <span id="oyVal">0px</span></label><input id="offset_y" type="range" min="-250" max="250" step="5" value="0" /></div>
          </div>
          <div class="row" style="gap:8px">
            <div style="flex:1"><label>Animasyon</label><select id="animation"><option value="on">Acik</option><option value="calm">Sakin</option><option value="off">Kapali</option></select></div>
            <div style="flex:1"><label>Yon</label><select id="anim_dir"><option value="up">Yukari</option><option value="down">Asagi</option><option value="left">Soldan</option><option value="right">Sagdan</option><option value="fade">Soluklasma</option></select></div>
          </div>

          <h2 style="margin-top:14px">Secili Overlay'e Ozel Ayarlar</h2>
          <div id="wgPanel">
            <div data-wg="tts">
              <label>TTS Baslik Etiketi</label>
              <input id="tts_title" type="text" value="CANLI TTS" onchange="saveStyle()" />
              <label class="chk"><input id="tts_show_header" type="checkbox" checked onchange="saveStyle()" /> Baslik etiketini goster</label>
              <label>Otomatik Gizleme (sn, 0=konusurken) <span id="ttsAhVal">0s</span></label>
              <input id="tts_auto_hide_secs" type="range" min="0" max="20" value="0" />
            </div>
            <div data-wg="chat">
              <label>Chat Baslik Etiketi</label>
              <input id="chat_title" type="text" value="SOHBET" onchange="saveStyle()" />
              <label class="chk"><input id="chat_show_header" type="checkbox" checked onchange="saveStyle()" /> Baslik etiketini goster</label>
              <label>Mesaj Suresi (sn, 0=hep) <span id="chatHideVal">25s</span></label>
              <input id="chat_hide_secs" type="range" min="0" max="120" step="5" value="25" />
              <label>Maks Mesaj <span id="chatMaxVal">12</span></label>
              <input id="chat_max_msgs" type="range" min="1" max="30" value="12" />
              <label class="chk"><input id="chat_show_time" type="checkbox" onchange="saveStyle()" /> Saat goster (SS:DD)</label>
            </div>
            <div data-wg="donation">
              <label>Bagis Baslik Etiketi</label>
              <input id="donation_title" type="text" value="BAGIS" onchange="saveStyle()" />
              <label>Gosterim Suresi (sn) <span id="durVal">5s</span></label>
              <input id="alert_duration_secs" type="range" min="2" max="15" value="5" />
              <label class="chk"><input id="donation_show_amount" type="checkbox" checked onchange="saveStyle()" /> Tutari goster</label>
              <label class="chk"><input id="donation_show_message" type="checkbox" checked onchange="saveStyle()" /> Mesaji goster</label>
              <label class="chk"><input id="show_popup" type="checkbox" checked onchange="saveStyle()" /> Sag ustte mini rozet goster</label>
            </div>
            <div data-wg="alert">
              <label class="chk"><input id="alert_show_label" type="checkbox" checked onchange="saveStyle()" /> Bildirim etiketini goster</label>
            </div>
            <div data-wg="alert-banner">
              <label class="chk"><input id="banner_full_width" type="checkbox" onchange="saveStyle()" /> Tam genislik serit</label>
              <label class="chk"><input id="banner_show_pill" type="checkbox" checked onchange="saveStyle()" /> Etiket rozetini goster</label>
            </div>
            <div data-wg="chat-highlight">
              <label>Rozet Metni</label>
              <input id="highlight_badge_text" type="text" value="ONE CIKAN MESAJ" onchange="saveStyle()" />
              <label class="chk"><input id="highlight_show_user" type="checkbox" checked onchange="saveStyle()" /> Kullanici adini goster</label>
              <label>Oto Gizle (sn, 0=manuel) <span id="hlAhVal">0s</span></label>
              <input id="highlight_auto_hide_secs" type="range" min="0" max="60" step="5" value="0" />
            </div>
            <div data-wg="poll">
              <label>Anket Baslik Etiketi</label>
              <input id="poll_title" type="text" value="CANLI ANKET" onchange="saveStyle()" />
              <label class="chk"><input id="poll_show_votes" type="checkbox" checked onchange="saveStyle()" /> Oy sayisini goster</label>
              <label class="chk"><input id="poll_show_timer" type="checkbox" checked onchange="saveStyle()" /> Geri sayimi goster</label>
            </div>
            <div data-wg="goal">
              <label class="chk"><input id="goal_show_title" type="checkbox" checked onchange="saveStyle()" /> Hedef basligini goster</label>
              <label class="chk"><input id="goal_show_percent" type="checkbox" checked onchange="saveStyle()" /> Yuzde goster (%)</label>
              <label class="chk"><input id="goal_auto_raise" type="checkbox" onchange="saveStyle()" /> Dolunca hedefi otomatik yukselt</label>
              <label>Cubuk Kalinligi <span id="gbhVal">8px</span></label>
              <input id="goal_bar_height" type="range" min="4" max="24" value="8" />
            </div>
            <div data-wg="latest">
              <label>Baslik Etiketi</label>
              <input id="latest_title" type="text" value="SON ETKILESIMLER" onchange="saveStyle()" />
              <label>Duzen</label>
              <select id="latest_layout" onchange="saveStyle()"><option value="stack">Alt Alta</option><option value="row">Yan Yana</option></select>
              <label class="chk"><input id="latest_show_follower" type="checkbox" checked onchange="saveStyle()" /> Son takipciyi goster</label>
              <label class="chk"><input id="latest_show_sub" type="checkbox" checked onchange="saveStyle()" /> Son aboneyi goster</label>
              <label class="chk"><input id="latest_show_gifter" type="checkbox" checked onchange="saveStyle()" /> Son hediyeyi goster</label>
            </div>
            <div data-wg="feed">
              <label>Baslik Etiketi</label>
              <input id="feed_title" type="text" value="SON OLAYLAR" onchange="saveStyle()" />
              <label class="chk"><input id="feed_show_header" type="checkbox" checked onchange="saveStyle()" /> Basligi goster</label>
              <label>Maks Olay Sayisi <span id="fmaxVal">8</span></label>
              <input id="feed_max_items" type="range" min="2" max="15" value="8" />
            </div>
            <div data-wg="ticker">
              <label>Kayma Hizi (sn) <span id="tksVal">24s</span></label>
              <input id="ticker_speed_secs" type="range" min="8" max="60" value="24" />
              <label>Ayirici Karakter</label>
              <select id="ticker_separator" onchange="saveStyle()"><option value="•">•</option><option value="|">|</option><option value="—">—</option><option value="/">/</option></select>
            </div>
            <div data-wg="counter">
              <label>Baslik Etiketi</label>
              <input id="counter_title" type="text" value="SAYACLAR" onchange="saveStyle()" />
              <label class="chk"><input id="counter_show_viewers" type="checkbox" checked onchange="saveStyle()" /> Izleyici</label>
              <label class="chk"><input id="counter_show_followers" type="checkbox" checked onchange="saveStyle()" /> Takipci</label>
              <label class="chk"><input id="counter_show_subs" type="checkbox" checked onchange="saveStyle()" /> Abone</label>
              <label class="chk"><input id="counter_show_deaths" type="checkbox" checked onchange="saveStyle()" /> Olum</label>
              <label class="chk"><input id="counter_show_wl" type="checkbox" checked onchange="saveStyle()" /> W/L (Win/Loss)</label>
            </div>
            <div data-wg="timer">
              <label class="chk"><input id="timer_show_label" type="checkbox" checked onchange="saveStyle()" /> Basligi goster</label>
              <label class="chk"><input id="timer_show_badge" type="checkbox" checked onchange="saveStyle()" /> Durum rozetini goster</label>
              <label>Sayac Boyutu Carpani <span id="tfsVal">1.0x</span></label>
              <input id="timer_font_scale" type="range" min="0.6" max="2.2" step="0.1" value="1.0" />
            </div>
            <div data-wg="emote-wall">
              <label>Emote Boyutu <span id="emsVal">40px</span></label>
              <input id="emote_size_px" type="range" min="20" max="96" value="40" />
              <label>Yukselme Suresi (sn) <span id="emspdVal">3.6s</span></label>
              <input id="emote_speed_secs" type="range" min="1.5" max="8.0" step="0.2" value="3.6" />
              <label>Ayni Anda Maks Emote <span id="emmaxVal">18</span></label>
              <input id="emote_max_count" type="range" min="5" max="40" value="18" />
            </div>
          </div>

          <div style="margin-top:12px"><button class="btn primary" style="width:100%" onclick="saveStyle()">Secili Overlay'e Uygula</button></div>
        </div>
        <div style="display:flex;flex-direction:column;gap:12px">
          <div class="card">
            <div class="row" style="justify-content:space-between;margin-bottom:8px">
              <h2 style="margin:0">Canli Onizleme (1920x1080)</h2>
              <select id="previewRoute" style="width:210px" onchange="document.getElementById('pv').src=this.value">
                <option value="/">Tumu (Birlesik)</option><option value="/tts">TTS</option><option value="/alert">Alerts</option><option value="/alert-banner">Alert Banner</option><option value="/chat-highlight">Chat Highlight</option><option value="/donation">Bagis Overlay</option><option value="/poll">Anket</option>
                <option value="/goal">Hedef</option><option value="/chat">Chat Overlay</option><option value="/latest">Latest Follow/Sub</option>
                <option value="/feed">Event List</option><option value="/ticker">Event Ticker</option><option value="/counter">Sayaclar (W/L & Olum)</option>
                <option value="/timer">Subathon / Sayac</option><option value="/emote-wall">Emote Wall</option>
              </select>
            </div>
            <div class="preview"><iframe id="pv" src="/"></iframe></div>
            <div class="row" style="margin-top:10px">
              <button class="btn" onclick="fireTest('tts')">Test TTS</button>
              <button class="btn" onclick="fireTest('follow')">Test Follow</button>
              <button class="btn" onclick="fireTest('sub')">Test Sub</button>
              <button class="btn" onclick="fireTest('clip')">Test Klip</button>
              <button class="btn" onclick="fireTest('donation')">Test Bagis</button>
              <button class="btn" onclick="fireTest('chat')">Test Chat</button>
              <button class="btn" onclick="fireTest('highlight')">Test Highlight</button>
              <button class="btn" onclick="fireTest('emote')">Test Emote</button>
              <button class="btn" onclick="fireTest('death')">+Olum</button>
              <button class="btn" onclick="fireTest('win')">+Win</button>
              <button class="btn" onclick="fireTest('loss')">+Loss</button>
            </div>
          </div>
          <div class="widgets" id="widgetGrid"></div>
        </div>
      </div>
    </section>

    <!-- PAGE 4: YAYIN, BOT & SISTEM -->
    <section id="tab-mod" class="page">
      <div class="gridEq">
        <div class="card">
          <h2>Hizli Yayin Yonetimi (Kick API)</h2>
          <p class="hint">Kick OAuth bagliyken yayin oyununu/basligini degistirir, ban/timeout atar veya sohbete mesaj gonderir.</p>
          <label>Oyun / Kategori Degistir</label>
          <div class="row">
            <input id="modGame" type="text" placeholder="Minecraft" style="flex:1" />
            <button class="btn primary" onclick="botCmd('/oyun ' + document.getElementById('modGame').value)">Degistir</button>
          </div>
          <label>Yayin Basligi Degistir</label>
          <div class="row">
            <input id="modTitle" type="text" placeholder="Minecraft oynuyoruz!" style="flex:1" />
            <button class="btn primary" onclick="botCmd('/baslik ' + document.getElementById('modTitle').value)">Guncelle</button>
          </div>
          <label style="margin-top:12px">Moderasyon</label>
          <input id="modUser" type="text" placeholder="kullaniciadi" />
          <div class="row" style="margin-top:8px">
            <button class="btn danger" onclick="botCmd('/ban ' + document.getElementById('modUser').value)">Kalici Ban</button>
            <button class="btn" onclick="botCmd('/timeout ' + document.getElementById('modUser').value + ' 5')">TO 5dk</button>
            <button class="btn" onclick="botCmd('/unban ' + document.getElementById('modUser').value)">Ban Kaldir</button>
          </div>
          <label style="margin-top:12px">Kick Chat'e Mesaj Gonder</label>
          <div class="row">
            <input id="modChat" type="text" placeholder="Selam chat!" style="flex:1" />
            <button class="btn primary" onclick="botCmd(document.getElementById('modChat').value);document.getElementById('modChat').value=''">Gonder</button>
          </div>
          <div id="modStatus" class="status" style="margin-top:8px"></div>
        </div>
        <div class="card">
          <h2>Hedef Cubugu &amp; Subathon Sayaci</h2>
          <p class="hint">/goal ve /timer overlay'lerini gunceller; takipci sayisini Kick kanalindan tek tikla ceker.</p>
          <label>Hedef Basligi</label>
          <input id="goalTitle" type="text" value="TAKIPCI HEDEFI" onchange="pushPatch({goal_title:this.value})" />
          <div class="row" style="margin-top:8px">
            <input id="goalCur" type="number" value="0" style="width:90px" />
            <input id="goalTgt" type="number" value="100" style="width:90px" />
            <button class="btn primary" onclick="pushGoal(true)">Guncelle</button>
            <button class="btn" onclick="pushGoal(false)">Gizle</button>
            <button class="btn" onclick="apiAction({action:'fetch_followers'})">Kanaldan Cek</button>
          </div>
          <div class="row" style="margin-top:12px">
            <button class="btn primary" onclick="timerCmd({running:true})">Sayac Baslat</button>
            <button class="btn" onclick="timerCmd({running:false})">Duraklat</button>
            <button class="btn" onclick="timerCmd({add_secs:300})">+5 dk</button>
            <button class="btn danger" onclick="timerCmd({remaining_secs:3600,running:false})">Sifirla</button>
          </div>
          <label style="margin-top:12px">Hizli Sayac Kontrolleri (/counter &amp; /goal)</label>
          <div class="row">
            <button class="btn" onclick="fireTest('death')">+1 Olum</button>
            <button class="btn" onclick="fireTest('win')">+1 Win</button>
            <button class="btn" onclick="fireTest('loss')">+1 Loss</button>
            <button class="btn danger" onclick="fireTest('counter_reset')">Sayac Sifirla</button>
            <button class="btn" onclick="stepGoal(1)">Goal +1</button>
            <button class="btn" onclick="stepGoal(-1)">Goal -1</button>
          </div>
          <label style="margin-top:12px">Ekrana Mesaj Yansit (/chat-highlight veya !show)</label>
          <div class="row">
            <input id="hlInput" type="text" placeholder="One cikarilacak mesaj..." style="flex:1" />
            <button class="btn primary" onclick="sendHighlight(true)">Yansit</button>
            <button class="btn" onclick="sendHighlight(false)">Gizle</button>
          </div>
          <h2 style="margin-top:16px">Buyume &amp; Soundboard</h2>
          <p class="hint">Hype algilama, !zar/!anket mini oyunlari ve chat uzerinden !ses calmak icin soundboard klasoru ayarlari.</p>
          <label class="chk"><input id="chkHype" type="checkbox" onchange="pushPatch({hype_enabled:this.checked})" /> Hype dedektoru</label>
          <label class="chk"><input id="chkGames" type="checkbox" onchange="pushPatch({minigames_enabled:this.checked})" /> Mini oyunlar (!zar, !anket)</label>
          <label class="chk"><input id="chkSbChat" type="checkbox" onchange="pushPatch({soundboard_chat_enabled:this.checked})" /> Soundboard chat tetikleme (!ses)</label>
          <label>Soundboard Klasoru</label>
          <input id="sbDir" type="text" placeholder="D:\Sesler" onchange="pushPatch({soundboard_dir:this.value})" />
          <label>Soundboard Ses <span id="sbVolVal">85%</span></label>
          <input id="sbVol" type="range" min="0" max="1" step="0.05" value="0.85" oninput="document.getElementById('sbVolVal').textContent=Math.round(this.value*100)+'%'" onchange="pushPatch({soundboard_volume:parseFloat(this.value)})" />
        </div>
        <div class="card">
          <div class="row" style="justify-content:space-between;margin-bottom:8px">
            <h2 style="margin:0">Webhook &amp; TTS API (Coklu Sablon)</h2>
            <span class="pill">Aktif</span>
          </div>
          <p class="hint-top">Dis uygulamadan herhangi bir JSON POST et; sistem event ve alanlara uyan en ozel sablonu otomatik secip okur.</p>
          <label>Endpoints</label>
          <input type="text" readonly value="POST http://127.0.0.1:8790/api/webhook  (alias: /api/tts, /api/donation)" />
          <label>Test JSON (istedigin alanlari ekleyebilirsin)</label>
          <textarea id="donJsonBox" rows="5" style="font-family:var(--font-mono);font-size:12px">{
  "event": "donation",
  "sender": "Muhammet Emin B",
  "amount": "1 PLN",
  "message": "Yayin harika!"
}</textarea>
          <div class="row" style="margin-top:8px">
            <button class="btn primary" onclick="navigator.clipboard.writeText(document.getElementById('donJsonBox').value);document.getElementById('revStatus').textContent='JSON kopyalandi.'">JSON Kopyala</button>
            <button class="btn" onclick="testWebhook()">Test Gonder</button>
          </div>
          <div id="revStatus" class="status" style="margin-top:6px"></div>

          <h2 style="margin-top:16px">Kayitli TTS Sablonlari</h2>
          <div id="whTplList" style="display:flex;flex-direction:column;gap:8px;margin-bottom:12px"></div>

          <h2>+ Yeni Sablon Ekle</h2>
          <div class="row">
            <div style="flex:1"><label>Ad</label><input id="whName" type="text" placeholder="Raid Bildirimi" /></div>
            <div style="width:120px"><label>Event (* = hepsi)</label><input id="whEvent" type="text" value="*" placeholder="donation" /></div>
          </div>
          <label>Zorunlu Alanlar (virgulle, ornek: sender, amount)</label>
          <input id="whReq" type="text" placeholder="sender, viewers" />
          <label>TTS Sablonu (herhangi bir {alan} kullanabilirsin)</label>
          <input id="whTpl" type="text" placeholder="{sender}, {viewers} kisiyle baskin yapti!" />
          <div class="row">
            <div style="flex:1"><label>Ses Dosyasi (opsiyonel)</label><input id="whSfx" type="text" placeholder="!ses veya C:\ses.mp3" /></div>
            <div style="width:110px"><label>Gecikme (sn)</label><input id="whDly" type="number" step="0.5" min="0" max="15" value="0" /></div>
          </div>
          <label class="chk"><input id="whOv" type="checkbox" checked /> Overlay'de goster (/donation veya /alert)</label>
          <button class="btn primary" style="width:100%;margin-top:6px" onclick="addWebhookTpl()">Sablon Ekle</button>
          <div class="row" style="justify-content:space-between;margin-top:14px">
            <h2 style="margin:0">Son Webhook Kayitlari</h2>
            <button class="btn" style="padding:3px 9px;font-size:10.5px" onclick="loadWebhookLog()">Yenile</button>
          </div>
          <div id="whLogBox" style="display:flex;flex-direction:column;gap:6px;margin-top:6px;max-height:160px;overflow-y:auto"></div>
        </div>
        <div class="card">
          <div class="row" style="justify-content:space-between;margin-bottom:8px">
            <h2 style="margin:0">Takip &amp; Abone Bildirimleri (SFX + TTS)</h2>
            <span class="pill">Aktif</span>
          </div>
          <p class="hint-top">Yeni takip veya abonelik geldiginde calacak ses efekti ve okunacak TTS sablonunu ayarla ({text} = olay metni).</p>
          <label>Takip TTS Sablonu</label>
          <input id="folTpl" type="text" value="Takip için teşekkürler! {text}" onchange="saveAlertCfg()" />
          <label>Takip Ses Dosyasi (!soundboard)</label>
          <input id="folSfx" type="text" placeholder="ornek: !takip" onchange="saveAlertCfg()" />
          <label>Takip Ses -> TTS Gecikmesi <span id="folDlyVal">1.5s</span></label>
          <input id="folDly" type="range" min="0" max="10" step="0.5" value="1.5" oninput="document.getElementById('folDlyVal').textContent=parseFloat(this.value).toFixed(1)+'s'" onchange="saveAlertCfg()" />
          <label style="margin-top:12px">Abone TTS Sablonu</label>
          <input id="subTpl" type="text" value="Abonelik için çok teşekkürler! {text}" onchange="saveAlertCfg()" />
          <label>Abone Ses Dosyasi (!soundboard)</label>
          <input id="subSfx" type="text" placeholder="ornek: !abone" onchange="saveAlertCfg()" />
          <label>Abone Ses -> TTS Gecikmesi <span id="subDlyVal">1.5s</span></label>
          <input id="subDly" type="range" min="0" max="10" step="0.5" value="1.5" oninput="document.getElementById('subDlyVal').textContent=parseFloat(this.value).toFixed(1)+'s'" onchange="saveAlertCfg()" />
          <div class="row" style="margin-top:10px">
            <button class="btn" onclick="fireTest('follow')">Test Takip</button>
            <button class="btn" onclick="fireTest('sub')">Test Abone</button>
          </div>
        </div>
        <div class="card">
          <div class="row" style="justify-content:space-between;margin-bottom:8px">
            <h2 style="margin:0">Kick OAuth &amp; Bot Ayarlari</h2>
            <span class="pill" id="oauthCardBadge">Yukleniyor...</span>
          </div>
          <p class="hint-top">Moderasyon, baslik/oyun guncelleme ve chate otomatik yanit icin Kick Developer hesabinla giris yap.</p>
          <div class="row" style="margin-bottom:10px">
            <button class="btn primary" onclick="apiAction({action:'oauth_login'})">Kick ile Giris Yap</button>
            <button class="btn" onclick="apiAction({action:'refresh_token'})">Token Yenile</button>
          </div>
          <label>Broadcaster ID</label>
          <input id="botBid" type="text" placeholder="31973038" onchange="pushPatch({chat_bot_broadcaster_id:this.value})" />
          <label>Client ID</label>
          <input id="botCid" type="text" placeholder="Kick Developer Client ID" onchange="pushPatch({chat_bot_client_id:this.value})" />
          <label>Client Secret</label>
          <input id="botCsec" type="password" placeholder="Degistirmek icin yeni secret gir" onchange="pushPatch({chat_bot_client_secret:this.value})" />
          <label class="chk"><input id="chkBotEn" type="checkbox" onchange="pushPatch({chat_bot_enabled:this.checked})" /> Chat yanit botu aktif</label>
          <label class="chk"><input id="chkBotClip" type="checkbox" onchange="pushPatch({chat_bot_reply_clips:this.checked})" /> Klip alinca chate yaz</label>
          <label class="chk"><input id="chkBotPoll" type="checkbox" onchange="pushPatch({chat_bot_reply_polls:this.checked})" /> Anket acinca chate yaz</label>
          <h2 style="margin-top:16px">Sistem</h2>
          <p class="hint">Programin sistem tepsisinde sessiz calismasini ve Windows acilisinda otomatik baslamasini yonet.</p>
          <label class="chk"><input id="chkTray" type="checkbox" onchange="pushPatch({minimize_to_tray:this.checked})" /> Sistem tepsisinde calis</label>
          <label class="chk"><input id="chkAutostart" type="checkbox" onchange="apiAction({action:'set_autostart',muted:this.checked})" /> Windows acilisinda otomatik baslat</label>
        </div>
      </div>
    </section>
  </main>
<script>
  function applyTheme(t) {
    document.documentElement.setAttribute("data-theme", t);
    localStorage.setItem("kh_theme", t);
    const b = document.getElementById("themeToggle");
    if (b) b.textContent = t === "dark" ? "Acik" : "Koyu";
  }
  function toggleTheme() {
    const cur = document.documentElement.getAttribute("data-theme") || "dark";
    applyTheme(cur === "dark" ? "light" : "dark");
  }
  applyTheme(localStorage.getItem("kh_theme") || "dark");

  function showTab(name, btn) {
    document.querySelectorAll(".page").forEach((p) => p.classList.remove("active"));
    document.querySelectorAll("nav button").forEach((b) => b.classList.remove("active"));
    document.getElementById("tab-" + name).classList.add("active");
    if (btn) btn.classList.add("active");
  }

  let muted = false;
  function apiAction(payload) {
    return fetch("/api/action", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
  }
  function pushPatch(settings) {
    return apiAction({ action: "update_settings", settings });
  }
  function doConnect() {
    const ch = document.getElementById("chSlug").value.trim();
    const rm = parseInt(document.getElementById("chRoom").value.trim(), 10);
    apiAction({ action: "connect", channel: ch, chatroom_id: isNaN(rm) ? null : rm });
  }
  function doSpeak() {
    const t = document.getElementById("speakBox").value.trim();
    if (t) { apiAction({ action: "speak", text: t }); document.getElementById("speakBox").value = ""; }
  }
  function toggleMute() {
    muted = !muted;
    document.getElementById("muteBtn").textContent = muted ? "TTS Ac" : "TTS Sustur";
    apiAction({ action: "mute", muted });
  }
  function syncTts() {
    const vol = parseFloat(document.getElementById("ttsVol").value);
    const spd = parseFloat(document.getElementById("ttsSpd").value);
    const dly = parseFloat(document.getElementById("ttsDly").value);
    document.getElementById("volVal").textContent = Math.round(vol * 100) + "%";
    document.getElementById("spdVal").textContent = spd.toFixed(2) + "x";
    document.getElementById("dlyVal").textContent = dly.toFixed(1) + "s";
    apiAction({
      action: "set_tts",
      tts_volume: vol,
      speed: spd,
      delay_seconds: dly,
      read_username: document.getElementById("chkUser").checked,
      greeter_enabled: document.getElementById("chkGreet").checked,
      ducking_enabled: document.getElementById("chkDuck").checked,
    });
  }
  function syncPerms() {
    pushPatch({
      tts_perms: {
        broadcaster: document.getElementById("pBroad").checked,
        moderator: document.getElementById("pMod").checked,
        vip: document.getElementById("pVip").checked,
        subscriber: document.getElementById("pSub").checked,
        follower: document.getElementById("pFol").checked,
        everyone: document.getElementById("pAll").checked,
      },
    });
  }
  function botCmd(cmd) {
    if (!cmd.trim()) return;
    apiAction({ action: "bot_action", text: cmd.trim() });
    document.getElementById("modStatus").textContent = "Gonderildi: " + cmd.trim();
  }
  function syncCostream() {
    const enabled = document.getElementById("chkCostream").checked;
    const prefix = document.getElementById("chkCostreamPrefix").checked;
    const channels = document.getElementById("costreamChannels").value.trim();
    apiAction({
      action: "costream_sync",
      settings: { costream_enabled: enabled, costream_prefix: prefix, costream_channels: channels },
    });
    document.getElementById("costreamStatus").textContent = enabled ? "Baglaniyor: " + (channels || "-") : "Ortak yayin kapatildi";
  }
  let whTemplates = [];
  function renderWhTemplates() {
    const box = document.getElementById("whTplList");
    if (!box) return;
    if (!whTemplates.length) {
      box.innerHTML = `<div class="hint-top">Henuz sablon yok.</div>`;
      return;
    }
    box.innerHTML = whTemplates.map((t, i) =>
      `<div class="fmsg" style="display:flex;justify-content:space-between;gap:8px;align-items:flex-start">
        <div style="min-width:0;flex:1">
          <div><b>${t.name}</b> <span class="pill" style="font-size:9.5px">${t.event || "*"}</span></div>
          <div style="font-size:11px;color:var(--text-muted);font-family:var(--font-mono);margin-top:2px">Alanlar: ${t.required_fields || "-"}</div>
          <div style="font-size:12px;margin-top:3px">${t.template}</div>
          ${t.sfx_file ? `<div style="font-size:11px;color:var(--accent);margin-top:2px">SFX: ${t.sfx_file} (${t.sfx_delay_secs || 0}s)</div>` : ""}
        </div>
        <button class="btn danger" style="padding:4px 9px" onclick="removeWebhookTpl(${i})">Sil</button>
      </div>`
    ).join("");
  }
  function addWebhookTpl() {
    const name = document.getElementById("whName").value.trim();
    const tpl = document.getElementById("whTpl").value.trim();
    if (!name || !tpl) {
      document.getElementById("revStatus").textContent = "Ad ve TTS sablonu zorunlu.";
      return;
    }
    whTemplates.push({
      name,
      event: document.getElementById("whEvent").value.trim() || "*",
      required_fields: document.getElementById("whReq").value.trim(),
      template: tpl,
      sfx_file: document.getElementById("whSfx").value.trim(),
      sfx_delay_secs: parseFloat(document.getElementById("whDly").value) || 0,
      show_overlay: document.getElementById("whOv").checked,
    });
    document.getElementById("whName").value = "";
    document.getElementById("whReq").value = "";
    document.getElementById("whTpl").value = "";
    document.getElementById("whSfx").value = "";
    renderWhTemplates();
    pushPatch({ webhook_templates: whTemplates });
    document.getElementById("revStatus").textContent = "Sablon kaydedildi.";
  }
  function removeWebhookTpl(idx) {
    whTemplates.splice(idx, 1);
    renderWhTemplates();
    pushPatch({ webhook_templates: whTemplates });
  }
  function loadWebhookLog() {
    fetch("/api/webhook-log").then((r) => r.json()).then((rows) => {
      const box = document.getElementById("whLogBox");
      if (!box) return;
      if (!rows.length) { box.innerHTML = `<div class="hint-top">Henuz istek gelmedi.</div>`; return; }
      box.innerHTML = rows.slice(0, 10).map((r) =>
        `<div class="fmsg" style="font-size:11px;font-family:var(--font-mono);padding:6px 10px"><b>${r.time || ""}</b> ${r.path || ""} -> ${r.event || "*"}</div>`
      ).join("");
    }).catch(() => {});
  }
  function testWebhook() {
    fetch("/api/webhook", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: document.getElementById("donJsonBox").value,
    }).then(() => setTimeout(loadWebhookLog, 250));
    document.getElementById("revStatus").textContent = "Webhook gonderildi.";
  }
  loadWebhookLog();
  function saveAlertCfg() {
    pushPatch({
      follow_alert: {
        sfx_file: document.getElementById("folSfx").value.trim(),
        tts_template: document.getElementById("folTpl").value,
        play_mode: "once",
        delay_secs: parseFloat(document.getElementById("folDly").value) || 0,
      },
      sub_alert: {
        sfx_file: document.getElementById("subSfx").value.trim(),
        tts_template: document.getElementById("subTpl").value,
        play_mode: "once",
        delay_secs: parseFloat(document.getElementById("subDly").value) || 0,
      },
    });
  }

  let hydrated = false;
  function pollApp() {
    fetch("/api/app").then((r) => r.json()).then((a) => {
      const ex = a.extra || {};
      // Always refresh live telemetry
      document.getElementById("navOauth").textContent = a.has_oauth ? "OAuth: Bagli" : "OAuth: Giris Yok";
      const ob = document.getElementById("oauthCardBadge");
      if (ob) ob.textContent = a.has_oauth ? "Bagli" : "Giris Yok";
      if (ex.has_client_secret) document.getElementById("botCsec").placeholder = "Kayitli (gizli)";
      document.getElementById("navLive").textContent = ex.stream_is_live ? "Yayin: CANLI" : "Yayin: Kapali";
      document.getElementById("navBuf").textContent = ex.clip_buffering ? "Buffer: KAYITTA" : "Buffer: Kapali";
      const cb = document.getElementById("costreamBadge");
      if (cb) {
        const cnt = (ex.costream_channels || "").split(/[,;\n]/).map((s) => s.trim()).filter(Boolean).length;
        cb.textContent = ex.costream_enabled && cnt > 0 ? `Aktif (${cnt})` : "Kapali";
      }
      document.getElementById("liveBadge").textContent = a.chatroom_id ? `#${a.chatroom_id}` : "Bekliyor";
      document.getElementById("clipRam").textContent = (ex.clip_ram_mb || 0).toFixed(1) + " MB";
      document.getElementById("clipFrames").textContent = String(ex.clip_frames || 0);
      document.getElementById("clipBufState").textContent = ex.clip_buffering ? "KAYITTA" : "KAPALI";
      const pk = Math.min(100, Math.round((ex.clip_mic_peak || 0) * 100));
      document.getElementById("clipPeakTxt").textContent = pk + "%";
      document.getElementById("clipPeakBar").style.width = pk + "%";
      if (ex.clip_status) document.getElementById("clipStatus").textContent = ex.clip_status;
      if (Array.isArray(ex.clips)) renderClips(ex.clips);

      if (hydrated || !a.extra || Object.keys(ex).length === 0) return;
      hydrated = true;
      if (a.channel) document.getElementById("chSlug").value = a.channel;
      if (a.chatroom_id) document.getElementById("chRoom").value = String(a.chatroom_id);
      if (typeof a.tts_volume === "number") { document.getElementById("ttsVol").value = a.tts_volume; document.getElementById("volVal").textContent = Math.round(a.tts_volume * 100) + "%"; }
      if (typeof a.speed === "number") { document.getElementById("ttsSpd").value = a.speed; document.getElementById("spdVal").textContent = a.speed.toFixed(2) + "x"; }
      if (typeof a.delay_seconds === "number") { document.getElementById("ttsDly").value = a.delay_seconds; document.getElementById("dlyVal").textContent = a.delay_seconds.toFixed(1) + "s"; }
      document.getElementById("chkUser").checked = !!a.read_username;
      document.getElementById("chkGreet").checked = !!a.greeter_enabled;
      document.getElementById("chkDuck").checked = !!a.ducking_enabled;
      muted = !!a.muted;
      document.getElementById("muteBtn").textContent = muted ? "TTS Ac" : "TTS Sustur";

      if (typeof ex.vip_speed_mult === "number") { document.getElementById("vipSpd").value = ex.vip_speed_mult; document.getElementById("vipVal").textContent = ex.vip_speed_mult.toFixed(2) + "x"; }
      if (typeof ex.ducking_level === "number") { document.getElementById("duckLvl").value = ex.ducking_level; document.getElementById("duckLvlVal").textContent = Math.round(ex.ducking_level * 100) + "%"; }
      document.getElementById("chkAlerts").checked = ex.alerts_enabled !== false;
      if (ex.tts_msg_template) document.getElementById("ttsMsgTpl").value = ex.tts_msg_template;
      document.getElementById("chkAudioOverlay").checked = !!ex.audio_overlay_only;
      if (Array.isArray(ex.webhook_templates)) {
        whTemplates = ex.webhook_templates;
        renderWhTemplates();
      }
      if (ex.follow_alert) {
        if (ex.follow_alert.tts_template) document.getElementById("folTpl").value = ex.follow_alert.tts_template;
        if (ex.follow_alert.sfx_file) document.getElementById("folSfx").value = ex.follow_alert.sfx_file;
        if (typeof ex.follow_alert.delay_secs === "number") {
          document.getElementById("folDly").value = ex.follow_alert.delay_secs;
          document.getElementById("folDlyVal").textContent = ex.follow_alert.delay_secs.toFixed(1) + "s";
        }
      }
      if (ex.sub_alert) {
        if (ex.sub_alert.tts_template) document.getElementById("subTpl").value = ex.sub_alert.tts_template;
        if (ex.sub_alert.sfx_file) document.getElementById("subSfx").value = ex.sub_alert.sfx_file;
        if (typeof ex.sub_alert.delay_secs === "number") {
          document.getElementById("subDly").value = ex.sub_alert.delay_secs;
          document.getElementById("subDlyVal").textContent = ex.sub_alert.delay_secs.toFixed(1) + "s";
        }
      }
      document.getElementById("chkCostream").checked = !!ex.costream_enabled;
      document.getElementById("chkCostreamPrefix").checked = ex.costream_prefix !== false;
      if (ex.costream_channels) document.getElementById("costreamChannels").value = ex.costream_channels;
      if (ex.tts_perms) {
        document.getElementById("pBroad").checked = !!ex.tts_perms.broadcaster;
        document.getElementById("pMod").checked = !!ex.tts_perms.moderator;
        document.getElementById("pVip").checked = !!ex.tts_perms.vip;
        document.getElementById("pSub").checked = !!ex.tts_perms.subscriber;
        document.getElementById("pFol").checked = !!ex.tts_perms.follower;
        document.getElementById("pAll").checked = !!ex.tts_perms.everyone;
      }
      if (ex.banned_words) document.getElementById("bannedWords").value = ex.banned_words;
      if (ex.blacklist_users) document.getElementById("blacklistUsers").value = ex.blacklist_users;

      if (ex.clip_output_dir) document.getElementById("clipDir").value = ex.clip_output_dir;
      if (ex.clip_hotkey_vk) document.getElementById("clipHotkey").value = String(ex.clip_hotkey_vk);
      if (ex.clip_buffer_seconds) { document.getElementById("clipBufSec").value = ex.clip_buffer_seconds; document.getElementById("bufSecVal").textContent = ex.clip_buffer_seconds + " sn"; }
      if (ex.clip_fps) { document.getElementById("clipFps").value = ex.clip_fps; document.getElementById("fpsVal").textContent = ex.clip_fps + " fps"; }
      if (ex.clip_scale_percent) { document.getElementById("clipScale").value = ex.clip_scale_percent; document.getElementById("scaleVal").textContent = ex.clip_scale_percent + "%"; }
      if (ex.clip_jpeg_quality) { document.getElementById("clipJpg").value = ex.clip_jpeg_quality; document.getElementById("jpgVal").textContent = ex.clip_jpeg_quality; }
      document.getElementById("chkAutoBuf").checked = !!ex.auto_buffer_on_live;
      document.getElementById("chkRecMic").checked = !!ex.clip_record_mic;
      document.getElementById("chkRecSys").checked = !!ex.clip_record_system;
      document.getElementById("chkChatClip").checked = !!ex.clip_on_chat_command;
      document.getElementById("chkSndClip").checked = !!ex.clip_sound_enabled;
      if (typeof ex.clip_sound_threshold === "number") { document.getElementById("clipSndThr").value = ex.clip_sound_threshold; document.getElementById("sndThrVal").textContent = ex.clip_sound_threshold.toFixed(2); }
      document.getElementById("chkLaughClip").checked = !!ex.clip_laughter_enabled;
      if (typeof ex.clip_laughter_threshold === "number") { document.getElementById("clipLaughThr").value = ex.clip_laughter_threshold; document.getElementById("laughThrVal").textContent = ex.clip_laughter_threshold.toFixed(2); }
      document.getElementById("chkSysClip").checked = !!ex.clip_system_audio_enabled;
      if (typeof ex.clip_system_audio_threshold === "number") { document.getElementById("clipSysThr").value = ex.clip_system_audio_threshold; document.getElementById("sysThrVal").textContent = Math.round(ex.clip_system_audio_threshold * 100) + "%"; }
      if (typeof ex.clip_delay_secs === "number") { document.getElementById("clipDly").value = ex.clip_delay_secs; document.getElementById("clipDlyVal").textContent = ex.clip_delay_secs.toFixed(1) + "s"; }
      if (typeof ex.clip_periodic_secs === "number") { document.getElementById("clipPer").value = ex.clip_periodic_secs; document.getElementById("perVal").textContent = ex.clip_periodic_secs + " sn"; }

      document.getElementById("chkObsEn").checked = !!ex.obs_ws_enabled;
      if (ex.obs_ws_port) document.getElementById("obsPort").value = ex.obs_ws_port;
      if (ex.obs_scene_name) document.getElementById("obsScene").value = ex.obs_scene_name;
      document.getElementById("chkObsShorts").checked = !!ex.obs_auto_shorts;
      if (ex.obs_watch_dir) document.getElementById("obsWatchDir").value = ex.obs_watch_dir;

      if (ex.goal_title) document.getElementById("goalTitle").value = ex.goal_title;
      if (typeof ex.goal_current === "number") document.getElementById("goalCur").value = ex.goal_current;
      if (typeof ex.goal_target === "number") document.getElementById("goalTgt").value = ex.goal_target;
      document.getElementById("chkHype").checked = !!ex.hype_enabled;
      document.getElementById("chkGames").checked = !!ex.minigames_enabled;
      document.getElementById("chkSbChat").checked = !!ex.soundboard_chat_enabled;
      if (ex.soundboard_dir) document.getElementById("sbDir").value = ex.soundboard_dir;
      if (typeof ex.soundboard_volume === "number") { document.getElementById("sbVol").value = ex.soundboard_volume; document.getElementById("sbVolVal").textContent = Math.round(ex.soundboard_volume * 100) + "%"; }

      if (ex.chat_bot_broadcaster_id) document.getElementById("botBid").value = ex.chat_bot_broadcaster_id;
      if (ex.chat_bot_client_id) document.getElementById("botCid").value = ex.chat_bot_client_id;
      document.getElementById("chkBotEn").checked = !!ex.chat_bot_enabled;
      document.getElementById("chkBotClip").checked = !!ex.chat_bot_reply_clips;
      document.getElementById("chkBotPoll").checked = !!ex.chat_bot_reply_polls;
      document.getElementById("chkTray").checked = !!ex.minimize_to_tray;
      document.getElementById("chkAutostart").checked = !!ex.windows_autostart;
    }).catch(() => {});
  }
  pollApp();
  setInterval(pollApp, 1000);

  // Live SSE feed for Dashboard
  function connectDash() {
    const es = new EventSource("/events");
    es.onmessage = (ev) => {
      try {
        const e = JSON.parse(ev.data);
        if (e.kind === "tts") document.getElementById("nowSpeaking").textContent = e.text;
        else if (e.kind === "idle") document.getElementById("nowSpeaking").textContent = "Sessiz — mesaj bekleniyor";
        else if (e.kind === "chat") {
          const feed = document.getElementById("chatFeed");
          const row = document.createElement("div");
          row.className = "fmsg";
          row.innerHTML = `<b>${e.user || "Izleyici"}</b>${e.text}`;
          feed.prepend(row);
          while (feed.children.length > 80) feed.lastChild.remove();
        }
      } catch {}
    };
    es.onerror = () => { es.close(); setTimeout(connectDash, 2000); };
  }
  connectDash();

  const WIDGETS = [
    ["Tumu (Birlesik)", "/", "1920x1080"],
    ["Canli TTS", "/tts", "500x200"],
    ["TTS & Ses (Goruntusuz)", "/audio", "100x100"],
    ["Stream Alerts", "/alert", "800x400"],
    ["Alert Banner", "/alert-banner", "1200x90"],
    ["Chat Highlight", "/chat-highlight", "800x300"],
    ["Bagis Overlay", "/donation", "520x240"],
    ["Canli Anket", "/poll", "500x300"],
    ["Hedef Cubugu", "/goal", "600x140"],
    ["Chat Overlay", "/chat", "450x600"],
    ["Latest Follow / Sub", "/latest", "420x140"],
    ["Event List", "/feed", "540x340"],
    ["Event Ticker", "/ticker", "1920x60"],
    ["Sayaclar (W/L & Olum)", "/counter", "460x100"],
    ["Countdown / Subathon", "/timer", "400x170"],
    ["Emote Wall", "/emote-wall", "1920x1080"],
  ];
  const base = location.origin;
  document.getElementById("widgetGrid").innerHTML = WIDGETS.map(([name, path, dim]) =>
    `<div class="wcard"><b>${name}</b><small>Onerilen: ${dim}</small><small>${base}${path}</small>
     <div class="row"><button class="btn primary" onclick="navigator.clipboard.writeText('${base}${path}')">Copy URL</button>
     <button class="btn" onclick="document.getElementById('pv').src='${path}';document.getElementById('previewRoute').value='${path}'">Onizle</button></div></div>`
  ).join("");

  let styleCache = { style: null, per_widget: {} };
  const setVal = (id, v) => { const el = document.getElementById(id); if (el && v !== undefined && v !== null) el.value = String(v); };
  const setChk = (id, v) => { const el = document.getElementById(id); if (el) el.checked = !!v; };
  const setTxt = (id, v) => { const el = document.getElementById(id); if (el) el.textContent = v; };
  const getVal = (id, d) => { const el = document.getElementById(id); return el ? el.value : d; };
  const getNum = (id, d) => { const n = parseFloat(getVal(id, String(d))); return isNaN(n) ? d : n; };
  const getInt = (id, d) => { const n = parseInt(getVal(id, String(d)), 10); return isNaN(n) ? d : n; };
  const getChk = (id, d) => { const el = document.getElementById(id); return el ? el.checked : d; };

  function updateWidgetPanelVisibility(target) {
    document.querySelectorAll("#wgPanel [data-wg]").forEach((el) => {
      const wg = el.getAttribute("data-wg");
      const show = target === "all" || wg === target || (target === "alert" && wg === "donation") || (target === "alert-banner" && wg === "donation");
      el.style.display = show ? "" : "none";
    });
    const pill = document.getElementById("ovStatusPill");
    if (pill) {
      if (target === "all") pill.textContent = "Genel";
      else if (styleCache.per_widget && styleCache.per_widget[target]) pill.textContent = "Ozel Ayar";
      else pill.textContent = "Varsayilan";
    }
  }
  function updateStyleLabels() {
    setTxt("accentVal", getVal("accent", "#E07A4F"));
    setTxt("opVal", Math.round(getNum("bg_opacity", 0.92) * 100) + "%");
    setTxt("bwVal", getInt("border_width", 1) + "px");
    setTxt("blurVal", getInt("blur_px", 14) + "px");
    setTxt("fsVal", getInt("font_size", 18) + "px");
    setTxt("szVal", getInt("size_pct", 100) + "%");
    setTxt("radVal", getInt("radius", 18) + "px");
    setTxt("padVal", getInt("padding_px", 18) + "px");
    const mw = getInt("max_width_px", 0);
    setTxt("mwVal", mw > 0 ? mw + "px" : "Oto");
    setTxt("oxVal", getInt("offset_x", 0) + "px");
    setTxt("oyVal", getInt("offset_y", 0) + "px");
    setTxt("durVal", getInt("alert_duration_secs", 5) + "s");
    setTxt("ttsAhVal", getInt("tts_auto_hide_secs", 0) + "s");
    setTxt("chatHideVal", getInt("chat_hide_secs", 25) + "s");
    setTxt("chatMaxVal", String(getInt("chat_max_msgs", 12)));
    setTxt("hlAhVal", getInt("highlight_auto_hide_secs", 0) + "s");
    setTxt("gbhVal", getInt("goal_bar_height", 8) + "px");
    setTxt("fmaxVal", String(getInt("feed_max_items", 8)));
    setTxt("tksVal", getInt("ticker_speed_secs", 24) + "s");
    setTxt("tfsVal", getNum("timer_font_scale", 1.0).toFixed(1) + "x");
    setTxt("emsVal", getInt("emote_size_px", 40) + "px");
    setTxt("emspdVal", getNum("emote_speed_secs", 3.6).toFixed(1) + "s");
    setTxt("emmaxVal", String(getInt("emote_max_count", 18)));
  }
  function fillStyleForm(s) {
    if (!s) return;
    setVal("preset", s.preset || "clean");
    setVal("accent", s.accent || "#E07A4F");
    setVal("text_color", s.text_color || "#F2EFE9");
    setVal("bg_color", s.bg_color || "#171715");
    setVal("bg_opacity", s.bg_opacity ?? 0.92);
    setVal("border_width", s.border_width ?? 1);
    setVal("blur_px", s.blur_px ?? 14);
    setChk("shadow", s.shadow !== false);
    setVal("font", s.font || "Plus Jakarta Sans");
    setVal("font_size", s.font_size ?? 18);
    setVal("font_weight", s.font_weight ?? 500);
    setChk("uppercase", !!s.uppercase);
    setVal("size_pct", s.size_pct ?? 100);
    setVal("radius", s.radius ?? 18);
    setVal("padding_px", s.padding_px ?? 18);
    setVal("max_width_px", s.max_width_px ?? 0);
    setVal("position", s.position || "bottom-left");
    setVal("offset_x", s.offset_x ?? 0);
    setVal("offset_y", s.offset_y ?? 0);
    setVal("animation", s.animation || "on");
    setVal("anim_dir", s.anim_dir || "up");
    setVal("alert_duration_secs", s.alert_duration_secs ?? 5);
    setChk("show_popup", s.show_popup !== false);
    setChk("alert_show_label", s.alert_show_label !== false);
    setVal("donation_title", s.donation_title || "BAGIS");
    setChk("donation_show_amount", s.donation_show_amount !== false);
    setChk("donation_show_message", s.donation_show_message !== false);
    setChk("banner_full_width", !!s.banner_full_width);
    setChk("banner_show_pill", s.banner_show_pill !== false);
    setVal("highlight_badge_text", s.highlight_badge_text || "ONE CIKAN MESAJ");
    setChk("highlight_show_user", s.highlight_show_user !== false);
    setVal("highlight_auto_hide_secs", s.highlight_auto_hide_secs ?? 0);
    setVal("tts_title", s.tts_title || "CANLI TTS");
    setChk("tts_show_header", s.tts_show_header !== false);
    setVal("tts_auto_hide_secs", s.tts_auto_hide_secs ?? 0);
    setVal("chat_title", s.chat_title || "SOHBET");
    setChk("chat_show_header", s.chat_show_header !== false);
    setVal("chat_hide_secs", s.chat_hide_secs ?? 25);
    setVal("chat_max_msgs", s.chat_max_msgs ?? 12);
    setChk("chat_show_time", !!s.chat_show_time);
    setVal("poll_title", s.poll_title || "CANLI ANKET");
    setChk("poll_show_votes", s.poll_show_votes !== false);
    setChk("poll_show_timer", s.poll_show_timer !== false);
    setChk("goal_show_title", s.goal_show_title !== false);
    setChk("goal_show_percent", s.goal_show_percent !== false);
    setChk("goal_auto_raise", !!s.goal_auto_raise);
    setVal("goal_bar_height", s.goal_bar_height ?? 8);
    setVal("latest_title", s.latest_title || "SON ETKILESIMLER");
    setVal("latest_layout", s.latest_layout || "stack");
    setChk("latest_show_follower", s.latest_show_follower !== false);
    setChk("latest_show_sub", s.latest_show_sub !== false);
    setChk("latest_show_gifter", s.latest_show_gifter !== false);
    setVal("feed_title", s.feed_title || "SON OLAYLAR");
    setChk("feed_show_header", s.feed_show_header !== false);
    setVal("feed_max_items", s.feed_max_items ?? 8);
    setVal("ticker_speed_secs", s.ticker_speed_secs ?? 24);
    setVal("ticker_separator", s.ticker_separator || "•");
    setVal("counter_title", s.counter_title || "SAYACLAR");
    setChk("counter_show_viewers", s.counter_show_viewers !== false);
    setChk("counter_show_followers", s.counter_show_followers !== false);
    setChk("counter_show_subs", s.counter_show_subs !== false);
    setChk("counter_show_deaths", s.counter_show_deaths !== false);
    setChk("counter_show_wl", s.counter_show_wl !== false);
    setChk("timer_show_label", s.timer_show_label !== false);
    setChk("timer_show_badge", s.timer_show_badge !== false);
    setVal("timer_font_scale", s.timer_font_scale ?? 1.0);
    setVal("emote_size_px", s.emote_size_px ?? 40);
    setVal("emote_speed_secs", s.emote_speed_secs ?? 3.6);
    setVal("emote_max_count", s.emote_max_count ?? 18);
    updateStyleLabels();
  }
  function loadStyleCache() {
    fetch("/api/state").then((r) => r.json()).then((st) => {
      styleCache = { style: st.style || {}, per_widget: st.per_widget || {} };
      const t = getVal("editTarget", "all");
      updateWidgetPanelVisibility(t);
      fillStyleForm(t !== "all" && styleCache.per_widget[t] ? styleCache.per_widget[t] : styleCache.style);
    }).catch(() => {});
  }
  function onSelectEditTarget() {
    const t = getVal("editTarget", "all");
    const route = t === "all" ? "/" : `/${t}`;
    document.getElementById("previewRoute").value = route;
    document.getElementById("pv").src = route;
    updateWidgetPanelVisibility(t);
    fillStyleForm(t !== "all" && styleCache.per_widget[t] ? styleCache.per_widget[t] : styleCache.style);
  }
  function resetWidgetStyle() {
    const t = getVal("editTarget", "all");
    if (t === "all") return;
    fetch("/api/style", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ widget: t, reset: true }) })
      .then(() => { delete styleCache.per_widget[t]; updateWidgetPanelVisibility(t); fillStyleForm(styleCache.style); });
  }
  function readStyle() {
    return {
      widget: getVal("editTarget", "all"),
      preset: getVal("preset", "clean"),
      accent: getVal("accent", "#E07A4F"),
      text_color: getVal("text_color", "#F2EFE9"),
      bg_color: getVal("bg_color", "#171715"),
      bg_opacity: getNum("bg_opacity", 0.92),
      border_width: getInt("border_width", 1),
      blur_px: getInt("blur_px", 14),
      shadow: getChk("shadow", true),
      font: getVal("font", "Plus Jakarta Sans"),
      font_size: getInt("font_size", 18),
      font_weight: getInt("font_weight", 500),
      uppercase: getChk("uppercase", false),
      size_pct: getInt("size_pct", 100),
      radius: getInt("radius", 18),
      padding_px: getInt("padding_px", 18),
      max_width_px: getInt("max_width_px", 0),
      position: getVal("position", "bottom-left"),
      offset_x: getInt("offset_x", 0),
      offset_y: getInt("offset_y", 0),
      animation: getVal("animation", "on"),
      anim_dir: getVal("anim_dir", "up"),
      alert_duration_secs: getInt("alert_duration_secs", 5),
      show_popup: getChk("show_popup", true),
      alert_show_label: getChk("alert_show_label", true),
      donation_title: getVal("donation_title", "BAGIS"),
      donation_show_amount: getChk("donation_show_amount", true),
      donation_show_message: getChk("donation_show_message", true),
      banner_full_width: getChk("banner_full_width", false),
      banner_show_pill: getChk("banner_show_pill", true),
      highlight_badge_text: getVal("highlight_badge_text", "ONE CIKAN MESAJ"),
      highlight_show_user: getChk("highlight_show_user", true),
      highlight_auto_hide_secs: getInt("highlight_auto_hide_secs", 0),
      tts_title: getVal("tts_title", "CANLI TTS"),
      tts_show_header: getChk("tts_show_header", true),
      tts_auto_hide_secs: getInt("tts_auto_hide_secs", 0),
      chat_title: getVal("chat_title", "SOHBET"),
      chat_show_header: getChk("chat_show_header", true),
      chat_hide_secs: getInt("chat_hide_secs", 25),
      chat_max_msgs: getInt("chat_max_msgs", 12),
      chat_show_time: getChk("chat_show_time", false),
      poll_title: getVal("poll_title", "CANLI ANKET"),
      poll_show_votes: getChk("poll_show_votes", true),
      poll_show_timer: getChk("poll_show_timer", true),
      goal_show_title: getChk("goal_show_title", true),
      goal_show_percent: getChk("goal_show_percent", true),
      goal_auto_raise: getChk("goal_auto_raise", false),
      goal_bar_height: getInt("goal_bar_height", 8),
      latest_title: getVal("latest_title", "SON ETKILESIMLER"),
      latest_layout: getVal("latest_layout", "stack"),
      latest_show_follower: getChk("latest_show_follower", true),
      latest_show_sub: getChk("latest_show_sub", true),
      latest_show_gifter: getChk("latest_show_gifter", true),
      feed_title: getVal("feed_title", "SON OLAYLAR"),
      feed_show_header: getChk("feed_show_header", true),
      feed_max_items: getInt("feed_max_items", 8),
      ticker_speed_secs: getInt("ticker_speed_secs", 24),
      ticker_separator: getVal("ticker_separator", "•"),
      counter_title: getVal("counter_title", "SAYACLAR"),
      counter_show_viewers: getChk("counter_show_viewers", true),
      counter_show_followers: getChk("counter_show_followers", true),
      counter_show_subs: getChk("counter_show_subs", true),
      counter_show_deaths: getChk("counter_show_deaths", true),
      counter_show_wl: getChk("counter_show_wl", true),
      timer_show_label: getChk("timer_show_label", true),
      timer_show_badge: getChk("timer_show_badge", true),
      timer_font_scale: getNum("timer_font_scale", 1.0),
      emote_size_px: getInt("emote_size_px", 40),
      emote_speed_secs: getNum("emote_speed_secs", 3.6),
      emote_max_count: getInt("emote_max_count", 18),
    };
  }
  ["accent","text_color","bg_color","bg_opacity","border_width","blur_px","font_size","size_pct","radius","padding_px","max_width_px","offset_x","offset_y","alert_duration_secs","tts_auto_hide_secs","chat_hide_secs","chat_max_msgs","highlight_auto_hide_secs","goal_bar_height","feed_max_items","ticker_speed_secs","timer_font_scale","emote_size_px","emote_speed_secs","emote_max_count"].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.addEventListener("input", () => { updateStyleLabels(); saveStyle(); });
  });
  ["preset","font","font_weight","position","animation","anim_dir"].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.addEventListener("change", saveStyle);
  });
  function saveStyle() {
    const payload = readStyle();
    if (payload.widget && payload.widget !== "all") styleCache.per_widget[payload.widget] = payload;
    else styleCache.style = payload;
    updateWidgetPanelVisibility(payload.widget || "all");
    fetch("/api/style", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(payload) });
  }
  loadStyleCache();
  function fireTest(kind) {
    fetch("/api/test", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ kind }) });
  }
  function pushGoal(visible) {
    fetch("/api/goal", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        title: document.getElementById("goalTitle").value,
        current: parseInt(document.getElementById("goalCur").value, 10) || 0,
        target: parseInt(document.getElementById("goalTgt").value, 10) || 100,
        visible,
      }),
    });
  }
  function timerCmd(payload) {
    fetch("/api/timer", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(payload) });
  }
  function stepGoal(delta) {
    const el = document.getElementById("goalCur");
    const next = Math.max(0, (parseInt(el.value, 10) || 0) + delta);
    el.value = String(next);
    pushGoal(true);
  }
  function sendHighlight(visible) {
    const txt = (document.getElementById("hlInput").value || "").trim();
    fetch("/api/highlight", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ user: "YAYINCI", text: visible ? txt : "", visible: visible && !!txt }),
    });
  }
  function renderClips(clips) {
    const box = document.getElementById("clipListBox");
    const cnt = document.getElementById("clipListCount");
    if (!box) return;
    if (cnt) cnt.textContent = `${clips.length} klip`;
    if (!clips.length) {
      box.innerHTML = `<div class="hint-top">Henuz kaydedilmis klip yok.</div>`;
      return;
    }
    box.innerHTML = clips.map((c, i) => {
      const name = String(c.path || "").split(/[\\/]/).pop() || "klip.mp4";
      return `<div class="fmsg" style="display:flex;justify-content:space-between;align-items:center;gap:8px">
        <div style="min-width:0;flex:1">
          <div style="font-size:12px;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis">${name}</div>
          <div style="font-size:10.5px;color:var(--text-muted);font-family:var(--font-mono)">${(c.size_mb || 0).toFixed(2)} MB • ${(c.duration_secs || 0).toFixed(0)}s • ${c.trigger || "Klip"}</div>
        </div>
        <button class="btn danger" style="padding:3px 9px;font-size:10.5px" onclick="apiAction({action:'clip_delete',text:'${i}'})">Sil</button>
      </div>`;
    }).join("");
  }
</script>
</body>
</html>
"##;

pub async fn run_overlay_server(
    port: u16,
    tx: broadcast::Sender<OverlayEvent>,
    action_tx: tokio::sync::mpsc::UnboundedSender<WebAction>,
    app_state: Arc<Mutex<WebAppState>>,
    audio_store: AudioStore,
    initial_style: OverlayStyle,
    initial_per_widget: std::collections::HashMap<String, OverlayStyle>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr).await?;
    let snapshot = Arc::new(Mutex::new(OverlaySnapshot {
        style: initial_style,
        per_widget: initial_per_widget,
        ..OverlaySnapshot::default()
    }));
    info!("OBS Overlay & Studio running at http://{addr} (studio: http://{addr}/studio)");

    // Track broadcast events inside snapshot so late-joining OBS sources hydrate immediately.
    let mut snap_rx = tx.subscribe();
    let snap_ref = Arc::clone(&snapshot);
    let mut snap_shut = shutdown.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = snap_shut.changed() => { if *snap_shut.borrow() { break; } }
                ev = snap_rx.recv() => {
                    if let Ok(e) = ev {
                        let mut st = snap_ref.lock().unwrap();
                        if let Some(s) = e.style {
                            if e.tag.as_deref().is_none_or(|t| t.is_empty() || t == "all") {
                                st.style = s;
                            }
                        }
                        if let Some(g) = e.goal { st.goal = Some(g); }
                        if let Some(p) = e.poll { st.poll = Some(p); }
                        if let Some(c) = e.counters { st.counters = c; }
                        if let Some(l) = e.latest { st.latest = l; }
                        if let Some(t) = e.timer { st.timer = t; }
                        if e.kind == "highlight" {
                            if e.tag.as_deref() == Some("hide") || e.text.trim().is_empty() {
                                st.highlight = None;
                            } else {
                                st.highlight = Some((e.user.clone().unwrap_or_else(|| "IZLEYICI".to_string()), e.text.clone()));
                            }
                        }
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (mut stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!("Overlay accept error: {err}");
                        continue;
                    }
                };
                let tx = tx.clone();
                let action_tx = action_tx.clone();
                let app_state = Arc::clone(&app_state);
                let audio_store = Arc::clone(&audio_store);
                let mut rx = tx.subscribe();
                let mut shut = shutdown.clone();
                let snap = Arc::clone(&snapshot);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 8192];
                    let n = match stream.read(&mut req_buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_raw = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req_raw.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let body_str = req_raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

                    if path == "/events" || path == "/stream" {
                        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
                        if stream.write_all(header.as_bytes()).await.is_err() {
                            return;
                        }
                        loop {
                            tokio::select! {
                                _ = shut.changed() => { if *shut.borrow() { break; } }
                                ev = rx.recv() => {
                                    match ev {
                                        Ok(payload) => {
                                            if let Ok(json) = serde_json::to_string(&payload) {
                                                let frame = format!("data: {json}\n\n");
                                                if stream.write_all(frame.as_bytes()).await.is_err() { break; }
                                            }
                                        }
                                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                        Err(broadcast::error::RecvError::Closed) => break,
                                    }
                                }
                            }
                        }
                    } else if let Some(key) = path.strip_prefix("/audio-data/") {
                        let found = {
                            let guard = audio_store.lock().unwrap();
                            guard
                                .iter()
                                .find(|(k, _, _)| k == key)
                                .map(|(_, b, ct)| (b.clone(), *ct))
                        };
                        if let Some((bytes, ct)) = found {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(&bytes).await;
                        } else {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                    } else if path == "/api/health" {
                        let (chatroom_id, muted, audio_ov, tpl_cnt, clip_buf) = {
                            let a = app_state.lock().unwrap();
                            let ex = &a.extra;
                            (
                                a.chatroom_id,
                                a.muted,
                                ex.get("audio_overlay_only").and_then(|v| v.as_bool()).unwrap_or(false),
                                ex.get("webhook_templates").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                                ex.get("clip_buffering").and_then(|v| v.as_bool()).unwrap_or(false),
                            )
                        };
                        let ov_cnt = snap.lock().unwrap().per_widget.len();
                        let json = serde_json::json!({
                            "ok": true,
                            "chat_connected": chatroom_id.is_some(),
                            "chatroom_id": chatroom_id,
                            "tts_muted": muted,
                            "audio_overlay_only": audio_ov,
                            "clip_buffering": clip_buf,
                            "webhook_templates_count": tpl_cnt,
                            "overlay_overrides_count": ov_cnt,
                        })
                        .to_string();
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(json.as_bytes()).await;
                    } else if path == "/api/webhook-log" {
                        let rows: Vec<serde_json::Value> = snap.lock().unwrap().webhook_log.iter().cloned().collect();
                        let json = serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string());
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(json.as_bytes()).await;
                    } else if path == "/api/app" {
                        let json = serde_json::to_string(&*app_state.lock().unwrap()).unwrap_or_else(|_| "{}".to_string());
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(json.as_bytes()).await;
                    } else if method == "POST" && path == "/api/action" {
                        if let Ok(act) = serde_json::from_str::<WebAction>(body_str) {
                            let _ = action_tx.send(act);
                        }
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if path == "/api/state" {
                        let json = serde_json::to_string(&*snap.lock().unwrap()).unwrap_or_else(|_| "{}".to_string());
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(json.as_bytes()).await;
                    } else if method == "POST" && path == "/api/style" {
                        let v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        let widget = v
                            .get("widget")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("all")
                            .trim()
                            .to_lowercase();
                        let is_reset = v
                            .get("reset")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        if is_reset && !widget.is_empty() && widget != "all" {
                            let base_style = {
                                let mut s = snap.lock().unwrap();
                                s.per_widget.remove(&widget);
                                s.style.clone()
                            };
                            let mut ev = OverlayEvent::style_state(base_style);
                            ev.tag = Some(widget.clone());
                            let _ = tx.send(ev);
                            let _ = action_tx.send(WebAction {
                                action: "save_overlay_style".to_string(),
                                text: String::new(),
                                channel: String::new(),
                                chatroom_id: None,
                                scene: String::new(),
                                muted: None,
                                speed: None,
                                tts_volume: None,
                                delay_seconds: None,
                                read_username: None,
                                greeter_enabled: None,
                                ducking_enabled: None,
                                settings: serde_json::json!({ "widget": widget, "reset": true }),
                            });
                        } else if let Ok(style) = serde_json::from_value::<OverlayStyle>(v) {
                            let target = if widget.is_empty() || widget == "all" {
                                snap.lock().unwrap().style = style.clone();
                                "all".to_string()
                            } else {
                                snap.lock().unwrap().per_widget.insert(widget.clone(), style.clone());
                                widget
                            };
                            let mut ev = OverlayEvent::style_state(style.clone());
                            ev.tag = Some(target.clone());
                            let _ = tx.send(ev);
                            let _ = action_tx.send(WebAction {
                                action: "save_overlay_style".to_string(),
                                text: String::new(),
                                channel: String::new(),
                                chatroom_id: None,
                                scene: String::new(),
                                muted: None,
                                speed: None,
                                tts_volume: None,
                                delay_seconds: None,
                                read_username: None,
                                greeter_enabled: None,
                                ducking_enabled: None,
                                settings: serde_json::json!({ "widget": target, "reset": false, "style": style }),
                            });
                        }
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if method == "POST" && path == "/api/goal" {
                        let v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        let goal = OverlayGoal {
                            title: v.get("title").and_then(serde_json::Value::as_str).unwrap_or("TAKIPCI HEDEFI").to_string(),
                            current: v.get("current").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            target: v.get("target").and_then(serde_json::Value::as_u64).unwrap_or(100).max(1) as u32,
                            visible: v.get("visible").and_then(serde_json::Value::as_bool).unwrap_or(true),
                        };
                        snap.lock().unwrap().goal = Some(goal.clone());
                        let _ = tx.send(OverlayEvent::goal_state(Some(goal)));
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if method == "POST" && path == "/api/timer" {
                        let v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        let timer_copy = {
                            let mut s = snap.lock().unwrap();
                            if let Some(lbl) = v.get("label").and_then(serde_json::Value::as_str) { s.timer.label = lbl.to_string(); }
                            if let Some(rem) = v.get("remaining_secs").and_then(serde_json::Value::as_i64) { s.timer.remaining_secs = rem.max(0); }
                            if let Some(add) = v.get("add_secs").and_then(serde_json::Value::as_i64) { s.timer.remaining_secs = (s.timer.remaining_secs + add).max(0); }
                            if let Some(run) = v.get("running").and_then(serde_json::Value::as_bool) { s.timer.running = run; }
                            s.timer.clone()
                        };
                        let _ = tx.send(OverlayEvent::timer_state(timer_copy));
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if method == "POST" && path == "/api/highlight" {
                        let v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        let user = v.get("user").and_then(serde_json::Value::as_str).unwrap_or("IZLEYICI").to_string();
                        let text = v.get("text").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
                        let visible = v.get("visible").and_then(serde_json::Value::as_bool).unwrap_or(!text.is_empty());
                        {
                            let mut s = snap.lock().unwrap();
                            if visible && !text.is_empty() {
                                s.highlight = Some((user.clone(), text.clone()));
                            } else {
                                s.highlight = None;
                            }
                        }
                        let _ = tx.send(OverlayEvent::highlight(user, text, visible));
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if path == "/api/clips" {
                        let clips = {
                            let a = app_state.lock().unwrap();
                            a.extra.get("clips").cloned().unwrap_or_else(|| serde_json::json!([]))
                        };
                        let body = serde_json::to_vec(&clips).unwrap_or_else(|_| b"[]".to_vec());
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    } else if method == "POST" && matches!(path, "/api/donation" | "/api/webhook" | "/api/tts") {
                        let mut v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        if path == "/api/donation" {
                            if let Some(obj) = v.as_object_mut() {
                                obj.entry("event".to_string())
                                    .or_insert_with(|| serde_json::Value::String("donation".to_string()));
                            }
                        }
                        let ev_name = v
                            .get("event")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_lowercase();
                        {
                            let mut s = snap.lock().unwrap();
                            let ts = chrono::Local::now().format("%H:%M:%S").to_string();
                            s.webhook_log.push_front(serde_json::json!({
                                "time": ts,
                                "path": path,
                                "event": if ev_name.is_empty() { "*" } else { &ev_name },
                                "payload": v,
                            }));
                            while s.webhook_log.len() > 25 {
                                s.webhook_log.pop_back();
                            }
                        }
                        if ev_name == "donation" || path == "/api/donation" {
                            let sender = v.get("sender").and_then(serde_json::Value::as_str).unwrap_or("Bir izleyici").trim().to_string();
                            let amount = v.get("amount").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
                            let message = v.get("message").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
                            {
                                let mut s = snap.lock().unwrap();
                                s.latest.gifter = if amount.is_empty() { sender.clone() } else { format!("{sender} ({amount})") };
                                let _ = tx.send(OverlayEvent::latest_state(s.latest.clone()));
                            }
                            let _ = tx.send(OverlayEvent {
                                kind: "donation",
                                text: message,
                                user: Some(sender),
                                tag: Some(amount),
                                poll: None,
                                goal: None,
                                style: None,
                                counters: None,
                                latest: None,
                                timer: None,
                            });
                        }
                        let _ = action_tx.send(WebAction {
                            action: "webhook_dispatch".to_string(),
                            text: String::new(),
                            channel: String::new(),
                            chatroom_id: None,
                            scene: String::new(),
                            muted: None,
                            speed: None,
                            tts_volume: None,
                            delay_seconds: None,
                            read_username: None,
                            greeter_enabled: None,
                            ducking_enabled: None,
                            settings: v,
                        });
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if method == "POST" && path == "/api/test" {
                        let v: serde_json::Value = serde_json::from_str(body_str).unwrap_or_default();
                        let kind = v.get("kind").and_then(serde_json::Value::as_str).unwrap_or("");
                        match kind {
                            "tts" => { let _ = tx.send(OverlayEvent::new("tts", "BayGorunmez \"KickHelper Overlay Studio calisiyor!\" dedi")); }
                            "follow" => {
                                let mut s = snap.lock().unwrap();
                                s.latest.follower = "TestIzleyici".to_string();
                                s.counters.followers += 1;
                                let _ = tx.send(OverlayEvent::latest_state(s.latest.clone()));
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                                let _ = tx.send(OverlayEvent::new("alert", "TestIzleyici takip etti!"));
                            }
                            "sub" => {
                                let mut s = snap.lock().unwrap();
                                s.latest.sub = "TestAbone".to_string();
                                s.counters.subs += 1;
                                let _ = tx.send(OverlayEvent::latest_state(s.latest.clone()));
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                                let _ = tx.send(OverlayEvent::new("alert", "TestAbone abone oldu!"));
                            }
                            "clip" => { let _ = tx.send(OverlayEvent::new("clip", "Minecraft (Test Klip)")); }
                            "donation" => {
                                let _ = tx.send(OverlayEvent {
                                    kind: "donation",
                                    text: "Yayin harika!".to_string(),
                                    user: Some("Muhammet Emin B".to_string()),
                                    tag: Some("1 PLN".to_string()),
                                    poll: None,
                                    goal: None,
                                    style: None,
                                    counters: None,
                                    latest: None,
                                    timer: None,
                                });
                            }
                            "chat" => { let _ = tx.send(OverlayEvent::chat_msg("TestIzleyici", "Selam yayin, overlay efsane!", "vip")); }
                            "emote" => { let _ = tx.send(OverlayEvent::emote("GG")); }
                            "death" => {
                                let mut s = snap.lock().unwrap();
                                s.counters.deaths += 1;
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                            }
                            "win" => {
                                let mut s = snap.lock().unwrap();
                                s.counters.wins += 1;
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                            }
                            "loss" => {
                                let mut s = snap.lock().unwrap();
                                s.counters.losses += 1;
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                            }
                            "counter_reset" => {
                                let mut s = snap.lock().unwrap();
                                s.counters.deaths = 0;
                                s.counters.wins = 0;
                                s.counters.losses = 0;
                                let _ = tx.send(OverlayEvent::counters_state(s.counters.clone()));
                            }
                            "highlight" => {
                                let mut s = snap.lock().unwrap();
                                s.highlight = Some(("TestIzleyici".to_string(), "Harika bir an, one cikarildi!".to_string()));
                                let _ = tx.send(OverlayEvent::highlight("TestIzleyici", "Harika bir an, one cikarildi!", true));
                            }
                            "timer_start" => {
                                let mut s = snap.lock().unwrap();
                                s.timer.running = true;
                                let _ = tx.send(OverlayEvent::timer_state(s.timer.clone()));
                            }
                            "timer_pause" => {
                                let mut s = snap.lock().unwrap();
                                s.timer.running = false;
                                let _ = tx.send(OverlayEvent::timer_state(s.timer.clone()));
                            }
                            _ => {}
                        }
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                    } else if path == "/studio" || path == "/studio/" || path == "/dashboard" || path == "/dashboard/" {
                        let body = STUDIO_HTML.as_bytes();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else {
                        let body = WIDGET_HTML.as_bytes();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    }
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{OverlayStyle, default_webhook_templates, match_webhook_template, render_webhook_template};

    #[test]
    fn matches_most_specific_webhook_template() {
        let tpls = default_webhook_templates();
        let with_msg = serde_json::json!({
            "event": "donation",
            "sender": "Ali",
            "amount": "5 PLN",
            "message": "GG"
        });
        let m1 = match_webhook_template(&tpls, &with_msg).expect("msg template");
        assert_eq!(m1.name, "Bagis (Mesajli)");
        assert_eq!(render_webhook_template(&m1.template, &with_msg), "Ali, 5 PLN gönderdi: GG");

        let no_msg = serde_json::json!({
            "event": "donation",
            "sender": "Ali",
            "amount": "5 PLN"
        });
        let m2 = match_webhook_template(&tpls, &no_msg).expect("no-msg template");
        assert_eq!(m2.name, "Bagis (Mesajsiz)");

        let generic = serde_json::json!({ "text": "Merhaba yayin!" });
        let m3 = match_webhook_template(&tpls, &generic).expect("generic template");
        assert_eq!(render_webhook_template(&m3.template, &generic), "Merhaba yayin!");
    }

    #[test]
    fn overlay_style_defaults_are_valid() {
        let s = OverlayStyle::default();
        assert_eq!(s.preset, "clean");
        assert_eq!(s.accent, "#E07A4F");
        assert_eq!(s.position, "bottom-left");
        assert!((0.0..=1.0).contains(&s.bg_opacity));
    }

    #[test]
    fn overlay_style_deserializes_partial_legacy_json() {
        let legacy = r##"{"accent":"#00FF00","chat_hide_secs":15}"##;
        let s: OverlayStyle = serde_json::from_str(legacy).expect("legacy json");
        assert_eq!(s.accent, "#00FF00");
        assert_eq!(s.chat_hide_secs, 15);
        assert_eq!(s.border_width, 1);
        assert_eq!(s.blur_px, 14);
        assert!(s.shadow);
        assert_eq!(s.tts_title, "CANLI TTS");
        assert_eq!(s.ticker_speed_secs, 24);
        assert_eq!(s.emote_max_count, 18);
    }

    #[test]
    fn highlight_event_serializes_show_and_hide() {
        let show = super::OverlayEvent::highlight("Ali", "Selam!", true);
        let j = serde_json::to_value(&show).expect("serialize");
        assert_eq!(j["kind"], "highlight");
        assert_eq!(j["user"], "Ali");
        assert_eq!(j["text"], "Selam!");
        assert_eq!(j["tag"], "show");

        let hide = super::OverlayEvent::highlight("", "", false);
        let j2 = serde_json::to_value(&hide).expect("serialize");
        assert_eq!(j2["tag"], "hide");
    }
}
