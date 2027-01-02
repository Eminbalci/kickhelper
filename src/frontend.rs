use std::collections::HashSet;
use std::sync::OnceLock;

use normalizer_tr::{NormalizeOptions, Normalizer};
use regex::{Captures, Regex};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const LETTERS_PER_SECOND: f32 = 18.0;
const MAX_SECONDS: f32 = 10.0;
const MAX_LETTERS: usize = 250;
const SENTENCE_PAUSE: f32 = 0.25;
const CLAUSE_PAUSE: f32 = 0.12;
const BLOCK_BYTES: usize = 8 * 1024;

fn is_turkish_letter(ch: char) -> bool {
    matches!(ch, 'ç' | 'ğ' | 'ı' | 'ö' | 'ş' | 'ü' | 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü')
}

fn map_typography(ch: char) -> &'static str {
    match ch {
        '\u{2019}' | '\u{2018}' | '\u{02BC}' | '\u{00B4}' | '`' => "'",
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' => "\"",
        '\u{2013}' | '\u{2014}' | '\u{2212}' => "-",
        '\u{2026}' => "...",
        _ => "",
    }
}

fn is_unsafe_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x00..=0x08 | 0x0B..=0x1F | 0x7F..=0x9F | 0x061C | 0x200E..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

fn currency_name_tr(code: &str) -> Option<&'static str> {
    match code.trim().to_uppercase().as_str() {
        "PLN" | "ZŁ" | "ZL" => Some("polonya zlotisi"),
        "EUR" | "€" => Some("euro"),
        "USD" | "$" => Some("dolar"),
        "GBP" | "£" => Some("sterlin"),
        "TRY" | "TL" | "₺" => Some("türk lirası"),
        "CHF" => Some("isviçre frangı"),
        "CAD" => Some("kanada doları"),
        "AUD" => Some("avustralya doları"),
        "JPY" | "¥" => Some("japon yeni"),
        "RUB" => Some("rus rublesi"),
        "SEK" => Some("isveç kronu"),
        "NOK" => Some("norveç kronu"),
        "DKK" => Some("danimarka kronu"),
        "CZK" => Some("çek korunası"),
        "HUF" => Some("macar forinti"),
        "RON" => Some("romen leyi"),
        "BGN" => Some("bulgar levası"),
        "UAH" => Some("ukrayna grivnası"),
        "AZN" => Some("azerbaycan manatı"),
        _ => None,
    }
}

fn u64_to_turkish(mut n: u64) -> String {
    const ONES: [&str; 10] = [
        "", "bir", "iki", "üç", "dört", "beş", "altı", "yedi", "sekiz", "dokuz",
    ];
    const TENS: [&str; 10] = [
        "", "on", "yirmi", "otuz", "kırk", "elli", "altmış", "yetmiş", "seksen", "doksan",
    ];
    if n == 0 {
        return "sıfır".to_string();
    }
    let below_1000 = |v: u64| -> String {
        let mut p = Vec::new();
        let h = v / 100;
        let t = (v % 100) / 10;
        let o = v % 10;
        if h == 1 {
            p.push("yüz");
        } else if h > 1 {
            p.push(ONES[h as usize]);
            p.push("yüz");
        }
        if t > 0 {
            p.push(TENS[t as usize]);
        }
        if o > 0 {
            p.push(ONES[o as usize]);
        }
        p.join(" ")
    };

    let mut parts = Vec::new();
    let scales: [(u64, &str); 3] = [(1_000_000_000, "milyar"), (1_000_000, "milyon"), (1_000, "bin")];
    for (div, label) in scales {
        if n >= div {
            let q = n / div;
            n %= div;
            if div == 1_000 && q == 1 {
                parts.push(label.to_string());
            } else {
                parts.push(format!("{} {label}", below_1000(q)));
            }
        }
    }
    if n > 0 {
        parts.push(below_1000(n));
    }
    parts.join(" ")
}

fn decimal_to_turkish(raw: &str) -> Option<String> {
    let normalized = raw.replace(',', ".");
    if let Some((int_s, frac_s)) = normalized.split_once('.') {
        let int_v = int_s.parse::<u64>().ok()?;
        let frac_trimmed = frac_s.trim_end_matches('0');
        if frac_trimmed.is_empty() {
            return Some(u64_to_turkish(int_v));
        }
        let leading_zeros = frac_trimmed.chars().take_while(|c| *c == '0').count();
        let rest_frac = &frac_trimmed[leading_zeros..];
        let mut frac_words: Vec<String> = (0..leading_zeros).map(|_| "sıfır".to_string()).collect();
        if !rest_frac.is_empty() {
            let frac_v = rest_frac.parse::<u64>().ok()?;
            frac_words.push(u64_to_turkish(frac_v));
        }
        Some(format!("{} virgül {}", u64_to_turkish(int_v), frac_words.join(" ")))
    } else {
        let v = normalized.parse::<u64>().ok()?;
        Some(u64_to_turkish(v))
    }
}

