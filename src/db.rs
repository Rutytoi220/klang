//! SQLite-backed local fingerprint index and match history.

use crate::audio;
use crate::dsp::{self, WarpMode, HOP_SIZE};
use anyhow::{Context, Result};
use chrono::Utc;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use walkdir::WalkDir;

/// Stop fingerprinting after this many seconds unless `--full` is requested.
pub const DEFAULT_INDEX_SECONDS: u64 = 120;
const WRITE_BATCH_TRACKS: usize = 250;

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "wav", "m4a", "aac", "mp4", "mka", "wv", "aiff", "aif",
];

#[derive(Debug, Clone)]
pub struct MatchResult {
    pub track_id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub path: String,
    pub duration_secs: f64,
    pub confidence: f32,
    pub offset_frames: i64,
    pub matched_hashes: usize,
    pub query_hashes: usize,
}

impl MatchResult {
    pub fn offset_secs(&self) -> f64 {
        self.offset_frames as f64 * HOP_SIZE as f64 / dsp::SAMPLE_RATE as f64
    }
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    pub matched_at: String,
    pub source: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub confidence: f32,
    pub lyrics: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct IndexSummary {
    pub indexed: usize,
    pub skipped: usize,
    pub failed: usize,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_inner(path, true)
    }

    fn open_for_index(path: &Path) -> Result<Self> {
        Self::open_inner(path, false)
    }

