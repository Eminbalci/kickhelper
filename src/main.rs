#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_audio;
mod audio;
mod clip_recorder;
mod config;
mod ema;
mod features;
mod filter;
mod frontend;
mod gui;
mod kick;
mod kick_bot;
mod obs_ws;
mod overlay;
mod revolut_mail;
mod shorts_export;
mod stt;
mod voice_commands;
mod voice_triggers;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::audio::{AudioPlayer, list_output_devices};
use crate::config::AppConfig;
use crate::ema::{EmaEngine, ensure_models_downloaded};
use crate::filter::MessageFilter;
use crate::kick::{KickEvent, fetch_chatroom_id, listen_forever};

fn main() -> Result<()> {
    // Ensure relative paths (models/, clips/, profiles/, last_session.json) resolve
    // next to kickhelper.exe even when launched from Windows Startup (CWD = System32).
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let _ = std::env::set_current_dir(dir);
        }
    }
    let _ = dotenvy::dotenv();

    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("kickhelper.log")))
        .unwrap_or_else(|| std::path::PathBuf::from("kickhelper.log"));
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,ort::logging=warn"));
    if let Some(file) = log_file {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }
    std::panic::set_hook(Box::new(|info| {
        error!("PANIC: {info}");
    }));

    let cfg = AppConfig::parse();
    cfg.validate()?;

    if cfg.list_devices {
        for (idx, name) in list_output_devices()? {
            println!("[{idx}] {name}");
        }
        return Ok(());
    }

    if cfg.test_text.is_some() {
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async move {
            ensure_models_downloaded(&cfg.model_dir, cfg.fp16).await?;
            let test_text = cfg.test_text.clone().unwrap();
            let mut engine = EmaEngine::load(&cfg.model_dir)?;
            let player = AudioPlayer::open(cfg.device.as_deref())?;
            let cancel = AtomicBool::new(false);
            let rate = engine.sample_rate();
            info!("Speaking test text: {test_text}");
            engine.synthesize_stream(&test_text, cfg.speed, 0, &cancel, |chunk| {
                player.push_mono(chunk, rate);
            })?;
            player.wait_until_drained(&cancel);
            Ok(())
        });
    }

    if !cfg.headless {
        return gui::run_gui(cfg);
    }

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_headless(cfg))
}

async fn run_headless(cfg: AppConfig) -> Result<()> {
    ensure_models_downloaded(&cfg.model_dir, cfg.fp16).await?;

    let chatroom_id = match cfg.chatroom_id {
        Some(id) => id,
        None => {
            let channel = cfg.normalized_channel();
            if channel.is_empty() {
                bail!("KICK_CHANNEL / --channel or --chatroom-id is required");
            }
            let id = fetch_chatroom_id(&channel).await?;
            info!("Resolved '{channel}' -> chatroom_id={id}");
            id
        }
    };

    let (chat_tx, mut chat_rx) = mpsc::channel::<KickEvent>(128);
    let (tts_tx, mut tts_rx) = mpsc::channel::<String>(cfg.max_queue_size);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let deleted_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
    let clear_epoch = Arc::new(AtomicU64::new(0));

    let ws_url = cfg.ws_url.clone();
    let ws_task = tokio::spawn(async move {
        listen_forever(chatroom_id, &ws_url, chat_tx, shutdown_rx).await;
    });

    let model_dir = cfg.model_dir.clone();
    let device = cfg.device.clone();
    let speed = cfg.speed;
    let worker_cancel = Arc::clone(&cancel_flag);
    let tts_thread = std::thread::Builder::new()
        .name("ema-tts-worker".to_string())
        .spawn(move || {
            let mut engine = match EmaEngine::load(&model_dir) {
                Ok(e) => e,
                Err(err) => {
                    error!("Failed to load EMA Lightning engine: {err:#}");
                    return;
                }
            };
            let player = match AudioPlayer::open(device.as_deref()) {
                Ok(p) => p,
                Err(err) => {
                    error!("Failed to open audio output: {err:#}");
                    return;
                }
            };
            let rate = engine.sample_rate();
            let mut seed = 0u32;
            while let Some(text) = tts_rx.blocking_recv() {
                worker_cancel.store(false, Ordering::Relaxed);
                info!("Speaking: {text}");
                if let Err(err) =
                    engine.synthesize_stream(&text, speed, seed, &worker_cancel, |chunk| {
                        player.push_mono(chunk, rate);
                    })
                {
                    error!("TTS synthesis failed: {err:#}");
                }
                player.wait_until_drained(&worker_cancel);
                seed = seed.wrapping_add(1);
            }
        })?;

    let mut msg_filter = MessageFilter::new(
        !cfg.no_username,
        cfg.max_chars,
        cfg.user_cooldown_seconds,
        cfg.ignored_users_set(),
        cfg.ignore_prefixes_vec(),
    );
    let skip_cmd = cfg.skip_command_normalized();

    info!("Kick EMA Lightning TTS bridge running. Press Ctrl+C to stop.");
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Shutdown requested.");
                break;
            }
            maybe_ev = chat_rx.recv() => {
                let Some(ev) = maybe_ev else { break; };
                match ev {
                    KickEvent::StreamLive(live) => {
                        info!("Stream live state changed: {live}");
                    }
                    KickEvent::StreamAlert { kind, text } => {
                        info!("Stream alert [{kind}]: {text}");
                    }
                    KickEvent::MessageDeleted { message_id } => {
                        info!("Message deleted: {message_id}");
                        deleted_ids.lock().unwrap().insert(message_id);
                    }
                    KickEvent::ChatroomClear => {
                        info!("Chatroom cleared; cancelling pending messages.");
                        clear_epoch.fetch_add(1, Ordering::Relaxed);
                        cancel_flag.store(true, Ordering::Relaxed);
                    }
                    KickEvent::Chat(msg) => {
                        if let Some(ref cmd) = skip_cmd {
                            if msg.is_privileged && msg.content.trim().to_lowercase() == *cmd {
                                info!("Skip requested by {}", msg.username);
                                cancel_flag.store(true, Ordering::Relaxed);
                                continue;
                            }
                        }
                        if let Some(spoken) = msg_filter.process(&msg.username, &msg.content) {
                            let delay = cfg.delay_seconds;
                            if delay <= 0.0 {
                                if let Err(mpsc::error::TrySendError::Full(_)) = tts_tx.try_send(spoken) {
                                    warn!("TTS queue full ({}); dropping message from {}", cfg.max_queue_size, msg.username);
                                }
                            } else {
                                let tts_tx = tts_tx.clone();
                                let deleted_ids = Arc::clone(&deleted_ids);
                                let clear_epoch = Arc::clone(&clear_epoch);
                                let epoch = clear_epoch.load(Ordering::Relaxed);
                                let msg_id = msg.id.clone();
                                let max_q = cfg.max_queue_size;
                                let user = msg.username.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                                    if clear_epoch.load(Ordering::Relaxed) != epoch {
                                        info!("Skipping message from {user} (chatroom cleared).");
                                        return;
                                    }
                                    if let Some(id) = msg_id {
                                        if deleted_ids.lock().unwrap().remove(&id) {
                                            info!("Skipping deleted message {id} from {user}.");
                                            return;
                                        }
                                    }
                                    if let Err(mpsc::error::TrySendError::Full(_)) = tts_tx.try_send(spoken) {
                                        warn!("TTS queue full ({max_q}); dropping message from {user}");
                                    }
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = shutdown_tx.send(true);
    cancel_flag.store(true, Ordering::Relaxed);
    drop(tts_tx);
    let _ = ws_task.await;
    let _ = tts_thread.join();
    Ok(())
}
