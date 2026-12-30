use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use chrono::Local;
use serde::Serialize;

use crate::features::ChatLogEntry;

#[derive(Debug, Serialize)]
struct ClipSidecar {
    created_at: String,
    game_title: String,
    reason: String,
    video_file: String,
    recent_chat: Vec<ChatLogEntry>,
}

/// Saves `.json` and human-readable `.txt` chat context next to a recorded clip.
pub fn write_clip_sidecar(
    avi_path: &Path,
    game_title: &str,
    reason: &str,
    recent_chat: &[ChatLogEntry],
) -> Result<(PathBuf, PathBuf)> {
    let json_path = avi_path.with_extension("json");
    let txt_path = avi_path.with_extension("txt");
    let created_at = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    let sidecar = ClipSidecar {
        created_at: created_at.clone(),
        game_title: game_title.to_string(),
        reason: reason.to_string(),
        video_file: avi_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string(),
        recent_chat: recent_chat.to_vec(),
    };
    std::fs::write(&json_path, serde_json::to_string_pretty(&sidecar)?)?;

    let mut lines = vec![
        format!("Oyun / Pencere: {game_title}"),
        format!("Tetikleyici: {reason}"),
        format!("Tarih: {created_at}"),
        String::new(),
        "--- Klip Oncesi Chat ---".to_string(),
    ];
    for entry in recent_chat {
        lines.push(format!("[{}] {}: {}", entry.time, entry.user, entry.text));
    }
    std::fs::write(&txt_path, lines.join("\n"))?;

    Ok((json_path, txt_path))
}

/// Converts a horizontal `.avi` clip (and optional `.wav` mic track) into a 9:16
/// `1080x1920` `.mp4` ready for TikTok / YouTube Shorts / Instagram Reels using `ffmpeg`.
pub fn export_vertical_short(avi_path: &Path, audio_path: Option<&Path>) -> Result<PathBuf> {
    if !avi_path.is_file() {
        bail!("Video dosyasi bulunamadi: {}", avi_path.display());
    }

    let stem = avi_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let out_path = avi_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}_9x16.mp4"));

    // Blurred full-bleed background + crisp centered foreground inside 1080x1920
    let filter = "[0:v]split=2[bg][fg];\
                  [bg]scale=1080:1920:force_original_aspect_ratio=increase,\
                  crop=1080:1920,boxblur=24:6[bg_b];\
                  [fg]scale=1080:1920:force_original_aspect_ratio=decrease[fg_s];\
                  [bg_b][fg_s]overlay=(W-w)/2:(H-h)/2,format=yuv420p[outv]";

    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    cmd.arg("-y").arg("-i").arg(avi_path);
    if let Some(ap) = audio_path.filter(|p| p.is_file()) {
        cmd.arg("-i").arg(ap);
    }
    cmd.args([
        "-filter_complex",
        filter,
        "-map",
        "[outv]",
    ]);
    if audio_path.is_some_and(Path::is_file) {
        cmd.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "128k", "-shortest"]);
    }
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-movflags",
        "+faststart",
    ])
    .arg(&out_path);

    let output = cmd
        .output()
        .context("ffmpeg calistirilamadi (PATH icinde ffmpeg kurulu mu?)")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.chars().rev().take(300).collect::<String>().chars().rev().collect();
        bail!("ffmpeg hatasi: {tail}");
    }
    Ok(out_path)
}