    fn open_inner(path: &Path, create_fp_index: bool) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        let db = Self { conn };
        db.migrate(create_fp_index)?;
        Ok(db)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let db = Self {
            conn: Connection::open_in_memory()?,
        };
        db.migrate(true)?;
        Ok(db)
    }

    fn migrate(&self, create_fp_index: bool) -> Result<()> {
        self.conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA cache_size=-64000;
             CREATE TABLE IF NOT EXISTS tracks (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL,
                 path TEXT NOT NULL,
                 duration_secs REAL NOT NULL
             );
             CREATE TABLE IF NOT EXISTS fingerprints (
                 hash INTEGER NOT NULL,
                 track_id INTEGER NOT NULL,
                 anchor_time INTEGER NOT NULL
             );
             CREATE UNIQUE INDEX IF NOT EXISTS idx_track_path ON tracks(path);
             CREATE TABLE IF NOT EXISTS history (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 matched_at TEXT NOT NULL,
                 source TEXT NOT NULL,
                 title TEXT NOT NULL,
                 artist TEXT NOT NULL,
                 album TEXT NOT NULL,
                 confidence REAL NOT NULL,
                 lyrics TEXT
             );",
        )?;
        if create_fp_index {
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_fp_hash ON fingerprints(hash);",
            )?;
        }
        Ok(())
    }

    pub fn track_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    pub fn fingerprint_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM fingerprints", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    fn all_track_paths(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM tracks")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut paths = Vec::new();
        for row in rows {
            paths.push(row?);
        }
        Ok(paths)
    }

    #[cfg(test)]
    pub fn insert_track(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        path: &str,
        duration_secs: f64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT OR REPLACE INTO tracks (title, artist, album, path, duration_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![title, artist, album, path, duration_secs],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    #[cfg(test)]
    pub fn insert_fingerprints(&self, track_id: i64, hashes: &[(u32, u32)]) -> Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        self.conn.execute_batch("BEGIN")?;
        {
            let mut stmt = self.conn.prepare(
                "INSERT INTO fingerprints (hash, track_id, anchor_time) VALUES (?1, ?2, ?3)",
            )?;
            for &(hash, anchor) in hashes {
                stmt.execute(params![hash as i64, track_id, anchor as i64])?;
            }
        }
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    fn track_by_id(&self, id: i64) -> Result<(String, String, String, String, f64)> {
        self.conn
            .query_row(
                "SELECT title, artist, album, path, duration_secs FROM tracks WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                },
            )
            .context("track lookup")
    }

    /// Histogram time-offset coherence matcher.
    ///
    /// For every matching hash, `delta = db_anchor_time - query_anchor_time`.
    /// The delta mode (±2 frames tolerance) wins, and the fraction of query
    /// hashes covered by that bin becomes the confidence.
    pub fn match_fingerprints(&self, hashes: &[(u32, u32)]) -> Result<Option<MatchResult>> {
        if hashes.is_empty() {
            return Ok(None);
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS query_hashes (hash INTEGER, qtime INTEGER);
             DELETE FROM query_hashes;",
        )?;
        {
            let mut insert = tx.prepare("INSERT INTO query_hashes (hash, qtime) VALUES (?1, ?2)")?;
            for &(hash, qtime) in hashes {
                insert.execute(params![hash as i64, qtime as i64])?;
            }
        }

        let mut bins: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT f.track_id, f.anchor_time - q.qtime AS delta, COUNT(*)
                 FROM fingerprints f
                 JOIN query_hashes q ON f.hash = q.hash
                 GROUP BY f.track_id, delta",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (track_id, delta, count) = row?;
                bins.entry(track_id).or_default().push((delta, count));
            }
        }
        drop(tx);

        let mut best: Option<(i64, i64, i64)> = None; // (track, score, delta)
        for (track_id, deltas) in &bins {
            for &(candidate, _) in deltas {
                let score: i64 = deltas
                    .iter()
                    .filter(|(delta, _)| (delta - candidate).abs() <= 2)
                    .map(|(_, count)| *count)
                    .sum();
                match best {
                    Some((_, best_score, _)) if best_score >= score => {}
                    _ => best = Some((*track_id, score, candidate)),
                }
            }
        }

        let Some((track_id, score, delta)) = best else {
            return Ok(None);
        };
        if score < 5 {
            return Ok(None);
        }
        let (title, artist, album, path, duration_secs) = self.track_by_id(track_id)?;
        let query_count = hashes.len().max(1);
        Ok(Some(MatchResult {
            track_id,
            title,
            artist,
            album,
            path,
            duration_secs,
            confidence: (score as f32 / query_count as f32).clamp(0.0, 1.0),
            offset_frames: delta,
            matched_hashes: score as usize,
            query_hashes: query_count,
        }))
    }

    pub fn record_history(
        &self,
        source: &str,
        title: &str,
        artist: &str,
        album: &str,
        confidence: f32,
        lyrics: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO history (matched_at, source, title, artist, album, confidence, lyrics)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                Utc::now().to_rfc3339(),
                source,
                title,
                artist,
                album,
                confidence as f64,
                lyrics
            ],
        )?;
        Ok(())
    }

    pub fn recent_history(&self, limit: usize) -> Result<Vec<HistoryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, matched_at, source, title, artist, album, confidence, lyrics
             FROM history ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(HistoryEntry {
                id: row.get(0)?,
                matched_at: row.get(1)?,
                source: row.get(2)?,
                title: row.get(3)?,
                artist: row.get(4)?,
                album: row.get(5)?,
                confidence: row.get::<_, f64>(6)? as f32,
                lyrics: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

}

/// Run local identification over all warp probes for the selected mode.
pub fn identify_local(
    db: &Database,
    samples: &[f32],
    warp: WarpMode,
) -> Option<(MatchResult, f64)> {
    let mut best: Option<(MatchResult, f64)> = None;
    for ratio in warp.probe_ratios() {
        let resampled;
        let probe: &[f32] = if (ratio - 1.0).abs() < 1e-9 {
            samples
        } else {
            resampled = dsp::resample_linear(samples, ratio);
            &resampled
        };
        if probe.len() < dsp::SAMPLE_RATE as usize / 2 {
            continue;
        }
        let fp = dsp::fingerprint(probe);
        if fp.hashes.is_empty() {
            continue;
        }
        if let Ok(Some(found)) = db.match_fingerprints(&fp.hashes) {
            if found.confidence < 0.02 || found.matched_hashes < 5 {
                continue;
            }
            let better = best
                .as_ref()
                .map_or(true, |(current, _)| found.confidence > current.confidence);
            if better {
                best = Some((found, ratio));
            }
        }
    }
    best
}

fn derive_metadata(path: &Path) -> (String, String, String) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();
    let (artist, title) = if let Some((artist, title)) = stem.split_once(" - ") {
        (artist.trim().to_string(), title.trim().to_string())
    } else {
        ("Unknown Artist".to_string(), stem)
    };
    let album = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    (title, artist, album)
}

pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Default)]
pub struct IndexProgress {
    pub done: usize,
    pub total: usize,
    pub skipped: usize,
    pub current: String,
}

struct ProgressCounters {
    done: AtomicUsize,
    indexed: AtomicUsize,
    skipped: AtomicUsize,
    failed: AtomicUsize,
    current: Mutex<String>,
}

impl ProgressCounters {
    fn new() -> Self {
        Self {
            done: AtomicUsize::new(0),
            indexed: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            failed: AtomicUsize::new(0),
            current: Mutex::new(String::new()),
        }
    }

    fn snapshot(&self, total: usize) -> IndexProgress {
        IndexProgress {
            done: self.done.load(Ordering::Relaxed),
            total,
            skipped: self.skipped.load(Ordering::Relaxed),
            current: self.current.lock().map(|c| c.clone()).unwrap_or_default(),
        }
    }
}

struct TrackBatch {
    title: String,
    artist: String,
    album: String,
    path: String,
    duration_secs: f64,
    hashes: Vec<(u32, u32)>,
}

enum FileOutcome {
    Skipped,
    Failed,
    Indexed(TrackBatch),
}

fn canonical_string(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn process_file(
    path: &Path,
    existing: &HashSet<String>,
    max_seconds: Option<u64>,
) -> FileOutcome {
    let raw = path.to_string_lossy().to_string();
    let canonical = canonical_string(path);
    if existing.contains(&raw) || existing.contains(&canonical) {
        return FileOutcome::Skipped;
    }

    let decoded = match audio::decode_audio_file(path) {
        Ok(decoded) if decoded.duration_secs >= 2.0 => decoded,
        _ => return FileOutcome::Failed,
    };
    let mut samples = decoded.resampled_16k();
    if let Some(seconds) = max_seconds {
        let limit = (seconds as usize).saturating_mul(dsp::SAMPLE_RATE as usize);
        if samples.len() > limit {
            samples.truncate(limit);
        }
    }
    let fp = dsp::fingerprint(&samples);
    if fp.hashes.len() < 20 {
        return FileOutcome::Failed;
    }
    let (title, artist, album) = derive_metadata(path);
    FileOutcome::Indexed(TrackBatch {
        title,
        artist,
        album,
        path: canonical,
        duration_secs: decoded.duration_secs,
        hashes: fp.hashes,
    })
}

fn write_track_chunk(conn: &mut Connection, tracks: &[TrackBatch]) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut insert_track = tx.prepare(
            "INSERT INTO tracks (title, artist, album, path, duration_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut insert_fp = tx.prepare(
            "INSERT INTO fingerprints (hash, track_id, anchor_time) VALUES (?1, ?2, ?3)",
        )?;
        for track in tracks {
            insert_track.execute(params![
                track.title,
                track.artist,
                track.album,
                track.path,
                track.duration_secs
            ])?;
            let track_id = tx.last_insert_rowid();
            for &(hash, anchor) in &track.hashes {
                insert_fp.execute(params![hash as i64, track_id, anchor as i64])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn writer_thread(
    db_path: &Path,
    rx: mpsc::Receiver<TrackBatch>,
    counters: Arc<ProgressCounters>,
) -> Result<()> {
    let mut conn = Connection::open(db_path)
        .with_context(|| format!("opening database {}", db_path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-64000;
         DROP INDEX IF EXISTS idx_fp_hash;",
    )?;

    let mut chunk: Vec<TrackBatch> = Vec::with_capacity(WRITE_BATCH_TRACKS);
    for track in rx {
        chunk.push(track);
        if chunk.len() >= WRITE_BATCH_TRACKS {
            write_track_chunk(&mut conn, &chunk)?;
            counters
                .indexed
                .fetch_add(chunk.len(), Ordering::Relaxed);
            chunk.clear();
        }
    }
    if !chunk.is_empty() {
        write_track_chunk(&mut conn, &chunk)?;
        counters
            .indexed
            .fetch_add(chunk.len(), Ordering::Relaxed);
    }

    // Build the lookup index once after all bulk writes.
    conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_fp_hash ON fingerprints(hash);")?;
    Ok(())
}

fn spawn_progress_thread<F>(
    counters: Arc<ProgressCounters>,
    total: usize,
    stop: Arc<AtomicBool>,
    mut progress: F,
) -> thread::JoinHandle<()>
where
    F: FnMut(IndexProgress) + Send + 'static,
{
    thread::spawn(move || loop {
        progress(counters.snapshot(total));
        if stop.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(200));
    })
}

/// Index a directory recursively with parallel decoding/fingerprinting and a
/// single batched SQLite writer. `max_seconds` caps fingerprinting per track.
pub fn index_directory<F>(
    dir: &Path,
    db_path: &Path,
    max_seconds: Option<u64>,
    progress: F,
) -> Result<IndexSummary>
where
    F: FnMut(IndexProgress) + Send + 'static,
{
    if !dir.is_dir() {
        anyhow::bail!("not a directory: {}", dir.display());
    }
    let files: Vec<PathBuf> = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| is_audio_path(path))
        .collect();
    let total = files.len();

    // Load existing canonical paths once; interrupted runs resume immediately.
    let existing: Arc<HashSet<String>> = {
        let db = Database::open_for_index(db_path)?;
        let mut set = HashSet::new();
        for raw in db.all_track_paths()? {
            if let Ok(canonical) = std::fs::canonicalize(&raw) {
                set.insert(canonical.to_string_lossy().to_string());
            }
            set.insert(raw);
        }
        Arc::new(set)
    };

    let counters = Arc::new(ProgressCounters::new());
    let stop = Arc::new(AtomicBool::new(false));
    let progress_thread = spawn_progress_thread(
        Arc::clone(&counters),
        total,
        Arc::clone(&stop),
        progress,
    );

    let (tx, rx) = mpsc::sync_channel::<TrackBatch>(64);
    let db_path_owned = db_path.to_path_buf();
    let writer_counters = Arc::clone(&counters);
    let writer = thread::spawn(move || writer_thread(&db_path_owned, rx, writer_counters));

    let abort = Arc::new(AtomicBool::new(false));
    files.par_iter().for_each(|path| {
        if abort.load(Ordering::Relaxed) {
            return;
        }
        let outcome = process_file(path, &existing, max_seconds);
        match outcome {
            FileOutcome::Skipped => {
                counters.skipped.fetch_add(1, Ordering::Relaxed);
            }
            FileOutcome::Failed => {
                counters.failed.fetch_add(1, Ordering::Relaxed);
            }
            FileOutcome::Indexed(track) => {
                if tx.send(track).is_err() {
                    abort.store(true, Ordering::Relaxed);
                }
            }
        }
        if let Ok(mut current) = counters.current.lock() {
            *current = path.to_string_lossy().to_string();
        }
        counters.done.fetch_add(1, Ordering::Relaxed);
    });
    drop(tx);

    let writer_result = match writer.join() {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("SQLite writer thread panicked")),
    };
    stop.store(true, Ordering::SeqCst);
    let _ = progress_thread.join();
    writer_result?;

    Ok(IndexSummary {
        indexed: counters.indexed.load(Ordering::Relaxed),
        skipped: counters.skipped.load(Ordering::Relaxed),
        failed: counters.failed.load(Ordering::Relaxed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Database, i64, Vec<f32>) {
        let db = Database::open_in_memory().unwrap();
        let signal = dsp::synthetic_test_signal(9.0);
        let fp = dsp::fingerprint(&signal);
        assert!(fp.hashes.len() > 200, "not enough hashes: {}", fp.hashes.len());
        let track_id = db
            .insert_track("Test Signal", "Unit Test", "Fixtures", "/tmp/test.wav", 9.0)
            .unwrap();
        db.insert_fingerprints(track_id, &fp.hashes).unwrap();
        (db, track_id, signal)
    }

    #[test]
    fn exact_sample_shift_yields_exact_delta() {
        let (db, track_id, signal) = setup();
        let shift_frames = 64usize;
        let mut query = vec![0.0f32; shift_frames * HOP_SIZE];
        query.extend_from_slice(&signal);
        let fp = dsp::fingerprint(&query);
        let found = db.match_fingerprints(&fp.hashes).unwrap().expect("match");
        assert_eq!(found.track_id, track_id);
        assert_eq!(
            found.offset_frames, -(shift_frames as i64),
            "expected exact -{shift_frames} frame offset, got {}",
            found.offset_frames
        );
        assert!(found.confidence > 0.2, "confidence {}", found.confidence);
    }

    #[test]
    fn unshifted_query_matches_at_zero_delta() {
        let (db, _, signal) = setup();
        let fp = dsp::fingerprint(&signal);
        let found = db.match_fingerprints(&fp.hashes).unwrap().expect("match");
        assert_eq!(found.offset_frames, 0);
        assert!(found.confidence > 0.5);
    }

    #[test]
    fn sped_up_warp_is_recovered_by_probe() {
        let (db, track_id, signal) = setup();
        // Simulate nightcore: play the original 8% faster.
        let nightcore = dsp::resample_linear(&signal, 1.08);
        // WarpMode::SpedUp probes with ratio 1/1.08 to undo the speed-up.
        let found = identify_local(&db, &nightcore, WarpMode::SpedUp).expect("warped match");
        assert_eq!(found.0.track_id, track_id);
        assert!(
            found.0.offset_frames.abs() <= 2,
            "offset drifted: {}",
            found.0.offset_frames
        );
        assert!(found.0.confidence > 0.05, "confidence {}", found.0.confidence);
        let ratio = found.1;
        assert!(
            (ratio - 1.0 / 1.08).abs() < 1e-9 || (ratio - 1.0).abs() < 1e-9,
            "unexpected probe ratio {ratio}"
        );
    }

    #[test]
    fn history_round_trips() {
        let db = Database::open_in_memory().unwrap();
        db.record_history("Local DB", "Song", "Artist", "Album", 0.9, None)
            .unwrap();
        db.record_history("Shazam", "Song 2", "Artist 2", "Album 2", 0.8, Some("la la"))
            .unwrap();
        let history = db.recent_history(10).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].title, "Song 2");
        assert_eq!(history[1].title, "Song");
    }

    #[test]
    fn wrong_signal_does_not_match() {
        let (db, _, _) = setup();
        let noise: Vec<f32> = (0..(16_000 * 6))
            .map(|i| {
                let x = i as f32 * 0.991_73;
                (x.sin() * 0.3 + (x * 2.3).cos() * 0.1) * 0.4
            })
            .collect();
        let fp = dsp::fingerprint(&noise);
        if let Ok(Some(found)) = db.match_fingerprints(&fp.hashes) {
            assert!(
                found.confidence < 0.02,
                "noise false positive at {}",
                found.confidence
            );
        }
    }
}
