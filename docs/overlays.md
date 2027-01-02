# OBS Overlays & `OverlayStyle` Specification

All overlays are served from `http://127.0.0.1:8790` with transparent backgrounds and hydrate immediately from `GET /api/state`, then subscribe to `EventSource("/events")`.

## Routes

| Route | Recommended OBS Size | Purpose |
| --- | --- | --- |
| `/` | `1920x1080` | Combined view (all visible widgets). |
| `/tts` | `500x200` | Currently spoken TTS utterance card. |
| `/audio` | `100x100` | Invisible audio-only Browser Source (plays TTS WAV + SFX via `/audio-data/<id>` with silent Web Audio keepalive, no buttons). |
| `/alert` | `800x400` | Follow, sub, clip, poll, and webhook alerts. |
| `/alert-banner` | `1200x90` | Slim single-line pill banner for alerts and donations. |
| `/chat-highlight` | `800x300` | Large pinned message card triggered by `!show <msg>` or `POST /api/highlight`. |
| `/donation` | `520x240` | Dedicated donation card (sender, amount badge, optional message). |
| `/poll` | `500x300` | Live `!anket` progress bars with optional countdown. |
| `/goal` | `600x140` | Follower/subscriber goal bar with optional auto-raise. |
| `/chat` | `450x600` | Live chat feed with auto-hide timer, max messages, and optional `HH:MM` timestamp. |
| `/latest` | `420x140` | Latest follower, subscriber, and gifter. |
| `/feed` | `540x340` | Scrolling list of recent stream events. |
| `/ticker` | `1920x60` | Horizontal marquee ticker for recent events. |
| `/counter` | `460x100` | Viewers, followers, subs, deaths, and W/L counters. |
| `/timer` | `400x170` | Countdown / subathon timer. |
| `/emote-wall` | `1920x1080` | Floating emotes rising across the full viewport. |

## `OverlayStyle` Fields (Per-Overlay Persisted)

All fields use `#[serde(default)]` for backwards compatibility with legacy `last_session.json` entries. Each overlay route can define its own override inside `overlay_per_widget[route]`; omitting an override falls back to the global `overlay_style`.

### Universal Look & Layout

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `preset` | `String` | `"clean"` | `"clean"`, `"glass"`, `"bare"`, `"block"`, `"pill"`. |
| `accent` | `String` | `"#E07A4F"` | Hex accent color. |
| `text_color` | `String` | `"#F2EFE9"` | Hex foreground text color. |
| `bg_color` | `String` | `"#171715"` | Hex card background color. |
| `bg_opacity` | `f32` | `0.92` | `0.0..=1.0`. |
| `border_width` | `u32` | `1` | `0..=6` px. |
| `blur_px` | `u32` | `14` | `0..=24` px backdrop blur. |
| `shadow` | `bool` | `true` | Drop shadow toggle. |
| `font` | `String` | `"Plus Jakarta Sans"` | Google Font family name. |
| `font_size` | `u32` | `18` | `12..=36` px base size. |
| `font_weight` | `u32` | `500` | `400 \| 500 \| 600 \| 700 \| 800`. |
| `uppercase` | `bool` | `false` | Forces uppercase text transform. |
| `radius` | `u32` | `18` | `0..=28` px border radius. |
| `padding_px` | `u32` | `18` | `4..=40` px internal horizontal padding. |
| `max_width_px` | `u32` | `0` | `0` = default `430px`, otherwise explicit px width. |
| `size_pct` | `u32` | `100` | `60..=160` % transform scale. |
| `position` | `String` | `"bottom-left"` | 9-grid (`top\|center\|bottom` + `left\|center\|right`). |
| `offset_x` / `offset_y` | `i32` | `0` | `-250..=250` px fine offset. |
| `animation` | `String` | `"on"` | `"on"`, `"calm"`, `"off"`. |
| `anim_dir` | `String` | `"up"` | `"up"`, `"down"`, `"left"`, `"right"`, `"fade"`. |

### Widget-Specific Fields

| Widget | Fields & Defaults |
| --- | --- |
| `/tts` | `tts_title` (`"CANLI TTS"`), `tts_show_header` (`true`), `tts_auto_hide_secs` (`0` = hide on idle) |
| `/chat` | `chat_title` (`"SOHBET"`), `chat_show_header` (`true`), `chat_hide_secs` (`25`, `0` = never), `chat_max_msgs` (`12`), `chat_show_time` (`false`) |
| `/donation` | `donation_title` (`"BAGIS"`), `donation_show_amount` (`true`), `donation_show_message` (`true`), `alert_duration_secs` (`5`), `show_popup` (`true`) |
| `/alert` | `alert_duration_secs` (`5`), `show_popup` (`true`), `alert_show_label` (`true`) |
| `/alert-banner` | `alert_duration_secs` (`5`), `banner_full_width` (`false`), `banner_show_pill` (`true`) |
| `/chat-highlight` | `highlight_badge_text` (`"ONE CIKAN MESAJ"`), `highlight_show_user` (`true`), `highlight_auto_hide_secs` (`0` = manual) |
| `/poll` | `poll_title` (`"CANLI ANKET"`), `poll_show_votes` (`true`), `poll_show_timer` (`true`) |
| `/goal` | `goal_show_title` (`true`), `goal_show_percent` (`true`), `goal_auto_raise` (`false`), `goal_bar_height` (`8`) |
| `/latest` | `latest_title` (`"SON ETKILESIMLER"`), `latest_layout` (`"stack"` \| `"row"`), `latest_show_follower` (`true`), `latest_show_sub` (`true`), `latest_show_gifter` (`true`) |
| `/feed` | `feed_title` (`"SON OLAYLAR"`), `feed_show_header` (`true`), `feed_max_items` (`8`) |
| `/ticker` | `ticker_speed_secs` (`24`), `ticker_separator` (`"•"`) |
| `/counter` | `counter_title` (`"SAYACLAR"`), `counter_show_viewers` / `followers` / `subs` / `deaths` / `wl` (`true`) |
| `/timer` | `timer_show_label` (`true`), `timer_show_badge` (`true`), `timer_font_scale` (`1.0`) |
| `/emote-wall` | `emote_size_px` (`40`), `emote_speed_secs` (`3.6`), `emote_max_count` (`18`) |

## `/audio` Headless Keepalive Behavior

- Hides `#hud` completely.
- Starts a silent Web Audio `AudioContext` oscillator (`gain = 0.00001`, ~`-100 dB`) so OBS Studio keeps the browser source's audio track permanently open.
- Never renders a clickable unlock button; if a browser blocks autoplay, it retries silently on the next `pointerdown` event.
