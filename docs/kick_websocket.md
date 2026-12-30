# Kick WebSocket Protocol

## Chatroom Lookup

- Endpoint: `GET https://kick.com/api/v2/channels/{slug}`
- Extracted JSON field: `chatroom.id` (positive integer).
- Fallback: If Cloudflare responds with HTTP `403`, pass `--chatroom-id` or set `KICK_CHATROOM_ID`.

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
- Supported chat events:
  - `App\Events\ChatMessageEvent`
  - `App\Events\ChatMessageSentEvent`
- Sender resolution: Reads `data.sender.username` (fallback `data.user.username`) and `data.content` (fallback `data.message`).
- Privilege detection: Checks `sender.identity.badges[].type` for `broadcaster` or `moderator` to authorize `!skip`.
