# Architecture

## Data Flow

```text
Kick Pusher WS (chatrooms.{id}.v2)
    -> parse_pusher_frame (src/kick.rs)
    -> mpsc::channel<ChatMessage> (cap: 128)
    -> skip check (broadcaster/moderator + !skip -> AtomicBool)
    -> MessageFilter::process (src/filter.rs)
    -> mpsc::channel<String> (cap: max_queue_size)
    -> ema-tts-worker thread (src/main.rs)
        -> EmaEngine::synthesize_stream (src/ema.rs)
            -> normalize_turkish + alphabet + chunk_text (src/frontend.rs)
            -> text.onnx -> build_plan -> sound.onnx -> decoder.onnx (windowed)
        -> AudioPlayer::push_mono (src/audio.rs, cpal)
```

## Concurrency Model

- **Tokio runtime:** Runs `kick::listen_forever`, OS `ctrl_c` signal handling, and message filtering.
- **Dedicated OS thread (`ema-tts-worker`):** Holds `EmaEngine` (ONNX sessions + `normalizer-tr`) and `AudioPlayer` (`cpal::Stream`) so blocking inference never stalls WebSocket pings.
- **Cancellation:** `Arc<AtomicBool>` stops both ONNX window decoding and drains/clears the `cpal` ring buffer on `!skip` or shutdown.
- **Backpressure:** Bounded `mpsc` channel drops incoming TTS utterances when full and logs a warning instead of growing unboundedly during chat raids.

## Error Handling & Edge Cases

- Kick API `403` returns an explicit error instructing the user to pass `--chatroom-id` / `KICK_CHATROOM_ID`.
- WebSocket disconnects trigger exponential backoff reconnection (1s to 30s).
- Model downloads write to `.part` temporary files before atomic rename to avoid corrupted partial ONNX files.
- `AudioPlayer` resamples linearly if the selected output device sample rate differs from `48000 Hz`.
