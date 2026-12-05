//! Application state, background identification, and key handling.

use crate::audio::{self, AudioEngine, Source};
use crate::cloud::{self, LyricsDoc, SongMeta};
use crate::config::{self, Config};
use crate::db::{self, Database, HistoryEntry, MatchResult};
use crate::dsp::{self, WarpMode};
use anyhow::Result;
use chrono::Utc;
use crossterm::event::{KeyCode, KeyModifiers};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Details,
    History,
    Lyrics,
}

impl FocusPane {
    pub fn next(self) -> Self {
        match self {
            Self::Details => Self::History,
            Self::History => Self::Lyrics,
            Self::Lyrics => Self::Details,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Details => Self::Lyrics,
            Self::History => Self::Details,
            Self::Lyrics => Self::History,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Details => "Details",
            Self::History => "History",
            Self::Lyrics => "Lyrics",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MatchDetails {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub year: Option<String>,
    pub isrc: Option<String>,
    pub genre: Option<String>,
    pub source: String,
    pub confidence: f32,
    pub offset_frames: i64,
    pub offset_secs: f64,
    pub warp_label: String,
    pub matched_hashes: usize,
    pub query_hashes: usize,
    pub duration_secs: f64,
    pub cover_url: Option<String>,
    pub matched_at: String,
}

impl MatchDetails {
    fn from_local(found: MatchResult, ratio: f64) -> Self {
        let offset_secs = found.offset_secs();
        let album = if found.album.is_empty() {
            None
        } else {
            Some(found.album.clone())
        };
        Self {
            title: found.title,
            artist: found.artist,
            album,
            year: None,
            isrc: None,
            genre: None,
            source: "Local DB".to_string(),
            confidence: found.confidence,
            offset_frames: found.offset_frames,
            offset_secs,
            warp_label: dsp::warp_label(ratio),
            matched_hashes: found.matched_hashes,
            query_hashes: found.query_hashes,
            duration_secs: found.duration_secs,
            cover_url: None,
            matched_at: Utc::now().to_rfc3339(),
        }
    }

    fn from_cloud(
        meta: SongMeta,
        confidence: f32,
        duration_secs: f64,
        offset_secs: Option<f64>,
    ) -> Self {
        let offset_secs = offset_secs.unwrap_or(0.0);
        Self {
            title: meta.title,
            artist: meta.artist,
            album: meta.album,
            year: meta.year,
            isrc: meta.isrc,
            genre: meta.genre,
            source: if meta.source.is_empty() {
                "Shazam".to_string()
            } else {
                meta.source
            },
            confidence,
            offset_frames: (offset_secs / 0.032).round() as i64,
            offset_secs,
            warp_label: "Normal".to_string(),
            matched_hashes: 0,
            query_hashes: 0,
            duration_secs,
            cover_url: meta.cover_url,
            matched_at: Utc::now().to_rfc3339(),
        }
    }
}

pub enum BgEvent {
    Match(Box<MatchDetails>),
    Lyrics(Option<LyricsDoc>),
    NoMatch(String),
    IndexProgress {
        done: usize,
        total: usize,
        current: String,
    },
    IndexDone {
        indexed: usize,
        skipped: usize,
        failed: usize,
    },
    IndexFailed(String),
}

#[derive(Debug, Clone)]
pub struct IndexState {
    pub done: usize,
    pub total: usize,
    pub current: String,
}

pub struct PromptState {
    pub input: String,
}

pub struct App {
    pub config: Config,
    pub db: Arc<Mutex<Database>>,
    pub audio: AudioEngine,
    pub source: Source,
    pub warp: WarpMode,
    pub listening: bool,
    pub matching: bool,
    pub focus: FocusPane,
    pub details: Option<MatchDetails>,
    pub lyrics: Option<LyricsDoc>,
    pub history: Vec<HistoryEntry>,
    pub history_scroll: usize,
    pub lyrics_scroll: usize,
    pub track_count: usize,
    pub spectrum: Vec<f32>,
    pub peaks: Vec<dsp::Peak>,
    pub vu: f32,
    pub status: String,
    pub toast: Option<(String, Instant)>,
    pub prompt: Option<PromptState>,
    pub indexing: Option<IndexState>,
    pub quit: bool,
    tx: UnboundedSender<BgEvent>,
    rx: UnboundedReceiver<BgEvent>,
    last_peaks: Instant,
    last_auto: Instant,
}

impl App {
    pub fn new(config: Config) -> Result<Self> {
        let db = Database::open(&config::db_path())?;
        let track_count = db.track_count().unwrap_or(0);
        let history = db.recent_history(200).unwrap_or_default();
        let db = Arc::new(Mutex::new(db));
        let (tx, rx) = mpsc::unbounded_channel();

        let mut app = Self {
            config,
            db,
            audio: AudioEngine::new(),
            source: Source::DesktopMonitor,
            warp: WarpMode::Normal,
            listening: false,
            matching: false,
            focus: FocusPane::Details,
            details: None,
            lyrics: None,
            history,
            history_scroll: 0,
            lyrics_scroll: 0,
            track_count,
            spectrum: vec![0.0; 64],
            peaks: Vec::new(),
            vu: 0.0,
            status: "Ready".to_string(),
            toast: None,
            prompt: None,
            indexing: None,
            quit: false,
            tx,
            rx,
            last_peaks: Instant::now(),
            last_auto: Instant::now(),
        };

        if app.config.auto_listen {
            match app.audio.start(app.source) {
                Ok(()) => {
                    app.listening = true;
                    app.last_auto = Instant::now();
                    app.status = format!("Listening on {}", app.source.label());
                }
                Err(err) => {
                    app.status = format!("Audio unavailable: {err}");
                    app.set_toast(format!("Could not start audio: {err}"));
                }
            }
        }
        Ok(app)
    }

    pub fn set_toast(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status = message.clone();
        self.toast = Some((message, Instant::now()));
    }

    pub fn reload_history(&mut self) {
        if let Ok(db) = self.db.lock() {
            if let Ok(history) = db.recent_history(200) {
                self.history = history;
            }
            if let Ok(count) = db.track_count() {
                self.track_count = count;
            }
        }
    }

    pub fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            self.handle_bg_event(event);
        }
    }

    fn handle_bg_event(&mut self, event: BgEvent) {
        match event {
            BgEvent::Match(details) => {
                self.matching = false;
                self.lyrics = None;
                self.lyrics_scroll = 0;
                self.status = format!(
                    "Matched {} — {} ({})",
                    details.title, details.artist, details.source
                );
                if let Ok(db) = self.db.lock() {
                    let _ = db.record_history(
                        &details.source,
                        &details.title,
                        &details.artist,
                        details.album.as_deref().unwrap_or(""),
                        details.confidence,
                        None,
                    );
                }
                self.details = Some(*details);
                self.reload_history();
            }
            BgEvent::Lyrics(lyrics) => {
                if let Some(doc) = lyrics {
                    self.lyrics = Some(doc);
                    if self.status.starts_with("Matched") {
                        self.status = format!("{}  ·  lyrics loaded", self.status);
                    }
                }
            }
            BgEvent::NoMatch(message) => {
                self.matching = false;
                self.set_toast(message);
            }
            BgEvent::IndexProgress {
                done,
                total,
                current,
            } => {
                self.indexing = Some(IndexState {
                    done,
                    total,
                    current,
                });
            }
            BgEvent::IndexDone {
                indexed,
                skipped,
                failed,
            } => {
                self.indexing = None;
                self.set_toast(format!(
                    "Index complete: {indexed} added, {skipped} skipped, {failed} failed"
                ));
                self.reload_history();
            }
            BgEvent::IndexFailed(message) => {
                self.indexing = None;
                self.set_toast(format!("Indexing failed: {message}"));
            }
        }
    }

    pub fn on_tick(&mut self) {
        let recent = self.audio.ring().snapshot(2048);
        self.spectrum = dsp::spectrum_bars(&recent, 64);
        self.vu = (dsp::rms(&recent) * 7.0).clamp(0.0, 1.0);

        if let Some(error) = self.audio.take_error() {
            self.set_toast(error);
        }

        if self.listening && self.last_peaks.elapsed() >= Duration::from_millis(320) {
            self.last_peaks = Instant::now();
            let window = self.audio.snapshot_secs(4.0);
            let fp = dsp::fingerprint(&window);
            if fp.peaks.len() > 700 {
                let skip = fp.peaks.len() - 700;
                self.peaks = fp.peaks.into_iter().skip(skip).collect();
            } else {
                self.peaks = fp.peaks;
            }
        }

        if self.listening
            && !self.matching
            && self.last_auto.elapsed() >= Duration::from_secs(self.config.sample_window_secs.max(3))
        {
            self.trigger_identification(self.config.sample_window_secs.max(3) as f64);
            self.last_auto = Instant::now();
        }

        if let Some((_, at)) = &self.toast {
            if at.elapsed() > Duration::from_secs(5) {
                self.toast = None;
            }
        }
    }

    pub fn toggle_listening(&mut self) {
        if self.listening {
            self.audio.stop();
            self.listening = false;
            self.peaks.clear();
            self.status = "Paused".to_string();
            return;
        }
        if self.source == Source::FileInput {
            self.source = Source::DesktopMonitor;
        }
        match self.audio.start(self.source) {
            Ok(()) => {
                self.listening = true;
                self.last_auto = Instant::now();
                self.status = format!("Listening on {}", self.source.label());
            }
            Err(err) => self.set_toast(format!("Could not start audio: {err}")),
        }
    }

    pub fn toggle_source(&mut self) {
        let next = self.source.toggled_input();
        if self.listening {
            match self.audio.start(next) {
                Ok(()) => {
                    self.source = next;
                    self.last_auto = Instant::now();
                    self.set_toast(format!("Input: {}", next.label()));
                }
                Err(err) => self.set_toast(format!("Could not switch input: {err}")),
            }
        } else {
            self.source = next;
            self.set_toast(format!("Input: {} (paused)", next.label()));
        }
    }

    pub fn cycle_warp(&mut self) {
        self.warp = self.warp.next();
        self.set_toast(format!("Warp probe: {}", self.warp.label()));
    }

    pub fn trigger_identification(&mut self, secs: f64) {
        if self.matching {
            return;
        }
        let samples = self.audio.snapshot_secs(secs);
        let min_len = dsp::SAMPLE_RATE as usize;
        if samples.len() < min_len {
            self.set_toast(format!(
                "Need at least 1 second of audio (have {:.1}s)",
                samples.len() as f32 / dsp::SAMPLE_RATE as f32
            ));
            return;
        }
        self.matching = true;
        self.status = "MATCHING…".to_string();
        let tx = self.tx.clone();
        let db = Arc::clone(&self.db);
        let warp = self.warp;
        let config = self.config.clone();
        tokio::spawn(async move {
            identify_worker(samples, warp, db, config, tx).await;
        });
    }

    pub fn scroll_up(&mut self) {
        match self.focus {
            FocusPane::History => self.history_scroll = self.history_scroll.saturating_sub(1),
            FocusPane::Lyrics => self.lyrics_scroll = self.lyrics_scroll.saturating_sub(1),
            FocusPane::Details => {}
        }
    }

    pub fn scroll_down(&mut self) {
        match self.focus {
            FocusPane::History => {
                let max = self.history.len().saturating_sub(1);
                self.history_scroll = (self.history_scroll + 1).min(max);
            }
            FocusPane::Lyrics => {
                let max = self
                    .lyrics
                    .as_ref()
                    .map(|l| l.lines.len().saturating_sub(1))
                    .unwrap_or(0);
                self.lyrics_scroll = (self.lyrics_scroll + 1).min(max);
            }
            FocusPane::Details => {}
        }
    }

    pub fn focus_next(&mut self) {
        self.focus = self.focus.next();
    }

    pub fn focus_prev(&mut self) {
        self.focus = self.focus.prev();
    }

    pub fn yank_match(&mut self) {
        let Some(details) = &self.details else {
            self.set_toast("Nothing matched yet");
            return;
        };
        let text = format!("{} - {}", details.artist, details.title);
        if audio::copy_to_clipboard(&text) {
            self.set_toast(format!("Copied: {text}"));
        } else {
            self.set_toast("Clipboard tool not found (wl-copy/xclip/xsel)");
        }
    }

    pub fn run_hook(&mut self) {
        let Some(details) = self.details.clone() else {
            self.set_toast("Nothing matched yet");
            return;
        };
        let Some(command) = self.config.on_match_cmd.clone() else {
            self.set_toast("No on_match_cmd configured in config.toml");
            return;
        };
        let result = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .env("SHAZTUI_TITLE", &details.title)
            .env("SHAZTUI_ARTIST", &details.artist)
            .env("SHAZTUI_ALBUM", details.album.as_deref().unwrap_or(""))
            .env("SHAZTUI_SOURCE", &details.source)
            .env(
                "SHAZTUI_CONFIDENCE",
                format!("{:.3}", details.confidence),
            )
            .spawn();
        match result {
            Ok(_) => self.set_toast("Hook command launched"),
            Err(err) => self.set_toast(format!("Hook failed: {err}")),
        }
    }

    pub fn open_prompt(&mut self) {
        self.prompt = Some(PromptState {
            input: String::new(),
        });
    }

    pub fn submit_prompt(&mut self) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        let raw = prompt.input.trim().to_string();
        if raw.is_empty() {
            self.set_toast("No directory given");
            return;
        }
        let path = if let Some(rest) = raw.strip_prefix("~/") {
            dirs::home_dir()
                .map(|home| home.join(rest))
                .unwrap_or_else(|| PathBuf::from(&raw))
        } else {
            PathBuf::from(&raw)
        };
        if !path.is_dir() {
            self.set_toast(format!("Not a directory: {}", path.display()));
            return;
        }
        self.start_index(path);
    }