/// Converts currencies (e.g. `PLN`, `€`, `15.50 EUR`) and numbers into Turkish spoken words.
pub fn expand_numbers_and_currencies(text: &str) -> String {
    static SUFFIX_CUR: OnceLock<Regex> = OnceLock::new();
    static PREFIX_CUR: OnceLock<Regex> = OnceLock::new();
    static PLAIN_NUM: OnceLock<Regex> = OnceLock::new();
    static STANDALONE_CODE: OnceLock<Regex> = OnceLock::new();

    let suffix_re = SUFFIX_CUR.get_or_init(|| {
        Regex::new(r"(?i)\b(\d+(?:[.,]\d{1,2})?)\s*(PLN|zł|zl|EUR|USD|GBP|TRY|TL|CHF|CAD|AUD|JPY|RUB|SEK|NOK|DKK|CZK|HUF|RON|BGN|UAH|AZN|€|\$|£|₺|¥)\b?")
            .expect("suffix currency regex")
    });
    let prefix_re = PREFIX_CUR.get_or_init(|| {
        Regex::new(r"(?i)(€|\$|£|₺|¥|\b(?:PLN|EUR|USD|GBP|TRY|TL|CHF|CAD|AUD|JPY|RUB|SEK|NOK|DKK|CZK|HUF|RON|BGN|UAH|AZN))\s*(\d+(?:[.,]\d{1,2})?)\b")
            .expect("prefix currency regex")
    });
    let plain_num_re = PLAIN_NUM.get_or_init(|| {
        Regex::new(r"\b(\d+(?:[.,]\d{1,2})?)\b").expect("plain number regex")
    });
    let code_re = STANDALONE_CODE.get_or_init(|| {
        Regex::new(r"(?i)\b(PLN|EUR|USD|GBP|TRY|CHF|CAD|AUD|JPY|RUB|SEK|NOK|DKK|CZK|HUF|RON|BGN|UAH|AZN)\b")
            .expect("currency code regex")
    });

    let step1 = suffix_re.replace_all(text, |caps: &Captures| {
        let num = decimal_to_turkish(&caps[1]).unwrap_or_else(|| caps[1].to_string());
        if let Some(cur) = currency_name_tr(&caps[2]) {
            format!("{num} {cur}")
        } else {
            caps[0].to_string()
        }
    });
    let step2 = prefix_re.replace_all(&step1, |caps: &Captures| {
        let num = decimal_to_turkish(&caps[2]).unwrap_or_else(|| caps[2].to_string());
        if let Some(cur) = currency_name_tr(&caps[1]) {
            format!("{num} {cur}")
        } else {
            caps[0].to_string()
        }
    });
    let step3 = plain_num_re.replace_all(&step2, |caps: &Captures| {
        decimal_to_turkish(&caps[1]).unwrap_or_else(|| caps[0].to_string())
    });
    code_re
        .replace_all(&step3, |caps: &Captures| {
            currency_name_tr(&caps[1])
                .unwrap_or(&caps[0])
                .to_string()
        })
        .into_owned()
}

pub fn normalize_turkish(normalizer: &Normalizer, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if is_unsafe_char(c) { ' ' } else { c })
        .collect();
    if cleaned.trim().is_empty() {
        return String::new();
    }
    let cleaned = expand_numbers_and_currencies(&cleaned);

    let opts = NormalizeOptions::default();
    let mut blocks = Vec::new();
    let mut block = String::new();

    for word in cleaned.split_whitespace() {
        let extra = word.len() + 1;
        if !block.is_empty() && block.len() + extra > BLOCK_BYTES {
            blocks.push(std::mem::take(&mut block));
        }
        if !block.is_empty() {
            block.push(' ');
        }
        block.push_str(word);
    }
    if !block.is_empty() {
        blocks.push(block);
    }

    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        match normalizer.normalize(&b, &opts) {
            Ok(res) => out.push(res.normalized_text().to_string()),
            Err(_) => out.push(b),
        }
    }
    expand_numbers_and_currencies(&out.join(" "))
}

