# Architecture

## High-Level Component Graph

```text
Kick Pusher WS (main channel + up to 5 co-stream channels)
    -> parse_pusher_frame (src/kick.rs)
    -> ui_tx / backend event loop (src/gui.rs)
        -> !skip / !show / !klip / !ses / !anket / !zar / !duello / !8ball
        -> BannedWordFilter + RolePermissions::allows + MessageFilter::process (src/filter.rs)
        -> delay queue (deleted-message cancellation)
        -> ema-tts-worker thread (src/main.rs / src/gui.rs)
            -> normalize_turkish + expand_numbers_and_currencies (src/frontend.rs)
            -> alphabet + chunk_text (src/frontend.rs)
            -> text.onnx -> build_plan -> sound.onnx -> decoder.onnx (src/ema.rs)
            -> AudioPlayer::push_mono (src/audio.rs, cpal)  [PC output]
            OR encode_wav_i16_mono -> AudioStore -> /audio-data/<id> -> SSE "audio"  [OBS /audio]

External Webhook (MacroDroid / bot)
    -> POST /api/webhook (or /api/tts, /api/donation) (src/overlay.rs)
    -> match_webhook_template (exact event > "*", more required_fields > fewer)
    -> render_webhook_template ({field} substitution)
    -> webhook_log ring buffer (last 25 entries)
    -> WebAction::webhook_dispatch -> optional SFX + TTS + /donation or /alert SSE

Web Dashboard (http://127.0.0.1:8790/dashboard)
    -> GET /api/app, /api/state, /api/health, /api/clips, /api/webhook-log
    -> POST /api/action, /api/style, /api/goal, /api/timer, /api/highlight, /api/test
    -> EventSource /events (SSE live push)
```

## Concurrency Model

- **Headless `eframe` main thread (`src/gui.rs`):** Window is permanently hidden (`with_visible(false)`, `with_taskbar(false)`, `1x1`). Processes system tray events, `UiMsg` queue, global clip hotkeys, and persists `last_session.json`.
- **Tokio runtime:** Runs Kick Pusher WebSocket listeners (primary + co-stream), Kick OAuth/API requests, OBS WebSocket v5 client, and the local HTTP/SSE server (`127.0.0.1:8790`).
- **Dedicated TTS worker thread:** Holds `EmaEngine` (ONNX Runtime sessions + `normalizer-tr`) and `AudioPlayer` (`cpal::Stream`) so blocking inference never stalls WebSocket pings or HTTP responses.
- **Clip engine threads (`src/clip_recorder.rs`):** Captures screen JPEG frames into a bounded RAM ring buffer alongside optional WASAPI Loopback and microphone PCM streams.
- **Audio routing (`AudioStore`):** When `audio_overlay_only` is enabled, synthesized 16-bit mono WAV buffers and soundboard files are stored in a bounded rolling cache (`VecDeque`) served at `/audio-data/<id>` and triggered via SSE `kind: "audio"`.

## State Synchronization & Snapshot Isolation

- `WebAppState` (`Arc<Mutex<WebAppState>>`): Live snapshot of backend settings, OAuth status, clip telemetry, recent clips (`extra.clips`), and webhook templates exposed at `GET /api/app`.
- `OverlaySnapshot` (`Arc<Mutex<OverlaySnapshot>>`): Live state of global `style`, per-widget `per_widget` overrides, `goal`, `poll`, `counters`, `latest`, `timer`, `highlight`, and `webhook_log` exposed at `GET /api/state` and hydrated on OBS Browser Source connect.
- **Style isolation invariant:** When a broadcast `OverlayEvent` has `kind: "style"` and `tag` set to a specific widget name (e.g. `"chat"`), the snapshot listener MUST NOT overwrite the global `st.style`. Only `tag: None | "" | "all"` updates `st.style`.
- **Hydration guard in Web UI:** The dashboard waits until `GET /api/app` returns a non-empty `extra` object before marking `hydrated = true`, avoiding default-value races on startup.

## Error Handling & Platform Notes

- **Windows child processes:** `kickhelper.exe` uses `windows_subsystem = "windows"` in release builds. Every spawned CLI process (e.g. `ffmpeg -version`) MUST set `stdin(Stdio::null())` and `creation_flags(0x0800_0000)` (`CREATE_NO_WINDOW`) to avoid `0x800700e8` errors.
- **Kick API `403`:** Cloudflare blocks return an explicit error instructing the user to set `--chatroom-id` / `KICK_CHATROOM_ID`.
- **WebSocket reconnect:** Disconnects trigger exponential backoff reconnection (1s to 30s).
- **Model downloads:** Downloaded to `.part` temporary files before atomic rename to prevent corrupted ONNX artifacts.
- **Audio resampling:** `AudioPlayer` resamples linearly if the selected output device differs from `48000 Hz`.
- **Serialization limit:** `sync_web_state()` constructs `extra` with `serde_json::Map::new()` rather than a single giant `serde_json::json!({...})` macro invocation to stay well below Rust's default recursion limit.
