//! klang — keyboard-first terminal audio recognition & music intelligence.

mod app;
mod audio;
mod cloud;
mod config;
mod db;
mod dsp;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures::StreamExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "klang",
    version,
    about = "Keyboard-first terminal audio recognition & music intelligence"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Recursively fingerprint local music files into the SQLite index.
    Index {
        /// Directory containing audio files.
        dir: PathBuf,
        /// Fingerprint entire tracks instead of the first 120 seconds.
        #[arg(long)]
        full: bool,
    },
    /// Identify a single audio file from the command line.
    Identify {
        /// Audio file to identify.
        file: PathBuf,
        /// Tempo/pitch warp probing strategy.
        #[arg(long, value_enum, default_value_t = WarpArg::AllWarps)]
        warp: WarpArg,
    },
    /// Record 3s from Desktop + Mic and diagnose capture and Shazam.
    DebugAudio,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum WarpArg {
    Normal,
    SpedUp,
    Slowed,
    AllWarps,
}

impl From<WarpArg> for dsp::WarpMode {
    fn from(value: WarpArg) -> Self {
        match value {
            WarpArg::Normal => dsp::WarpMode::Normal,
            WarpArg::SpedUp => dsp::WarpMode::SpedUp,
            WarpArg::Slowed => dsp::WarpMode::Slowed,
            WarpArg::AllWarps => dsp::WarpMode::AllWarps,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => run_tui().await,
        Some(Commands::Index { dir, full }) => run_index(dir, full),
        Some(Commands::Identify { file, warp }) => run_identify(file, warp.into()).await,
        Some(Commands::DebugAudio) => run_debug_audio().await,
    }
}

async fn run_tui() -> Result<()> {
    let config = config::Config::load();
    let mut app = app::App::new(config).context("initializing application")?;

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ratatui::restore();
        previous_hook(info);
    }));

    let mut terminal = ratatui::init();
    let result = tui_loop(&mut terminal, &mut app).await;
    app.audio.shutdown();
    ratatui::restore();
    result
}

async fn tui_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut app::App) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                        if app.handle_key(key.code, key.modifiers) {
                            break;
                        }
                    }
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return Err(err).context("reading terminal events");
                    }
                    None => break,
                }
            }
            _ = tick.tick() => {
                app.on_tick();
                app.poll_events();
                terminal.draw(|frame| ui::draw(frame, app))?;
            }
        }
    }
    Ok(())
}

fn run_index(dir: PathBuf, full: bool) -> Result<()> {
    let db_path = config::db_path();
    let max_seconds = if full {
        None
    } else {
        Some(db::DEFAULT_INDEX_SECONDS)
    };
    println!(
        "Indexing {} into {} ({})",
        dir.display(),
        db_path.display(),
        if full {
            "full tracks".to_string()
        } else {
            format!("first {}s per track", db::DEFAULT_INDEX_SECONDS)
        }
    );

    let started = Instant::now();
    let summary = db::index_directory(&dir, &db_path, max_seconds, move |p| {
        let elapsed = started.elapsed().as_secs_f64().max(0.001);
        let rate = p.done as f64 / elapsed;
        let remaining = p.total.saturating_sub(p.done);
        let eta = if rate > 0.0 {
            (remaining as f64 / rate) as u64
        } else {
            0
        };
        eprint!(
            "\r[{}/{}] {:.1} tracks/sec · ETA {:02}:{:02} · skipped {}",
            p.done,
            p.total,
            rate,
            eta / 60,
            eta % 60,
            p.skipped
        );
    })?;
    eprintln!();
    println!(
        "Done: {} indexed, {} skipped, {} failed",
        summary.indexed, summary.skipped, summary.failed
    );
    Ok(())
}

