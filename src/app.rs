//! Application state, background identification, and key handling.

use crate::audio::{self, AudioBus, AudioService, InputMode, Lane, METER_BANDS};
use crate::cloud::{self, CloudMatch, LyricsDoc, ShazamError, SongMeta};
use crate::config::{self, Config};
use crate::db::{self, Database, HistoryEntry, MatchResult};
use crate::dsp::{self, WarpMode};
use anyhow::Result;
use chrono::Utc;
use crossterm::event::{KeyCode, KeyModifiers};
use futures::future::join_all;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const AUTO_SCAN_INTERVAL: Duration = Duration::from_secs(6);
const CLOUD_CONFIDENCE: f32 = 0.90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Details,
    Lyrics,
    History,
}

impl FocusPane {
    pub fn next(self) -> Self {
        match self {
            Self::Details => Self::Lyrics,
            Self::Lyrics => Self::History,
            Self::History => Self::Details,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Details => Self::History,
            Self::Lyrics => Self::Details,
            Self::History => Self::Lyrics,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Details => "Details",
            Self::Lyrics => "Lyrics",
            Self::History => "History",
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
    pub heard_on: Option<Lane>,
}

impl MatchDetails {
    fn from_local(found: MatchResult, ratio: f64, lane: Lane) -> Self {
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
            heard_on: Some(lane),
        }
    }

    fn from_cloud(
        meta: SongMeta,
        confidence: f32,
        offset_secs: Option<f64>,
        lane: Lane,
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
            duration_secs: 0.0,
            cover_url: meta.cover_url,
            matched_at: Utc::now().to_rfc3339(),
            heard_on: Some(lane),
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
    pub audio: AudioService,
    pub input_mode: InputMode,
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
    pub spectrum: [f32; METER_BANDS],
    pub desktop_level: f32,
    pub mic_level: f32,
    pub spinner: u8,
    pub toast: Option<(String, Instant)>,
    pub prompt: Option<PromptState>,
    pub indexing: Option<IndexState>,
    pub quit: bool,
    pub vim_cmd: Option<String>,
    tx: UnboundedSender<BgEvent>,
    rx: UnboundedReceiver<BgEvent>,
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
            audio: AudioService::spawn(),
            input_mode: InputMode::Both,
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
            spectrum: [0.0; METER_BANDS],
            desktop_level: 0.0,
            mic_level: 0.0,
            spinner: 0,
            toast: None,
            prompt: None,
            indexing: None,
            quit: false,
            vim_cmd: None,
            tx,
            rx,
            last_auto: Instant::now(),
        };

        if app.config.auto_listen {
            app.listening = true;
            app.last_auto = Instant::now();
            app.audio.start(app.input_mode);
        }
        Ok(app)
    }

    pub fn set_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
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

    fn window_secs(&self) -> f64 {
        (self.config.sample_window_secs as f64).clamp(5.0, 10.0)
    }

    pub fn on_tick(&mut self) {
        let meter = self.audio.meter();
        self.desktop_level = meter.desktop_level;
        self.mic_level = meter.mic_level;
        self.spectrum = meter.spectrum;
        if self.matching {
            self.spinner = self.spinner.wrapping_add(1);
        }

        if let Some(error) = self.audio.take_error() {
            self.set_toast(error);
        }

        if self.listening && !self.matching && self.last_auto.elapsed() >= AUTO_SCAN_INTERVAL {
            let audible = self
                .input_mode
                .lanes()
                .into_iter()
                .any(|lane| lane_level(&meter, lane) > 0.02);
            if audible {
                self.trigger_identification(self.window_secs());
            }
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
            self.spectrum = [0.0; METER_BANDS];
            self.desktop_level = 0.0;
            self.mic_level = 0.0;
            return;
        }
        self.audio.start(self.input_mode);
        self.listening = true;
        self.last_auto = Instant::now();
    }

    pub fn cycle_input_mode(&mut self) {
        let next = self.input_mode.next();
        self.input_mode = next;
        if self.listening {
            self.audio.set_mode(next);
            self.last_auto = Instant::now();
        }
        self.set_toast(format!(
            "Input: {}{}",
            next.label(),
            if self.listening { "" } else { " (paused)" }
        ));
    }

