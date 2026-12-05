//! Online recognition and metadata waterfall.
//!
//! The Shazam client generates a real `vnd.shazam.sig` v1 binary payload
//! (constellation peaks -> band-delta encoding -> CRC32 header) and posts it to
//! the public discovery endpoint. MusicBrainz and LRCLIB enrich the result.
//!
//! All network calls are bounded with timeouts and fail gracefully so the TUI
//! remains usable offline.

use crate::dsp;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::Utc;
use reqwest::Client;
use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;
use uuid::Uuid;

const USER_AGENT: &str =
    "Dalvik/2.1.0 (Linux; U; Android 13; Pixel 7 Build/TQ3A.230901.001)";
const SHAZAM_FFT: usize = 2048;
/// 16000 / 128 = 125 frames/sec -- Shazam's delta_frames clock.
const SHAZAM_HOP: usize = 128;
const SHAZAM_MAGIC: u32 = 0xCAFE_2580;
const SHAZAM_UNKNOWN: u32 = 0x9411_9C00;
const SHAZAM_TAIL: u32 = 0x007C_0000;
const PEAK_RADIUS: isize = 3;
const PEAK_THRESHOLD_RATIO: f64 = 1.5;
const MIN_PEAK_ENERGY: f32 = 1.0 / 64.0;
/// One peak every 5 frames at 125 fps ≈ 25 peaks/sec ceiling; the SNR gate
/// keeps typical music around 15–20 peaks/sec.
const PEAK_BUCKET_FRAMES: usize = 5;
const MAX_SIGNATURE_SECONDS: usize = 10;

const SHAZAM_BANDS: [(u32, f32, f32); 4] = [
    (0x6003_0040, 250.0, 520.0),
    (0x6003_0041, 520.0, 1450.0),
    (0x6003_0042, 1450.0, 3500.0),
    (0x6003_0043, 3500.0, 5500.0),
];

#[derive(Debug)]
pub enum ShazamError {
    NoMatch,
    Http(u16),
    Network(String),
    Api(String),
}

