use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::f32::consts::TAU;

const BAND_FREQS_HZ: [f32; 8] = [250.0, 450.0, 750.0, 1150.0, 1650.0, 2300.0, 3100.0, 4000.0];

/// Detects rhythmic voiced bursts characteristic of human laughter (3.5-8 Hz syllable rate).
pub struct LaughterDetector {
    sample_rate: f32,
    env: f32,
    in_burst: bool,
    burst_start_sample: u64,
    last_burst_end_sample: u64,
    total_samples: u64,
    burst_times_sec: VecDeque<f32>,
    energy_threshold: f32,
}

impl LaughterDetector {
    pub fn new(sample_rate: f32, energy_threshold: f32) -> Self {
        Self {
            sample_rate: sample_rate.max(8000.0),
            env: 0.0,
            in_burst: false,
            burst_start_sample: 0,
            last_burst_end_sample: 0,
            total_samples: 0,
            burst_times_sec: VecDeque::with_capacity(16),
            energy_threshold: energy_threshold.clamp(0.02, 0.5),
        }
    }

    pub fn set_threshold(&mut self, threshold: f32) {
        self.energy_threshold = threshold.clamp(0.02, 0.5);
    }

    /// Returns `true` when 4+ rhythmic voiced bursts occur within 1.6 seconds.
    pub fn process_samples(&mut self, samples: &[f32]) -> bool {
        let mut triggered = false;
        let alpha_attack = 0.015_f32;
        let alpha_release = 0.0025_f32;
        let min_burst_samples = (self.sample_rate * 0.035) as u64;
        let min_gap_samples = (self.sample_rate * 0.045) as u64;

        for &s in samples {
            let abs_s = s.abs();
            let alpha = if abs_s > self.env {
                alpha_attack
            } else {
                alpha_release
            };
            self.env += alpha * (abs_s - self.env);
            self.total_samples += 1;

            if !self.in_burst && self.env >= self.energy_threshold {
                if self
                    .total_samples
                    .saturating_sub(self.last_burst_end_sample)
                    >= min_gap_samples
                {
                    self.in_burst = true;
                    self.burst_start_sample = self.total_samples;
                }
            } else if self.in_burst && self.env < self.energy_threshold * 0.55 {
                self.in_burst = false;
                let dur = self.total_samples.saturating_sub(self.burst_start_sample);
                self.last_burst_end_sample = self.total_samples;
                if dur >= min_burst_samples && dur <= (self.sample_rate * 0.35) as u64 {
                    let now_sec = (self.total_samples as f32) / self.sample_rate;
                    self.burst_times_sec.push_back(now_sec);
                    while let Some(&front) = self.burst_times_sec.front() {
                        if now_sec - front > 1.6 {
                            self.burst_times_sec.pop_front();
                        } else {
                            break;
                        }
                    }
                    if self.burst_times_sec.len() >= 4 {
                        self.burst_times_sec.clear();
                        triggered = true;
                    }
                }
            }
        }
        triggered
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeywordTemplate {
    pub name: String,
    pub frames: Vec<[f32; 8]>,
}

/// Pure-Rust spectral-band DTW keyword spotter for custom spoken phrases.
pub struct KeywordSpotter {
    templates: Vec<KeywordTemplate>,
    frame_buf: Vec<f32>,
    active_frames: Vec<[f32; 8]>,
    silence_frames: usize,
    sample_rate: f32,
}

impl KeywordSpotter {
    pub fn new(sample_rate: f32, templates: Vec<KeywordTemplate>) -> Self {
        Self {
            templates,
            frame_buf: Vec::with_capacity(512),
            active_frames: Vec::with_capacity(80),
            silence_frames: 0,
            sample_rate: sample_rate.max(8000.0),
        }
    }

    pub fn set_templates(&mut self, templates: Vec<KeywordTemplate>) {
        self.templates = templates;
    }

    pub fn enroll_from_pcm(
        name: String,
        samples: &[f32],
        sample_rate: f32,
    ) -> Option<KeywordTemplate> {
        let frame_len = ((sample_rate * 0.025) as usize).max(160);
        let mut frames = Vec::new();
        for chunk in samples.chunks_exact(frame_len) {
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / (chunk.len() as f32)).sqrt();
            if rms > 0.015 {
                frames.push(extract_band_features(chunk, sample_rate));
            }
        }
        if frames.len() < 6 {
            return None;
        }
        if frames.len() > 64 {
            frames.truncate(64);
        }
        Some(KeywordTemplate { name, frames })
    }

    pub fn process_samples(&mut self, samples: &[f32], max_dtw_dist: f32) -> Option<String> {
        if self.templates.is_empty() {
            return None;
        }
        let frame_len = ((self.sample_rate * 0.025) as usize).max(160);
        self.frame_buf.extend_from_slice(samples);
        let mut matched: Option<String> = None;

        while self.frame_buf.len() >= frame_len {
            let chunk: Vec<f32> = self.frame_buf.drain(..frame_len).collect();
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / (chunk.len() as f32)).sqrt();
            if rms > 0.018 {
                self.silence_frames = 0;
                self.active_frames
                    .push(extract_band_features(&chunk, self.sample_rate));
                if self.active_frames.len() > 75 {
                    self.active_frames.remove(0);
                }
            } else if !self.active_frames.is_empty() {
                self.silence_frames += 1;
                if self.silence_frames >= 6 {
                    if self.active_frames.len() >= 6 {
                        matched = self.match_active(max_dtw_dist);
                    }
                    self.active_frames.clear();
                    self.silence_frames = 0;
                }
            }
        }
        matched
    }

