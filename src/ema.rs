use std::collections::{HashMap, HashSet};
use std::f32::consts::PI;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use normalizer_tr::Normalizer;
use ort::session::{Session, builder::GraphOptimizationLevel};
use ort::value::Value;
use serde::Deserialize;
use tracing::info;

use crate::frontend::{alphabet, chunk_text, normalize_turkish};

const HF_BASE_URL: &str = "https://huggingface.co/ozcancelik/ema-lightning-onnx/resolve/main";
const FIRST_WINDOW: usize = 25;
const WINDOW: usize = 100;
const CONTEXT: usize = 8;
const MAX_WORD_FRAMES: usize = 250;
const MAX_FRAMES: usize = 3000;

#[derive(Debug, Clone, Deserialize)]
pub struct ModelMeta {
    pub vocab: Vec<String>,
    pub times: Vec<f32>,
    pub latent_dim: usize,
    pub hop: usize,
    pub sample_rate: u32,
}

pub async fn ensure_models_downloaded(model_dir: &Path, fp16: bool) -> Result<()> {
    tokio::fs::create_dir_all(model_dir).await?;
    let sound_remote = if fp16 { "fp16/sound.onnx" } else { "sound.onnx" };
    let files = [
        ("meta.json", "meta.json"),
        ("text.onnx", "text.onnx"),
        (sound_remote, "sound.onnx"),
        ("decoder.onnx", "decoder.onnx"),
    ];

    let client = reqwest::Client::new();
    for (remote, local) in files {
        let dest = model_dir.join(local);
        if dest.is_file() {
            continue;
        }
        let url = format!("{HF_BASE_URL}/{remote}");
        info!("Downloading {remote} -> {} ...", dest.display());
        let bytes = client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("failed to download {url}"))?
            .error_for_status()
            .with_context(|| format!("HTTP error downloading {url}"))?
            .bytes()
            .await?;
        let tmp = dest.with_extension("part");
        tokio::fs::write(&tmp, &bytes).await?;
        tokio::fs::rename(&tmp, &dest).await?;
        info!("Downloaded {local} ({:.2} MB)", bytes.len() as f64 / 1_048_576.0);
    }
    Ok(())
}

pub struct EmaEngine {
    text_session: Session,
    sound_session: Session,
    decoder_session: Session,
    normalizer: Normalizer,
    meta: ModelMeta,
    stoi: HashMap<char, i64>,
    alpha: HashSet<char>,
}

impl EmaEngine {
    pub fn load(model_dir: &Path) -> Result<Self> {
        let meta_path = model_dir.join("meta.json");
        let meta_raw = std::fs::read_to_string(&meta_path)
            .with_context(|| format!("failed to read {}", meta_path.display()))?;
        let meta: ModelMeta = serde_json::from_str(&meta_raw)?;

        let mut stoi = HashMap::new();
        let mut alpha = HashSet::new();
        for (i, token) in meta.vocab.iter().enumerate() {
            let mut chars = token.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                stoi.insert(ch, i as i64);
                alpha.insert(ch);
            }
        }

        let env = ort::init()
            .build()
            .map_err(|e| anyhow::anyhow!("failed to initialize ONNX Runtime environment: {e}"))?;

