# Kick EMA Lightning - Buyume Ozellikleri Todo

- [x] Implement `src/features.rs`: HypeDetector, BannedWordFilter, FirstTimeGreeter, MiniGames (`!anket`, `!zar`, `!duello`, `!8ball`), StreamStats & Summary/Title generator
- [x] Implement `src/shorts_export.rs`: 9:16 vertical TikTok/Shorts/Reels `.mp4` exporter (`ffmpeg` + audio muxing) + clip sidecar `.json`/`.txt` chat context writer
- [x] Implement `src/overlay.rs`: Lightweight local HTTP/SSE OBS transparent browser-source overlay (`http://127.0.0.1:8790`)
- [x] Integrate Soundboard / alert WAV player (`cpal`) and badge-aware TTS priority/speed in `src/kick.rs`, `src/audio.rs`, and `src/gui.rs`
- [x] Add auto-buffer start when stream is live (`App\Events\StreamerIsLive` + `fetch_is_live`)
- [x] Add **Yayin** tab in `src/gui.rs` with controls for Hype trigger, Greeter, Banned Words, Mini Games, OBS Overlay, Soundboard, Stream Stats, and Summary export
- [ ] Verify unit tests with `cargo test`, build release, and copy to Desktop
