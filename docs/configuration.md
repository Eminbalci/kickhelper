# Configuration Reference

All options can be supplied as CLI flags or environment variables (including `.env`).

| CLI Flag | Env Variable | Default | Validation / Notes |
| --- | --- | --- | --- |
| `--channel` | `KICK_CHANNEL` | `""` | Required unless `--chatroom-id`, `--list-devices`, or `--test-text` is set. |
| `--chatroom-id` | `KICK_CHATROOM_ID` | none | Numeric chatroom ID; bypasses Kick API lookup. |
| `--ws-url` | `KICK_WS_URL` | Kick US2 Pusher | WebSocket endpoint URL. |
| `--model-dir` | `EMA_MODEL_DIR` | `models` | Directory for ONNX files and `meta.json`. |
| `--fp16` | `EMA_FP16` | `false` | Downloads `fp16/sound.onnx` instead of fp32 `sound.onnx`. |
| `--speed` | `TTS_SPEED` | `1.0` | Range `0.25..=4.0`. |
| `--device` | `TTS_AUDIO_DEVICE` | default device | Output device index or case-insensitive name substring. |
| `--no-username` | `TTS_NO_USERNAME` | `false` | Omits `<username> dedi ki:` prefix. |
| `--max-chars` | `TTS_MAX_CHARS` | `240` | Must be `>= 1`. Truncates on word boundary. |
| `--max-queue-size` | `TTS_MAX_QUEUE_SIZE` | `25` | Must be `>= 1`. Drops newest messages when full. |
| `--delay-seconds` | `TTS_DELAY_SECONDS` | `3.0` | Must be `>= 0.0`. Cancels message if deleted in chat before delay elapses. |
| `--user-cooldown-seconds` | `TTS_USER_COOLDOWN_SECONDS` | `2.0` | Must be `>= 0.0`. |
| `--ignored-users` | `TTS_IGNORED_USERS` | `botrix,kickbot` | Comma-separated, case-insensitive. |
| `--ignore-prefixes` | `TTS_IGNORE_PREFIXES` | `!,/` | Comma-separated prefixes ignored before speaking. |
| `--skip-command` | `TTS_SKIP_COMMAND` | `!skip` | Empty disables skip command. Mod/broadcaster only. |
| `--list-devices` | - | `false` | Prints output device indices/names and exits. |
| `--test-text` | - | none | Speaks the provided text locally and exits. |
