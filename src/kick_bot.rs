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

/// Refreshes an expired Kick OAuth access token using the stored `refresh_token`.
pub async fn refresh_kick_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<OAuthTokens> {
    let cid = client_id.trim();
    let csec = client_secret.trim();
    let rt = refresh_token.trim();
    if cid.is_empty() || csec.is_empty() || rt.is_empty() {
        bail!("Token yenilemek icin Client ID, Secret ve Refresh Token gerekli.");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let form_body = format!(
        "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
        url_encode(cid),
        url_encode(csec),
        url_encode(rt),
    );
    let resp = client
        .post("https://id.kick.com/oauth/token")
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .context("Kick token yenileme istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Token yenileme hatasi (HTTP {status}): {body}");
    }
    let json: Value = resp.json().await.context("Gecersiz token yaniti")?;
    let access_token = json
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let new_rt = json
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(rt)
        .to_string();
    if access_token.is_empty() {
        bail!("Yenileme yanitinda access_token yok.");
    }
    let (user_id, username) = fetch_current_user_info(&client, &access_token)
        .await
        .unwrap_or((None, None));
    Ok(OAuthTokens {
        access_token,
        refresh_token: new_rt,
        user_id,
        username,
    })
}

#[derive(Debug, Clone, Default)]
pub struct ChannelLiveStats {
    pub is_live: bool,
    pub viewer_count: u64,
    pub category_name: String,
    pub stream_title: String,
    pub started_at: Option<String>,
    pub followers_count: Option<u64>,
}

/// Fetches live viewer count, title, category, and start time for the broadcaster via `GET /public/v1/channels`.
pub async fn fetch_channel_live_stats(
    access_token: &str,
    broadcaster_id: u64,
) -> Result<ChannelLiveStats> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!("https://api.kick.com/public/v1/channels?broadcaster_user_id={broadcaster_id}");
    let resp = client
        .get(&url)
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("channels HTTP {}", resp.status());
    }
    let body: Value = resp.json().await?;
    let item = body.pointer("/data/0").unwrap_or(&Value::Null);
    let stream = item.get("stream").unwrap_or(&Value::Null);
    let is_live = stream.get("is_live").and_then(Value::as_bool).unwrap_or(false);
    let viewer_count = stream
        .get("viewer_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let category_name = item
        .pointer("/category/name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let stream_title = item
        .get("stream_title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let started_at = stream
        .get("start_time")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let followers_count = item
        .get("followers_count")
        .or_else(|| item.get("follower_count"))
        .and_then(Value::as_u64);
    Ok(ChannelLiveStats {
        is_live,
        viewer_count,
        category_name,
        stream_title,
        started_at,
        followers_count,
    })
}

#[derive(Debug, Clone)]
pub struct ChannelRewardInfo {
    pub id: String,
    pub title: String,
    pub cost: u64,
}

/// Lists channel point rewards via `GET /public/v1/channels/rewards`.
pub async fn list_channel_rewards(access_token: &str) -> Result<Vec<ChannelRewardInfo>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let resp = client
        .get("https://api.kick.com/public/v1/channels/rewards")
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Oduller alinamadi (HTTP {status}): {body}");
    }
    let body: Value = resp.json().await?;
    let mut out = Vec::new();
    if let Some(arr) = body.get("data").and_then(Value::as_array) {
        for r in arr {
            let id = r.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            let title = r.get("title").and_then(Value::as_str).unwrap_or_default().to_string();
            let cost = r.get("cost").and_then(Value::as_u64).unwrap_or(0);
            if !title.is_empty() {
                out.push(ChannelRewardInfo { id, title, cost });
            }
        }
    }
    Ok(out)
}

