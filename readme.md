# KickHelper

Kick yayinlari icin **EMA Lightning** (ONNX) Turkce TTS, Medal tarzi anlik klip alici, 9:16 TikTok/Shorts/Reels donusturucu, OBS overlay ve sohbet etkilesim araclarini tek bir yerel Rust masaustu uygulamasinda birlestirir.

## Gereksinimler

- Rust (1.85+, `edition = 2024`)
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

# Kick chat okuma baslat
copy .env.example .env
# .env icinde KICK_CHANNEL degerini duzenle
cargo run --release
```

Cloudflare `403` engeli olursa chatroom ID'yi dogrudan ver:

```powershell
cargo run --release -- --chatroom-id 123456
```

## Modul Yapisi

- `src/config.rs`: CLI ve `.env` yapilandirmasi, dogrulama.
- `src/kick.rs`: Kick v2 API `chatroom_id` cozumleme ve Pusher WebSocket dinleyicisi (`chatrooms.{id}.v2`, auto-reconnect, `ping`/`pong`).
- `src/filter.rs`: Kick emote (`[emote:id:ad]`), URL, komut ve bot filtreleme, kullanici cooldown ve karakter siniri.
- `src/frontend.rs`: `normalizer-tr` ile Turkce metin normalizasyonu, NFKD alfabe esleme ve parcalama (chunking).
- `src/ema.rs`: `ort` (ONNX Runtime) ile 3 asamali EMA Lightning pipeline (`text.onnx`, `sound.onnx`, `decoder.onnx`) ve otomatik model indirme.
- `src/audio.rs`: `cpal` tabanli gercek zamanli ses cikisi, cihaz secimi ve `!skip` ile aninda durdurma.
- `src/gui.rs`: `eframe` / `egui` tabanli yerlesik masaustu arayuzu (**Kick TTS**, **Klip Alici** ve **Yayin** sekmeleri).
- `src/features.rs`: `HypeDetector`, `BannedWordFilter`, `FirstTimeGreeter`, `MiniGames` (`!anket`, `!oy`, `!anketkapat`, `!zar`, `!duello`, `!8ball`), `StreamStats` ve yayin ozeti/baslik/hashtag uretici.
- `src/shorts_export.rs`: Klip yanina otomatik `.json`/`.txt` chat baglami yazma ve `ffmpeg` ile `1080x1920` (9:16) TikTok/Shorts/Reels `.mp4` donusturucu.
- `src/overlay.rs`: OBS icin seffaf yerel Tarayici Kaynagi overlay sunucusu (`http://127.0.0.1:8790`).
- `src/clip_recorder.rs` & `src/voice_triggers.rs`: `allapp` projesinden uyarlanan Medal tarzi klip tamponu (`.avi` + `.wav` mikrofon kaydi, `F8` global kisayol, oyun/pencere etiketleme, yuksek ses, periyodik, kahkaha, anahtar kelime ve canli yayinda otomatik baslatma).
- `src/main.rs`: Native GUI, `--test-text`, `--list-devices` ve `--headless` CLI orkestratoru.

## Teknik Dokumantasyon

- [docs/architecture.md](docs/architecture.md)
- [docs/ema_onnx_pipeline.md](docs/ema_onnx_pipeline.md)
- [docs/kick_websocket.md](docs/kick_websocket.md)
- [docs/configuration.md](docs/configuration.md)

## Test

```powershell
cargo test
```