pub fn alphabet(text: &str, vocab: &HashSet<char>) -> String {
    let mut mapped = String::with_capacity(text.len());
    for ch in text.chars() {
        if is_unsafe_char(ch) {
            mapped.push(' ');
            continue;
        }
        let rep = map_typography(ch);
        if !rep.is_empty() {
            mapped.push_str(rep);
        } else if ch == 'İ' {
            mapped.push('i');
        } else if ch == 'I' {
            mapped.push('ı');
        } else {
            for lower in ch.to_lowercase() {
                mapped.push(lower);
            }
        }
    }

    let mut out = String::with_capacity(mapped.len());
    for ch in mapped.chars() {
        if is_turkish_letter(ch) {
            if vocab.contains(&ch) {
                out.push(ch);
            } else {
                out.push(' ');
            }
        } else {
            let stripped: String = ch.nfkd().filter(|c| !is_combining_mark(*c)).collect();
            if !stripped.is_empty() && stripped.chars().all(|c| vocab.contains(&c)) {
                out.push_str(&stripped);
            } else {
                out.push(' ');
            }
        }
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn finish_piece(piece: &str) -> String {
    let trimmed = piece.trim_end_matches(['"', '\'', ')']);
    if trimmed.ends_with(['.', '!', '?']) {
        piece.to_string()
    } else {
        format!(
            "{}.",
            piece.trim_end_matches([',', ';', ':', '-', ' '])
        )
    }
}

pub fn chunk_text(text: &str, speed: f32) -> Vec<(String, f32)> {
    let limit = ((LETTERS_PER_SECOND * MAX_SECONDS * speed).min(MAX_LETTERS as f32)).floor() as usize;
    let limit = limit.max(1);
    let mut pieces: Vec<(String, f32)> = Vec::new();
    let mut rest = text.trim();

    while !rest.is_empty() {
        let char_count = rest.chars().count();
        let (cut_byte, pause) = if char_count > limit {
            let limit_byte = rest
                .char_indices()
                .nth(limit)
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            let head = &rest[..limit_byte];

            let mut best: Option<(usize, f32)> = None;
            let bytes = head.as_bytes();
            let rest_bytes = rest.as_bytes();

            // 1. Sentence boundary followed by space
            for i in (0..bytes.len()).rev() {
                if matches!(bytes[i], b'.' | b'!' | b'?') {
                    let mut end = i + 1;
                    while end < bytes.len() && matches!(bytes[end], b'"' | b'\'' | b')') {
                        end += 1;
                    }
                    if end < rest_bytes.len() && rest_bytes[end] == b' ' {
                        best = Some((end, SENTENCE_PAUSE));
                        break;
                    }
                }
            }
            // 2. Clause boundary followed by space
            if best.is_none() {
                for i in (0..bytes.len()).rev() {
                    if matches!(bytes[i], b',' | b';' | b':') {
                        let end = i + 1;
                        if end < rest_bytes.len() && rest_bytes[end] == b' ' {
                            best = Some((end, CLAUSE_PAUSE));
                            break;
                        }
                    }
                }
            }
            // 3. Word boundary
            if best.is_none() {
                for i in (0..bytes.len()).rev() {
                    if bytes[i] != b' ' && i + 1 < rest_bytes.len() && rest_bytes[i + 1] == b' ' {
                        best = Some((i + 1, CLAUSE_PAUSE));
                        break;
                    }
                }
            }
            best.unwrap_or((limit_byte, 0.0))
        } else {
            (rest.len(), 0.0)
        };

        let piece = rest[..cut_byte].trim();
        rest = rest[cut_byte..].trim();
        if piece.chars().any(|c| c.is_alphabetic()) {
            pieces.push((finish_piece(piece), pause));
        }
    }

    if let Some(last) = pieces.last_mut() {
        last.1 = 0.0;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_turkish_casing_and_strips_accents() {
        let vocab: HashSet<char> = " abcdefghijklmnopqrstuvwxyzçğıöşü.!?,".chars().collect();
        assert_eq!(alphabet("İSTANBUL IŞIK café", &vocab), "istanbul ışık cafe");
    }

    #[test]
    fn expands_numbers_and_currencies_to_turkish_words() {
        assert_eq!(expand_numbers_and_currencies("1 PLN"), "bir polonya zlotisi");
        assert_eq!(expand_numbers_and_currencies("1,05 PLN"), "bir virgül sıfır beş polonya zlotisi");
        assert_eq!(expand_numbers_and_currencies("€15.50"), "on beş virgül beş euro");
        assert_eq!(expand_numbers_and_currencies("100,25 TL"), "yüz virgül yirmi beş türk lirası");
        assert_eq!(expand_numbers_and_currencies("2027"), "iki bin yirmi yedi");
        assert_eq!(expand_numbers_and_currencies("PLN geldi"), "polonya zlotisi geldi");
        assert_eq!(
            expand_numbers_and_currencies("Muhammet Emin B (1 PLN): Yayin harika!"),
            "Muhammet Emin B (bir polonya zlotisi): Yayin harika!"
        );
    }

    #[test]
    fn chunks_long_text_with_punctuation() {
        let text = "merhaba dünya. bugün yayın çok güzel geçecek, herkese iyi seyirler";
        let pieces = chunk_text(text, 1.0);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].0, format!("{text}."));
        assert_eq!(pieces[0].1, 0.0);
    }
}
