//! Custom combinatorial audio fingerprinting engine.
//!
//! Pipeline:
//!   PCM 16 kHz mono
//!   -> Hann-windowed 1024-sample frames (64 ms), 512-sample hop (32 ms)
//!   -> rustfft magnitude spectrum
//!   -> 5 logarithmic bands
//!   -> adaptive-threshold local-maxima peak picking
//!   -> combinatorial landmark hashes
//!
//! Hash layout (32 bits):
//!   ((f1 & 0x3FF) << 22) | ((f2 & 0x3FF) << 12) | (dt & 0xFFF)
//!
//! Frequency bins are quantized by two before packing so that small spectral
//! shifts caused by pitch/tempo resampling still land on the same hash.

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_SIZE: usize = 1024;
pub const HOP_SIZE: usize = 512;
pub const BANDS_HZ: [(f32, f32); 5] = [
    (250.0, 520.0),
    (520.0, 1000.0),
    (1000.0, 2000.0),
    (2000.0, 3500.0),
    (3500.0, 5500.0),
];
pub const MAX_DT_FRAMES: u32 = 64;
pub const MAX_FREQ_DELTA_BINS: u32 = 128;
pub const PAIRS_PER_ANCHOR: usize = 5;
pub const MAX_PEAKS_PER_FRAME: usize = 1;
/// Quantization applied to frequency bins before hashing (tolerates warp jitter).
const BIN_QUANT: u32 = 2;

/// Tempo/pitch probing modes used when looking tracks up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarpMode {
    Normal,
    SpedUp,
    Slowed,
    AllWarps,
}

impl Default for WarpMode {
    fn default() -> Self {
        Self::Normal
    }
}

impl WarpMode {
    pub fn next(self) -> Self {
        match self {
            Self::Normal => Self::SpedUp,
            Self::SpedUp => Self::Slowed,
            Self::Slowed => Self::AllWarps,
            Self::AllWarps => Self::Normal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::SpedUp => "SPED-UP",
            Self::Slowed => "SLOWED",
            Self::AllWarps => "ALL-WARPS",
        }
    }

    /// Ratios fed to [`resample_linear`] to compensate a warped recording.
    /// A ratio > 1 makes audio longer/lower; < 1 makes it shorter/higher.
    pub fn probe_ratios(self) -> Vec<f64> {
        match self {
            Self::Normal => vec![1.0],
            Self::SpedUp => vec![1.0, 1.0 / 1.08, 1.0 / 1.15],
            Self::Slowed => vec![1.0, 1.08, 1.15],
            Self::AllWarps => vec![1.0, 1.0 / 1.08, 1.0 / 1.15, 1.08, 1.15],
        }
    }
}