async fn run_identify(file: PathBuf, warp: dsp::WarpMode) -> Result<()> {
    println!("Decoding {}…", file.display());
    let decoded = audio::decode_audio_file(&file)?;
    if decoded.mono.is_empty() {
        anyhow::bail!("decoded no audio from {}", file.display());
    }
    println!(
        "Decoded {:.1}s mono @ {} Hz",
        decoded.duration_secs, decoded.sample_rate
    );
    let samples = decoded.resampled_16k();

    let db = db::Database::open(&config::db_path())?;
    println!(
        "Local index: {} tracks, {} fingerprints",
        db.track_count()?,
        db.fingerprint_count()?
    );

    if let Some((found, ratio)) = db::identify_local(&db, &samples, warp) {
        println!("\n== MATCH (Local DB) ==");
        println!("Track ID:   {}", found.track_id);
        println!("Title:      {}", found.title);
        println!("Artist:     {}", found.artist);
        println!("Album:      {}", found.album);
        println!("Path:       {}", found.path);
        println!("Confidence: {:.1}%", found.confidence * 100.0);
        println!(
            "Offset:     {} frames ({:+.3}s)",
            found.offset_frames,
            found.offset_secs()
        );
        println!("Warp:       {}", dsp::warp_label(ratio));
        if let Ok(Some(lyrics)) = cloud::fetch_lyrics(
            &found.artist,
            &found.title,
            Some(&found.album),
            Some(found.duration_secs),
        )
        .await
        {
            print_lyrics(&lyrics);
        }
        return Ok(());
    }

    println!("\nNo confident local match. Trying Shazam…");
    let cloud_samples = if samples.len() > dsp::SAMPLE_RATE as usize * 12 {
        &samples[..dsp::SAMPLE_RATE as usize * 12]
    } else {
        &samples[..]
    };
    match cloud::identify_shazam(cloud_samples).await {
        Ok(found) => {
            let mut meta = found.meta;
            if let Ok(enrichment) =
                cloud::enrich_musicbrainz(&meta.artist, &meta.title).await
            {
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
            }
            println!("\n== MATCH (Shazam) ==");
            println!("Title:  {}", meta.title);
            println!("Artist: {}", meta.artist);
            println!("Album:  {}", meta.album.unwrap_or_else(|| "—".into()));
            println!("Year:   {}", meta.year.unwrap_or_else(|| "—".into()));
            println!("ISRC:   {}", meta.isrc.unwrap_or_else(|| "—".into()));
            println!(
                "Genre:  {}",
                meta.genre.unwrap_or_else(|| "—".into())
            );
            if let Ok(Some(lyrics)) = cloud::fetch_lyrics(
                &meta.artist,
                &meta.title,
                None,
                Some(decoded.duration_secs),
            )
            .await
            {
                print_lyrics(&lyrics);
            }
        }
        Err(cloud::ShazamError::NoMatch) => {
            println!("No match found.");
        }
        Err(err) => {
            println!("No match found: {err}");
        }
    }
    Ok(())
}

async fn run_debug_audio() -> Result<()> {
    use audio::{AudioEngine, InputMode, Lane};

    let mut engine = AudioEngine::new();
    println!("Starting Desktop + Mic capture…");
    let started = engine.start(InputMode::Both);
    if let Err(err) = &started {
        eprintln!("capture start error: {err}");
    }
    if let Some(err) = engine.take_error() {
        eprintln!("capture warning: {err}");
    }
    if !engine.is_lane_running(Lane::Desktop) && !engine.is_lane_running(Lane::Mic) {
        anyhow::bail!("no audio lanes could be opened");
    }

    println!("Recording 3 seconds…");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let desktop = engine.snapshot(Lane::Desktop, 3.0);
    let mic = engine.snapshot(Lane::Mic, 3.0);
    let desktop_db = dsp::rms_dbfs(&desktop).max(-120.0);
    let mic_db = dsp::rms_dbfs(&mic).max(-120.0);

    for (lane, samples, db) in [
        (Lane::Desktop, &desktop, desktop_db),
        (Lane::Mic, &mic, mic_db),
    ] {
        let device = engine.device_name(lane).unwrap_or("<unavailable>");
        let running = engine.is_lane_running(lane);
        let counts = cloud::debug_peak_counts(samples);
        let level = dsp::dbfs_level(db);
        println!("\n{}:", lane.label());
        println!("  device:   {device}");
        println!(
            "  running:  {} · {} samples",
            if running { "yes" } else { "no" },
            samples.len()
        );
        println!(
            "  RMS:      {db:.1} dBFS ({:.0}% meter)",
            level * 100.0
        );
        println!(
            "  peaks:    b0={} b1={} b2={} b3={} (total {})",
            counts[0],
            counts[1],
            counts[2],
            counts[3],
            counts.iter().sum::<usize>()
        );
    }

    let (probe_lane, probe) = if !desktop.is_empty() && desktop_db >= mic_db {
        (Lane::Desktop, &desktop)
    } else if !mic.is_empty() {
        (Lane::Mic, &mic)
    } else {
        (Lane::Desktop, &desktop)
    };

    println!("\nShazam probe using {} ({} samples)…", probe_lane.label(), probe.len());
    match cloud::debug_shazam_request(probe).await {
        Ok((status, body)) => {
            println!("HTTP status: {status}");
            println!("Response snippet: {}", snippet(&body, 600));
        }
        Err(err) => println!("Request error: {err}"),
    }

    engine.stop_all();
    Ok(())
}

fn snippet(value: &str, max: usize) -> String {
    let text = value.replace('\n', " ").replace('\r', "");
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

fn print_lyrics(lyrics: &cloud::LyricsDoc) {
    println!("\n== LYRICS ({}) ==", if lyrics.synced { "synced" } else { "plain" });
    for line in lyrics.lines.iter().take(80) {
        if let Some(ts) = line.timestamp {
            let mins = (ts / 60.0).floor() as u64;
            let secs = ts - mins as f64 * 60.0;
            println!("[{mins:02}:{secs:05.2}] {}", line.text);
        } else {
            println!("{}", line.text);
        }
    }
}
