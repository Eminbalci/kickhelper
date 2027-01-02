use std::collections::HashSet;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RevolutMailConfig {
    pub enabled: bool,
    pub imap_host: String,
    pub imap_port: u16,
    pub email: String,
    pub password: String,
    pub poll_secs: u32,
    pub sender_filter: String,
    pub announce_tts: bool,
    pub tts_template: String,
}

impl Default for RevolutMailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            email: String::new(),
            password: String::new(),
            poll_secs: 25,
            sender_filter: "revolut".to_string(),
            announce_tts: true,
            tts_template: "{sender} {amount} gonderdi! Tesekkurler!".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevolutDonation {
    pub uid: String,
    pub sender: String,
    pub amount: String,
    pub subject: String,
}

pub fn format_donation_tts(template: &str, sender: &str, amount: &str) -> String {
    let tpl = if template.trim().is_empty() {
        "{sender} {amount} gonderdi! Tesekkurler!"
    } else {
        template.trim()
    };
    tpl.replace("{sender}", sender).replace("{amount}", amount)
}

/// Extracts `(sender, amount)` from common English/Turkish Revolut incoming payment emails.
pub fn parse_revolut_email(subject: &str, body: &str) -> Option<(String, String)> {
    static AMOUNT_RE: OnceLock<Regex> = OnceLock::new();
    static FROM_RE: OnceLock<Regex> = OnceLock::new();
    static SENT_YOU_RE: OnceLock<Regex> = OnceLock::new();
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();

    let combined = format!("{subject}\n{body}");
    let amount_re = AMOUNT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)((?:€|\$|£|₺|zł)\s?\d+(?:[.,]\d{1,2})?|\d+(?:[.,]\d{1,2})?\s?(?:€|\$|£|₺|zł|zl|EUR|USD|GBP|TRY|TL|PLN|CHF|CAD|AUD|SEK|NOK|DKK|RON|HUF|CZK)\b|(?:EUR|USD|GBP|TRY|TL|PLN|CHF|CAD|AUD|SEK|NOK|DKK|RON|HUF|CZK)\s?\d+(?:[.,]\d{1,2})?)",
        )
        .expect("amount regex")
    });
    let from_re = FROM_RE.get_or_init(|| {
        Regex::new(r"(?i)\bfrom\s+([A-ZÇĞİÖŞÜa-zçğıöşü0-9@._' -]{2,40})")
            .expect("from regex")
    });
    let sent_you_re = SENT_YOU_RE.get_or_init(|| {
        Regex::new(r"(?i)([A-ZÇĞİÖŞÜa-zçğıöşü0-9@._' -]{2,40}?)\s+sent\s+you\b")
            .expect("sent_you regex")
    });
    let size_re = SIZE_RE.get_or_init(|| {
        Regex::new(r"(?i)([A-ZÇĞİÖŞÜa-zçğıöşü0-9@._' -]{2,40}?)\s+size\b")
            .expect("size regex")
    });

    let amount = amount_re
        .find(&combined)?
        .as_str()
        .trim()
        .to_string();

    let clean_name = |raw: &str| -> String {
        raw.trim()
            .trim_end_matches(|c: char| matches!(c, '.' | ',' | '!' | ':' | ';'))
            .trim()
            .to_string()
    };

    let sender = sent_you_re
        .captures(subject)
        .or_else(|| size_re.captures(subject))
        .or_else(|| from_re.captures(subject))
        .or_else(|| sent_you_re.captures(body))
        .or_else(|| size_re.captures(body))
        .or_else(|| from_re.captures(body))
        .and_then(|c| c.get(1))
        .map(|m| clean_name(m.as_str()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Bir izleyici".to_string());

    Some((sender, amount))
}

/// Checks whether a message looks like an incoming payment notification (and not outgoing).
pub fn is_incoming_payment(subject: &str, body: &str) -> bool {
    let low = format!("{subject} {body}").to_lowercase();
    let incoming_hit = low.contains("received")
        || low.contains("sent you")
        || low.contains("paid you")
        || low.contains("gonderdi")
        || low.contains("gönderdi")
        || low.contains("aldiniz")
        || low.contains("aldınız")
        || low.contains("incoming")
        || low.contains("transfer received");
    let outgoing_hit = low.contains("you sent")
        || low.contains("you paid")
        || low.contains("gonderdiniz")
        || low.contains("gönderdiniz");
    incoming_hit && !outgoing_hit
}

/// Fetches unseen emails matching `sender_filter` over TLS IMAP using Windows `.NET SslStream`.
/// Credentials are passed via process environment variables (never interpolated into script text).
#[cfg(windows)]
pub async fn fetch_unseen_revolut_emails(
    cfg: &RevolutMailConfig,
) -> Result<Vec<(String, String, String, String)>> {
    use std::os::windows::process::CommandExt;

    if cfg.imap_host.trim().is_empty()
        || cfg.email.trim().is_empty()
        || cfg.password.trim().is_empty()
    {
        bail!("IMAP sunucu, e-posta ve uygulama sifresi gerekli.");
    }

    let host = cfg.imap_host.trim().to_string();
    let port = cfg.imap_port.to_string();
    let email = cfg.email.trim().to_string();
    let pass = cfg.password.clone();
    let filter = if cfg.sender_filter.trim().is_empty() {
        "revolut".to_string()
    } else {
        cfg.sender_filter.trim().to_string()
    };

    let ps_script = r#"
$ErrorActionPreference = 'Stop'
$hostName = $env:KH_IMAP_HOST
$port = [int]$env:KH_IMAP_PORT
$user = $env:KH_IMAP_USER
$pass = $env:KH_IMAP_PASS
$filter = $env:KH_IMAP_FILTER

function Read-ImapTag($reader, $tag) {
    $lines = New-Object System.Collections.Generic.List[string]
    while ($true) {
        $line = $reader.ReadLine()
        if ($null -eq $line) { break }
        $lines.Add($line)
        if ($line.StartsWith("$tag OK") -or $line.StartsWith("$tag NO") -or $line.StartsWith("$tag BAD")) {
            break
        }
    }
    return $lines
}

$tcp = New-Object System.Net.Sockets.TcpClient($hostName, $port)
$tcp.ReceiveTimeout = 10000
$tcp.SendTimeout = 10000
$ssl = New-Object System.Net.Security.SslStream($tcp.GetStream(), $false)
$ssl.AuthenticateAsClient($hostName)
$reader = New-Object System.IO.StreamReader($ssl, [System.Text.Encoding]::UTF8)
$writer = New-Object System.IO.StreamWriter($ssl, [System.Text.Encoding]::ASCII)
$writer.AutoFlush = $true
$writer.NewLine = "`r`n"

try {
    $null = $reader.ReadLine()
    $escUser = $user.Replace('\', '\\').Replace('"', '\"')
    $escPass = $pass.Replace('\', '\\').Replace('"', '\"')
    $writer.WriteLine("a1 LOGIN `"$escUser`" `"$escPass`"")
    $loginRes = Read-ImapTag $reader 'a1'
    if (-not ($loginRes | Where-Object { $_ -like 'a1 OK*' })) {
        throw "IMAP giris basarisiz (uygulama sifresi kontrol et)."
    }
    $writer.WriteLine('a2 SELECT INBOX')
    $null = Read-ImapTag $reader 'a2'

    $escFilter = $filter.Replace('\', '\\').Replace('"', '\"')
    $writer.WriteLine("a3 UID SEARCH UNSEEN FROM `"$escFilter`"")
    $searchRes = Read-ImapTag $reader 'a3'
    $uids = @()
    foreach ($l in $searchRes) {
        if ($l -like '* SEARCH*') {
            $parts = ($l -replace '^\*\s+SEARCH\s*', '').Trim().Split(' ', [System.StringSplitOptions]::RemoveEmptyEntries)
            $uids = $parts
        }
    }
    if ($uids.Count -gt 8) {
        $uids = $uids[($uids.Count - 8)..($uids.Count - 1)]
    }
    $items = @()
    foreach ($uid in $uids) {
        $writer.WriteLine("a4 UID FETCH $uid (BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)] BODY.PEEK[TEXT]<0.2048>)")
        $fetchRes = Read-ImapTag $reader 'a4'
        $raw = ($fetchRes -join "`n")
        $subj = ''
        $from = ''
        foreach ($fl in $fetchRes) {
            if ($fl -match '^Subject:\s*(.*)$' -and $subj -eq '') { $subj = $matches[1].Trim() }
            if ($fl -match '^From:\s*(.*)$' -and $from -eq '') { $from = $matches[1].Trim() }
        }
        $items += [pscustomobject]@{
            uid = $uid
            from = $from
            subject = $subj
            body = $raw
        }
    }
    $writer.WriteLine('a5 LOGOUT')
    $null = Read-ImapTag $reader 'a5'
    if ($items.Count -eq 0) {
        Write-Output '[]'
    } else {
        ConvertTo-Json -InputObject @($items) -Compress -Depth 3
    }
} finally {
    $ssl.Dispose()
    $tcp.Dispose()
}
"#;

    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("powershell")
            .creation_flags(0x0800_0000)
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
            .env("KH_IMAP_HOST", host)
            .env("KH_IMAP_PORT", port)
            .env("KH_IMAP_USER", email)
            .env("KH_IMAP_PASS", pass)
            .env("KH_IMAP_FILTER", filter)
            .output()
    })
    .await??;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!(
            "{}",
            if stderr.is_empty() {
                "IMAP baglanti hatasi"
            } else {
                &stderr
            }
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() || stdout == "[]" {
        return Ok(Vec::new());
    }
    let val: serde_json::Value = serde_json::from_str(&stdout)?;
    let arr = val.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for item in arr {
        let uid = item.get("uid").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let from = item.get("from").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let subject = item.get("subject").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let body = item.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !uid.is_empty() {
            out.push((uid, from, subject, body));
        }
    }
    Ok(out)
}

#[cfg(not(windows))]
pub async fn fetch_unseen_revolut_emails(
    _cfg: &RevolutMailConfig,
) -> Result<Vec<(String, String, String, String)>> {
    bail!("IMAP kontrolu su an sadece Windows'ta destekleniyor.");
}

/// Filters raw fetched messages against `seen_uids`, returning only new incoming donations.
pub fn extract_new_donations(
    raw: Vec<(String, String, String, String)>,
    seen_uids: &mut HashSet<String>,
    seed_only: bool,
) -> Vec<RevolutDonation> {
    let mut out = Vec::new();
    for (uid, _from, subject, body) in raw {
        if !seen_uids.insert(uid.clone()) || seed_only {
            continue;
        }
        if !is_incoming_payment(&subject, &body) {
            continue;
        }
        if let Some((sender, amount)) = parse_revolut_email(&subject, &body) {
            out.push(RevolutDonation {
                uid,
                sender,
                amount,
                subject,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{extract_new_donations, format_donation_tts, parse_revolut_email};
    use std::collections::HashSet;

    #[test]
    fn parses_english_and_turkish_revolut_emails() {
        let (s1, a1) =
            parse_revolut_email("You received €15.50 from Ali Veli", "").expect("en from");
        assert_eq!(s1, "Ali Veli");
        assert_eq!(a1, "€15.50");

        let (s2, a2) =
            parse_revolut_email("Mehmet Demir sent you 25.00 EUR", "").expect("en sent you");
        assert_eq!(s2, "Mehmet Demir");
        assert_eq!(a2, "25.00 EUR");

        let (s3, a3) =
            parse_revolut_email("Ayse size 100,00 TL gonderdi", "").expect("tr size");
        assert_eq!(s3, "Ayse");
        assert_eq!(a3, "100,00 TL");

        let (s4, a4) = parse_revolut_email(
            "Payment received",
            "You've received 1 PLN from Muhammet Emin B",
        )
        .expect("pln push");
        assert_eq!(s4, "Muhammet Emin B");
        assert_eq!(a4, "1 PLN");
    }

    #[test]
    fn seeds_existing_uids_without_spamming() {
        let mut seen = HashSet::new();
        let raw = vec![(
            "42".to_string(),
            "no-reply@revolut.com".to_string(),
            "You received €10 from Test".to_string(),
            String::new(),
        )];
        assert!(extract_new_donations(raw.clone(), &mut seen, true).is_empty());
        assert!(extract_new_donations(raw, &mut seen, false).is_empty());

        let newer = vec![(
            "43".to_string(),
            "no-reply@revolut.com".to_string(),
            "You received €20 from YeniBagisci".to_string(),
            String::new(),
        )];
        let got = extract_new_donations(newer, &mut seen, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sender, "YeniBagisci");
        assert_eq!(got[0].amount, "€20");
        assert_eq!(
            format_donation_tts("{sender} {amount} atti!", &got[0].sender, &got[0].amount),
            "YeniBagisci €20 atti!"
        );
    }
}