    fn match_active(&self, max_dtw_dist: f32) -> Option<String> {
        let mut best_name: Option<String> = None;
        let mut best_dist = max_dtw_dist;

        for tpl in &self.templates {
            let len_ratio = (self.active_frames.len() as f32) / (tpl.frames.len().max(1) as f32);
            if !(0.45..=2.2).contains(&len_ratio) {
                continue;
            }
            let dist = dtw_distance(&self.active_frames, &tpl.frames);
            if dist < best_dist {
                best_dist = dist;
                best_name = Some(tpl.name.clone());
            }
        }
        best_name
    }
}

fn extract_band_features(frame: &[f32], sample_rate: f32) -> [f32; 8] {
    let mut out = [0.0_f32; 8];
    let n = frame.len() as f32;
    let mut sum_sq = 1e-6_f32;

    for (b_idx, &freq) in BAND_FREQS_HZ.iter().enumerate() {
        let omega = TAU * freq / sample_rate;
        let coeff = 2.0 * omega.cos();
        let mut q1 = 0.0_f32;
        let mut q2 = 0.0_f32;
        for &x in frame {
            let q0 = coeff * q1 - q2 + x;
            q2 = q1;
            q1 = q0;
        }
        let power = (q1 * q1 + q2 * q2 - q1 * q2 * coeff).max(0.0) / n;
        let log_e = (1.0 + power).ln();
        out[b_idx] = log_e;
        sum_sq += log_e * log_e;
    }

    let norm = sum_sq.sqrt();
    for v in &mut out {
        *v /= norm;
    }
    out
}

fn dtw_distance(a: &[[f32; 8]], b: &[[f32; 8]]) -> f32 {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        return f32::MAX;
    }
    let mut prev = vec![f32::MAX / 2.0; m + 1];
    let mut curr = vec![f32::MAX / 2.0; m + 1];
    prev[0] = 0.0;

    for i in 1..=n {
        curr[0] = f32::MAX / 2.0;
        for j in 1..=m {
            let cost = l2_frame(&a[i - 1], &b[j - 1]);
            let best_prev = prev[j].min(curr[j - 1]).min(prev[j - 1]);
            curr[j] = cost + best_prev;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m] / ((n + m) as f32)
}

fn l2_frame(a: &[f32; 8], b: &[f32; 8]) -> f32 {
    let mut sum = 0.0_f32;
    for i in 0..8 {
        let d = a[i] - b[i];
        sum += d * d;
    }
    sum.sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn laughter_detector_triggers_on_rhythmic_bursts_only() {
        let sr = 16_000.0;
        let mut det = LaughterDetector::new(sr, 0.15);
        assert!(!det.process_samples(&vec![0.4_f32; 1600]));
        assert!(!det.process_samples(&vec![0.0_f32; 1600]));

        let mut det2 = LaughterDetector::new(sr, 0.15);
        let mut triggered = false;
        for _ in 0..4 {
            triggered |= det2.process_samples(&vec![0.45_f32; 1600]);
            triggered |= det2.process_samples(&vec![0.0_f32; 1600]);
        }
        assert!(triggered);
    }

    #[test]
    fn keyword_spotter_matches_enrolled_phrase() {
        let sr = 16_000.0;
        let phrase: Vec<f32> = (0..8000)
            .map(|i| {
                let t = (i as f32) / sr;
                (t * 450.0 * TAU).sin() * 0.4 + (t * 1150.0 * TAU).sin() * 0.25
            })
            .collect();
        let tpl = KeywordSpotter::enroll_from_pcm("klip al".into(), &phrase, sr).unwrap();
        let mut spotter = KeywordSpotter::new(sr, vec![tpl]);
        let mut input = phrase;
        input.extend(vec![0.0_f32; 4000]);
        assert_eq!(spotter.process_samples(&input, 0.35).as_deref(), Some("klip al"));
    }
}
