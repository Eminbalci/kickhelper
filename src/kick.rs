use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

const CHAT_EVENTS: &[&str] = &[
    r"App\Events\ChatMessageEvent",
    r"App\Events\ChatMessageSentEvent",
];
const DELETE_EVENT: &str = r"App\Events\MessageDeletedEvent";
const CLEAR_EVENT: &str = r"App\Events\ChatroomClearEvent";
const LIVE_EVENT: &str = r"App\Events\StreamerIsLive";
const OFFLINE_EVENT: &str = r"App\Events\StopStreamBroadcast";
const FOLLOW_EVENT: &str = r"App\Events\FollowersUpdated";
const SUB_EVENT: &str = r"App\Events\SubscriptionEvent";
const GIFT_SUB_EVENT: &str = r"App\Events\GiftedSubscriptionsEvent";
const HOST_EVENT: &str = r"App\Events\StreamHostEvent";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: Option<String>,
    pub username: String,
    pub content: String,
    pub is_privileged: bool,
    pub is_subscriber: bool,
    pub is_broadcaster: bool,
    pub is_moderator: bool,
    pub is_vip: bool,
    pub is_follower: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KickEvent {
    Chat(ChatMessage),
    MessageDeleted { message_id: String },
    ChatroomClear,
    StreamLive(bool),
    StreamAlert { kind: &'static str, text: String },
}

pub async fn fetch_chatroom_id(channel_slug: &str) -> Result<u64> {
    let slug = channel_slug.trim().trim_start_matches('@').to_lowercase();
    if slug.is_empty() {
        bail!("KICK_CHANNEL / --channel must not be empty");
    }

    let url = format!("https://kick.com/api/v2/channels/{slug}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?;

    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Referer", format!("https://kick.com/{slug}"))
        .send()
        .await
        .with_context(|| format!("failed to request Kick API for '{slug}'"))?;

    if resp.status().as_u16() == 403 {
        bail!(
            "Kick API returned 403 (Cloudflare) for '{slug}'. \
             Set KICK_CHATROOM_ID in .env or pass --chatroom-id."
        );
    }
    if !resp.status().is_success() {
        bail!("Kick API returned HTTP {} for '{slug}'", resp.status());
    }

    let body: Value = resp.json().await.context("invalid JSON from Kick API")?;
    let id = body
        .get("chatroom")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .with_context(|| format!("missing chatroom.id in Kick response for '{slug}'"))?;

    Ok(id)
}

pub async fn fetch_is_live(channel_slug: &str) -> Result<bool> {
    let slug = channel_slug.trim().trim_start_matches('@').to_lowercase();
    if slug.is_empty() {
        return Ok(false);
    }
    let url = format!("https://kick.com/api/v2/channels/{slug}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?;
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Referer", format!("https://kick.com/{slug}"))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Ok(false);
    }
    let body: Value = resp.json().await?;
    Ok(body.get("livestream").is_some_and(|v| !v.is_null()))
}

pub async fn fetch_followers_count(channel_slug: &str) -> Result<u64> {
    let slug = channel_slug.trim().trim_start_matches('@').to_lowercase();
    if slug.is_empty() {
        bail!("Kanal adi bos.");
    }
    let url = format!("https://kick.com/api/v2/channels/{slug}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?;
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Referer", format!("https://kick.com/{slug}"))
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("Kick API HTTP {}", resp.status());
    }
    let body: Value = resp.json().await?;
    body.get("followers_count")
        .or_else(|| body.get("follower_count"))
        .and_then(Value::as_u64)
        .context("followers_count alani bulunamadi")
}

pub fn parse_pusher_frame(raw: &str) -> Result<(String, Option<KickEvent>)> {
    let frame: Value = serde_json::from_str(raw)?;
    let event = frame
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    if event == LIVE_EVENT {
        return Ok((event, Some(KickEvent::StreamLive(true))));
    }
    if event == OFFLINE_EVENT {
        return Ok((event, Some(KickEvent::StreamLive(false))));
    }
    if event == FOLLOW_EVENT {
        let data: Value = match frame.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let count = data.get("followersCount").and_then(Value::as_u64);
        let text = match count {
            Some(c) => format!("Yeni takipçi! Toplam takipçi {c} oldu."),
            None => "Yeni bir takipçi geldi, hoş geldin!".to_string(),
        };
        return Ok((event, Some(KickEvent::StreamAlert { kind: "takip", text })));
    }
    if event == SUB_EVENT {
        let data: Value = match frame.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let user = data
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("Bir izleyici");
        let months = data.get("months").and_then(Value::as_u64).unwrap_or(1);
        let text = format!("{user} abone oldu! {months}. ay kutlu olsun!");
        return Ok((event, Some(KickEvent::StreamAlert { kind: "abone", text })));
    }
    if event == GIFT_SUB_EVENT {
        let data: Value = match frame.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let gifter = data
            .get("gifter_username")
            .and_then(Value::as_str)
            .unwrap_or("Bir izleyici");
        let count = data
            .get("gifted_usernames")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(1);
        let text = format!("{gifter}, {count} adet abonelik hediye etti! Çok teşekkürler!");
        return Ok((event, Some(KickEvent::StreamAlert { kind: "hediye", text })));
    }
    if event == HOST_EVENT {
        let data: Value = match frame.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let host = data
            .get("host_username")
            .and_then(Value::as_str)
            .unwrap_or("Bir yayıncı");
        let viewers = data
            .get("number_viewers")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let text = format!("{host}, {viewers} izleyici ile baskın yaptı! Hoş geldiniz!");
        return Ok((event, Some(KickEvent::StreamAlert { kind: "raid", text })));
    }
    if event == CLEAR_EVENT {
        return Ok((event, Some(KickEvent::ChatroomClear)));
    }

    if event == DELETE_EVENT {
        let data: Value = match frame.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => return Ok((event, None)),
        };
        let message_id = data
            .get("message")
            .and_then(|m| m.get("id"))
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        return Ok((
            event,
            message_id.map(|message_id| KickEvent::MessageDeleted { message_id }),
        ));
    }

    if !CHAT_EVENTS.contains(&event.as_str()) {
        return Ok((event, None));
    }

    let data: Value = match frame.get("data") {
        Some(Value::String(s)) => serde_json::from_str(s)?,
        Some(v) => v.clone(),
        None => return Ok((event, None)),
    };

    let sender = data.get("sender").or_else(|| data.get("user"));
    let Some(sender) = sender else {
        return Ok((event, None));
    };

    let id = data
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let username = sender
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let content = data
        .get("content")
        .or_else(|| data.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();

    if username.is_empty() || content.is_empty() {
        return Ok((event, None));
    }

    let (is_broadcaster, is_moderator, is_vip, is_subscriber, is_follower) = sender
        .get("identity")
        .and_then(|id| id.get("badges"))
        .and_then(Value::as_array)
        .map(|badges| {
            let mut br = false;
            let mut md = false;
            let mut vp = false;
            let mut sb = false;
            let mut fl = false;
            for b in badges {
                let t = b
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|s| s.to_lowercase());
                match t.as_deref() {
                    Some("broadcaster") => br = true,
                    Some("moderator") => md = true,
                    Some("vip") | Some("og") => vp = true,
                    Some("subscriber") | Some("founder") => sb = true,
                    Some("follower") => fl = true,
                    _ => {}
                }
            }
            (br, md, vp, sb, fl)
        })
        .unwrap_or((false, false, false, false, false));

    let is_privileged = is_broadcaster || is_moderator;

    Ok((
        event,
        Some(KickEvent::Chat(ChatMessage {
            id,
            username,
            content,
            is_privileged,
            is_subscriber,
            is_broadcaster,
            is_moderator,
            is_vip,
            is_follower,
        })),
    ))
}

pub async fn resolve_pusher_ws_url(chatroom_id: u64) -> Result<String> {
    let url = format!("https://web.kick.com/api/v1/realtime/channels/{chatroom_id}/chat/connection");
    let body = json!({
        "channel_id": chatroom_id,
        "client": {
            "id": format!("kick-ema-tts-{chatroom_id}"),
            "type": "web"
        },
        "capabilities": {
            "accepted_providers": [
                { "provider": "pusher" }
            ]
        }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .build()?;

    let resp = client
        .post(&url)
        .header("Origin", "https://kick.com")
        .header("Referer", "https://kick.com/")
        .json(&body)
        .send()
        .await
        .context("failed to negotiate Kick realtime connection")?;

    if !resp.status().is_success() {
        bail!("Kick realtime negotiation returned HTTP {}", resp.status());
    }

    let payload: Value = resp.json().await?;
    let connections = payload
        .get("data")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_array)
        .context("missing data.connections in Kick realtime response")?;

    for conn in connections {
        if conn.get("provider").and_then(Value::as_str) == Some("pusher") {
            let creds = conn.get("credentials").context("missing pusher credentials")?;
            let app_key = creds
                .get("app_key")
                .and_then(Value::as_str)
                .context("missing pusher app_key")?;
            let cluster = creds
                .get("cluster")
                .and_then(Value::as_str)
                .unwrap_or("us2");
            return Ok(format!(
                "wss://ws-{cluster}.pusher.com/app/{app_key}?protocol=7&client=js&version=8.4.0-rc2&flash=false"
            ));
        }
    }

    bail!("no pusher provider found in Kick realtime negotiation response")
}

pub async fn listen_forever(
    chatroom_id: u64,
    fallback_ws_url: &str,
    tx: mpsc::Sender<KickEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let channel_name = format!("chatrooms.{chatroom_id}.v2");
    let mut backoff = Duration::from_secs(1);

    while !*shutdown.borrow() {
        let ws_url = match resolve_pusher_ws_url(chatroom_id).await {
            Ok(url) => {
                info!("Negotiated live Kick Pusher endpoint.");
                url
            }
            Err(err) => {
                warn!("Realtime negotiation failed ({err}); using fallback WS URL.");
                fallback_ws_url.to_string()
            }
        };

        info!("Connecting to Kick WebSocket ({channel_name})...");
        match connect_async(&ws_url).await {
            Ok((ws_stream, _)) => {
                backoff = Duration::from_secs(1);
                let (mut write, mut read) = ws_stream.split();

                let sub_v2 = json!({
                    "event": "pusher:subscribe",
                    "data": {
                        "auth": "",
                        "channel": channel_name,
                    }
                });
                let sub_v1 = json!({
                    "event": "pusher:subscribe",
                    "data": {
                        "auth": "",
                        "channel": format!("chatrooms.{chatroom_id}"),
                    }
                });
                if let Err(err) = write.send(Message::Text(sub_v2.to_string().into())).await {
                    warn!("Failed to subscribe: {err}");
                } else {
                    let _ = write.send(Message::Text(sub_v1.to_string().into())).await;
                    info!("Subscribed to {channel_name} and chatrooms.{chatroom_id}");
                    let mut keepalive = tokio::time::interval(Duration::from_secs(45));
                    keepalive.tick().await; // consume immediate first tick
                    let mut last_rx = Instant::now();
                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    let _ = write.close().await;
                                    return;
                                }
                            }
                            _ = keepalive.tick() => {
                                if last_rx.elapsed() >= Duration::from_secs(120) {
                                    warn!("Kick WebSocket idle for {:?}; forcing reconnect...", last_rx.elapsed());
                                    let _ = write.close().await;
                                    break;
                                }
                                let ping = json!({"event": "pusher:ping", "data": {}});
                                if let Err(err) = write.send(Message::Text(ping.to_string().into())).await {
                                    warn!("Kick WebSocket keepalive ping failed ({err}); reconnecting...");
                                    break;
                                }
                            }
                            maybe_msg = read.next() => {
                                match maybe_msg {
                                    Some(Ok(Message::Text(text))) => {
                                        last_rx = Instant::now();
                                        info!("WS frame: {text}");
                                        match parse_pusher_frame(&text) {
                                            Ok((_event, Some(kick_ev))) => {
                                                if tx.send(kick_ev).await.is_err() {
                                                    return;
                                                }
                                            }
                                            Ok((event, None)) if event == "pusher:ping" => {
                                                let pong = json!({"event": "pusher:pong", "data": {}});
                                                if let Err(err) = write.send(Message::Text(pong.to_string().into())).await {
                                                    warn!("Failed to send pong: {err}");
                                                    break;
                                                }
                                            }
                                            Ok((event, None)) if event == "pusher_internal:subscription_succeeded" => {
                                                info!("Kick chat subscription confirmed for {channel_name}");
                                            }
                                            Ok((event, None)) if event == "pusher:error" => {
                                                warn!("Kick Pusher error frame: {text}");
                                            }
                                            Ok(_) => {}
                                            Err(err) => warn!("Failed to parse Pusher frame: {err}"),
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | None => {
                                        warn!("Kick WebSocket closed; reconnecting...");
                                        break;
                                    }
                                    Some(Ok(_)) => {
                                        last_rx = Instant::now();
                                    }
                                    Some(Err(err)) => {
                                        warn!("Kick WebSocket read error: {err}");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                warn!("Kick WebSocket connect error: {err}");
            }
        }

        if *shutdown.borrow() {
            return;
        }
        warn!("Reconnecting in {:?}...", backoff);
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_message_event() {
        let raw = r#"{
            "event": "App\\Events\\ChatMessageEvent",
            "data": "{\"id\":\"msg-1\",\"content\":\"selam chat\",\"sender\":{\"username\":\"Yigit\",\"identity\":{\"badges\":[{\"type\":\"moderator\"}]}}}"
        }"#;
        let (event, msg) = parse_pusher_frame(raw).unwrap();
        assert_eq!(event, r"App\Events\ChatMessageEvent");
        assert_eq!(
            msg,
            Some(KickEvent::Chat(ChatMessage {
                id: Some("msg-1".to_string()),
                username: "Yigit".to_string(),
                content: "selam chat".to_string(),
                is_privileged: true,
                is_subscriber: false,
                is_broadcaster: false,
                is_moderator: true,
                is_vip: false,
                is_follower: false,
            }))
        );
    }

    #[test]
    fn parses_legacy_sent_event_and_ping() {
        let legacy = r#"{
            "event": "App\\Events\\ChatMessageSentEvent",
            "data": {"message":"test","user":{"username":"Deniz"}}
        }"#;
        let (_, msg) = parse_pusher_frame(legacy).unwrap();
        assert_eq!(
            msg,
            Some(KickEvent::Chat(ChatMessage {
                id: None,
                username: "Deniz".to_string(),
                content: "test".to_string(),
                is_privileged: false,
                is_subscriber: false,
                is_broadcaster: false,
                is_moderator: false,
                is_vip: false,
                is_follower: false,
            }))
        );

        let ping = r#"{"event":"pusher:ping","data":{}}"#;
        let (event, msg) = parse_pusher_frame(ping).unwrap();
        assert_eq!(event, "pusher:ping");
        assert!(msg.is_none());
    }

    #[test]
    fn parses_message_deleted_and_clear_events() {
        let del = r#"{
            "event": "App\\Events\\MessageDeletedEvent",
            "data": "{\"id\":\"ev-1\",\"message\":{\"id\":\"msg-42\"}}"
        }"#;
        let (_, ev) = parse_pusher_frame(del).unwrap();
        assert_eq!(
            ev,
            Some(KickEvent::MessageDeleted {
                message_id: "msg-42".to_string()
            })
        );

        let clear = r#"{"event":"App\\Events\\ChatroomClearEvent","data":"{}"}"#;
        let (_, ev) = parse_pusher_frame(clear).unwrap();
        assert_eq!(ev, Some(KickEvent::ChatroomClear));
    }
}