/// Creates a channel point reward via `POST /public/v1/channels/rewards`.
pub async fn create_channel_reward(
    access_token: &str,
    title: &str,
    cost: u64,
    prompt: &str,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let payload = json!({
        "title": title.trim(),
        "cost": cost.max(1),
        "description": prompt.trim(),
        "is_enabled": true,
        "is_user_input_required": false
    });
    let resp = client
        .post("https://api.kick.com/public/v1/channels/rewards")
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Odul olusturulamadi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Deletes a channel point reward via `DELETE /public/v1/channels/rewards/{id}`.
pub async fn delete_channel_reward(access_token: &str, reward_id: &str) -> Result<()> {
    let rid = reward_id.trim();
    if rid.is_empty() {
        bail!("Odul ID bos.");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!(
        "https://api.kick.com/public/v1/channels/rewards/{}",
        url_encode(rid)
    );
    let resp = client
        .delete(&url)
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Odul silinemedi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Searches Kick categories by name and returns the top match `(id, name)`.
pub async fn search_category_id(access_token: &str, query: &str) -> Result<(u64, String)> {
    let q = query.trim();
    if q.is_empty() {
        bail!("Kategori adi bos.");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!(
        "https://api.kick.com/public/v1/categories?q={}&limit=1",
        url_encode(q)
    );
    let resp = client
        .get(&url)
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await
        .context("Kick kategori aramasi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Kategori aramasi hatasi (HTTP {status}): {body}");
    }
    let body: Value = resp.json().await.context("Gecersiz kategori JSON")?;
    let id = body
        .pointer("/data/0/id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .with_context(|| format!("Kategori bulunamadi: '{q}'"))?;
    let name = body
        .pointer("/data/0/name")
        .and_then(Value::as_str)
        .unwrap_or(q)
        .to_string();
    Ok((id, name))
}

/// Updates the authenticated broadcaster's stream title and/or category via `PATCH /public/v1/channels`.
pub async fn update_channel_stream(
    access_token: &str,
    title: Option<&str>,
    category_id: Option<u64>,
) -> Result<()> {
    let mut payload = serde_json::Map::new();
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        payload.insert("stream_title".to_string(), Value::String(t.to_string()));
    }
    if let Some(cid) = category_id {
        payload.insert("category_id".to_string(), json!(cid));
    }
    if payload.is_empty() {
        bail!("Guncellenecek baslik veya kategori yok.");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let resp = client
        .patch("https://api.kick.com/public/v1/channels")
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .json(&Value::Object(payload))
        .send()
        .await
        .context("Kick kanal guncelleme istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Kanal guncelleme hatasi (HTTP {status}): {body}");
    }
    Ok(())
}

async fn resolve_user_id_by_slug(client: &reqwest::Client, access_token: &str, slug: &str) -> Result<u64> {
    let url = format!(
        "https://api.kick.com/public/v1/channels?slug={}",
        url_encode(slug.trim().trim_start_matches('@'))
    );
    let resp = client
        .get(&url)
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await
        .context("Kullanici ID sorgusu basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Kullanici bulunamadi (HTTP {status}): {body}");
    }
    let body: Value = resp.json().await.context("Gecersiz kanal JSON")?;
    body.pointer("/data/0/broadcaster_user_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .with_context(|| format!("'{slug}' icin user_id bulunamadi"))
}

/// Bans or times out a user via `POST /public/v1/moderation/bans`.
pub async fn moderate_ban_or_timeout(
    access_token: &str,
    broadcaster_id: u64,
    username: &str,
    duration_minutes: Option<u32>,
    reason: Option<&str>,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let target_id = resolve_user_id_by_slug(&client, access_token, username).await?;
    let mut payload = json!({
        "broadcaster_user_id": broadcaster_id,
        "user_id": target_id
    });
    if let Some(mins) = duration_minutes {
        payload["duration"] = json!(mins.clamp(1, 10080));
    }
    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        payload["reason"] = Value::String(r.to_string());
    }
    let resp = client
        .post("https://api.kick.com/public/v1/moderation/bans")
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .context("Kick ban/timeout istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Moderasyon hatasi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Removes a ban or timeout for a user via `DELETE /public/v1/moderation/bans`.
pub async fn moderate_unban(
    access_token: &str,
    broadcaster_id: u64,
    username: &str,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let target_id = resolve_user_id_by_slug(&client, access_token, username).await?;
    let payload = json!({
        "broadcaster_user_id": broadcaster_id,
        "user_id": target_id
    });
    let resp = client
        .delete("https://api.kick.com/public/v1/moderation/bans")
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .context("Kick unban istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Ban kaldirma hatasi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Deletes a single chat message via `DELETE /public/v1/chat/{message_id}`.
pub async fn delete_chat_message(access_token: &str, message_id: &str) -> Result<()> {
    let mid = message_id.trim();
    if mid.is_empty() {
        bail!("Mesaj ID bos.");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!("https://api.kick.com/public/v1/chat/{}", url_encode(mid));
    let resp = client
        .delete(&url)
        .bearer_auth(access_token.trim())
        .header("Accept", "application/json")
        .send()
        .await
        .context("Kick mesaj silme istegi basarisiz")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Mesaj silme hatasi (HTTP {status}): {body}");
    }
    Ok(())
}

/// Executes an expanded voice/bot action (`/oyun`, `/baslik`, `/ban`, `/timeout`, `/unban`, `/untimeout`, `/sil`, or plain chat message).
pub async fn dispatch_command_action(
    access_token: &str,
    broadcaster_id: u64,
    action: &str,
) -> Result<String> {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        bail!("Bos komut.");
    }
    let lower = trimmed.to_lowercase();

    for prefix in ["/baslik ", "/title "] {
        if lower.starts_with(prefix) {
            let new_title = trimmed[prefix.len()..].trim();
            update_channel_stream(access_token, Some(new_title), None).await?;
            return Ok(format!("Yayın başlığı güncellendi: {new_title}"));
        }
    }
    for prefix in ["/oyun ", "/game ", "/kategori ", "/category "] {
        if lower.starts_with(prefix) {
            let query = trimmed[prefix.len()..].trim();
            let (cat_id, cat_name) = search_category_id(access_token, query).await?;
            update_channel_stream(access_token, None, Some(cat_id)).await?;
            return Ok(format!("Oyun değişti: {cat_name}"));
        }
    }
    if lower.starts_with("/ban ") {
        let rest = trimmed["/ban ".len()..].trim();
        let mut parts = rest.splitn(2, char::is_whitespace);
        let user = parts.next().unwrap_or_default().trim();
        let reason = parts.next().map(str::trim);
        moderate_ban_or_timeout(access_token, broadcaster_id, user, None, reason).await?;
        return Ok(format!("Kalıcı ban atıldı: {user}"));
    }
    if lower.starts_with("/timeout ") {
        let rest = trimmed["/timeout ".len()..].trim();
        let mut parts = rest.split_whitespace();
        let user = parts.next().unwrap_or_default();
        let mins = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(5);
        moderate_ban_or_timeout(access_token, broadcaster_id, user, Some(mins), None).await?;
        return Ok(format!("{user} kullanıcısına {mins} dakika timeout atıldı."));
    }
    for prefix in ["/unban ", "/banac "] {
        if lower.starts_with(prefix) {
            let user = trimmed[prefix.len()..].trim();
            moderate_unban(access_token, broadcaster_id, user).await?;
            return Ok(format!("Ban kaldırıldı: {user}"));
        }
    }
    if lower.starts_with("/untimeout ") {
        let user = trimmed["/untimeout ".len()..].trim();
        moderate_unban(access_token, broadcaster_id, user).await?;
        return Ok(format!("Timeout kaldırıldı: {user}"));
    }
    for prefix in ["/sil ", "/delete "] {
        if lower.starts_with(prefix) {
            let msg_id = trimmed[prefix.len()..].trim();
            delete_chat_message(access_token, msg_id).await?;
            return Ok("Mesaj silindi.".to_string());
        }
    }

    send_kick_chat_message(access_token, broadcaster_id, trimmed).await?;
    Ok(format!("Sohbete gönderildi: {trimmed}"))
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
