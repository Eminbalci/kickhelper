# KickHelper

Kick yayinlari icin **EMA Lightning** (ONNX) Turkce TTS, Medal tarzi anlik klip alici, OBS WebSocket v5 Replay Buffer, 9:16 TikTok/Shorts/Reels donusturucu, yerel Whisper STT sesli komut & altyazi, Kick OAuth 2.1 sohbet/moderasyon botu ve OBS overlay araclarini tek bir yerel Rust masaustu uygulamasinda birlestirir.

## Gereksinimler

- Rust (1.85+, `edition = 2024`)
- `ffmpeg` (`PATH` icinde — 16:9 mux, 9:16 Shorts export ve `.srt` hardsub icin)
- Internet baglantisi (ilk calistirmada `ozcancelik/ema-lightning-onnx` modelleri `models/` klasorune otomatik indirilir)

## Kurulum ve Calistirma

```powershell
# Masaustu arayuzunu baslat
cargo run --release

# Headless CLI modunda calistir (pencere olmadan)
cargo run --release -- --headless --channel baygorunmez --chatroom-id 30633950

# Ses cikis cihazlarini listele (VB-Cable / OBS icin)
cargo run --release -- --list-devices

# Kick'e baglanmadan hizli Turkce ses testi
cargo run --release -- --test-text "Merhaba yayin, EMA Lightning Rust ile calisiyor!"

# Testleri calistir
cargo test
```

## Ozellikler

- **Kick TTS:** EMA Lightning ONNX Turkce TTS, ses seviyesi (`0-200%`), hiz, silinme kontrol gecikmesi, ardisik mesaj birlestirme, rol bazli yetkiler, kara liste (`Sustur`), Auto-Ducking, `TO 5dk` / `Ban` / `Sil` moderasyon butonlari.
- **Kick OAuth 2.1 (PKCE) & Yanit Botu:** Tarayicidan tek tikla giris + otomatik kanal baglantisi, otomatik `401` / manuel `refresh_token` yenileme, `!dc`/`!steam` ozel komutlar, canli izleyici/kategori/yayin suresi rozeti, kanal puani odulleri (`Listele` / `Olustur` / `Sil`).
- **Takip & Abone Ses + TTS Bildirimleri:** Her olay icin soundboard klasorunden secilen ses efekti, **Once Ses** (gecikme suresi ayarlanabilir) veya **Ayni Anda** modu, ozel `{text}` tesekkur sablonu ve **Test** butonu.
- **Sesli Yayin Yonetimi & Moderasyon (Secilebilir PTT / `Win+H`):** `oyunu {oyun} yap`, `basligi {baslik} yap`, `banla {username}`, `sustur {username} {sure}`, `banini kaldir {username}`, `timeout kaldir {username}`, `sahneyi {sahne} yap` + Turkce TTS geribildirim.
- **Yerel & Bulut Whisper STT + Altyazi:** `whisper-cli.exe` + GGML `.bin` (tamamen offline) veya Groq/OpenAI Whisper API; otomatik `.srt` ve gomulu `_sub.mp4` altyazi uretimi.
- **Klip Alici & OBS WebSocket v5:** Yerel tampon (WASAPI Loopback + mikrofon), gercek FPS, `F8` kisayol, 10s gecikmeli yakalama, OBS `SaveReplayBuffer` / `StartReplayBuffer` / `SetCurrentProgramScene`, OBS klasor izleyici (otomatik 9:16), 9:16 duzen secici (`Bulanik Arka Plan`, `Tam Ekran Kirpma`, `Webcam Ust / Oyun Alt`) + baslik bandi, 5sn akilli ses esigi kalibrasyonu.
- **OBS Overlay (`http://127.0.0.1:8790`):** Seffaf TTS karti, bildirimler, canli anket cubugu ve takipci/abone hedef cubugu.
- **Sistem Durumu & Tepsi:** Tek satir **Sistem Durumu** rozeti (`Kick OAuth`, `ffmpeg`, `Whisper`, `OBS` + **Kontrol Et**), tek tikla sistem tepsisi menusu (`Goster`, `TTS Sustur / Ac`, `Cikis`), cift tikla geri yukleme, anlik ayar kaydi (`last_session.json`) ve profil yonetimi (`profiles/`).

## Modul Yapisi

- `src/config.rs`: CLI ve `.env` yapilandirmasi.
- `src/kick.rs`: Kick v2 API `chatroom_id` cozumleme ve Pusher WebSocket dinleyicisi.
- `src/kick_bot.rs`: Kick OAuth 2.1 PKCE giris, `refresh_token`, chat mesaji, kategori/baslik guncelleme, ban/timeout/unban/mesaj silme, canli istatistikler ve kanal puani odulleri.
- `src/obs_ws.rs`: OBS WebSocket v5 istemcisi (SHA-256 kimlik dogrulama, Replay Buffer, sahne degistirme).
- `src/stt.rs`: Mikrofon kaydi, yerel `whisper-cli` / Groq Whisper STT, `.srt` uretimi ve `ffmpeg` hardsub.
- `src/voice_commands.rs`: Turkce uyumlu cok kelimeli sesli komut sablon motoru.
- `src/filter.rs`: Emote, URL, komut ve cooldown filtreleme.
- `src/frontend.rs` & `src/ema.rs`: `normalizer-tr` + `ort` EMA Lightning ONNX pipeline.
- `src/audio.rs` & `src/app_audio.rs`: `cpal` cikis, ses efekti oynatici, WASAPI Loopback ve per-app peak / auto-ducking.
- `src/features.rs`: HypeDetector, BannedWordFilter, FirstTimeGreeter, MiniGames (`!anket`, `!zar`, `!duello`, `!8ball`), CustomCommand, StreamReminder, StreamStats.
- `src/clip_recorder.rs`, `src/voice_triggers.rs`, `src/shorts_export.rs`: Klip tamponu, ses/kahkaha/anahtar kelime tetikleyicileri ve 9:16 Shorts export.
- `src/overlay.rs`: OBS tarayici kaynagi SSE overlay sunucusu.
- `src/gui.rs`: `eframe` / `egui` masaustu arayuzu ve sistem tepsisi.

## Teknik Dokumantasyon

- [docs/architecture.md](docs/architecture.md)
- [docs/ema_onnx_pipeline.md](docs/ema_onnx_pipeline.md)
- [docs/kick_websocket.md](docs/kick_websocket.md)
- [docs/configuration.md](docs/configuration.md)
