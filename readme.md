# KickHelper

Kick yayinlari icin **tamamen yerel Rust** tabanli, **headless Web arayuzlu** (sistem tepsisi + tarayici dashboard) yayin yardimcisi. EMA Lightning (ONNX) Turkce TTS, Turkce sayi ve para birimi okuma motoru, coklu kanal ortak yayin TTS, goruntusuz OBS `/audio` kaynagi, coklu sablonlu Webhook & TTS API, 14+ bagimsiz ozellestirilebilir OBS overlay widget'i, anlik klip alici, OBS WebSocket v5 Replay Buffer, 9:16 TikTok/Shorts/Reels donusturucu ve Kick OAuth 2.1 sohbet/moderasyon botunu tek bir calistirilabilir dosyada (`kickhelper.exe`) birlestirir.

## Gereksinimler

- Rust `1.85+` (`edition = 2024`, Windows'ta test edildi: `rustc 1.97.1`)
- `ffmpeg` (`PATH` icinde; 16:9 mux, 9:16 Shorts export ve `.srt` hardsub icin)
- Internet baglantisi (ilk calistirmada `ozcancelik/ema-lightning-onnx` modelleri `models/` klasorune otomatik indirilir)

## Kurulum ve Calistirma

```powershell
# Release derlemesi
cargo build --release

# Headless uygulamayi baslat (sistem tepsisi + http://127.0.0.1:8790/dashboard)
cargo run --release

# CLI headless modda calistir (GUI/tepsi olmadan)
cargo run --release -- --headless --channel baygorunmez --chatroom-id 30633950

# Ses cikis cihazlarini listele (VB-Cable / OBS icin)
cargo run --release -- --list-devices

# Kick'e baglanmadan hizli Turkce ses testi
cargo run --release -- --test-text "1,05 PLN ve 15.50 EUR test mesaji."

# Tum birim testlerini calistir
cargo test
```

Uygulama acilisinda tarayici otomatik **acilmaz**. Sistem tepsisindeki ikon uzerinden `Web Dashboard Ac` secenegiyle veya dogrudan `http://127.0.0.1:8790/dashboard` adresinden arayuze ulasilir. Masaustu kopyasi ve Windows otomatik baslatma icin:

- Masaustu exe yolu: `C:\Users\muham\Desktop\kickhelper.exe`
- Windows Run anahtari: `HKCU:\Software\Microsoft\Windows\CurrentVersion\Run` -> `KickHelper`
- Ayar kayit dosyasi: `last_session.json` (git tarafindan yok sayilir; OAuth token ve secret icerir)

## Ozellikler

### 1. Headless Web Dashboard (`http://127.0.0.1:8790/dashboard`)
- Yerel `eframe`/`egui` penceresi tamamen gizlidir (`with_visible(false)`, `with_taskbar(false)`). Tum yonetim 4 sekmeli Web arayuzunden yapilir.
- `balcioglu.tr` ilhamli koyu (varsayilan) ve acik tema secenegi (`localStorage` uzerinde kalici), `Instrument Serif`, `Plus Jakarta Sans` ve `JetBrains Mono` tipografi.
- Her kart ve ayarda aciklayici alt metinler (`.hint` / `.hint-top`).

### 2. Turkce EMA Lightning TTS & Ortak Yayin
- Yerel ONNX tabanli 48 kHz Turkce TTS (`models/text.onnx`, `sound.onnx`, `decoder.onnx`).
- **Sayi ve Para Birimi Okuma Motoru (`src/frontend.rs`):** `0`–`999 milyar` arasi tam sayilar, ondalikli sayilar (`1,05` -> `bir virgül sıfır beş`, basindaki sifirlar korunur) ve 19 para birimi (`PLN`/`zł`/`zl` -> `polonya zlotisi`, `EUR`/`€`, `USD`/`$`, `TRY`/`TL`/`₺`, `GBP`, `CHF` vb.) hem `normalizer-tr` oncesi hem sonrasi sozel Turkceye cevrilir.
- **Mesaj Okuma Sablonu:** `{user}` ve `{message}` yer tutuculariyla ozel okuma formati.
- **Rol Bazli TTS Izni:** `Herkes` seciliyse tum izleyiciler okunur; `Herkes` kapaliysa yalnizca secili roller (`Yayinci`, `Mod`, `VIP/OG`, `Abone`, `Takipci`) okunur.
- **Ortak Yayin TTS (Coklu Kanal):** 5 adede kadar partner Kick kanali veya chatroom ID eklenerek tek yayin gibi dinleme ve istege bagli kanal oneki.
- **OBS `/audio` Goruntusuz Ses Kaynagi:** `Sesleri sadece OBS /audio overlay'inde cal` acildiginda tum TTS ve soundboard sesleri bellek ici WAV/dosya uzerinden `/audio-data/<id>` ile OBS'e aktarilir. Sessiz Web Audio keepalive (`gain = 0.00001`, ~`-100 dB`) ile OBS ses kanali surekli acik tutulur; gorunur buton yoktur.
- **Filtreler ve Kontroller:** Ses seviyesi (`0-200%`), konusma hizi, VIP hiz carpani, silinme kontrol gecikmesi, yeni izleyici karsilama (`greeter`), Auto-Ducking, yasakli kelimeler, kara liste ve `!skip`.
- **Not:** Whisper tabanli sesli komut ozelligi devre disidir. `src/stt.rs` yalnizca klip `.srt` altyazi uretimi icin korunur.

### 3. Coklu Sablonlu Webhook & TTS API
- Dis uygulamalardan (MacroDroid, bot, otomasyon) `POST /api/webhook` (alias: `/api/tts`, `/api/donation`) adresine herhangi bir JSON gonderilebilir.
- Sistem `event` eslesmesi (`exact > "*"`) ve `required_fields` sayisina gore **en ozel** sablonu otomatik secip `{alan}` degerlerini doldurur.
- Varsayilan sablonlar: `Bagis (Mesajli)`, `Bagis (Mesajsiz)`, `Genel TTS`.
- Son 25 cagri `GET /api/webhook-log` ve Web arayuzundeki **Son Webhook Kayitlari** panelinden gorulur.

### 4. OBS Overlay & Studio (`http://127.0.0.1:8790`)
- 16 rota: `/`, `/tts`, `/audio`, `/alert`, `/alert-banner`, `/chat-highlight`, `/donation`, `/poll`, `/goal`, `/chat`, `/latest`, `/feed`, `/ticker`, `/counter`, `/timer`, `/emote-wall`.
- **Bagimsiz Per-Overlay Ayarlari:** Her overlay icin genel varsayilandan bagimsiz gorunum (`preset`, `accent`, `text_color`, `bg_color`, `bg_opacity`, `border_width`, `blur_px`, `shadow`), tipografi (`font`, `font_size`, `font_weight`, `uppercase`), olcu ve konum (`size_pct`, `radius`, `padding_px`, `max_width_px`, `position`, `offset_x`, `offset_y`), animasyon (`animation`, `anim_dir`) ve **widget'a ozel** alanlar (`last_session.json` -> `overlay_per_widget`).
- **Chat Highlight (`!show`):** Moderator/yayinci `!show <mesaj>` yazarak mesaji `/chat-highlight` overlay'inde buyuk kart olarak sabitler; `!show off` veya `!show gizle` ile kapatir.

### 5. Klip Alici, Son Klipler & OBS WebSocket v5
- RAM tamponlu ekran kaydi + WASAPI Loopback + mikrofon (`.wav`), global kisayol (`F6`–`F10`, `V`, `B`, `X`), chat `!klip`, yuksek ses, kahkaha, sistem sesi ve periyodik tetikleyiciler, 5sn ses kalibrasyonu.
- **Son Kaydedilen Klipler:** `GET /api/clips` ve Web arayuzunde son 10 klibi listeleme ve silme (`clip_delete`).
- **OBS WebSocket v5:** Replay Buffer baslat/kaydet, sahne degistirme ve izlenen klasordeki yeni kliplerden otomatik 9:16 Shorts export.
- Windows'ta arka plan `ffmpeg` kontrolleri `CREATE_NO_WINDOW` (`0x0800_0000`) ile calistirilir; konsol hatasi (`0x800700e8`) uretmez.

### 6. Kick OAuth 2.1, Moderasyon & Buyume Araclari
- PKCE giris akisi, otomatik/manuel `refresh_token`, oyun/baslik degistirme, ban/timeout/unban, chate mesaj gonderme.
- Takipci hedefi (`/goal` + `Kanaldan Cek`), Subathon sayaci (`/timer`), hizli sayaclar (`+1 Olum`, `+1 Win`, `+1 Loss`, `Sayac Sifirla`, `Goal +1/-1`), Hype dedektoru, mini oyunlar (`!anket`, `!zar`, `!duello`, `!8ball`), soundboard (`!ses`).

## Modul Yapisi

| Dosya | Gorev |
| --- | --- |
| `src/main.rs` | Uygulama giris noktasi, CLI/headless akis ve `ema-tts-worker` thread'i. |
| `src/config.rs` | CLI bayraklari ve `.env` yapilandirmasi. |
| `src/kick.rs` | Kick v2 API `chatroom_id` cozumleme ve Pusher WebSocket dinleyicisi. |
| `src/kick_bot.rs` | Kick OAuth 2.1 PKCE, `refresh_token`, moderasyon, kategori/baslik, istatistik ve oduller. |
| `src/frontend.rs` | Turkce sayi/para birimi genisletme, `normalizer-tr`, alfabe filtresi ve metin bolme. |
| `src/ema.rs` | ONNX Runtime (`ort`) EMA Lightning motoru ve pencere tabanli vocoder akisi. |
| `src/filter.rs` | Emote/URL temizleme, cooldown, tekrarlanan harf kisaltma ve komut filtreleme. |
| `src/audio.rs` | `cpal` ses cikisi, resampling ve soundboard/alert oynatici. |
| `src/app_audio.rs` | WASAPI Loopback ve uygulama bazli ses zirve / auto-ducking takibi. |
| `src/overlay.rs` | Yerel HTTP/SSE sunucusu, `STUDIO_HTML`, `WIDGET_HTML`, `OverlayStyle`, Webhook motoru ve ses akisi cache'i. |
| `src/gui.rs` | Gizli `eframe` ana dongusu, sistem tepsisi, backend komut yonlendiricisi, ayar kaliciligi ve Web durum senkronizasyonu. |
| `src/clip_recorder.rs` | RAM kare tamponu, ses kaydi, tetikleyici yonetimi ve disk klip listesi. |
| `src/voice_triggers.rs` | Yuksek ses, kahkaha ve anahtar kelime dedektorleri. |
| `src/shorts_export.rs` | `ffmpeg` ile 9:16 dikey klip donusturucu ve sidecar JSON/TXT yazici. |
| `src/obs_ws.rs` | OBS WebSocket v5 istemcisi (SHA-256 auth, Replay Buffer, sahne gecisi). |
| `src/features.rs` | `HypeDetector`, `BannedWordFilter`, `FirstTimeGreeter`, `MiniGames`, `CustomCommand`, `StreamReminder`, `StreamStats`. |
| `src/stt.rs` | Klip `.srt` altyazi uretimi (Whisper sesli komutlar devre disi). |
| `src/voice_commands.rs` | Sesli komut sablon yapisi (aktif degil; uyumluluk ve testler icin korunur). |

## Teknik Dokumantasyon

- [docs/architecture.md](docs/architecture.md) — Genel mimari, veri akisi ve eszamanlilik modeli.
- [docs/web_dashboard.md](docs/web_dashboard.md) — Headless Web Dashboard sekmeleri, tema token'lari ve sistem tepsisi.
- [docs/overlays.md](docs/overlays.md) — 16 overlay rotasi, `OverlayStyle` evrensel ve widget'a ozel alanlar, SSE olaylari.
- [docs/api_reference.md](docs/api_reference.md) — Tum HTTP/SSE endpoint'leri, Webhook sablon eslesme kurallari ve JSON ornekleri.
- [docs/configuration.md](docs/configuration.md) — CLI bayraklari, `.env` degiskenleri ve `last_session.json` alanlari.
- [docs/ema_onnx_pipeline.md](docs/ema_onnx_pipeline.md) — EMA Lightning ONNX tensor kontratlari ve Turkce metin on isleme.
- [docs/kick_websocket.md](docs/kick_websocket.md) — Kick v2/v1 API ve Pusher WebSocket protokolu.
