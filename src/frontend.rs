use std::collections::HashSet;

use normalizer_tr::{NormalizeOptions, Normalizer};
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

pub fn normalize_turkish(normalizer: &Normalizer, text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if is_unsafe_char(c) { ' ' } else { c })
        .collect();
    if cleaned.trim().is_empty() {
        return String::new();
    }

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
    out.join(" ")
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
    fn chunks_long_text_with_punctuation() {
        let text = "merhaba dünya. bugün yayın çok güzel geçecek, herkese iyi seyirler";
        let pieces = chunk_text(text, 1.0);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].0, format!("{text}."));
        assert_eq!(pieces[0].1, 0.0);
    }
}
