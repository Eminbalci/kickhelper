# Kick WebSocket Protocol & OAuth

## Chatroom Lookup

- Endpoint: `GET https://kick.com/api/v2/channels/{slug}`
- Extracted JSON field: `chatroom.id` (positive integer).
- Fallback: If Cloudflare responds with HTTP `403`, pass `--chatroom-id` or set `KICK_CHATROOM_ID` (or enter it in the Web Dashboard).

## Pusher WebSocket

- Dynamic negotiation: `POST https://web.kick.com/api/v1/realtime/channels/{chatroom_id}/chat/connection` with `accepted_providers: [{"provider":"pusher"}]` returns the live `app_key` and `cluster`.
- Fallback URL: `wss://ws-us2.pusher.com/app/34bf7a0ff419a2a775b9?protocol=7&client=js&version=8.4.0-rc2&flash=false`
- Subscription payload:
  ```json
  {
    "event": "pusher:subscribe",
    "data": { "auth": "", "channel": "chatrooms.<chatroom_id>.v2" }
  }
  ```
- Keepalive: Responds to `pusher:ping` with `{"event":"pusher:pong","data":{}}`.
- Reconnect policy: Exponential backoff from `1s` up to `30s` on disconnect or socket error.

## Supported Events

| Pusher Event | Behavior |
| --- | --- |
| `App\Events\ChatMessageEvent` | Parsed into `ChatMessage` (sender, badges, content, message ID). |
| `App\Events\ChatMessageSentEvent` | Legacy alias for chat messages. |
| `App\Events\MessageDeletedEvent` | Removes matching message ID from the TTS delay queue without stalling later messages. |
| `App\Events\ChatroomClearEvent` | Clears pending delayed TTS messages cleanly. |
| `App\Events\StreamerIsLive` | Triggers auto-buffer start when `auto_buffer_on_live` is enabled. |
| Follow / Subscription events | Triggers soundboard SFX + TTS template and `/alert` + `/latest` overlays. |

## Sender, Roles & Privileged Commands

- Sender resolution: `data.sender.username` (fallback `data.user.username`) and `data.content` (fallback `data.message`).
- Badge inspection: `sender.identity.badges[].type` maps to `broadcaster`, `moderator`, `vip`/`og`, `subscriber`, `follower`.
- Privileged (`broadcaster` or `moderator`) chat commands:
  - `!skip` — cancels current ONNX synthesis and clears active playback buffer.
  - `!show <message>` — pins message to `/chat-highlight` overlay via `OverlayEvent::highlight`.
  - `!show off` / `!show gizle` — hides `/chat-highlight`.
- Co-stream support: Up to 5 additional Kick channels or numeric chatroom IDs can run parallel WebSocket listeners merged into the same TTS queue (optionally prefixed with channel name).

## Kick OAuth 2.1 (PKCE) & Bot API (`src/kick_bot.rs`)

- Initiated from the Web Dashboard (`Kick ile Giris Yap` -> `POST /api/action` `{"action":"oauth_login"}`).
- Supports automatic refresh on `401` and manual refresh (`Token Yenile`).
- Used for: updating category/game, updating stream title, permanent ban, timeout, unban, sending bot chat replies, fetching follower count for `/goal`, and channel point rewards.
