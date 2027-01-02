# Web Dashboard

URL: `http://127.0.0.1:8790/dashboard` (alias: `http://127.0.0.1:8790/studio`).

`kickhelper.exe` runs strictly headless on Windows: the native `eframe` window is hidden (`with_visible(false)`, `with_taskbar(false)`), and the browser does **not** auto-open on startup. Open the dashboard via the system tray menu (`Web Dashboard Ac`) or directly in any browser.

## Theme & Typography

Inspired by `balcioglu.tr` (warm editorial minimalism):

- **Default Theme:** Dark (`data-theme="dark"`), toggleable to Light (`localStorage["kh_theme"]`).
- **Dark tokens:** canvas `#0E0E0D`, surface `#171715`, subtle `#20201D`, accent `#E07A4F`, text `#F2EFE9`, muted `#8A847D`, hairline `rgba(242, 239, 233, 0.10)`.
- **Light tokens:** canvas `#F8F7F4`, surface `#FFFFFF`, subtle `#EFECE6`, accent `#C2572B`, text `#141413`, muted `#78716C`, hairline `rgba(20, 20, 19, 0.10)`.
- **Fonts:** `Instrument Serif` (headings/brand), `Plus Jakarta Sans` (UI copy), `JetBrains Mono` (badges, counters, endpoints, JSON).
- **Helper subtexts:** Every card and control group explains its behavior using `.hint` / `.hint-top`.

## Tabs

### 1. `TTS & Canli Chat`
- Primary Kick channel connection (`slug` + optional `chatroom_id`), `Baglan` / `Kes`, OAuth badge.
- **Ortak Yayin TTS (Coklu Kanal):** Enable/disable, channel prefix toggle, up to 5 partner Kick slugs/IDs.
- **Ses & TTS Ayarlari:** Volume (`0-200%`), speed, VIP speed multiplier, delete-check delay, `Mesaj Okuma Sablonu` (`{user}`, `{message}`), `Sesleri sadece OBS /audio overlay'inde cal`, username reading, new viewer greeter, follow/sub alerts, Auto-Ducking + level.
- **Kimler Okuyabilsin (TTS):** `Herkes` checked allows everyone; unchecked restricts TTS strictly to checked roles (`Yayinci`, `Mod`, `VIP/OG`, `Abone`, `Takipci`).
- **Filtreler & Hizli Test:** Banned words CSV, blacklist users CSV, quick speak textarea, `Atla (!skip)`, `TTS Sustur`.
- **Canli Chat & TTS Akisi:** Currently spoken utterance card, live feed list, and `Akisi Temizle` button.

### 2. `Klip & OBS`
- Live telemetry: buffer RAM (MB), buffered frames, buffer state, microphone peak meter.
- Actions: `Buffer Baslat`, `Buffer Durdur`, `Anlik Klip Al`, `5sn Kalibre`.
- Settings: output folder, global hotkey (`F6`–`F10`, `V`, `B`, `X`), buffer duration (`5-60s`), FPS (`5-30`), scale (`25-100%`), JPEG quality (`30-95`), auto-buffer on live, mic `.wav`, WASAPI Loopback.
- Auto-triggers: chat `!klip`, high sound + threshold, laughter + sensitivity, system audio + threshold, capture delay (`0-20s`), periodic clip (`0-300s`).
- OBS WebSocket v5: enable Replay Buffer, port, password, `Replay Kaydet`, `Replay Baslat`, scene switcher, auto 9:16 Shorts export, watch folder.
- **Son Kaydedilen Klipler:** Shows up to 10 most recent clips from `GET /api/clips` (`extra.clips`) with file name, size (MB), duration, trigger reason, and `Sil` button.

### 3. `Overlay Studio`
- **Overlay Ayarlari:** Target selector (`Duzenlenen Overlay`), override status pill (`Genel` / `Ozel Ayar` / `Varsayilan`), `Varsayilana Sifirla`.
- Universal controls: preset, accent/text/bg colors, opacity, border width, blur, shadow, font, font size, weight, uppercase, scale, corner radius, padding, max width, 9-grid position, X/Y offset, animation & direction.
- Dynamic per-overlay panel (`#wgPanel`) showing only the fields relevant to the selected overlay.
- Live 16:9 `iframe` preview (`1920x1080`) with route selector and test buttons (`Test TTS`, `Test Follow`, `Test Sub`, `Test Klip`, `Test Bagis`, `Test Chat`, `Test Highlight`, `Test Emote`, `+Olum`, `+Win`, `+Loss`).
- Route directory cards with `Copy URL` and `Onizle` buttons.

### 4. `Yayin, Bot & Sistem`
- **Hizli Yayin Yonetimi (Kick API):** Change game/category, stream title, permanent ban, timeout 5m, unban, send chat message.
- **Hedef Cubugu & Subathon Sayaci:** Goal title/current/target/show/hide, `Kanaldan Cek`, timer start/pause/`+5 dk`/reset, quick counter controls (`+1 Olum`, `+1 Win`, `+1 Loss`, `Sayac Sifirla`, `Goal +1`, `Goal -1`), inline **Ekrana Mesaj Yansit** (`/chat-highlight` / `!show`) input with `Yansit` / `Gizle`.
- **Buyume & Soundboard:** Hype detector, mini-games toggle, chat `!ses` trigger, soundboard folder and volume.
- **Webhook & TTS API (Coklu Sablon):** Endpoint reference, editable test JSON + `JSON Kopyala` / `Test Gonder`, saved templates list (add/remove), and **Son Webhook Kayitlari** (`GET /api/webhook-log`).
- **Takip & Abone Bildirimleri (SFX + TTS):** Independent TTS template, SFX file (`!takip`, `!abone`, or path), and SFX->TTS delay for follow and subscriber events.
- **Kick OAuth & Bot Ayarlari:** `Kick ile Giris Yap`, `Token Yenile`, `Bagli` status badge, Broadcaster ID, Client ID, masked Client Secret, bot toggles.
- **Sistem:** `Sistem tepsisinde calis`, `Windows acilisinda otomatik baslat`.
