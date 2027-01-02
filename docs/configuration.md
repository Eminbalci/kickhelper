# Configuration Reference

Configuration comes from three sources:
1. CLI flags / environment variables (`.env`) for startup and headless CLI mode.
2. Persistent desktop session file `last_session.json` (auto-saved on changes; gitignored).
3. Runtime Web Dashboard updates via `POST /api/action` and `POST /api/style`.

## CLI Flags & Environment Variables

| CLI Flag | Env Variable | Default | Validation / Notes |
| --- | --- | --- | --- |
| `--channel` | `KICK_CHANNEL` | `""` | Kick channel slug. Required unless `--chatroom-id`, `--list-devices`, or `--test-text` is set. |
| `--chatroom-id` | `KICK_CHATROOM_ID` | none | Numeric chatroom ID; bypasses Kick v2 API lookup on Cloudflare `403`. |
| `--ws-url` | `KICK_WS_URL` | Kick US2 Pusher | WebSocket endpoint URL fallback. |
| `--headless` | - | `false` | Runs CLI-only mode without tray/Web Dashboard. |
| `--model-dir` | `EMA_MODEL_DIR` | `models` | Directory for ONNX files and `meta.json`. |
| `--fp16` | `EMA_FP16` | `false` | Downloads `fp16/sound.onnx` instead of fp32 `sound.onnx`. |
| `--speed` | `TTS_SPEED` | `1.0` | Range `0.25..=4.0`. |
| `--device` | `TTS_AUDIO_DEVICE` | default device | Output device index or case-insensitive name substring. |
| `--no-username` | `TTS_NO_USERNAME` | `false` | Omits username prefix when speaking chat messages. |
| `--max-chars` | `TTS_MAX_CHARS` | `240` | Must be `>= 1`. Truncates on word boundary. |
| `--max-queue-size` | `TTS_MAX_QUEUE_SIZE` | `25` | Must be `>= 1`. Drops newest messages when full. |
| `--delay-seconds` | `TTS_DELAY_SECONDS` | `3.0` | Must be `>= 0.0`. Cancels TTS if message is deleted before delay elapses. |
| `--user-cooldown-seconds` | `TTS_USER_COOLDOWN_SECONDS` | `2.0` | Must be `>= 0.0`. |
| `--ignored-users` | `TTS_IGNORED_USERS` | `botrix,kickbot` | Comma-separated, case-insensitive. |
| `--ignore-prefixes` | `TTS_IGNORE_PREFIXES` | `!,/` | Comma-separated prefixes ignored before speaking. |
| `--skip-command` | `TTS_SKIP_COMMAND` | `!skip` | Empty disables skip command. Mod/broadcaster only. |
| `--list-devices` | - | `false` | Prints output device indices/names and exits. |
| `--test-text` | - | none | Speaks the provided text locally and exits. |

## Persistent Session Keys (`last_session.json`)

| Group | Keys | Notes |
| --- | --- | --- |
| Kick Connection | `channel`, `chatroom_id_text` | Primary channel slug and optional chatroom ID override. |
| Co-Stream TTS | `costream_enabled`, `costream_channels`, `costream_prefix` | Comma/newline-separated partner slugs or IDs (max 5). |
| TTS Core | `speed`, `tts_volume`, `vip_speed_mult`, `delay_seconds`, `read_username`, `tts_msg_template`, `greeter_enabled`, `alerts_enabled`, `audio_overlay_only` | `tts_msg_template` supports `{user}` and `{message}`. `audio_overlay_only` routes all audio to `/audio`. |
| Ducking | `ducking_enabled`, `ducking_level` | Lowers configured background apps while TTS speaks. |
| Permissions | `tts_perms` (`broadcaster`, `moderator`, `vip`, `subscriber`, `follower`, `everyone`) | If `everyone` is `true`, all chatters are allowed; otherwise only checked roles are allowed. |
| Filters | `banned_words_csv`, `blacklist_users_csv` | Comma-separated filters. |
| Alerts & Webhook | `follow_alert`, `sub_alert`, `webhook_templates`, `donation_tts_template`, `donation_tts_no_msg_template`, `donation_sfx_file`, `donation_sfx_delay_secs` | Each `WebhookTemplate` stores `name`, `event`, `required_fields`, `template`, `sfx_file`, `sfx_delay_secs`, `show_overlay`. |
| Overlays | `overlay_style`, `overlay_per_widget` | Global default `OverlayStyle` plus map of route name -> widget-specific `OverlayStyle`. |
| Clip & OBS | `clip_output_text`, `clip_cfg`, `clip_delay_secs`, `clip_on_chat_command`, `auto_buffer_on_live`, `obs_ws_enabled`, `obs_ws_port`, `obs_ws_password`, `obs_scene_name`, `obs_auto_shorts`, `obs_watch_dir` | Real OBS password is persisted locally and never exposed unmasked in `GET /api/app`. |
| Growth & Bot | `goal_title`, `goal_current`, `goal_target`, `hype_enabled`, `minigames_enabled`, `soundboard_chat_enabled`, `soundboard_dir`, `soundboard_volume`, `chat_bot_broadcaster_id`, `chat_bot_client_id`, `chat_bot_client_secret`, `chat_bot_token`, `chat_bot_refresh_token`, `chat_bot_enabled`, `chat_bot_reply_clips`, `chat_bot_reply_polls` | Secret fields stay masked in the Web Dashboard. |
| System | `minimize_to_tray`, `windows_autostart` | Controls tray lifecycle and `HKCU\...\Run\KickHelper`. |

## Security Note

Never commit `last_session.json`, `profiles/`, or `.env` files to Git. They may contain Kick OAuth access/refresh tokens, client secrets, and OBS WebSocket passwords.
