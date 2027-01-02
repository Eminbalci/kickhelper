# KickHelper Per-Overlay Settings Todo

- [x] Expand `OverlayStyle` struct in `src/overlay.rs` with universal visual controls (`bg_color`, `border_width`, `blur_px`, `shadow`, `font_weight`, `uppercase`, `padding_px`, `max_width_px`, `offset_x`, `offset_y`) and widget-specific controls for every overlay route
- [x] Update `WIDGET_HTML` `applyStyle` and every widget renderer (`/tts`, `/chat`, `/donation`, `/alert`, `/alert-banner`, `/chat-highlight`, `/poll`, `/goal`, `/latest`, `/feed`, `/ticker`, `/counter`, `/timer`, `/emote-wall`) to honor all per-overlay fields
- [x] Rebuild Overlay Studio Look panel with categorized controls + dynamic per-overlay section + override status pill
- [x] Verify `/api/style` merging & persistence in `src/overlay.rs` and `src/gui.rs` (fixed `snap_rx` bug where per-widget updates overwrote global `st.style`)
- [x] Run `cargo test`, `cargo build --release`, deploy to Desktop, smoke test, commit & push