/// Human readable description of a compensation ratio.
pub fn warp_label(ratio: f64) -> String {
    if (ratio - 1.0).abs() < 1e-6 {
        "Normal".to_string()
    } else if ratio < 1.0 {
        format!("Sped-up +{:.0}%", (1.0 / ratio - 1.0) * 100.0)
    } else {
        format!("Slowed -{:.0}%", (1.0 - 1.0 / ratio) * 100.0)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Peak {
    pub frame: u32,
    pub bin: u16,
    /// Populated for diagnostics and tests; the live UI uses the 64-band view.
    #[allow(dead_code)]
    pub freq_hz: f32,
    #[allow(dead_code)]
    pub magnitude: f32,
}

#[derive(Debug, Clone, Default)]
pub struct Fingerprint {
    /// `(hash, anchor_time_in_frames)` pairs.
    pub hashes: Vec<(u32, u32)>,
    /// Kept for diagnostics/tests; matching only needs `hashes`.
    #[allow(dead_code)]
    pub peaks: Vec<Peak>,
    /// Number of analysis frames (kept for diagnostics/tests).
    #[allow(dead_code)]
    pub frames: usize,
}

fn fft_1024() -> Arc<dyn Fft<f32>> {
    static PLAN: OnceLock<Arc<dyn Fft<f32>>> = OnceLock::new();
    PLAN.get_or_init(|| FftPlanner::<f32>::new().plan_fft_forward(FRAME_SIZE))
        .clone()
}

fn fft_2048() -> Arc<dyn Fft<f32>> {
    static PLAN: OnceLock<Arc<dyn Fft<f32>>> = OnceLock::new();
    PLAN.get_or_init(|| FftPlanner::<f32>::new().plan_fft_forward(2048))
        .clone()
}

fn hann(size: usize) -> Vec<f32> {
    (0..size)
        .map(|i| {
            let x = std::f32::consts::PI * 2.0 * i as f32 / (size as f32 - 1.0);
            0.5 - 0.5 * x.cos()
        })
        .collect()
}

/// Linear-interpolation resampler. `ratio = input_rate / output_rate`.
/// `ratio > 1` shrinks the signal (speeds it up), `< 1` stretches it.
pub fn resample_linear(input: &[f32], ratio: f64) -> Vec<f32> {
    if input.is_empty() || !ratio.is_finite() || ratio <= 0.0 {
        return Vec::new();
    }
    let out_len = ((input.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let i0 = pos.floor() as usize;
        if i0 >= input.len() {
            break;
        }
        let frac = (pos - i0 as f64) as f32;
        let s0 = input[i0];
        let s1 = if i0 + 1 < input.len() {
            input[i0 + 1]
        } else {
            s0
        };
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

/// Root-mean-square of a slice.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

/// True RMS level in dBFS. Digital silence clamps to -140 dBFS.
pub fn rms_dbfs(samples: &[f32]) -> f32 {
    20.0 * rms(samples).max(1e-7).log10()
}

/// Fixed meter scale: -60 dBFS => 0%, 0 dBFS => 100%.
pub fn dbfs_level(dbfs: f32) -> f32 {
    ((dbfs + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Convenience for VU meters.
pub fn level_from_rms(samples: &[f32]) -> f32 {
    dbfs_level(rms_dbfs(samples))
}

pub fn frame_count(sample_count: usize) -> usize {
    if sample_count < FRAME_SIZE {
        0
    } else {
        (sample_count - FRAME_SIZE) / HOP_SIZE + 1
    }
}

/// Compute a fingerprint from 16 kHz mono PCM.
pub fn fingerprint(samples: &[f32]) -> Fingerprint {
    let n_frames = frame_count(samples.len());
    if n_frames == 0 {
        return Fingerprint::default();
    }

    let window = hann(FRAME_SIZE);
    let fft = fft_1024();
    let mut buffer = vec![Complex::new(0.0f32, 0.0); FRAME_SIZE];
    let mut band_bins = [(0usize, 0usize); 5];
    for (band, (lo_hz, hi_hz)) in BANDS_HZ.iter().enumerate() {
        let lo = ((*lo_hz as f32 * FRAME_SIZE as f32 / SAMPLE_RATE as f32).round() as usize)
            .min(FRAME_SIZE / 2 - 1);
        let hi = ((*hi_hz as f32 * FRAME_SIZE as f32 / SAMPLE_RATE as f32).round() as usize)
            .min(FRAME_SIZE / 2);
        band_bins[band] = (lo, hi.max(lo + 2));
    }

    let bin_hz = SAMPLE_RATE as f32 / FRAME_SIZE as f32;
    let mut band_ema = [1e-6f32; 5];
    let mut peaks: Vec<Peak> = Vec::new();
    let mut magnitude = vec![0.0f32; FRAME_SIZE / 2 + 1];

    for frame_idx in 0..n_frames {
        let start = frame_idx * HOP_SIZE;
        let frame = &samples[start..start + FRAME_SIZE];
        let level = rms(frame);
        if level < 5e-4 {
            for e in band_ema.iter_mut() {
                *e *= 0.8;
            }
            continue;
        }

        for (i, slot) in buffer.iter_mut().enumerate() {
            *slot = Complex::new(frame[i] * window[i], 0.0);
        }
        fft.process(&mut buffer);
        for (i, m) in magnitude.iter_mut().enumerate() {
            *m = buffer[i].norm();
        }

        let mut candidates: Vec<(f32, u16)> = Vec::with_capacity(10);
        for (band, &(lo, hi)) in band_bins.iter().enumerate() {
            let mut band_sum = 0.0f32;
            for &m in &magnitude[lo..hi] {
                band_sum += m;
            }
            let band_mean = band_sum / (hi - lo).max(1) as f32;
            band_ema[band] = band_ema[band] * 0.92 + band_mean * 0.08;
            let threshold = (band_ema[band] * 1.15).max(2e-3);

            let mut best: Option<(f32, u16)> = None;
            for bin in (lo + 1)..(hi - 1) {
                let m = magnitude[bin];
                if m <= magnitude[bin - 1] || m < magnitude[bin + 1] || m < threshold {
                    continue;
                }
                let score = m - threshold;
                if best.map_or(true, |(s, _)| score > s) {
                    best = Some((score, bin as u16));
                }
            }
            if let Some(b) = best {
                candidates.push(b);
            }
        }

        candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        candidates.truncate(MAX_PEAKS_PER_FRAME);
        for (score, bin) in candidates {
            peaks.push(Peak {
                frame: frame_idx as u32,
                bin,
                freq_hz: bin as f32 * bin_hz,
                magnitude: score,
            });
        }
    }

    peaks.sort_by_key(|p| (p.frame, p.bin));
    let hashes = hashes_from_peaks(&peaks);
    Fingerprint {
        hashes,
        peaks,
        frames: n_frames,
    }
}

/// Build combinatorial landmark hashes from a sorted peak list.
pub fn hashes_from_peaks(peaks: &[Peak]) -> Vec<(u32, u32)> {
    let mut hashes = Vec::with_capacity(peaks.len() * 2);
    for (i, anchor) in peaks.iter().enumerate() {
        let mut paired = 0usize;
        for target in &peaks[i + 1..] {
            if target.frame <= anchor.frame {
                continue;
            }
            let dt = target.frame - anchor.frame;
            if dt > MAX_DT_FRAMES {
                break;
            }
            let f1 = anchor.bin as u32;
            let f2 = target.bin as u32;
            if f1.abs_diff(f2) > MAX_FREQ_DELTA_BINS {
                continue;
            }
            let f1q = (f1 / BIN_QUANT) & 0x3FF;
            let f2q = (f2 / BIN_QUANT) & 0x3FF;
            let hash = (f1q << 22) | (f2q << 12) | (dt & 0xFFF);
            hashes.push((hash, anchor.frame));
            paired += 1;
            if paired >= PAIRS_PER_ANCHOR {
                break;
            }
        }
    }
    hashes
}

/// 64-band normalized magnitudes for the live spectrum visualizer.
pub fn spectrum_bars(samples: &[f32], bars: usize) -> Vec<f32> {
    if bars == 0 {
        return Vec::new();
    }
    if samples.is_empty() {
        return vec![0.0; bars];
    }
    const N: usize = 2048;
    let take = samples.len().min(N);
    let slice = &samples[samples.len() - take..];
    let window = hann(N);
    let mut buf = vec![Complex::new(0.0f32, 0.0); N];
    // Right-align the most recent samples so the newest audio is always visible.
    let offset = N - take;
    for i in 0..N {
        let s = if i >= offset { slice[i - offset] } else { 0.0 };
        buf[i] = Complex::new(s * window[i], 0.0);
    }
    let fft = fft_2048();
    fft.process(&mut buf);
    let mag: Vec<f32> = buf[..N / 2].iter().map(|c| c.norm()).collect();

    let nyquist = SAMPLE_RATE as f32 / 2.0;
    let f_lo = 40.0f32;
    let f_hi = nyquist.min(7800.0);
    let bin_hz = SAMPLE_RATE as f32 / N as f32;
    // Hann coherent gain 0.5: a full-scale sine has magnitude N/4.
    let full_scale_magnitude = N as f32 / 4.0;
    let mut out = Vec::with_capacity(bars);
    for b in 0..bars {
        let t0 = b as f32 / bars as f32;
        let t1 = (b + 1) as f32 / bars as f32;
        let lo = f_lo * (f_hi / f_lo).powf(t0);
        let hi = f_lo * (f_hi / f_lo).powf(t1);
        let b0 = ((lo / bin_hz) as usize).min(mag.len() - 1);
        let b1 = ((hi / bin_hz) as usize).max(b0 + 1).min(mag.len());
        let mut peak = 0.0f32;
        for &m in &mag[b0..b1] {
            peak = peak.max(m);
        }
        let amplitude = (peak / full_scale_magnitude).max(1e-7);
        let dbfs = 20.0 * amplitude.log10();
        out.push(dbfs_level(dbfs));
    }
    out
}

/// A rich, varied multi-tone signal used by tests and manual smoke checks.
#[cfg(test)]
pub fn synthetic_test_signal(secs: f64) -> Vec<f32> {
    let n = (secs * SAMPLE_RATE as f64) as usize;
    let tones = [
        320.0f32, 540.0, 780.0, 990.0, 1330.0, 1710.0, 2140.0, 2680.0, 3230.0, 3890.0, 4460.0,
        5010.0,
    ];
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f32 / SAMPLE_RATE as f32;
        let idx = ((t / 0.28) as usize) % tones.len();
        let f = tones[idx];
        let env = 0.55 + 0.25 * (2.0 * std::f32::consts::PI * 3.1 * t).sin();
        let s = (2.0 * std::f32::consts::PI * f * t).sin()
            + 0.45 * (2.0 * std::f32::consts::PI * f * 1.51 * t).sin()
            + 0.2 * (2.0 * std::f32::consts::PI * f * 0.5 * t).sin();
        out.push(env * s * 0.4);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_changes_length_and_preserves_shape() {
        let input: Vec<f32> = (0..16_000)
            .map(|i| (i as f32 / 16_000.0 * 440.0 * std::f32::consts::TAU).sin())
            .collect();
        let sped = resample_linear(&input, 1.08);
        assert!((sped.len() as f64 - input.len() as f64 / 1.08).abs() < 2.0);
        let restored = resample_linear(&sped, 1.0 / 1.08);
        assert!((restored.len() as i64 - input.len() as i64).abs() <= 2);
    }

    #[test]
    fn fingerprint_finds_peaks_and_hashes() {
        let signal = synthetic_test_signal(6.0);
        let fp = fingerprint(&signal);
        assert!(fp.frames > 100);
        assert!(fp.peaks.len() > 60, "peaks: {}", fp.peaks.len());
        assert!(fp.hashes.len() > 100, "hashes: {}", fp.hashes.len());
        for peak in &fp.peaks {
            assert!(peak.bin < (FRAME_SIZE / 2) as u16);
            assert!(peak.freq_hz >= 200.0 && peak.freq_hz <= 6000.0);
        }
    }

    #[test]
    fn hash_packing_round_trips_its_fields() {
        let peaks = vec![
            Peak {
                frame: 0,
                bin: 20,
                freq_hz: 300.0,
                magnitude: 1.0,
            },
            Peak {
                frame: 10,
                bin: 60,
                freq_hz: 900.0,
                magnitude: 1.0,
            },
        ];
        let hashes = hashes_from_peaks(&peaks);
        assert_eq!(hashes.len(), 1);
        let h = hashes[0].0;
        let f1 = (h >> 22) & 0x3FF;
        let f2 = (h >> 12) & 0x3FF;
        let dt = h & 0xFFF;
        assert_eq!(f1, 10);
        assert_eq!(f2, 30);
        assert_eq!(dt, 10);
    }

    #[test]
    fn warp_ratios_include_expected_compensation() {
        assert_eq!(WarpMode::Normal.probe_ratios(), vec![1.0]);
        let sped = WarpMode::SpedUp.probe_ratios();
        assert!(sped.iter().any(|r| (r - 1.0 / 1.08).abs() < 1e-9));
        let slowed = WarpMode::Slowed.probe_ratios();
        assert!(slowed.iter().any(|r| (r - 1.08).abs() < 1e-9));
        assert_eq!(WarpMode::AllWarps.probe_ratios().len(), 5);
    }

    #[test]
    fn spectrum_bars_are_normalized() {
        let signal = synthetic_test_signal(1.0);
        let bars = spectrum_bars(&signal, 64);
        assert_eq!(bars.len(), 64);
        assert!(bars.iter().all(|v| (0.0..=1.0).contains(v)));
        assert!(bars.iter().any(|v| *v > 0.1));
    }

    #[test]
    fn dbfs_meter_uses_fixed_scale() {
        assert_eq!(dbfs_level(-60.0), 0.0);
        assert_eq!(dbfs_level(-120.0), 0.0);
        assert_eq!(dbfs_level(0.0), 1.0);
        assert!((dbfs_level(-30.0) - 0.5).abs() < 1e-6);
        let silence = vec![0.0f32; 4096];
        assert_eq!(level_from_rms(&silence), 0.0);
        assert_eq!(spectrum_bars(&silence, 32), vec![0.0; 32]);
    }
}
