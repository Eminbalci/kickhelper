use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

fn compute_obs_auth(password: &str, salt: &str, challenge: &str) -> String {
    let mut h1 = Sha256::new();
    h1.update(password.as_bytes());
    h1.update(salt.as_bytes());
    let secret = B64.encode(h1.finalize());

    let mut h2 = Sha256::new();
    h2.update(secret.as_bytes());
    h2.update(challenge.as_bytes());
    B64.encode(h2.finalize())
}

/// Sends a single OBS WebSocket v5 request (e.g., `SaveReplayBuffer`, `StartReplayBuffer`, `SetCurrentProgramScene`).
pub async fn send_obs_request(port: u16, password: &str, request_type: &str) -> Result<()> {
    send_obs_request_with_data(port, password, request_type, None).await
}

/// Sends an OBS WebSocket v5 request with optional JSON `requestData`.
pub async fn send_obs_request_with_data(
    port: u16,
    password: &str,
    request_type: &str,
    request_data: Option<Value>,
) -> Result<()> {
    let url = format!("ws://127.0.0.1:{port}");
    let (ws, _) = connect_async(&url)
        .await
        .with_context(|| format!("OBS WebSocket ({url}) baglanilamadi"))?;
    let (mut write, mut read) = ws.split();

    // 1. Expect Hello (op: 0)
    let hello_raw = read
        .next()
        .await
        .context("OBS Hello mesaji alinamadi")?
        .context("OBS WS okuma hatasi")?;
    let hello: Value = serde_json::from_str(hello_raw.to_text()?)?;
    if hello.get("op").and_then(Value::as_u64) != Some(0) {
        bail!("Beklenmeyen OBS Hello cevabi: {hello}");
    }

    let mut identify_d = json!({
        "rpcVersion": 1,
        "eventSubscriptions": 0
    });
    if let Some(auth) = hello.pointer("/d/authentication") {
        let salt = auth.get("salt").and_then(Value::as_str).unwrap_or_default();
        let challenge = auth
            .get("challenge")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if password.is_empty() {
            bail!("OBS WebSocket sifresi gerekli.");
        }
        let token = compute_obs_auth(password, salt, challenge);
        identify_d["authentication"] = Value::String(token);
    }

    // 2. Send Identify (op: 1)
    let identify = json!({ "op": 1, "d": identify_d });
    write.send(Message::Text(identify.to_string().into())).await?;

    // 3. Expect Identified (op: 2)
    let identified_raw = read
        .next()
        .await
        .context("OBS Identified mesaji alinamadi")?
        .context("OBS WS kimlik dogrulama hatasi")?;
    let identified: Value = serde_json::from_str(identified_raw.to_text()?)?;
    if identified.get("op").and_then(Value::as_u64) != Some(2) {
        bail!("OBS kimlik dogrulama basarisiz (sifre yanlis olabilir).");
    }

    // 4. Send Request (op: 6)
    let mut req_d = json!({
        "requestType": request_type,
        "requestId": format!("kh-{request_type}")
    });
    if let Some(data) = request_data {
        req_d["requestData"] = data;
    }
    let req = json!({
        "op": 6,
        "d": req_d
    });
    write.send(Message::Text(req.to_string().into())).await?;

    // 5. Expect RequestResponse (op: 7)
    let resp_raw = read
        .next()
        .await
        .context("OBS yanit vermedi")?
        .context("OBS WS yanit hatasi")?;
    let resp: Value = serde_json::from_str(resp_raw.to_text()?)?;
    let ok = resp
        .pointer("/d/requestStatus/result")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ok {
        let comment = resp
            .pointer("/d/requestStatus/comment")
            .and_then(Value::as_str)
            .unwrap_or("Replay Buffer acik mi?");
        bail!("OBS {request_type} hatasi: {comment}");
    }

    let _ = write.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_deterministic_obs_auth_token() {
        let t1 = compute_obs_auth("secret", "salt123", "chal456");
        let t2 = compute_obs_auth("secret", "salt123", "chal456");
        assert_eq!(t1, t2);
        assert!(!t1.is_empty());
    }
}