    fn start_index(&mut self, path: PathBuf) {
        self.indexing = Some(IndexState {
            done: 0,
            total: 0,
            current: "Scanning…".to_string(),
        });
        self.status = format!("Indexing {}…", path.display());
        let tx = self.tx.clone();
        let tx_progress = tx.clone();
        let db_path = config::db_path();
        tokio::task::spawn_blocking(move || {
            let progress_tx = tx_progress;
            let result = db::index_directory(&path, &db_path, |done, total, file| {
                let _ = progress_tx.send(BgEvent::IndexProgress {
                    done,
                    total,
                    current: file
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("")
                        .to_string(),
                });
            });
            match result {
                Ok(summary) => {
                    let _ = tx.send(BgEvent::IndexDone {
                        indexed: summary.indexed,
                        skipped: summary.skipped,
                        failed: summary.failed,
                    });
                }
                Err(err) => {
                    let _ = tx.send(BgEvent::IndexFailed(err.to_string()));
                }
            }
        });
    }

    /// Returns true when the application should exit.
    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        if self.prompt.is_some() {
            match code {
                KeyCode::Esc => self.prompt = None,
                KeyCode::Enter => self.submit_prompt(),
                KeyCode::Backspace => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.input.pop();
                    }
                }
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.quit = true;
                }
                KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.input.push(c);
                    }
                }
                _ => {}
            }
            return self.quit;
        }

        if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.quit = true;
            return true;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char(' ') => self.toggle_listening(),
            KeyCode::Enter => {
                self.last_auto = Instant::now();
                self.trigger_identification(5.0);
            }
            KeyCode::Char('s') => self.toggle_source(),
            KeyCode::Char('w') => self.cycle_warp(),
            KeyCode::Char('y') => self.yank_match(),
            KeyCode::Char('x') => self.run_hook(),
            KeyCode::Char('i') => self.open_prompt(),
            KeyCode::Char('j') | KeyCode::Up => self.scroll_up(),
            KeyCode::Char('k') | KeyCode::Down => self.scroll_down(),
            KeyCode::Char('l') | KeyCode::Left => self.focus_prev(),
            KeyCode::Char(';') | KeyCode::Right => self.focus_next(),
            _ => {}
        }
        self.quit
    }
}