    pub fn cycle_warp(&mut self) {
        self.warp = self.warp.next();
        self.set_toast(format!("Warp probe: {}", self.warp.label()));
    }

    pub fn trigger_identification(&mut self, secs: f64) {
        if self.matching {
            return;
        }
        self.last_auto = Instant::now();
        let meter = self.audio.meter();
        let audible = self
            .input_mode
            .lanes()
            .into_iter()
            .any(|lane| lane_level(&meter, lane) > 0.02);
        if !audible {
            self.set_toast("No audible signal (RMS below threshold)");
            return;
        }
        self.matching = true;
        self.spinner = 0;
        let tx = self.tx.clone();
        let db = Arc::clone(&self.db);
        let warp = self.warp;
        let bus = self.audio.bus();
        let lanes = self.input_mode.lanes();
        tokio::spawn(async move {
            identify_worker(bus, lanes, secs, warp, db, tx).await;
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
            .env("KLANG_TITLE", &details.title)
            .env("KLANG_ARTIST", &details.artist)
            .env("KLANG_ALBUM", details.album.as_deref().unwrap_or(""))
            .env("KLANG_SOURCE", &details.source)
            .env(
                "KLANG_INPUT",
                details
                    .heard_on
                    .map(|lane| lane.label())
                    .unwrap_or("unknown"),
            )
            .env(
                "KLANG_CONFIDENCE",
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
        let tx = self.tx.clone();
        let tx_progress = tx.clone();
        let db_path = config::db_path();
        tokio::task::spawn_blocking(move || {
            let progress_tx = tx_progress;
            let result = db::index_directory(
                &path,
                &db_path,
                Some(db::DEFAULT_INDEX_SECONDS),
                move |progress| {
                    let _ = progress_tx.send(BgEvent::IndexProgress {
                        done: progress.done,
                        total: progress.total,
                        current: progress.current,
                    });
                },
            );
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

        if let Some(mut cmd) = self.vim_cmd.take() {
            match code {
                KeyCode::Enter => {
                    if matches!(cmd.as_str(), "q" | "q!" | "wq" | "wq!" | "x" | "quit" | "exit") {
                        self.quit = true;
                    }
                }
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    if cmd.pop().is_some() {
                        self.vim_cmd = Some(cmd);
                    }
                }
                KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
                    cmd.push(c);
                    self.vim_cmd = Some(cmd);
                }
                _ => {}
            }
            return self.quit;
        }

        if code == KeyCode::Char(':') && !modifiers.contains(KeyModifiers::CONTROL) {
            self.vim_cmd = Some(String::new());
            return self.quit;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char(' ') => self.toggle_listening(),
            KeyCode::Enter => self.trigger_identification(self.window_secs()),
            KeyCode::Char('s') => self.cycle_input_mode(),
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

fn lane_level(meter: &audio::MeterLevels, lane: Lane) -> f32 {
    match lane {
        Lane::Desktop => meter.desktop_level,
        Lane::Mic => meter.mic_level,
    }
}

fn gather_candidates(bus: &AudioBus, lanes: &[Lane], secs: f64) -> Vec<(Lane, Vec<f32>)> {
    let mut candidates = Vec::new();
    for &lane in lanes {
        let samples = bus.snapshot(lane, secs);
        if samples.len() < dsp::SAMPLE_RATE as usize {
            continue;
        }
        if dsp::rms(&samples) > audio::SILENCE_RMS {
            candidates.push((lane, samples));
        }
    }
    candidates
}

struct LaneScan {
    lane: Lane,
    local: Option<(MatchResult, f64)>,
    cloud: Option<CloudMatch>,
    error: Option<ShazamError>,
}

fn checked_label(lanes: &[Lane]) -> String {
    let desktop = lanes.contains(&Lane::Desktop);
    let mic = lanes.contains(&Lane::Mic);
    match (desktop, mic) {
        (true, true) => "Desktop + Mic".to_string(),
        (true, false) => "Desktop".to_string(),
        (false, true) => "Mic".to_string(),
        (false, false) => "no inputs".to_string(),
    }
}

async fn identify_worker(
    bus: AudioBus,
    lanes: Vec<Lane>,
    secs: f64,
    warp: WarpMode,
    db: Arc<Mutex<Database>>,
    tx: UnboundedSender<BgEvent>,
) {
    // Copying the rolling windows and running dB checks happens off the UI and
    // async runtime threads.
    let candidates = tokio::task::spawn_blocking(move || gather_candidates(&bus, &lanes, secs))
        .await
        .unwrap_or_default();
    if candidates.is_empty() {
        let _ = tx.send(BgEvent::NoMatch(
            "No audible signal (RMS below threshold)".to_string(),
        ));
        return;
    }

    let mut tasks = Vec::with_capacity(candidates.len());
    for (lane, samples) in candidates {
        let db = Arc::clone(&db);
        // Local DB lookup AND Shazam constellation generation are CPU-heavy.
        let blocking = tokio::task::spawn_blocking(move || {
            let local = db
                .lock()
                .ok()
                .and_then(|guard| db::identify_local(&guard, &samples, warp));
            let prepared = cloud::prepare_shazam_request(&samples).ok();
            (local, prepared)
        });
        tasks.push(async move {
            let (local, prepared) = blocking.await.unwrap_or((None, None));
            let (cloud, error) = match prepared {
                Some(request) => match cloud::send_shazam_prepared(&request).await {
                    Ok(found) => (Some(found), None),
                    Err(err) => (None, Some(err)),
                },
                None => (
                    None,
                    Some(ShazamError::Api(
                        "could not build Shazam signature".to_string(),
                    )),
                ),
            };
            LaneScan {
                lane,
                local,
                cloud,
                error,
            }
        });
    }

    let scans = join_all(tasks).await;
    let mut local_best: Option<(MatchResult, f64, Lane)> = None;
    let mut cloud_best: Option<(CloudMatch, Lane)> = None;
    let mut errors: Vec<ShazamError> = Vec::new();
    let mut lanes_checked: Vec<Lane> = Vec::new();

    for scan in scans {
        lanes_checked.push(scan.lane);
        if let Some((found, ratio)) = scan.local {
            let better = local_best
                .as_ref()
                .map_or(true, |(current, _, _)| found.confidence > current.confidence);
            if better {
                local_best = Some((found, ratio, scan.lane));
            }
        }
        if let Some(found) = scan.cloud {
            if cloud_best.is_none() {
                cloud_best = Some((found, scan.lane));
            }
        }
        if let Some(error) = scan.error {
            if !matches!(error, ShazamError::NoMatch) {
                errors.push(error);
            }
        }
    }

    // Shazam is authoritative when it returns a match: local fingerprint
    // false-positives against a large library must never override a real
    // catalog hit. Local matching is the fallback for when Shazam has nothing
    // (offline releases, unique edits), and then only at solid confidence.
    let prefer_local = match (&local_best, &cloud_best) {
        (Some((found, _, _)), None) => found.confidence >= 0.30 && found.matched_hashes >= 20,
        _ => false,
    };

    if prefer_local {
        let (found, ratio, lane) = local_best.expect("local best checked");
        let details = MatchDetails::from_local(found, ratio, lane);
        let _ = tx.send(BgEvent::Match(Box::new(details.clone())));
        fetch_and_send_lyrics(&tx, &details).await;
        return;
    }

    if let Some((cloud_match, lane)) = cloud_best {
        let CloudMatch { meta, offset_secs } = cloud_match;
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
        let details =
            MatchDetails::from_cloud(meta, CLOUD_CONFIDENCE, offset_secs, lane);
        let _ = tx.send(BgEvent::Match(Box::new(details.clone())));
        fetch_and_send_lyrics(&tx, &details).await;
        return;
    }

    let checked = checked_label(&lanes_checked);
    let message = if let Some(error) = errors.first() {
        format!("Network/API error: {error}")
    } else {
        format!("No match found (checked {checked})")
    };
    let _ = tx.send(BgEvent::NoMatch(message));
}

async fn fetch_and_send_lyrics(tx: &UnboundedSender<BgEvent>, details: &MatchDetails) {
    let duration = (details.duration_secs > 0.0).then_some(details.duration_secs);
    match cloud::fetch_lyrics(
        &details.artist,
        &details.title,
        details.album.as_deref(),
        duration,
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