impl fmt::Display for ShazamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMatch => write!(f, "No match found"),
            Self::Http(status) => write!(f, "HTTP {status}"),
            Self::Network(message) => write!(f, "{message}"),
            Self::Api(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ShazamError {}

#[derive(Debug, Clone, Default)]
pub struct SongMeta {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub year: Option<String>,
    pub isrc: Option<String>,
    pub genre: Option<String>,
    pub cover_url: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct CloudMatch {
    pub meta: SongMeta,
    pub offset_secs: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct Enrichment {
    pub album: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub isrc: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LyricsLine {
    pub timestamp: Option<f64>,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct LyricsDoc {
    pub synced: bool,
    pub plain: String,
    pub lines: Vec<LyricsLine>,
}

fn client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("building HTTP client")
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Debug, Clone, Copy)]
struct SignaturePeak {
    band: usize,
    frame: u32,
    /// SongRec's corrected frequency bin (FFT bin * 64 + interpolation).
    freq_bin: u16,
    /// SongRec's log magnitude, encoded as a 16-bit value.
    magnitude: u16,
}

/// Build the `data:audio/vnd.shazam.sig;base64,...` URI for a 16 kHz mono
/// slice (at most 10 seconds of it is used, matching Shazam's rolling window).
pub fn build_shazam_signature(samples: &[f32]) -> String {
    let bytes = build_signature_bytes(samples);
    format!(
        "data:audio/vnd.shazam.sig;base64,{}",
        BASE64.encode(bytes)
    )
}

fn build_signature_bytes(samples: &[f32]) -> Vec<u8> {
    let max_samples = dsp::SAMPLE_RATE as usize * MAX_SIGNATURE_SECONDS;
    let slice = if samples.len() > max_samples {
        &samples[..max_samples]
    } else {
        samples
    };
    let body = build_signature_body(slice);
    let mut out = Vec::with_capacity(48 + body.len());
    out.extend_from_slice(&SHAZAM_MAGIC.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC32 placeholder
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&SHAZAM_UNKNOWN.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // RawSignatureHeader.shifted_sample_rate_id: 3 (16 kHz) << 27.
    out.extend_from_slice(&(3u32 << 27).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // number_samples + sample_rate * 0.24
    out.extend_from_slice(&((slice.len() as u32).saturating_add(3_840)).to_le_bytes());
    out.extend_from_slice(&SHAZAM_TAIL.to_le_bytes());
    debug_assert_eq!(out.len(), 48);
    out.extend_from_slice(&body);

    let crc = crc32_ieee(&out[8..]);
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    out
}

fn build_signature_body(samples: &[f32]) -> Vec<u8> {
    let peaks = extract_signature_peaks(samples);
    let mut contents = Vec::new();

    for (band, &(tag, _, _)) in SHAZAM_BANDS.iter().enumerate() {
        let mut entries = Vec::new();
        let mut last_frame = 0u32;
        for peak in peaks.iter().filter(|peak| peak.band == band) {
            let delta = peak.frame.saturating_sub(last_frame);
            if delta >= 255 {
                entries.push(0xFFu8);
                entries.extend_from_slice(&peak.frame.to_le_bytes());
            } else {
                entries.push(delta as u8);
            }
            entries.extend_from_slice(&peak.magnitude.to_le_bytes());
            entries.extend_from_slice(&peak.freq_bin.to_le_bytes());
            last_frame = peak.frame;
        }
        if entries.is_empty() {
            continue;
        }
        let unpadded = entries.len();
        while entries.len() % 4 != 0 {
            entries.push(0);
        }
        contents.extend_from_slice(&tag.to_le_bytes());
        contents.extend_from_slice(&(unpadded as u32).to_le_bytes());
        contents.extend_from_slice(&entries);
    }

    let mut body = Vec::with_capacity(contents.len() + 8);
    body.extend_from_slice(&0x4000_0000u32.to_le_bytes());
    body.extend_from_slice(&((contents.len() as u32) + 8).to_le_bytes());
    body.extend_from_slice(&contents);
    body
}

fn extract_signature_peaks(samples: &[f32]) -> Vec<SignaturePeak> {
    if samples.len() < SHAZAM_FFT {
        return Vec::new();
    }
    let frames = (samples.len() - SHAZAM_FFT) / SHAZAM_HOP + 1;
    let bins = SHAZAM_FFT / 2 + 1;
    let bin_hz = dsp::SAMPLE_RATE as f32 / SHAZAM_FFT as f32;
    // SongRec's hanning(2050)[1:-1], i.e. no zero samples at the edges.
    let window: Vec<f32> = (0..SHAZAM_FFT)
        .map(|i| {
            let x = std::f32::consts::PI * 2.0 * (i + 1) as f32 / (SHAZAM_FFT as f32 + 1.0);
            0.5 - 0.5 * x.cos()
        })
        .collect();

    let mut band_ranges = Vec::with_capacity(SHAZAM_BANDS.len());
    for &(_, lo_hz, hi_hz) in SHAZAM_BANDS.iter() {
        let lo = ((lo_hz / bin_hz).round() as usize).clamp(1, bins - 2);
        let hi = ((hi_hz / bin_hz).round() as usize).clamp(lo + 2, bins - 1);
        band_ranges.push((lo, hi));
    }

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(SHAZAM_FFT);
    let mut buffer = vec![Complex::new(0.0f32, 0.0); SHAZAM_FFT];
    let mut spectrum = vec![0.0f32; frames * bins];

    for frame in 0..frames {
        let start = frame * SHAZAM_HOP;
        for i in 0..SHAZAM_FFT {
            // SongRec's v1 protocol scales normalized f32 PCM back to s16.
            buffer[i] = Complex::new(samples[start + i] * 32768.0 * window[i], 0.0);
        }
        fft.process(&mut buffer);
        let base = frame * bins;
        for bin in 0..bins {
            let value = buffer[bin];
            // SongRec divides the s16 FFT power by 2^17 and clamps the floor.
            let power = (value.re * value.re + value.im * value.im) / (1u32 << 17) as f32;
            spectrum[base + bin] = power.max(1e-10);
        }
    }

    // 2D prefix sums make the ±3 local mean cheap for every candidate bin.
    let stride = bins + 1;
    let mut prefix = vec![0.0f64; (frames + 1) * stride];
    for frame in 0..frames {
        let mut row_sum = 0.0f64;
        for bin in 0..bins {
            row_sum += spectrum[frame * bins + bin] as f64;
            prefix[(frame + 1) * stride + bin + 1] =
                prefix[frame * stride + bin + 1] + row_sum;
        }
    }
    let region_sum = |f0: usize, f1: usize, b0: usize, b1: usize| -> f64 {
        prefix[f1 * stride + b1] - prefix[f0 * stride + b1] - prefix[f1 * stride + b0]
            + prefix[f0 * stride + b0]
    };

    let mut buckets: Vec<Option<SignaturePeak>> =
        vec![None; (frames + PEAK_BUCKET_FRAMES - 1) / PEAK_BUCKET_FRAMES];
    for (band, &(lo, hi)) in band_ranges.iter().enumerate() {
        for frame in 0..frames {
            for bin in lo..hi {
                let energy = spectrum[frame * bins + bin];
                if energy <= MIN_PEAK_ENERGY {
                    continue;
                }

                let f0 = frame.saturating_sub(PEAK_RADIUS as usize);
                let f1 = (frame + PEAK_RADIUS as usize + 1).min(frames);
                let b0 = bin.saturating_sub(PEAK_RADIUS as usize);
                let b1 = (bin + PEAK_RADIUS as usize + 1).min(bins);
                let area = ((f1 - f0) * (b1 - b0)).max(1) as f64;
                let local_mean = region_sum(f0, f1, b0, b1) / area;
                if energy as f64 <= local_mean * PEAK_THRESHOLD_RATIO {
                    continue;
                }

                let mut is_max = true;
                'neighbours: for df in -PEAK_RADIUS..=PEAK_RADIUS {
                    for db in -PEAK_RADIUS..=PEAK_RADIUS {
                        if df == 0 && db == 0 {
                            continue;
                        }
                        let nf = frame as isize + df;
                        let nb = bin as isize + db;
                        if nf < 0 || nb < 0 {
                            continue;
                        }
                        let (nf, nb) = (nf as usize, nb as usize);
                        if nf >= frames || nb >= bins {
                            continue;
                        }
                        let neighbour = spectrum[nf * bins + nb];
                        let loses_tie = neighbour == energy
                            && (df < 0 || (df == 0 && db < 0));
                        if neighbour > energy || loses_tie {
                            is_max = false;
                            break 'neighbours;
                        }
                    }
                }
                if !is_max {
                    continue;
                }

                let magnitude = (energy.max(1.0 / 64.0).ln() * 1477.3 + 6144.0) as u16;
                let before = (spectrum[frame * bins + bin - 1].max(1.0 / 64.0).ln()
                    * 1477.3
                    + 6144.0) as f32;
                let after = (spectrum[frame * bins + bin + 1].max(1.0 / 64.0).ln()
                    * 1477.3
                    + 6144.0) as f32;
                let centre = magnitude as f32;
                let variation_1 = centre * 2.0 - before - after;
                if variation_1 <= 0.0 {
                    continue;
                }
                let variation_2 = (after - before) * 32.0 / variation_1;
                let corrected = bin as f32 * 64.0 + variation_2;
                if corrected < 0.0 || corrected > u16::MAX as f32 {
                    continue;
                }
                let freq_hz = corrected * (16_000.0 / 2.0 / 1024.0 / 64.0);
                if !(250.0..=5500.0).contains(&freq_hz) {
                    continue;
                }
                let candidate = SignaturePeak {
                    band,
                    frame: frame as u32,
                    freq_bin: corrected as u16,
                    magnitude,
                };
                let bucket = frame / PEAK_BUCKET_FRAMES;
                let replace = buckets[bucket]
                    .map(|current| candidate.magnitude > current.magnitude)
                    .unwrap_or(true);
                if replace {
                    buckets[bucket] = Some(candidate);
                }
            }
        }
    }

    let mut peaks: Vec<SignaturePeak> = buckets.into_iter().flatten().collect();
    peaks.sort_by_key(|peak| (peak.frame, peak.band));
    peaks
}

/// Peak counts per Shazam band, for `klang debug-audio`.
pub fn debug_peak_counts(samples: &[f32]) -> [usize; 4] {
    let mut counts = [0usize; 4];
    for peak in extract_signature_peaks(samples) {
        counts[peak.band] += 1;
    }
    counts
}

/// CPU-side Shazam work (resampling window + constellation + signature).
#[derive(Debug, Clone)]
pub struct ShazamRequest {
    pub signature: String,
    pub sample_ms: u64,
    pub timestamp: i64,
}

/// Build the expensive signature payload. Call this from `spawn_blocking`.
pub fn prepare_shazam_request(samples: &[f32]) -> Result<ShazamRequest, ShazamError> {
    if samples.len() < dsp::SAMPLE_RATE as usize {
        return Err(ShazamError::Api(
            "need at least one second of audio for Shazam".to_string(),
        ));
    }
    let max_samples = dsp::SAMPLE_RATE as usize * MAX_SIGNATURE_SECONDS;
    let slice = if samples.len() > max_samples {
        &samples[..max_samples]
    } else {
        samples
    };
    Ok(ShazamRequest {
        signature: build_shazam_signature(slice),
        sample_ms: slice.len() as u64 * 1000 / dsp::SAMPLE_RATE as u64,
        timestamp: Utc::now().timestamp_millis(),
    })
}

/// POST a prepared signature and return the raw HTTP status plus body.
async fn post_shazam_prepared(
    request: &ShazamRequest,
) -> Result<(u16, String), ShazamError> {
    let uuid = Uuid::new_v4();
    let url = format!(
        "https://amp.shazam.com/discovery/v5/en/US/android/-/tag/{uuid}/{uuid}?sync=true&webv3=true&sampling=true&connected=&shazamapiversion=v3&sharehub=true&hidelb=true&video=v3"
    );
    let body = json!({
        "geolocation": { "altitude": 0, "latitude": 0, "longitude": 0 },
        "signature": {
            "samplems": request.sample_ms,
            "timestamp": request.timestamp,
            "uri": request.signature
        },
        "timestamp": request.timestamp,
        "timezone": "Europe/Paris"
    });

    let client = client().map_err(|err| ShazamError::Network(err.to_string()))?;
    let response = client
        .post(&url)
        .header("User-Agent", USER_AGENT)
        .header("Content-Type", "application/json")
        .header("Content-Language", "en_US")
        .json(&body)
        .send()
        .await
        .map_err(|err| ShazamError::Network(err.to_string()))?;

    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|err| ShazamError::Network(err.to_string()))?;
    Ok((status, body))
}

/// Send a signature prepared on the blocking pool.
pub async fn send_shazam_prepared(
    request: &ShazamRequest,
) -> Result<CloudMatch, ShazamError> {
    let (status, body) = post_shazam_prepared(request).await?;
    if !(200..300).contains(&status) {
        return Err(ShazamError::Http(status));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|err| ShazamError::Api(format!("parsing Shazam response: {err}")))?;
    parse_shazam_response(&value)
}

/// Query Shazam's discovery endpoint. Signature generation runs on the
/// blocking pool so the caller's async runtime is never occupied by FFTs.
pub async fn identify_shazam(samples: &[f32]) -> Result<CloudMatch, ShazamError> {
    let owned = samples.to_vec();
    let request = tokio::task::spawn_blocking(move || prepare_shazam_request(&owned))
        .await
        .map_err(|err| ShazamError::Api(format!("signature worker failed: {err}")))??;
    send_shazam_prepared(&request).await
}

/// Raw Shazam probe for `klang debug-audio` (status + response body).
pub async fn debug_shazam_request(samples: &[f32]) -> Result<(u16, String), ShazamError> {
    let owned = samples.to_vec();
    let request = tokio::task::spawn_blocking(move || prepare_shazam_request(&owned))
        .await
        .map_err(|err| ShazamError::Api(format!("signature worker failed: {err}")))??;
    post_shazam_prepared(&request).await
}

fn parse_shazam_response(value: &Value) -> Result<CloudMatch, ShazamError> {
    let matches = value
        .get("matches")
        .and_then(|m| m.as_array())
        .ok_or(ShazamError::NoMatch)?;
    let first = matches.first().ok_or(ShazamError::NoMatch)?;
    // Current discovery responses put the matched track at the top level;
    // older responses nested it inside matches[0]. Support both.
    let track = value
        .get("track")
        .or_else(|| first.get("track"))
        .ok_or(ShazamError::NoMatch)?;

    let title = track
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown title")
        .to_string();
    let artist = track
        .get("subtitle")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown artist")
        .to_string();

    let mut meta = SongMeta {
        title,
        artist,
        source: "Shazam".to_string(),
        ..Default::default()
    };

    if let Some(isrc) = track
        .get("isrc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        meta.isrc = Some(isrc.to_string());
    }
    if let Some(cover) = track
        .get("images")
        .and_then(|i| i.get("coverart"))
        .and_then(|v| v.as_str())
    {
        meta.cover_url = Some(cover.to_string());
    }
    if let Some(primary) = track
        .get("genres")
        .and_then(|g| g.get("primary"))
        .and_then(|v| v.as_str())
    {
        meta.genre = Some(primary.to_string());
    }

    if let Some(sections) = track.get("sections").and_then(|s| s.as_array()) {
        for section in sections {
            let is_song = section
                .get("type")
                .and_then(|t| t.as_str())
                .map(|t| t.eq_ignore_ascii_case("song"))
                .unwrap_or(false);
            if !is_song {
                continue;
            }
            if let Some(metadata) = section.get("metadata").and_then(|m| m.as_array()) {
                for entry in metadata {
                    let key = entry
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_lowercase();
                    let text = entry.get("text").and_then(|v| v.as_str()).unwrap_or_default();
                    if text.is_empty() {
                        continue;
                    }
                    match key.as_str() {
                        "album" | "album name" => meta.album = Some(text.to_string()),
                        "released" | "release date" | "year" => {
                            meta.year = Some(text.to_string())
                        }
                        "genre" => meta.genre = Some(text.to_string()),
                        "isrc" => meta.isrc = Some(text.to_string()),
                        _ => {}
                    }
                }
            }
        }
    }

    if meta.album.is_none() {
        if let Some(album) = track.get("albumName").and_then(|v| v.as_str()) {
            meta.album = Some(album.to_string());
        }
    }
    let offset_secs = first
        .get("offset")
        .and_then(|v| v.as_f64())
        .map(|offset| offset / 1000.0)
        .or_else(|| {
            first
                .get("timeSkew")
                .and_then(|v| v.as_f64())
                .map(|skew| skew / 1000.0)
        });

    Ok(CloudMatch { meta, offset_secs })
}

/// Enrich metadata with MusicBrainz. Best-effort only.
pub async fn enrich_musicbrainz(artist: &str, title: &str) -> Result<Enrichment> {
    if artist.trim().is_empty() || title.trim().is_empty() {
        bail!("artist and title required for MusicBrainz");
    }
    let query = format!(
        "recording:\"{}\" AND artist:\"{}\"",
        title.replace('"', ""),
        artist.replace('"', "")
    );
    let response = client()?
        .get("https://musicbrainz.org/ws/2/recording/")
        .query(&[("query", query.as_str()), ("fmt", "json"), ("limit", "1")])
        .header(
            "User-Agent",
            "klang/0.1.0 (terminal music recognition; https://github.com/Rutytoi220/klang)",
        )
        .header("Accept", "application/json")
        .send()
        .await
        .context("MusicBrainz request failed")?;
    if !response.status().is_success() {
        bail!("MusicBrainz returned HTTP {}", response.status());
    }
    let value: Value = response.json().await.context("parsing MusicBrainz")?;
    let recording = value
        .get("recordings")
        .and_then(|r| r.as_array())
        .and_then(|r| r.first())
        .ok_or_else(|| anyhow!("MusicBrainz returned no recordings"))?;

    let mut enrichment = Enrichment::default();
    if let Some(releases) = recording.get("releases").and_then(|r| r.as_array()) {
        if let Some(release) = releases.first() {
            enrichment.album = release
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            enrichment.year = release
                .get("date")
                .and_then(|v| v.as_str())
                .map(|s| {
                    if s.len() >= 4 {
                        s[..4].to_string()
                    } else {
                        s.to_string()
                    }
                })
                .or_else(|| {
                    release
                        .get("release-group")
                        .and_then(|g| g.get("first-release-date"))
                        .and_then(|v| v.as_str())
                        .map(|s| {
                            if s.len() >= 4 {
                                s[..4].to_string()
                            } else {
                                s.to_string()
                            }
                        })
                });
        }
    }
    if enrichment.year.is_none() {
        enrichment.year = recording
            .get("first-release-date")
            .and_then(|v| v.as_str())
            .map(|s| {
                if s.len() >= 4 {
                    s[..4].to_string()
                } else {
                    s.to_string()
                }
            });
    }
    if let Some(tags) = recording.get("tags").and_then(|t| t.as_array()) {
        if let Some(tag) = tags
            .first()
            .and_then(|t| t.get("name"))
            .and_then(|n| n.as_str())
        {
            enrichment.genre = Some(tag.to_string());
        }
    }
    if let Some(isrcs) = recording.get("isrcs").and_then(|i| i.as_array()) {
        if let Some(isrc) = isrcs.first().and_then(|i| i.as_str()) {
            enrichment.isrc = Some(isrc.to_string());
        }
    }
    Ok(enrichment)
}

/// Fetch synced (or plain) lyrics from LRCLIB.
pub async fn fetch_lyrics(
    artist: &str,
    title: &str,
    album: Option<&str>,
    duration_secs: Option<f64>,
) -> Result<Option<LyricsDoc>> {
    if artist.trim().is_empty() || title.trim().is_empty() {
        return Ok(None);
    }
    let client = client()?;
    let mut query: Vec<(&str, String)> = vec![
        ("artist_name", artist.to_string()),
        ("track_name", title.to_string()),
    ];
    if let Some(album) = album.filter(|a| !a.trim().is_empty()) {
        query.push(("album_name", album.to_string()));
    }
    if let Some(duration) = duration_secs.filter(|d| *d > 0.0) {
        query.push(("duration", format!("{:.0}", duration.round())));
    }

    let response = client
        .get("https://lrclib.net/api/get")
        .query(&query)
        .send()
        .await;
    if let Ok(response) = response {
        if response.status().is_success() {
            if let Ok(value) = response.json::<Value>().await {
                if let Some(doc) = lyrics_from_value(&value) {
                    return Ok(Some(doc));
                }
            }
        }
    }

    // Fallback: fuzzy search and pick the first result carrying lyrics.
    let search = format!("{} {}", artist, title);
    let response = client
        .get("https://lrclib.net/api/search")
        .query(&[("q", search.as_str())])
        .send()
        .await;
    if let Ok(response) = response {
        if response.status().is_success() {
            if let Ok(value) = response.json::<Value>().await {
                if let Some(items) = value.as_array() {
                    for item in items {
                        if let Some(doc) = lyrics_from_value(item) {
                            return Ok(Some(doc));
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

fn lyrics_from_value(value: &Value) -> Option<LyricsDoc> {
    if value
        .get("instrumental")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Some(LyricsDoc {
            synced: false,
            plain: "(instrumental)".to_string(),
            lines: vec![LyricsLine {
                timestamp: None,
                text: "(instrumental)".to_string(),
            }],
        });
    }
    if let Some(synced) = value
        .get("syncedLyrics")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let lines = parse_synced_lyrics(synced);
        if !lines.is_empty() {
            return Some(LyricsDoc {
                synced: true,
                plain: synced.to_string(),
                lines,
            });
        }
    }
    if let Some(plain) = value
        .get("plainLyrics")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let lines = plain
            .lines()
            .map(|line| LyricsLine {
                timestamp: None,
                text: line.to_string(),
            })
            .collect();
        return Some(LyricsDoc {
            synced: false,
            plain: plain.to_string(),
            lines,
        });
    }
    None
}

fn parse_synced_lyrics(input: &str) -> Vec<LyricsLine> {
    let mut lines = Vec::new();
    for raw in input.lines() {
        let line = raw.trim();
        if !line.starts_with('[') {
            continue;
        }
        let Some(end) = line.find(']') else { continue };
        let timestamp = &line[1..end];
        let Some(secs) = parse_timestamp(timestamp) else {
            continue;
        };
        let text = line[end + 1..].trim().to_string();
        if text.is_empty() {
            continue;
        }
        lines.push(LyricsLine {
            timestamp: Some(secs),
            text,
        });
    }
    lines
}

fn parse_timestamp(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let minutes: f64 = parts.next()?.trim().parse().ok()?;
    let seconds: f64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(minutes * 60.0 + seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_reference() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn signature_header_and_crc_are_valid() {
        let samples = vec![0.0f32; dsp::SAMPLE_RATE as usize * 2];
        let bytes = build_signature_bytes(&samples);
        assert!(bytes.len() >= 48);
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            SHAZAM_MAGIC
        );
        let payload = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        assert_eq!(payload, bytes.len() - 48);
        let crc = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert_eq!(crc, crc32_ieee(&bytes[8..]));
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            3 << 27
        );
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            samples.len() as u32 + 3_840
        );
        assert_eq!(
            u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
            0x4000_0000
        );
        assert_eq!(
            u32::from_le_bytes(bytes[52..56].try_into().unwrap()) as usize,
            bytes.len() - 48
        );
    }

    #[test]
    fn signature_contains_constellation_peaks_and_bands() {
        let samples = dsp::synthetic_test_signal(6.0);
        let peaks = extract_signature_peaks(&samples);
        assert!(!peaks.is_empty(), "no constellation peaks");
        for peak in &peaks {
            // Corrected SongRec bins: 250 Hz -> ~2048, 5500 Hz -> ~45056.
            assert!((2_000..=45_100).contains(&peak.freq_bin));
            assert!(peak.frame as f32 <= 6.0 * 125.0);
        }
        let counts = debug_peak_counts(&samples);
        assert_eq!(counts.iter().sum::<usize>(), peaks.len());
        let bytes = build_signature_bytes(&samples);
        for (tag, _, _) in SHAZAM_BANDS {
            let needle = tag.to_le_bytes();
            assert!(
                bytes.windows(4).any(|window| window == needle),
                "missing band tag {tag:#x}"
            );
        }
    }

    #[test]
    fn signature_has_shazam_uri_prefix() {
        let samples = vec![0.0f32; dsp::SAMPLE_RATE as usize + 4096];
        let sig = build_shazam_signature(&samples);
        assert!(sig.starts_with("data:audio/vnd.shazam.sig;base64,"));
    }

    #[test]
    fn synced_lyrics_parse() {
        let doc = "[00:12.34] Hello world\n[01:02.50] Second line\nnot a timestamp";
        let lines = parse_synced_lyrics(doc);
        assert_eq!(lines.len(), 2);
        assert!((lines[0].timestamp.unwrap() - 12.34).abs() < 1e-6);
        assert_eq!(lines[1].text, "Second line");
    }
}
