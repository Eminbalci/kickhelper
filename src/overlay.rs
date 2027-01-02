use anyhow::Result;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

const OVERLAY_HTML: &str = r##"<!doctype html>
<html lang="tr">
<head>
<meta charset="utf-8" />
<title>KickHelper Overlay</title>
<style>
  html, body { margin: 0; padding: 0; background: transparent; overflow: hidden; font-family: "Segoe UI", system-ui, sans-serif; }
  .hud { position: fixed; left: 24px; bottom: 24px; display: flex; flex-direction: column; gap: 10px; width: 460px; max-width: calc(100vw - 48px); }
  .card { background: rgba(12, 16, 18, 0.90); border: 2px solid #53fc18; border-radius: 14px; padding: 12px 16px; color: #eef2f3; box-shadow: 0 8px 24px rgba(0,0,0,0.45); display: none; }
  .card.show { display: block; animation: fadeIn 0.2s ease; }
  .card.alert { border-color: #ffb838; }
  .card.poll { border-color: #53fc18; }
  .card.goal { border-color: #53fc18; padding: 10px 14px; }
  .goal-track { position: relative; height: 14px; background: rgba(255,255,255,0.10); border-radius: 99px; overflow: hidden; margin-top: 6px; }
  .goal-fill { position: absolute; left: 0; top: 0; bottom: 0; background: linear-gradient(90deg, #32b80e, #53fc18); border-radius: 99px; transition: width 0.35s ease; }
  .goal-meta { display: flex; justify-content: space-between; align-items: baseline; font-size: 13px; font-weight: 700; color: #eef2f3; }
  @keyframes fadeIn { from { opacity: 0; transform: translateY(8px); } to { opacity: 1; transform: translateY(0); } }
  .hdr { display: flex; justify-content: space-between; align-items: center; margin-bottom: 6px; }
  .label { font-size: 11px; font-weight: 700; letter-spacing: 0.08em; text-transform: uppercase; color: #53fc18; }
  .card.alert .label { color: #ffb838; }
  .timer { font-size: 12px; font-weight: 700; color: #061102; background: #53fc18; padding: 2px 8px; border-radius: 99px; }
  .text { font-size: 19px; font-weight: 600; line-height: 1.3; word-break: break-word; }
  .q { font-size: 17px; font-weight: 700; margin-bottom: 8px; }
  .opt { position: relative; background: rgba(255,255,255,0.08); border-radius: 8px; overflow: hidden; margin-bottom: 6px; padding: 6px 10px; display: flex; justify-content: space-between; font-size: 14px; font-weight: 600; }
  .opt:last-child { margin-bottom: 0; }
  .bar { position: absolute; left: 0; top: 0; bottom: 0; background: rgba(83, 252, 24, 0.28); transition: width 0.25s ease; z-index: 0; }
  .opt span { position: relative; z-index: 1; }
</style>
</head>
<body>
  <div class="hud">
    <div id="goalCard" class="card goal">
      <div class="goal-meta"><span id="goalTitle">TAKIPCI HEDEFI</span><span id="goalCounts">0 / 100 (0%)</span></div>
      <div class="goal-track"><div id="goalFill" class="goal-fill" style="width:0%"></div></div>
    </div>
    <div id="pollCard" class="card poll">
      <div class="hdr"><div class="label" id="pollLabel">CANLI ANKET</div><div class="timer" id="pollTimer" style="display:none"></div></div>
      <div class="q" id="pollQuestion"></div>
      <div id="pollOptions"></div>
    </div>
    <div id="alertCard" class="card alert"><div class="label" id="alertLabel">BILDIRIM</div><div class="text" id="alertText"></div></div>
    <div id="ttsCard" class="card"><div class="label">CANLI TTS</div><div class="text" id="ttsText"></div></div>
  </div>
<script>
  const ONLY = window.location.pathname.replace(/^\/+|\/+$/g, "").toLowerCase();
  const ALLOW = (name) => !ONLY || ONLY === name;
  let alertTimer = null;
  let pollHideTimer = null;
  let pollTick = null;
  let pollRemaining = null;

  function applyStyle(s) {
    if (!s) return;
    const accent = s.accent || "#53fc18";
    const bgAlpha = typeof s.bg_opacity === "number" ? Math.max(0, Math.min(1, s.bg_opacity)) : 0.90;
    const fontSize = typeof s.font_size === "number" ? Math.max(12, Math.min(36, s.font_size)) : 19;
    const radius = typeof s.radius === "number" ? Math.max(0, Math.min(28, s.radius)) : 14;
    const hud = document.querySelector(".hud");
    if (hud) {
      hud.style.left = "auto"; hud.style.right = "auto"; hud.style.top = "auto"; hud.style.bottom = "auto";
      hud.style.transform = "none";
      const pos = s.position || "bottom-left";
      if (pos === "bottom-left") { hud.style.left = "24px"; hud.style.bottom = "24px"; }
      else if (pos === "bottom-right") { hud.style.right = "24px"; hud.style.bottom = "24px"; }
      else if (pos === "top-left") { hud.style.left = "24px"; hud.style.top = "24px"; }
      else if (pos === "top-right") { hud.style.right = "24px"; hud.style.top = "24px"; }
      else if (pos === "center") { hud.style.left = "50%"; hud.style.top = "50%"; hud.style.transform = "translate(-50%, -50%)"; }
    }
    document.querySelectorAll(".card").forEach((c) => {
      c.style.background = `rgba(12, 16, 18, ${bgAlpha.toFixed(2)})`;
      c.style.borderRadius = `${radius}px`;
      if (!c.classList.contains("alert")) c.style.borderColor = accent;
    });
    document.querySelectorAll(".text").forEach((el) => { el.style.fontSize = `${fontSize}px`; });
    document.querySelectorAll(".card:not(.alert) .label").forEach((el) => { el.style.color = accent; });
    const fill = document.getElementById("goalFill");
    if (fill) fill.style.background = accent;
    const timer = document.getElementById("pollTimer");
    if (timer) timer.style.background = accent;
  }

  function showAlert(label, text) {
    if (!ALLOW("alert")) return;
    document.getElementById("alertLabel").textContent = label;
    document.getElementById("alertText").textContent = text;
    const c = document.getElementById("alertCard");
    c.classList.add("show");
    clearTimeout(alertTimer);
    alertTimer = setTimeout(() => c.classList.remove("show"), 4500);
  }

  function updatePollTimer() {
    const t = document.getElementById("pollTimer");
    if (pollRemaining === null || pollRemaining < 0) { t.style.display = "none"; return; }
    t.style.display = "inline-block";
    t.textContent = pollRemaining + "s";
  }

  function renderPoll(p) {
    if (!ALLOW("poll")) return;
    const card = document.getElementById("pollCard");
    const label = document.getElementById("pollLabel");
    clearTimeout(pollHideTimer);
    clearInterval(pollTick);
    if (!p) { card.classList.remove("show"); return; }

    label.textContent = p.active ? "CANLI ANKET" : "ANKET BITTI";
    document.getElementById("pollQuestion").textContent = p.question;

    const total = p.votes.reduce((a, b) => a + b, 0);
    const box = document.getElementById("pollOptions");
    box.innerHTML = "";
    p.options.forEach((opt, i) => {
      const v = p.votes[i] || 0;
      const pct = total > 0 ? Math.round((v / total) * 100) : 0;
      const row = document.createElement("div");
      row.className = "opt";
      const bar = document.createElement("div");
      bar.className = "bar";
      bar.style.width = pct + "%";
      const left = document.createElement("span");
      left.textContent = `${i + 1}. ${opt}`;
      const right = document.createElement("span");
      right.textContent = `${v} oy (${pct}%)`;
      row.appendChild(bar);
      row.appendChild(left);
      row.appendChild(right);
      box.appendChild(row);
    });

    card.classList.add("show");
    if (p.active && typeof p.remaining_secs === "number") {
      pollRemaining = p.remaining_secs;
      updatePollTimer();
      pollTick = setInterval(() => {
        if (pollRemaining > 0) { pollRemaining -= 1; updatePollTimer(); }
        else { clearInterval(pollTick); }
      }, 1000);
    } else {
      pollRemaining = null;
      updatePollTimer();
    }

    if (!p.active) {
      pollHideTimer = setTimeout(() => card.classList.remove("show"), 6000);
    }
  }

  function renderGoal(g) {
    if (!ALLOW("goal")) return;
    const card = document.getElementById("goalCard");
    if (!g || !g.visible) { card.classList.remove("show"); return; }
    const target = Math.max(1, g.target || 1);
    const current = Math.max(0, g.current || 0);
    const pct = Math.min(100, Math.round((current / target) * 100));
    document.getElementById("goalTitle").textContent = g.title || "HEDEF";
    document.getElementById("goalCounts").textContent = `${current} / ${target} (${pct}%)`;
    document.getElementById("goalFill").style.width = pct + "%";
    card.classList.add("show");
  }

  function connect() {
    const es = new EventSource("/events");
    es.onmessage = (ev) => {
      try {
        const e = JSON.parse(ev.data);
        const ttsCard = document.getElementById("ttsCard");
        if (e.kind === "tts") {
          if (ALLOW("tts")) {
            document.getElementById("ttsText").textContent = e.text;
            ttsCard.classList.add("show");
          }
        } else if (e.kind === "idle") {
          ttsCard.classList.remove("show");
        } else if (e.kind === "clip") {
          showAlert("KLIP ALINDI", e.text);
        } else if (e.kind === "poll_state") {
          renderPoll(e.poll);
        } else if (e.kind === "goal_state") {
          renderGoal(e.goal);
        } else if (e.kind === "style") {
          applyStyle(e.style);
        } else if (e.kind === "poll") {
          showAlert("ANKET", e.text);
        } else if (e.kind === "alert") {
          showAlert("BILDIRIM", e.text);
        }
      } catch {}
    };
    es.onerror = () => { es.close(); setTimeout(connect, 2000); };
  }
  connect();
</script>
</body>
</html>
"##;

#[derive(Debug, Clone, Serialize)]
pub struct OverlayPoll {
    pub question: String,
    pub options: Vec<String>,
    pub votes: Vec<u32>,
    pub active: bool,
    pub remaining_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayGoal {
    pub title: String,
    pub current: u32,
    pub target: u32,
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OverlayStyle {
    pub accent: String,
    pub bg_opacity: f32,
    pub font_size: u32,
    pub radius: u32,
    /// `"bottom-left"`, `"bottom-right"`, `"top-left"`, `"top-right"`, `"center"`.
    pub position: String,
}

impl Default for OverlayStyle {
    fn default() -> Self {
        Self {
            accent: "#53fc18".to_string(),
            bg_opacity: 0.90,
            font_size: 19,
            radius: 14,
            position: "bottom-left".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayEvent {
    pub kind: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<OverlayPoll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<OverlayGoal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<OverlayStyle>,
}

impl OverlayEvent {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            poll: None,
            goal: None,
            style: None,
        }
    }

    pub fn poll_state(poll: Option<OverlayPoll>) -> Self {
        Self {
            kind: "poll_state",
            text: String::new(),
            poll,
            goal: None,
            style: None,
        }
    }

    pub fn goal_state(goal: Option<OverlayGoal>) -> Self {
        Self {
            kind: "goal_state",
            text: String::new(),
            poll: None,
            goal,
            style: None,
        }
    }

    pub fn style_state(style: OverlayStyle) -> Self {
        Self {
            kind: "style",
            text: String::new(),
            poll: None,
            goal: None,
            style: Some(style),
        }
    }
}

pub async fn run_overlay_server(
    port: u16,
    tx: broadcast::Sender<OverlayEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr).await?;
    info!("OBS Overlay server running at http://{addr}");

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (mut stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!("Overlay accept error: {err}");
                        continue;
                    }
                };
                let mut rx = tx.subscribe();
                let mut shut = shutdown.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 1024];
                    let n = match stream.read(&mut req_buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_line = String::from_utf8_lossy(&req_buf[..n]);
                    if req_line.starts_with("GET /events") {
                        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
                        if stream.write_all(header.as_bytes()).await.is_err() {
                            return;
                        }
                        loop {
                            tokio::select! {
                                _ = shut.changed() => {
                                    if *shut.borrow() { break; }
                                }
                                ev = rx.recv() => {
                                    match ev {
                                        Ok(payload) => {
                                            if let Ok(json) = serde_json::to_string(&payload) {
                                                let frame = format!("data: {json}\n\n");
                                                if stream.write_all(frame.as_bytes()).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                        Err(broadcast::error::RecvError::Closed) => break,
                                    }
                                }
                            }
                        }
                    } else {
                        let body = OVERLAY_HTML.as_bytes();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    }
                });
            }
        }
    }
    Ok(())
}
