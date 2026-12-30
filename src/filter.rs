use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use regex::Regex;

pub struct MessageFilter {
    read_username: bool,
    max_chars: usize,
    cooldown: Duration,
    ignored_users: HashSet<String>,
    ignore_prefixes: Vec<String>,
    emote_re: Regex,
    url_re: Regex,
    ws_re: Regex,
    last_spoken: HashMap<String, Instant>,
}

impl MessageFilter {
    pub fn new(
        read_username: bool,
        max_chars: usize,
        cooldown_seconds: f64,
        ignored_users: HashSet<String>,
        ignore_prefixes: Vec<String>,
    ) -> Self {
        Self {
            read_username,
            max_chars,
            cooldown: Duration::from_secs_f64(cooldown_seconds.max(0.0)),
            ignored_users,
            ignore_prefixes,
            emote_re: Regex::new(r"\[emote:\d+:[^\]]+\]").expect("valid emote regex"),
            url_re: Regex::new(r"(?i)https?://\S+|www\.\S+").expect("valid url regex"),
            ws_re: Regex::new(r"\s+").expect("valid whitespace regex"),
            last_spoken: HashMap::new(),
        }
    }

    pub fn sanitize(&self, input: &str) -> String {
        let no_emotes = self.emote_re.replace_all(input.trim(), " ");
        let no_urls = self.url_re.replace_all(&no_emotes, " ");
        let collapsed = collapse_repeats(&no_urls, 3);
        self.ws_re.replace_all(&collapsed, " ").trim().to_string()
    }

    pub fn process(&mut self, username: &str, content: &str) -> Option<String> {
        self.process_at(username, content, Instant::now())
    }

    pub fn process_at(&mut self, username: &str, content: &str, now: Instant) -> Option<String> {
        let user_key = username.trim().to_lowercase();
        if user_key.is_empty() || self.ignored_users.contains(&user_key) {
            return None;
        }

        let raw = content.trim();
        if raw.is_empty() {
            return None;
        }
        if self.ignore_prefixes.iter().any(|p| raw.starts_with(p)) {
            return None;
        }

        let mut cleaned = self.sanitize(raw);
        if cleaned.is_empty() {
            return None;
        }

        if let Some(prev) = self.last_spoken.get(&user_key) {
            if now.duration_since(*prev) < self.cooldown {
                return None;
            }
        }
        self.last_spoken.insert(user_key, now);

        if cleaned.chars().count() > self.max_chars {
            let truncated: String = cleaned.chars().take(self.max_chars).collect();
            cleaned = truncated
                .rsplit_once(' ')
                .map(|(head, _)| head.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(truncated);
        }

        if self.read_username {
            Some(format!("{} \"{}\" dedi", username.trim(), cleaned))
        } else {
            Some(cleaned)
        }
    }
}

fn collapse_repeats(s: &str, max_run: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    let mut count = 0usize;
    for ch in s.chars() {
        if prev == Some(ch) {
            count += 1;
            if count <= max_run {
                out.push(ch);
            }
        } else {
            prev = Some(ch);
            count = 1;
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_filter(cooldown: f64, read_username: bool, max_chars: usize) -> MessageFilter {
        MessageFilter::new(
            read_username,
            max_chars,
            cooldown,
            HashSet::from(["botrix".to_string()]),
            vec!["!".to_string(), "/".to_string()],
        )
    }

    #[test]
    fn strips_kick_emotes_and_urls() {
        let mut f = make_filter(0.0, true, 200);
        let out = f.process(
            "Ahmet",
            "selam [emote:12345:KEKW] https://kick.com/test yayin guzel",
        );
        assert_eq!(out.as_deref(), Some("Ahmet \"selam yayin guzel\" dedi"));
    }

    #[test]
    fn collapses_repeated_characters() {
        let f = make_filter(0.0, false, 200);
        assert_eq!(f.sanitize("haaaaaahahaaaa"), "haaahahaaa");
    }

    #[test]
    fn blocks_ignored_users_and_commands() {
        let mut f = make_filter(0.0, true, 200);
        assert_eq!(f.process("BotRix", "selam"), None);
        assert_eq!(f.process("Veli", "!discord"), None);
        assert_eq!(f.process("Veli", "/timeout"), None);
        assert_eq!(f.process("Veli", "[emote:1:hi]"), None);
    }

    #[test]
    fn enforces_user_cooldown() {
        let mut f = make_filter(3.0, false, 200);
        let t0 = Instant::now();
        assert_eq!(f.process_at("Ali", "merhaba", t0).as_deref(), Some("merhaba"));
        assert_eq!(
            f.process_at("Ali", "tekrar", t0 + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            f.process_at("Ali", "gecti", t0 + Duration::from_secs(4)).as_deref(),
            Some("gecti")
        );
    }

    #[test]
    fn truncates_long_messages_on_word_boundary() {
        let mut f = make_filter(0.0, false, 12);
        assert_eq!(f.process("Ali", "bir iki uc dort").as_deref(), Some("bir iki uc"));
    }
}
