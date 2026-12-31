use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const OAUTH_REDIRECT_PORT: u16 = 8791;
pub const OAUTH_REDIRECT_URI: &str = "http://127.0.0.1:8791/callback";

/// Sends a message to a Kick channel chat using Kick's official public API (`POST /public/v1/chat`).
pub async fn send_kick_chat_message(
    access_token: &str,
    broadcaster_user_id: u64,
    content: &str,
) -> Result<()> {
    let token = access_token.trim();
    if token.is_empty() {
        bail!("Kick Chat Bot OAuth token bos.");
    }
    if broadcaster_user_id == 0 {
        bail!("Broadcaster User ID gecersiz (0).");
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        bail!("Gonderilecek chat mesaji bos.");
    }
    let msg: String = trimmed.chars().take(500).collect();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let payload = json!({
        "broadcaster_user_id": broadcaster_user_id,
        "content": msg,
        "type": "user"
    });

    let resp = client
        .post("https://api.kick.com/public/v1/chat")
        .bearer_auth(token)
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .context("Kick chat API istegi basarisiz")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Kick chat API hatasi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Validates and formats a broadcaster user ID string.
pub fn parse_broadcaster_id(raw: &str) -> Result<u64> {
    let id = raw
        .trim()
        .parse::<u64>()
        .with_context(|| format!("Gecersiz Broadcaster User ID: '{raw}'"))?;
    if id == 0 {
        bail!("Broadcaster User ID 0 olamaz.");
    }
    Ok(id)
}

#[derive(Debug, Clone)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub user_id: Option<u64>,
    pub username: Option<String>,
}

fn generate_pkce_pair() -> (String, String, String) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let mut h_ver = Sha256::new();
    h_ver.update(format!("kickhelper-verifier-{nanos}-{pid}").as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(h_ver.finalize());

    let mut h_chal = Sha256::new();
    h_chal.update(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(h_chal.finalize());

    let mut h_state = Sha256::new();
    h_state.update(format!("kickhelper-state-{nanos}-{pid}").as_bytes());
    let state = URL_SAFE_NO_PAD.encode(h_state.finalize())[..22].to_string();

    (verifier, challenge, state)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(url_decode(v));
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("Tarayici acilamadi")?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .context("Tarayici acilamadi")?;
    }
    Ok(())
}

