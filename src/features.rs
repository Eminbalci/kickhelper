use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::{Deserialize, Serialize};

/// Configurable soundboard SFX + TTS thank-you flow for follow/subscription alerts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertActionConfig {
    pub sfx_file: String,
    pub tts_template: String,
    /// `"once"` plays SFX then waits `delay_secs` before TTS; `"ayni_anda"` plays both simultaneously.
    pub play_mode: String,
    pub delay_secs: f32,
}

impl Default for AlertActionConfig {
    fn default() -> Self {
        Self {
            sfx_file: String::new(),
            tts_template: "{text}".to_string(),
            play_mode: "once".to_string(),
            delay_secs: 1.5,
        }
    }
}

/// Periodic stream reminder (e.g. drink water, Discord link, follow reminder).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StreamReminder {
    pub text: String,
    pub interval_mins: u32,
    pub send_chat: bool,
    pub speak_tts: bool,
    pub enabled: bool,
}

impl Default for StreamReminder {
    fn default() -> Self {
        Self {
            text: String::new(),
            interval_mins: 30,
            send_chat: true,
            speak_tts: true,
            enabled: true,
        }
    }
}

/// User-defined chat command (e.g. `!dc`, `!steam`, `!sosyal`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomCommand {
    pub trigger: String,
    pub response: String,
    pub cooldown_secs: u32,
    pub speak_tts: bool,
    pub send_chat: bool,
}

impl Default for CustomCommand {
    fn default() -> Self {
        Self {
            trigger: String::new(),
            response: String::new(),
            cooldown_secs: 5,
            speak_tts: true,
            send_chat: true,
        }
    }
}