        let load_session = |file: &str| -> Result<Session> {
            let path = model_dir.join(file);
            let session = Session::builder(&env)
                .map_err(|e| anyhow::anyhow!("failed to create session builder: {e}"))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| anyhow::anyhow!("failed to set optimization level: {e}"))?
                .commit_from_file(&path)
                .map_err(|e| anyhow::anyhow!("failed to load ONNX session {}: {e}", path.display()))?;
            Ok(session)
        };

        info!("Loading EMA Lightning ONNX sessions from {}...", model_dir.display());
        let text_session = load_session("text.onnx")?;
        let sound_session = load_session("sound.onnx")?;
        let decoder_session = load_session("decoder.onnx")?;
        let normalizer = Normalizer::new().context("failed to initialize normalizer-tr")?;
        info!(
            "EMA Lightning ready ({} Hz, {} steps, latent_dim={})",
            meta.sample_rate,
            meta.times.len(),
            meta.latent_dim
        );

        Ok(Self {
            text_session,
            sound_session,
            decoder_session,
            normalizer,
            meta,
            stoi,
            alpha,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.meta.sample_rate
    }

    /// Synthesize text and invoke `on_chunk` for each decoded PCM f32 chunk (streaming).
    pub fn synthesize_stream<F>(
        &mut self,
        text: &str,
        speed: f32,
        seed: u32,
        cancel: &AtomicBool,
        mut on_chunk: F,
    ) -> Result<()>
    where
        F: FnMut(&[f32]),
    {
        let normalized = normalize_turkish(&self.normalizer, text);
        let cleaned = alphabet(&normalized, &self.alpha);
        if cleaned.is_empty() {
            return Ok(());
        }

        let pieces = chunk_text(&cleaned, speed);
        let n_steps = self.meta.times.len();
        let d = self.meta.latent_dim;
        let hop = self.meta.hop;
        let rate = self.meta.sample_rate as f32;

        for (k, (piece, pause)) in pieces.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }

            let ids: Vec<i64> = piece
                .chars()
                .map(|ch| *self.stoi.get(&ch).unwrap_or(&1))
                .collect();
            let l = ids.len();
            if l == 0 {
                continue;
            }
            let (cw, wstart) = compute_words(piece);

            // 1. Text stage: ids [1, L] -> h [1, L, C], dur [1, L]
            let ids_val = Value::from_array(([1usize, l], ids))?;
            let (h_shape, h_data, dur_data) = {
                let text_out = self.text_session.run(ort::inputs!["ids" => ids_val])?;
                let (h_s, h_slice) = text_out["h"].try_extract_tensor::<f32>()?;
                let (_d_s, d_slice) = text_out["dur"].try_extract_tensor::<f32>()?;
                let shape: Vec<usize> = h_s.iter().map(|&v| v as usize).collect();
                (shape, h_slice.to_vec(), d_slice.to_vec())
            };

            let plan = build_plan(&cw, &wstart, &dur_data, speed);
            let t = plan.t;
            if t == 0 {
                continue;
            }

            // 2. Sound stage: (h, cg, fg, cw, fw, noise) -> latents [1, T, D]
            let noise = gaussian(seed.wrapping_mul(1_000_003).wrapping_add(k as u32), n_steps * t * d);
            let h_val = Value::from_array((h_shape, h_data))?;
            let cg_val = Value::from_array(([1usize, plan.cg.len()], plan.cg))?;
            let fg_val = Value::from_array(([1usize, t], plan.fg))?;
            let cw_val = Value::from_array(([1usize, cw.len()], cw))?;
            let fw_val = Value::from_array(([1usize, plan.fw.len()], plan.fw))?;
            let noise_val = Value::from_array(([1usize, n_steps, t, d], noise))?;

            let lat_data = {
                let sound_out = self.sound_session.run(ort::inputs![
                    "h" => h_val,
                    "cg" => cg_val,
                    "fg" => fg_val,
                    "cw" => cw_val,
                    "fw" => fw_val,
                    "noise" => noise_val
                ])?;
                let (_ls, l_slice) = sound_out["latents"].try_extract_tensor::<f32>()?;
                l_slice.to_vec()
            };

            // 3. Decoder stage in streaming windows
            let first = if k == 0 { FIRST_WINDOW } else { WINDOW };
            for (s, e) in compute_windows(t, first) {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let a = s.saturating_sub(CONTEXT);
                let b = (e + CONTEXT).min(t);
                let n = b - a;
                let mut z = vec![0.0f32; d * n];
                for f in 0..n {
                    for dim in 0..d {
                        z[dim * n + f] = lat_data[(a + f) * d + dim];
                    }
                }
                let z_val = Value::from_array(([1usize, d, n], z))?;
                let dec_out = self.decoder_session.run(ort::inputs!["z" => z_val])?;
                let (_as, audio_slice) = dec_out["audio"].try_extract_tensor::<f32>()?;
                let start_sample = (s - a) * hop;
                let end_sample = ((e - a) * hop).min(audio_slice.len());
                if start_sample < end_sample {
                    on_chunk(&audio_slice[start_sample..end_sample]);
                }
            }

            if *pause > 0.0 && !cancel.load(Ordering::Relaxed) {
                let silence = vec![0.0f32; (pause * rate).round() as usize];
                if !silence.is_empty() {
                    on_chunk(&silence);
                }
            }
        }

        Ok(())
    }
}