/// Runs Kick OAuth 2.1 Authorization Code + PKCE login in the user's browser.
pub async fn run_kick_oauth_login(client_id: &str, client_secret: &str) -> Result<OAuthTokens> {
    let cid = client_id.trim();
    let csec = client_secret.trim();
    if cid.is_empty() || csec.is_empty() {
        bail!("Once Kick Client ID ve Client Secret girilmeli.");
    }

    let listener = TcpListener::bind(("127.0.0.1", OAUTH_REDIRECT_PORT))
        .await
        .with_context(|| {
            format!("OAuth callback portu ({OAUTH_REDIRECT_PORT}) acilamadi (baska uygulama kullaniyor olabilir)")
        })?;

    let (verifier, challenge, expected_state) = generate_pkce_pair();
    let auth_url = format!(
        "https://id.kick.com/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        url_encode(cid),
        url_encode(OAUTH_REDIRECT_URI),
        url_encode("chat:write user:read moderation:ban moderation:chat_message:manage channel:read channel:write"),
        url_encode(&challenge),
        url_encode(&expected_state),
    );

    open_in_browser(&auth_url)?;

    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(180), listener.accept())
        .await
        .context("Giris zaman asimina ugradi (3 dk).")?
        .context("OAuth callback baglanti hatasi")?;

    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await.unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or_default();
    let path_and_query = first_line.split_whitespace().nth(1).unwrap_or_default();
    let query = path_and_query.split_once('?').map(|(_, q)| q).unwrap_or("");

    let html_reply = |title: &str, msg: &str| {
        let body = format!(
            "<!doctype html><html lang='tr'><head><meta charset='utf-8'><title>{title}</title></head>\
             <body style='background:#0a0c0e;color:#eef2f3;font-family:Segoe UI,sans-serif;padding:40px;'>\
             <h2 style='color:#53fc18'>{title}</h2><p>{msg}</p></body></html>"
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };

    if let Some(err) = parse_query_param(query, "error") {
        let _ = stream
            .write_all(html_reply("Giris iptal edildi", &err).as_bytes())
            .await;
        bail!("Kick OAuth hatasi: {err}");
    }

    let state = parse_query_param(query, "state").unwrap_or_default();
    if state != expected_state {
        let _ = stream
            .write_all(html_reply("Guvenlik hatasi", "State dogrulanamadi.").as_bytes())
            .await;
        bail!("Kick OAuth state dogrulanamadi.");
    }

    let code = match parse_query_param(query, "code") {
        Some(c) if !c.is_empty() => c,
        _ => {
            let _ = stream
                .write_all(html_reply("Hata", "Yetkilendirme kodu alinamadi.").as_bytes())
                .await;
            bail!("Kick OAuth kodu alinamadi.");
        }
    };

    let _ = stream
        .write_all(
            html_reply(
                "Kick girisi basarili",
                "Bu sekmeyi kapatip KickHelper uygulamasina donebilirsin.",
            )
            .as_bytes(),
        )
        .await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;

    let form_body = format!(
        "grant_type=authorization_code&client_id={}&client_secret={}&redirect_uri={}&code_verifier={}&code={}",
        url_encode(cid),
        url_encode(csec),
        url_encode(OAUTH_REDIRECT_URI),
        url_encode(&verifier),
        url_encode(&code),
    );
    let token_resp = client
        .post("https://id.kick.com/oauth/token")
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .context("Kick token istegi basarisiz")?;

    if !token_resp.status().is_success() {
        let status = token_resp.status();
        let body = token_resp.text().await.unwrap_or_default();
        bail!("Kick token hatasi (HTTP {status}): {body}");
    }

    let token_json: Value = token_resp.json().await.context("Gecersiz token JSON")?;
    let access_token = token_json
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let refresh_token = token_json
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if access_token.is_empty() {
        bail!("Kick token yanitinda access_token yok.");
    }

    // Best-effort lookup of the logged-in user's broadcaster ID and channel name
    let (user_id, username) = fetch_current_user_info(&client, &access_token)
        .await
        .unwrap_or((None, None));

    Ok(OAuthTokens {
        access_token,
        refresh_token,
        user_id,
        username,
    })
}

async fn fetch_current_user_info(
    client: &reqwest::Client,
    access_token: &str,
) -> Result<(Option<u64>, Option<String>)> {
    let resp = client
        .get("https://api.kick.com/public/v1/users")
        .bearer_auth(access_token)
        .header("Accept", "application/json")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("users endpoint HTTP {}", resp.status());
    }
    let body: Value = resp.json().await?;
    let user_id = body
        .pointer("/data/0/user_id")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0);
    let username = body
        .pointer("/data/0/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((user_id, username))
}

#[cfg(test)]
mod tests {
    use super::{parse_broadcaster_id, parse_query_param, url_decode, url_encode};

    #[test]
    fn parses_valid_broadcaster_id_and_rejects_invalid() {
        assert_eq!(parse_broadcaster_id("31973038").unwrap(), 31973038);
        assert_eq!(parse_broadcaster_id("  123  ").unwrap(), 123);
        assert!(parse_broadcaster_id("0").is_err());
        assert!(parse_broadcaster_id("abc").is_err());
    }

    #[test]
    fn parses_and_decodes_oauth_query_params() {
        let q = "code=abc%20123&state=xyz_99&extra=1";
        assert_eq!(parse_query_param(q, "code").as_deref(), Some("abc 123"));
        assert_eq!(parse_query_param(q, "state").as_deref(), Some("xyz_99"));
        assert_eq!(url_decode(&url_encode("http://127.0.0.1:8791/callback")), "http://127.0.0.1:8791/callback");
    }
}
