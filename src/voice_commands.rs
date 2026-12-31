use regex::Regex;
use serde::{Deserialize, Serialize};

/// A user-defined spoken command template (e.g. `banla {username} {süre}` -> `/ban {username} {süre}`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VoiceCommandRule {
    pub pattern: String,
    pub action: String,
    pub enabled: bool,
}

impl Default for VoiceCommandRule {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            action: String::new(),
            enabled: true,
        }
    }
}

/// Built-in Turkish stream-management and moderation voice command templates.
pub fn default_voice_commands() -> Vec<VoiceCommandRule> {
    vec![
        VoiceCommandRule {
            pattern: "oyunu {oyun} yap".to_string(),
            action: "/oyun {oyun}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "kategoriyi {oyun} yap".to_string(),
            action: "/oyun {oyun}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "kategoriye {oyun} yap".to_string(),
            action: "/oyun {oyun}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "kategori {oyun} yap".to_string(),
            action: "/oyun {oyun}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "basligi {baslik} yap".to_string(),
            action: "/baslik {baslik}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "banla {username}".to_string(),
            action: "/ban {username}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "sustur {username} {sure}".to_string(),
            action: "/timeout {username} {sure}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "bani kaldir {username}".to_string(),
            action: "/unban {username}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "banini kaldir {username}".to_string(),
            action: "/unban {username}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "timeout kaldir {username}".to_string(),
            action: "/untimeout {username}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "sahneyi {sahne} yap".to_string(),
            action: "/sahne {sahne}".to_string(),
            enabled: true,
        },
        VoiceCommandRule {
            pattern: "{sahne} sahnesine gec".to_string(),
            action: "/sahne {sahne}".to_string(),
            enabled: true,
        },
    ]
}

/// Normalizes Turkish characters, casing, and trailing punctuation for resilient voice-transcript matching.
fn normalize_text(input: &str) -> String {
    input
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '"' | '\''))
        .to_lowercase()
        .replace('ı', "i")
        .replace('İ', "i")
        .replace('ğ', "g")
        .replace('ü', "u")
        .replace('ş', "s")
        .replace('ö', "o")
        .replace('ç', "c")
}

/// Compiles a template like `banla {username} {süre}` into a regex and ordered placeholder list.
fn compile_template(pattern: &str) -> Option<(Regex, Vec<String>)> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut regex_str = String::from("(?i)^\\s*");
    let mut placeholders = Vec::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '}') {
                let end = i + 1 + end_rel;
                let name: String = chars[i + 1..end].iter().collect();
                let name = name.trim().to_string();
                if !name.is_empty() {
                    placeholders.push(name);
                    // Allow multi-word captures (e.g. "Minecraft oynuyoruz", "Counter-Strike 2").
                    let _ = end;
                    regex_str.push_str(r"(.+?)");
                    i = end + 1;
                    continue;
                }
            }
        }
        if chars[i].is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            regex_str.push_str(r"\s+");
        } else {
            let norm = normalize_text(&chars[i].to_string());
            regex_str.push_str(&regex::escape(&norm));
            i += 1;
        }
    }
    regex_str.push_str(r"\s*$");

    let re = Regex::new(&regex_str).ok()?;
    Some((re, placeholders))
}

/// Matches a spoken transcript against enabled voice command rules and returns the expanded action string.
pub fn match_voice_command(
    rules: &[VoiceCommandRule],
    transcript: &str,
) -> Option<(VoiceCommandRule, String)> {
    let trimmed_input = transcript.trim();
    if trimmed_input.is_empty() {
        return None;
    }
    let norm_input = normalize_text(trimmed_input);

    for rule in rules {
        if !rule.enabled || rule.pattern.trim().is_empty() || rule.action.trim().is_empty() {
            continue;
        }
        let Some((re, placeholders)) = compile_template(&rule.pattern) else {
            continue;
        };
        if let Some(caps) = re.captures(&norm_input) {
            let mut expanded = rule.action.clone();
            for (idx, name) in placeholders.iter().enumerate() {
                if let Some(m) = caps.get(idx + 1) {
                    let val = m.as_str().trim();
                    let token = format!("{{{name}}}");
                    expanded = expanded.replace(&token, val);
                }
            }
            return Some((rule.clone(), expanded.trim().to_string()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{VoiceCommandRule, match_voice_command};

    #[test]
    fn expands_stream_management_templates() {
        let rules = super::default_voice_commands();
        let (_, game) = match_voice_command(&rules, "oyunu Minecraft yap").unwrap();
        assert_eq!(game, "/oyun minecraft");
        let (_, title) =
            match_voice_command(&rules, "başlığı Minecraft oynuyoruz yap").unwrap();
        assert_eq!(title, "/baslik minecraft oynuyoruz");
        let (_, unban) =
            match_voice_command(&rules, "banını kaldır Ahmet").unwrap();
        assert_eq!(unban, "/unban ahmet");
        let (_, untimeout) =
            match_voice_command(&rules, "timeout kaldır Mehmet").unwrap();
        assert_eq!(untimeout, "/untimeout mehmet");
        let (_, dotted) =
            match_voice_command(&rules, "Kategoriye Minecraft yap.").unwrap();
        assert_eq!(dotted, "/oyun minecraft");
    }

    #[test]
    fn expands_ban_command_with_placeholders() {
        let rules = vec![VoiceCommandRule {
            pattern: "banla {username} {süre}".to_string(),
            action: "/ban {username} {süre}".to_string(),
            enabled: true,
        }];
        let (_, expanded) = match_voice_command(&rules, "Banla BayGorunmez 10").unwrap();
        assert_eq!(expanded, "/ban baygorunmez 10");
    }

    #[test]
    fn ignores_disabled_and_non_matching_rules() {
        let rules = vec![
            VoiceCommandRule {
                pattern: "banla {username}".to_string(),
                action: "/ban {username}".to_string(),
                enabled: false,
            },
            VoiceCommandRule {
                pattern: "sustur {user} {sure}".to_string(),
                action: "/timeout {user} {sure}".to_string(),
                enabled: true,
            },
        ];
        assert!(match_voice_command(&rules, "banla ahmet").is_none());
        let (_, expanded) = match_voice_command(&rules, "Sustur Mehmet 60").unwrap();
        assert_eq!(expanded, "/timeout mehmet 60");
    }
}
