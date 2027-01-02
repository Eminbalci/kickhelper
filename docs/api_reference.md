# HTTP & SSE API Reference

Base URL: `http://127.0.0.1:8790`

## Health, State & Read Endpoints

| Method | Path | Response |
| --- | --- | --- |
| `GET` | `/api/health` | JSON status: `ok`, `chat_connected`, `chatroom_id`, `tts_muted`, `audio_overlay_only`, `clip_buffering`, `webhook_templates_count`, `overlay_overrides_count`. |
| `GET` | `/api/app` | Full `WebAppState` snapshot used to hydrate the Web Dashboard (secrets stay masked). |
| `GET` | `/api/state` | `OverlaySnapshot`: `style`, `per_widget`, `goal`, `poll`, `counters`, `latest`, `timer`, `highlight`, `recent_events`. |
| `GET` | `/api/clips` | JSON array of last 10 saved clips (`path`, `size_mb`, `trigger`, `duration_secs`, `created_at`). |
| `GET` | `/api/webhook-log` | JSON array of the last 25 webhook calls. |
| `GET` | `/audio-data/<id>` | Serves synthesized WAV (`audio/wav`) or soundboard file from rolling `AudioStore` cache (`404` if evicted). |
| `GET` | `/events` (alias `/stream`) | Server-Sent Events stream emitting `OverlayEvent` JSON frames (`data: {...}\n\n`). |

## Multi-Template Webhook & TTS API

Endpoints: `POST /api/webhook` (aliases: `POST /api/tts`, `POST /api/donation`).

### Template Matching Algorithm (`match_webhook_template`)

1. Reads optional `event` string from JSON body (defaults to `"donation"` on `/api/donation`).
2. Filters templates where `tpl.event` matches exactly (case-insensitive) OR is `"*"` / empty.
3. Requires every comma-separated key in `tpl.required_fields` to exist and be non-empty.
4. Scores candidates: `score = (exact_event ? 1000 : 0) + required_fields.len()`.
5. Picks the highest-scoring template and replaces every `{field}` token in `tpl.template`.

### Default Templates

| Name | Event | Required Fields | Template |
| --- | --- | --- | --- |
| `Bagis (Mesajli)` | `donation` | `sender, amount, message` | `{sender}, {amount} gönderdi: {message}` |
| `Bagis (Mesajsiz)` | `donation` | `sender, amount` | `{sender}, {amount} gönderdi. Teşekkürler!` |
| `Genel TTS` | `*` | `text` | `{text}` |

### Examples

```json
POST /api/webhook
{
  "event": "donation",
  "sender": "Muhammet Emin B",
  "amount": "1,05 PLN",
  "message": "Yayin harika!"
}
```

```json
POST /api/tts
{
  "text": "Merhaba yayin!"
}
```

## Control Endpoints

### `POST /api/style`
Updates either global `style` (`widget: "all"`) or a per-overlay override (`widget: "chat"` etc.). Pass `{"widget":"chat","reset":true}` to delete an override and revert to global defaults. Per-widget updates do **not** overwrite global `style`.

### `POST /api/goal`
```json
{ "title": "TAKIPCI HEDEFI", "current": 42, "target": 100, "visible": true }
```

### `POST /api/timer`
Supports any combination of `label` (`string`), `remaining_secs` (`i64`), `add_secs` (`i64`), `running` (`bool`).

### `POST /api/highlight`
```json
{ "user": "YAYINCI", "text": "Bu mesaj ekranda!", "visible": true }
```
Send `{"visible": false}` to clear `/chat-highlight`.

### `POST /api/test`
Dispatches synthetic preview events. Supported `kind` values:
`tts`, `follow`, `sub`, `clip`, `donation`, `chat`, `emote`, `highlight`, `death`, `win`, `loss`, `counter_reset`, `timer_start`, `timer_pause`.

### `POST /api/action`
Sends a `WebAction` to the backend. Key `action` values:
- `connect`, `disconnect`, `oauth_login`, `refresh_token`
- `speak`, `skip`, `mute`, `set_tts`, `update_settings`, `costream_sync`
- `bot_action`, `fetch_followers`
- `clip_start`, `clip_stop`, `clip_save`, `clip_delete` (`text`: reverse index string), `clip_calibrate`
- `obs_save_replay`, `obs_start_replay`, `obs_set_scene`
- `set_autostart`, `save_overlay_style`, `webhook_dispatch`
