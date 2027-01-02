# KickHelper Autonomous Feature Loop Todo

- [x] Batch 1: Fix Turkish TTS decimal leading-zero bug (`1,05 PLN` -> `bir virgül sıfır beş polonya zlotisi`) in `src/frontend.rs` with unit test
- [x] Batch 2: Add `/alert-banner` & `/chat-highlight` overlay widgets, `POST /api/highlight` endpoint, Studio selector/preview/tests, and `!show` / `!show off` chat command support
- [x] Batch 3: Add quick Counter/Goal controls (`+1 Olum`, `+1 Win`, `+1 Loss`, `Sifirla`, `Goal +1/-1`) & Chat Highlight trigger in `Yayin, Bot & Sistem` tab
- [x] Batch 4: Expose `GET /api/clips` & `POST /api/clips/delete` + Recent Clips list in `Klip & OBS` tab (reusing existing `clip_engine.saved_clips()` & `delete_clip()`)
- [x] Batch 5: Verify (`cargo test`, `cargo build --release`), deploy to `C:\Users\muham\Desktop\kickhelper.exe`, HTTP smoke test, commit & push