fn gaussian(seed: u32, n: usize) -> Vec<f32> {
    let mut a = seed;
    let mut uniform = || -> f32 {
        a = a.wrapping_add(0x6d2b_79f5);
        let mut t = a;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        ((t ^ (t >> 14)) as f32) / 4_294_967_296.0
    };

    let mut out = vec![0.0f32; n];
    let mut i = 0;
    while i < n {
        let u1 = (1.0 - uniform()).max(1e-7);
        let u2 = uniform();
        let r = (-2.0 * u1.ln()).sqrt();
        let th = 2.0 * PI * u2;
        out[i] = r * th.cos();
        if i + 1 < n {
            out[i + 1] = r * th.sin();
        }
        i += 2;
    }
    out
}

fn compute_words(text: &str) -> (Vec<i64>, Vec<usize>) {
    let chars: Vec<char> = text.chars().collect();
    let mut starts = Vec::new();
    for i in 0..chars.len() {
        if chars[i] != ' ' && (i == 0 || chars[i - 1] == ' ') {
            starts.push(i);
        }
    }
    if starts.is_empty() {
        starts.push(0);
    }

    let mut bounds = Vec::with_capacity(starts.len() + 1);
    bounds.push(0usize);
    bounds.extend_from_slice(&starts[1..]);
    bounds.push(chars.len());

    let mut cw = Vec::with_capacity(chars.len());
    let mut wstart = Vec::with_capacity(chars.len());
    for w in 0..(bounds.len() - 1) {
        for _ in bounds[w]..bounds[w + 1] {
            cw.push(w as i64);
            wstart.push(bounds[w]);
        }
    }
    (cw, wstart)
}

struct Plan {
    t: usize,
    fw: Vec<i64>,
    cg: Vec<f32>,
    fg: Vec<f32>,
}

fn build_plan(cw: &[i64], wstart: &[usize], dur: &[f32], speed: f32) -> Plan {
    let l = cw.len();
    let n_words = (cw[l - 1] + 1) as usize;
    let d: Vec<f32> = dur.iter().map(|&x| x / speed).collect();

    let mut sums = vec![0.0f64; n_words];
    for i in 0..l {
        sums[cw[i] as usize] += d[i] as f64;
    }
    let counts: Vec<usize> = sums
        .iter()
        .map(|&s| (s.round() as isize).clamp(1, MAX_WORD_FRAMES as isize) as usize)
        .collect();
    let t = counts.iter().sum::<usize>().min(MAX_FRAMES);

    let mut fw = vec![0i64; t];
    let mut fp = vec![0.0f32; t];
    let mut f = 0usize;
    for (w, &count) in counts.iter().enumerate() {
        for j in 0..count {
            if f >= t {
                break;
            }
            fw[f] = w as i64;
            fp[f] = j as f32 / count as f32;
            f += 1;
        }
    }

    let c: Vec<f32> = d.iter().map(|&x| x.max(1e-4)).collect();
    let mut done = vec![0.0f32; l];
    let mut total = vec![0.0f32; n_words];
    let mut acc = 0.0f32;
    for i in 0..l {
        acc += c[i];
        done[i] = acc;
        total[cw[i] as usize] += c[i];
    }

    let mut wlen = vec![0.0f32; n_words];
    for &w in cw {
        wlen[w as usize] += 1.0;
    }
    let mut woff = vec![0.0f32; n_words];
    for w in 1..n_words {
        woff[w] = woff[w - 1] + wlen[w - 1].max(1.0);
    }

    let mut cg = vec![0.0f32; l];
    for i in 0..l {
        let w = cw[i] as usize;
        let ws = wstart[i];
        let before_ws = done[ws] - c[ws];
        let cp = ((done[i] - before_ws - 0.5 * c[i]) / total[w].max(1e-8)).clamp(0.0, 1.0);
        cg[i] = woff[w] + cp * wlen[w].max(1.0);
    }

    let mut fg = vec![0.0f32; t];
    for f_idx in 0..t {
        let w = fw[f_idx] as usize;
        fg[f_idx] = woff[w] + fp[f_idx] * wlen[w].max(1.0);
    }

    Plan { t, fw, cg, fg }
}

fn compute_windows(frames: usize, first: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut s = 0usize;
    while s < frames {
        let step = if s == 0 { first } else { WINDOW };
        let e = (s + step).min(frames);
        spans.push((s, e));
        s = e;
    }
    spans
}
