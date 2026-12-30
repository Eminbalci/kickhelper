use anyhow::Result;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

const OVERLAY_HTML: &str = r#"<!doctype html>
<html lang="tr">
<head>
<meta charset="utf-8" />
<title>Kick EMA Overlay</title>
<style>
  html, body { margin: 0; padding: 0; background: transparent; overflow: hidden; font-family: "Segoe UI", system-ui, sans-serif; }
  .hud { position: fixed; left: 24px; bottom: 24px; display: flex; flex-direction: column; gap: 10px; max-width: 560px; }
  .card { background: rgba(12, 16, 18, 0.88); border: 2px solid #53fc18; border-radius: 14px; padding: 12px 18px; color: #eef2f3; box-shadow: 0 8px 24px rgba(0,0,0,0.45); opacity: 0; transform: translateY(10px); transition: opacity 0.25s ease, transform 0.25s ease; }
  .card.show { opacity: 1; transform: translateY(0); }
  .card.alert { border-color: #ffb838; }
  .label { font-size: 11px; font-weight: 700; letter-spacing: 0.08em; text-transform: uppercase; color: #53fc18; margin-bottom: 4px; }
  .card.alert .label { color: #ffb838; }
  .text { font-size: 20px; font-weight: 600; line-height: 1.3; word-break: break-word; }
</style>
</head>
<body>
  <div class="hud">
    <div id="alertCard" class="card alert"><div class="label" id="alertLabel">BILDIRIM</div><div class="text" id="alertText"></div></div>
    <div id="ttsCard" class="card"><div class="label">CANLI TTS</div><div class="text" id="ttsText"></div></div>
  </div>
<script>
  let alertTimer = null;
  function showAlert(label, text) {
    document.getElementById("alertLabel").textContent = label;
    document.getElementById("alertText").textContent = text;
    const c = document.getElementById("alertCard");
    c.classList.add("show");
    clearTimeout(alertTimer);
    alertTimer = setTimeout(() => c.classList.remove("show"), 4500);
  }
  function connect() {
    const es = new EventSource("/events");
    es.onmessage = (ev) => {
      try {
        const e = JSON.parse(ev.data);
        const ttsCard = document.getElementById("ttsCard");
        if (e.kind === "tts") {
          document.getElementById("ttsText").textContent = e.text;
          ttsCard.classList.add("show");
        } else if (e.kind === "idle") {
          ttsCard.classList.remove("show");
        } else if (e.kind === "clip") {
          showAlert("KLIP ALINDI", e.text);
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
"#;

#[derive(Debug, Clone, Serialize)]
pub struct OverlayEvent {
    pub kind: &'static str,
    pub text: String,
}

impl OverlayEvent {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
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