async fn identify_worker(
    samples: Vec<f32>,
    warp: WarpMode,
    db: Arc<Mutex<Database>>,
    _config: Config,
    tx: UnboundedSender<BgEvent>,
) {
    let samples = Arc::new(samples);
    let samples_for_local = Arc::clone(&samples);
    let db_for_local = Arc::clone(&db);
    let local = tokio::task::spawn_blocking(move || -> Option<(MatchResult, f64)> {
        let guard = db_for_local.lock().ok()?;
        db::identify_local(&guard, &samples_for_local, warp)
    })
    .await
    .ok()
    .flatten();

    if let Some((found, ratio)) = local {
        let details = MatchDetails::from_local(found, ratio);
        let _ = tx.send(BgEvent::Match(Box::new(details.clone())));
        match cloud::fetch_lyrics(
            &details.artist,
            &details.title,
            details.album.as_deref(),
            Some(details.duration_secs),
        )
        .await
        {
            Ok(lyrics) => {
                let _ = tx.send(BgEvent::Lyrics(lyrics));
            }
            Err(_) => {
                let _ = tx.send(BgEvent::Lyrics(None));
            }
        }
        return;
    }

    // Local miss: fall through to the online waterfall.
    let cloud_result = cloud::identify_shazam(&samples).await;
    let cloud_match = match cloud_result {
        Ok(found) => found,
        Err(err) => {
            let _ = tx.send(BgEvent::NoMatch(format!(
                "No local match · Shazam unavailable: {err}"
            )));
            return;
        }
    };

    let cloud::CloudMatch { meta, offset_secs } = cloud_match;
    let mut meta = meta;
    let mut source = "Shazam".to_string();
    if let Ok(enrichment) = cloud::enrich_musicbrainz(&meta.artist, &meta.title).await {
        if meta.album.is_none() {
            meta.album = enrichment.album;
        }
        if meta.year.is_none() {
            meta.year = enrichment.year;
        }
        if meta.genre.is_none() {
            meta.genre = enrichment.genre;
        }
        if meta.isrc.is_none() {
            meta.isrc = enrichment.isrc;
        }
        source = "Shazam + MusicBrainz".to_string();
    }
    meta.source = source;

    let duration = samples.len() as f64 / dsp::SAMPLE_RATE as f64;
    let details = MatchDetails::from_cloud(meta, 0.95, duration, offset_secs);
    let _ = tx.send(BgEvent::Match(Box::new(details.clone())));
    match cloud::fetch_lyrics(
        &details.artist,
        &details.title,
        details.album.as_deref(),
        Some(details.duration_secs),
    )
    .await
    {
        Ok(lyrics) => {
            let _ = tx.send(BgEvent::Lyrics(lyrics));
        }
        Err(_) => {
            let _ = tx.send(BgEvent::Lyrics(None));
        }
    }
}