const DEFAULT_HYPE_KEYWORDS: &[&str] = &[
    "w", "l", "haha", "kekw", "omfg", "oha", "pog", "gg", "efsane", "helal", "fena", "clutch",
    "clip", "klip", "lol", "omg", "yuh", "agla", "king",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollState {
    pub question: String,
    pub options: Vec<String>,
    pub votes: Vec<u32>,
    pub voters: HashSet<String>,
    pub active: bool,
    pub duration_secs: Option<u64>,
}

impl PollState {
    pub fn total_votes(&self) -> u32 {
        self.votes.iter().sum()
    }
}

pub struct HypeDetector {
    window: Duration,
    cooldown: Duration,
    min_messages: usize,
    events: VecDeque<(Instant, bool)>, // (timestamp, is_hype_keyword)
    last_trigger: Option<Instant>,
}

impl HypeDetector {
    pub fn new(window_secs: u64, min_messages: usize, cooldown_secs: u64) -> Self {
        Self {
            window: Duration::from_secs(window_secs.max(3)),
            cooldown: Duration::from_secs(cooldown_secs.max(5)),
            min_messages: min_messages.max(2),
            events: VecDeque::new(),
            last_trigger: None,
        }
    }

    pub fn set_min_messages(&mut self, min_messages: usize) {
        self.min_messages = min_messages.max(2);
    }

    /// Returns `Some(reason)` when chat activity spikes past the hype threshold.
    pub fn push_message(&mut self, content: &str, now: Instant) -> Option<String> {
        while let Some(&(ts, _)) = self.events.front() {
            if now.duration_since(ts) > self.window {
                self.events.pop_front();
            } else {
                break;
            }
        }

        let lowered = content.to_lowercase();
        let is_kw = lowered
            .split_whitespace()
            .any(|tok| DEFAULT_HYPE_KEYWORDS.contains(&tok.trim_matches(|c: char| !c.is_alphanumeric())));
        self.events.push_back((now, is_kw));

        if let Some(prev) = self.last_trigger {
            if now.duration_since(prev) < self.cooldown {
                return None;
            }
        }

        let total = self.events.len();
        let kw_hits = self.events.iter().filter(|(_, kw)| *kw).count();
        let weighted = total + kw_hits;

        if weighted >= self.min_messages {
            self.last_trigger = Some(now);
            Some(format!("Chat hype ({total} mesaj, {kw_hits} tepki)"))
        } else {
            None
        }
    }
}

pub struct BannedWordFilter {
    words: Vec<String>,
}

impl BannedWordFilter {
    pub fn from_csv(csv: &str) -> Self {
        let words = csv
            .split(',')
            .map(|w| w.trim().to_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        Self { words }
    }

    pub fn is_blocked(&self, text: &str) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let lowered = text.to_lowercase();
        self.words.iter().any(|w| lowered.contains(w))
    }
}

pub struct FirstTimeGreeter {
    seen: HashSet<String>,
    cooldown: Duration,
    last_greet: Option<Instant>,
}

impl FirstTimeGreeter {
    pub fn new(cooldown_secs: u64) -> Self {
        Self {
            seen: HashSet::new(),
            cooldown: Duration::from_secs(cooldown_secs),
            last_greet: None,
        }
    }

    pub fn maybe_greet(&mut self, username: &str, now: Instant) -> Option<String> {
        let key = username.trim().to_lowercase();
        if key.is_empty() || !self.seen.insert(key) {
            return None;
        }
        if let Some(prev) = self.last_greet {
            if now.duration_since(prev) < self.cooldown {
                return None;
            }
        }
        self.last_greet = Some(now);
        Some(format!("Hoş geldin {}!", username.trim()))
    }
}

pub struct MiniGames {
    pub poll: Option<PollState>,
    rng_state: u64,
}

impl MiniGames {
    pub fn new() -> Self {
        let seed = Local::now().timestamp_nanos_opt().unwrap_or(0x9E37_79B9) as u64;
        Self {
            poll: None,
            rng_state: seed.max(1),
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// Handles `!anket`, `!oy`, `!anketkapat`, `!zar`, `!duello`, `!8ball`.
    /// Returns `Some(spoken_announcement)` if the command was recognized.
    pub fn handle_command(
        &mut self,
        username: &str,
        content: &str,
        is_privileged: bool,
        separator: &str,
    ) -> Option<String> {
        let trimmed = content.trim();
        let lowered = trimmed.to_lowercase();

        if lowered == "!zar" {
            let roll = (self.next_u64() % 6) + 1;
            return Some(format!("{username} zar attı: {roll} geldi!"));
        }

        if let Some(rest) = strip_prefix_ci(trimmed, "!8ball") {
            let answers = [
                "Kesinlikle evet.",
                "Büyük ihtimalle.",
                "Şimdi söylemek zor.",
                "Pek sanmıyorum.",
                "Kesinlikle hayır.",
                "Tekrar sor.",
            ];
            let idx = (self.next_u64() as usize) % answers.len();
            let q = rest.trim();
            if q.is_empty() {
                return Some(format!("{username}, sorunun cevabı: {}", answers[idx]));
            }
            return Some(format!("{username}: {}", answers[idx]));
        }

        if let Some(rest) = strip_prefix_ci(trimmed, "!duello") {
            let target = rest.trim().trim_start_matches('@');
            if target.is_empty() {
                return None;
            }
            let winner = if self.next_u64() % 2 == 0 {
                username
            } else {
                target
            };
            return Some(format!("{username} ile {target} düello attı! Kazanan: {winner}!"));
        }

        if is_privileged {
            if let Some(rest) = strip_prefix_ci(trimmed, "!anket ") {
                let custom_sep = separator.trim();
                let sep = if !custom_sep.is_empty() && rest.contains(custom_sep) {
                    custom_sep
                } else if rest.contains(",,") {
                    ",,"
                } else {
                    "|"
                };
                let parts: Vec<String> = rest
                    .split(sep)
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                if parts.len() >= 3 {
                    let question = parts[0].clone();
                    let (duration_secs, opt_start) = match parts[1].parse::<u64>() {
                        Ok(secs) if parts.len() >= 4 => (Some(secs.clamp(5, 3600)), 2),
                        _ => (None, 1),
                    };
                    let options = parts[opt_start..].to_vec();
                    if options.len() >= 2 {
                        let votes = vec![0u32; options.len()];
                        self.poll = Some(PollState {
                            question: question.clone(),
                            options,
                            votes,
                            voters: HashSet::new(),
                            active: true,
                            duration_secs,
                        });
                        if let Some(secs) = duration_secs {
                            return Some(format!(
                                "Yeni anket başladı: {question}. Süre {secs} saniye. Oy vermek için ünlem oy yazın."
                            ));
                        }
                        return Some(format!(
                            "Yeni anket başladı: {question}. Oy vermek için ünlem oy yazın."
                        ));
                    }
                }
            }
            if lowered == "!anketkapat" {
                return self.close_poll();
            }
        }

        if let Some(rest) = strip_prefix_ci(trimmed, "!oy") {
            let arg = rest.trim();
            if let Some(ref mut poll) = self.poll {
                if poll.active && !arg.is_empty() {
                    let target_idx = if let Ok(choice) = arg.parse::<usize>() {
                        if choice >= 1 && choice <= poll.options.len() {
                            Some(choice - 1)
                        } else {
                            None
                        }
                    } else {
                        let lowered_arg = arg.to_lowercase();
                        poll.options
                            .iter()
                            .position(|opt| opt.trim().to_lowercase() == lowered_arg)
                    };
                    if let Some(idx) = target_idx {
                        let key = username.to_lowercase();
                        if poll.voters.insert(key) {
                            poll.votes[idx] += 1;
                        }
                    }
                }
            }
        }

        None
    }

    pub fn close_poll(&mut self) -> Option<String> {
        if let Some(ref mut poll) = self.poll {
            if !poll.active {
                return None;
            }
            poll.active = false;
            let best = poll
                .options
                .iter()
                .zip(poll.votes.iter())
                .max_by_key(|(_, v)| *v)
                .map(|(o, v)| format!("{o} ({v} oy)"))
                .unwrap_or_else(|| "oy yok".to_string());
            return Some(format!("Anket kapandı! Kazanan: {best}"));
        }
        None
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatLogEntry {
    pub time: String,
    pub user: String,
    pub text: String,
}

#[derive(Debug, Default, Clone)]
pub struct StreamStats {
    pub total_messages: u64,
    pub clips_saved: u64,
    pub user_counts: HashMap<String, u64>,
    pub minute_buckets: HashMap<String, u64>,
    pub recent_chat: VecDeque<ChatLogEntry>,
    pub clip_titles: Vec<String>,
}

impl StreamStats {
    pub fn record_message(&mut self, username: &str, text: &str) {
        self.total_messages += 1;
        *self.user_counts.entry(username.to_string()).or_insert(0) += 1;
        let minute = Local::now().format("%H:%M").to_string();
        *self.minute_buckets.entry(minute.clone()).or_insert(0) += 1;
        self.recent_chat.push_back(ChatLogEntry {
            time: Local::now().format("%H:%M:%S").to_string(),
            user: username.to_string(),
            text: text.to_string(),
        });
        while self.recent_chat.len() > 25 {
            self.recent_chat.pop_front();
        }
    }

    pub fn record_clip(&mut self, game_title: &str, reason: &str) {
        self.clips_saved += 1;
        self.clip_titles.push(format!(
            "[{}] {} ({})",
            Local::now().format("%H:%M:%S"),
            game_title,
            reason
        ));
    }

    pub fn top_chatters(&self, limit: usize) -> Vec<(String, u64)> {
        let mut items: Vec<(String, u64)> = self
            .user_counts
            .iter()
            .map(|(u, c)| (u.clone(), *c))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1));
        items.truncate(limit);
        items
    }

    pub fn peak_minute(&self) -> Option<(String, u64)> {
        self.minute_buckets
            .iter()
            .max_by_key(|(_, c)| *c)
            .map(|(m, c)| (m.clone(), *c))
    }

    pub fn generate_summary(&self, channel: &str) -> String {
        let peak = self
            .peak_minute()
            .map(|(m, c)| format!("{m} ({c} mesaj)"))
            .unwrap_or_else(|| "veri yok".to_string());
        let top: Vec<String> = self
            .top_chatters(5)
            .into_iter()
            .map(|(u, c)| format!("{u}: {c}"))
            .collect();
        let ch = if channel.trim().is_empty() {
            "KickYayini"
        } else {
            channel.trim()
        };
        let mut lines = vec![
            format!("=== YAYIN OZETI ({}) ===", Local::now().format("%Y-%m-%d %H:%M")),
            format!("Kanal: {ch}"),
            format!("Toplam Mesaj: {}", self.total_messages),
            format!("Alinan Klip: {}", self.clips_saved),
            format!("En Yogun Dakika (Hype): {peak}"),
            format!("En Aktif Izleyiciler: {}", if top.is_empty() { "yok".to_string() } else { top.join(", ") }),
            String::new(),
            "--- Onerilen Basliklar ---".to_string(),
            format!("1) CHATI CILDIRTAN AN! | {ch} Yayin Kesiti"),
            format!("2) Bunu Canli Yayinda Yasamasaydik Kimse Inanmazdi #shorts"),
            format!("3) Chatle Duello ve En Komik Anlar | {ch}"),
            String::new(),
            "--- Hashtag Onerileri ---".to_string(),
            format!("#kick #{ch} #yayinkesitleri #turkceyayin #shorts #reels #tiktokturkiye"),
        ];
        if !self.clip_titles.is_empty() {
            lines.push(String::new());
            lines.push("--- Alinan Klipler ---".to_string());
            for c in &self.clip_titles {
                lines.push(format!("- {c}"));
            }
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hype_detector_triggers_on_keyword_spike() {
        let mut hd = HypeDetector::new(10, 4, 15);
        let t0 = Instant::now();
        assert!(hd.push_message("selam", t0).is_none());
        assert!(hd.push_message("oha", t0 + Duration::from_secs(1)).is_none());
        assert!(hd.push_message("kekw", t0 + Duration::from_secs(2)).is_some());
        assert!(hd.push_message("gg", t0 + Duration::from_secs(3)).is_none());
    }

    #[test]
    fn banned_words_and_greeter_behave_correctly() {
        let bw = BannedWordFilter::from_csv("reklam, spam");
        assert!(bw.is_blocked("bedava Reklam yap"));
        assert!(!bw.is_blocked("guzel yayin"));

        let mut gr = FirstTimeGreeter::new(0);
        let t0 = Instant::now();
        assert_eq!(gr.maybe_greet("Ali", t0).as_deref(), Some("Hoş geldin Ali!"));
        assert_eq!(gr.maybe_greet("ali", t0 + Duration::from_secs(5)), None);
    }

    #[test]
    fn strip_prefix_ci_handles_turkish_multibyte_chars() {
        assert_eq!(strip_prefix_ci("!anket test", "!anket"), Some(" test"));
        assert_eq!(strip_prefix_ci("aynı şekil", "!anket "), None);
        assert_eq!(strip_prefix_ci("haa şöyle yala bakayım", "!anket "), None);
        assert_eq!(strip_prefix_ci("şçğüıö", "!duello "), None);
    }

    #[test]
    fn minigames_handles_poll_and_dice() {
        let mut mg = MiniGames::new();
        assert!(mg.handle_command("Ali", "!zar", false, ",,").unwrap().contains("zar attı"));
        assert!(
            mg.handle_command("Mod", "!anket Oyun? ,, 30 ,, CS2 ,, Valo", true, ",,")
                .unwrap()
                .contains("30 saniye")
        );
        assert_eq!(mg.poll.as_ref().unwrap().duration_secs, Some(30));
        assert_eq!(mg.poll.as_ref().unwrap().options, vec!["CS2", "Valo"]);
        mg.handle_command("Ali", "!oy cs2", false, ",,");
        mg.handle_command("Ali", "!oy 2", false, ",,"); // duplicate voter ignored
        mg.handle_command("Veli", "!oy 2", false, ",,");
        assert_eq!(mg.poll.as_ref().unwrap().votes, vec![1, 1]);
        assert!(mg.handle_command("Mod", "!anketkapat", true, ",,").unwrap().contains("Anket kapandı"));
    }

    #[test]
    fn stats_generates_summary() {
        let mut st = StreamStats::default();
        st.record_message("Ali", "selam");
        st.record_message("Ali", "harika");
        st.record_message("Veli", "oha");
        st.record_clip("PEAK", "Hype");
        let summary = st.generate_summary("baygorunmez");
        assert!(summary.contains("Toplam Mesaj: 3"));
        assert!(summary.contains("Alinan Klip: 1"));
        assert!(summary.contains("Ali: 2"));
    }
}
