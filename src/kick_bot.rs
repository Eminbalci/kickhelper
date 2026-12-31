use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;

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

#[cfg(test)]
mod tests {
    use super::parse_broadcaster_id;

    #[test]
    fn parses_valid_broadcaster_id_and_rejects_invalid() {
        assert_eq!(parse_broadcaster_id("31973038").unwrap(), 31973038);
        assert_eq!(parse_broadcaster_id("  123  ").unwrap(), 123);
        assert!(parse_broadcaster_id("0").is_err());
        assert!(parse_broadcaster_id("abc").is_err());
    }
}
