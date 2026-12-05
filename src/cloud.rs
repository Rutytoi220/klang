//! Online recognition and metadata waterfall.
//!
//! 1. Shazam discovery lookup using a generated constellation signature.
//! 2. MusicBrainz enrichment for missing album / year / genre / ISRC.
//! 3. LRCLIB synced lyric fetching.
//!
//! All network calls are bounded with timeouts and fail gracefully so the TUI
//! remains usable offline.

use crate::dsp;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::Utc;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

const USER_AGENT: &str = "shaztui/0.1.0 (terminal music recognition; https://github.com/shaztui/shaztui)";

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
        .user_agent(USER_AGENT)
        .build()
        .context("building HTTP client")
}

/// Generate a compact constellation signature for Shazam's discovery API.
///
/// The payload is a self-describing binary blob (magic, sample rate, sample
/// count, peak count, then time/frequency pairs) wrapped in Shazam's expected
/// `data:audio/vnd.shazam.sig;base64,...` URI form.
pub fn build_shazam_signature(samples: &[f32]) -> String {
    let fp = dsp::fingerprint(samples);
    let mut out = Vec::with_capacity(16 + fp.peaks.len() * 4);
    out.extend_from_slice(b"SIG1");
    out.extend_from_slice(&dsp::SAMPLE_RATE.to_be_bytes());
    out.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    let count = fp.peaks.len().min(4096) as u32;
    out.extend_from_slice(&count.to_be_bytes());
    for peak in fp.peaks.iter().take(count as usize) {
        out.extend_from_slice(&(peak.frame as u16).to_be_bytes());
        out.extend_from_slice(&peak.bin.to_be_bytes());
    }
    format!("data:audio/vnd.shazam.sig;base64,{}", BASE64.encode(out))
}

/// Query Shazam's public discovery endpoint. Requires network access.
pub async fn identify_shazam(samples: &[f32]) -> Result<CloudMatch> {
    if samples.len() < dsp::SAMPLE_RATE as usize {
        bail!("need at least one second of audio for Shazam");
    }
    let signature = build_shazam_signature(samples);
    let sample_ms = samples.len() as u64 * 1000 / dsp::SAMPLE_RATE as u64;
    let uuid = Uuid::new_v4();
    let url = format!(
        "https://amp.shazam.com/discovery/v5/en/US/android/-/tag/{uuid}/{uuid}?sync=true&webv3=true&sampling=true&connected=&shazamapiversion=v3&sharehub=true&video=v3"
    );
    let body = json!({
        "geolocation": { "latitude": 0.0, "longitude": 0.0, "accuracy": 0.0 },
        "signature": { "uri": signature, "samplems": sample_ms },
        "timestamp": Utc::now().timestamp_millis(),
        "timezone": "UTC",
        "context": {},
        "linkedservices": {}
    });

    let response = client()?
        .post(&url)
        .header("X-Shazam-Platform", "IPHONE")
        .header("X-Shazam-AppVersion", "14.1.0")
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .context("Shazam request failed")?;
    if !response.status().is_success() {
        bail!("Shazam returned HTTP {}", response.status());
    }
    let value: Value = response.json().await.context("parsing Shazam response")?;
    parse_shazam_response(&value)
}

fn parse_shazam_response(value: &Value) -> Result<CloudMatch> {
    let matches = value
        .get("matches")
        .and_then(|m| m.as_array())
        .ok_or_else(|| anyhow!("Shazam response had no matches array"))?;
    let first = matches
        .first()
        .ok_or_else(|| anyhow!("Shazam could not identify the audio"))?;
    let track = first
        .get("track")
        .ok_or_else(|| anyhow!("Shazam match had no track"))?;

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
            .map(|s| if s.len() >= 4 { s[..4].to_string() } else { s.to_string() });
    }
    if let Some(tags) = recording.get("tags").and_then(|t| t.as_array()) {
        if let Some(tag) = tags.first().and_then(|t| t.get("name")).and_then(|n| n.as_str()) {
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
    fn synced_lyrics_parse() {
        let doc = "[00:12.34] Hello world\n[01:02.50] Second line\nnot a timestamp";
        let lines = parse_synced_lyrics(doc);
        assert_eq!(lines.len(), 2);
        assert!((lines[0].timestamp.unwrap() - 12.34).abs() < 1e-6);
        assert_eq!(lines[1].text, "Second line");
    }

    #[test]
    fn signature_has_shazam_uri_prefix() {
        let samples = vec![0.0f32; dsp::SAMPLE_RATE as usize + 4096];
        let sig = build_shazam_signature(&samples);
        assert!(sig.starts_with("data:audio/vnd.shazam.sig;base64,"));
    }
}
