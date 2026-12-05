//! Audio capture and decoding.
//!
//! Two independent 15 second ring buffers are fed by parallel capture threads:
//!   * `Desktop` – PipeWire default sink monitor (`pw-record`), with `parec`
//!     and CPAL monitor fallbacks.
//!   * `Mic` – default source (`pw-record`), with `parec` and CPAL fallbacks.
//!
//! Both lanes run simultaneously by default. Local file decoding (Symphonia)
//! is retained for indexing and one-shot CLI identification.

use crate::dsp;
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub const RING_SECONDS: usize = 15;
pub const RING_CAPACITY: usize = dsp::SAMPLE_RATE as usize * RING_SECONDS;
/// Buffers quieter than this are treated as silence for identification.
pub const SILENCE_RMS: f32 = 0.002;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Both,
    DesktopOnly,
    MicOnly,
}

impl Default for InputMode {
    fn default() -> Self {
        Self::Both
    }
}

impl InputMode {
    pub fn next(self) -> Self {
        match self {
            Self::Both => Self::DesktopOnly,
            Self::DesktopOnly => Self::MicOnly,
            Self::MicOnly => Self::Both,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Both => "Desktop + Mic",
            Self::DesktopOnly => "Desktop Only",
            Self::MicOnly => "Mic Only",
        }
    }

    pub fn desktop_enabled(self) -> bool {
        matches!(self, Self::Both | Self::DesktopOnly)
    }

    pub fn mic_enabled(self) -> bool {
        matches!(self, Self::Both | Self::MicOnly)
    }

    pub fn lanes(self) -> Vec<Lane> {
        let mut lanes = Vec::with_capacity(2);
        if self.desktop_enabled() {
            lanes.push(Lane::Desktop);
        }
        if self.mic_enabled() {
            lanes.push(Lane::Mic);
        }
        lanes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Desktop,
    Mic,
}

impl Lane {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Mic => "Mic",
        }
    }

}

pub const METER_BANDS: usize = 32;

#[derive(Debug, Clone, Copy, Default)]
pub struct MeterLevels {
    pub desktop_level: f32,
    pub mic_level: f32,
    pub spectrum: [f32; METER_BANDS],
}

struct MeterSnapshot {
    desktop: AtomicU32,
    mic: AtomicU32,
    bars: [AtomicU32; METER_BANDS],
}

impl MeterSnapshot {
    fn new() -> Self {
        Self {
            desktop: AtomicU32::new(0),
            mic: AtomicU32::new(0),
            bars: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }

    fn store(&self, desktop: f32, mic: f32, bars: &[f32; METER_BANDS]) {
        self.desktop.store(desktop.to_bits(), Ordering::Relaxed);
        self.mic.store(mic.to_bits(), Ordering::Relaxed);
        for (slot, value) in self.bars.iter().zip(bars) {
            slot.store(value.to_bits(), Ordering::Relaxed);
        }
    }

    fn read(&self) -> MeterLevels {
        let mut spectrum = [0.0f32; METER_BANDS];
        for (dst, src) in spectrum.iter_mut().zip(&self.bars) {
            *dst = f32::from_bits(src.load(Ordering::Relaxed));
        }
        MeterLevels {
            desktop_level: f32::from_bits(self.desktop.load(Ordering::Relaxed)),
            mic_level: f32::from_bits(self.mic.load(Ordering::Relaxed)),
            spectrum,
        }
    }
}

/// Lock-free UI view of the audio rings + a 30 Hz meter snapshot.
#[derive(Clone)]
pub struct AudioBus {
    desktop_ring: AudioRing,
    mic_ring: AudioRing,
    meter: Arc<MeterSnapshot>,
}

impl AudioBus {
    pub fn meter(&self) -> MeterLevels {
        self.meter.read()
    }

    pub fn snapshot(&self, lane: Lane, secs: f64) -> Vec<f32> {
        let n = (secs.max(0.0) * dsp::SAMPLE_RATE as f64) as usize;
        match lane {
            Lane::Desktop => self.desktop_ring.snapshot(n),
            Lane::Mic => self.mic_ring.snapshot(n),
        }
    }
}

/// Thread-safe rolling buffer of 16 kHz mono samples.
#[derive(Clone)]
pub struct AudioRing {
    inner: Arc<Mutex<VecDeque<f32>>>,
    capacity: usize,
}

impl AudioRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))),
            capacity,
        }
    }

    pub fn push(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut buf = self.inner.lock().unwrap();
        if samples.len() >= self.capacity {
            buf.clear();
            buf.extend(samples[samples.len() - self.capacity..].iter().copied());
            return;
        }
        let overflow = buf.len() + samples.len();
        if overflow > self.capacity {
            let drop_n = (overflow - self.capacity).min(buf.len());
            buf.drain(..drop_n);
        }
        buf.extend(samples.iter().copied());
    }

    /// Clone the newest `n` samples (fewer if the buffer is not full yet).
    pub fn snapshot(&self, n: usize) -> Vec<f32> {
        let buf = self.inner.lock().unwrap();
        let take = n.min(buf.len());
        buf.iter().skip(buf.len() - take).copied().collect()
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

/// Decoded audio, mono, at its native sample rate.
pub struct DecodedAudio {
    pub mono: Vec<f32>,
    pub sample_rate: u32,
    pub duration_secs: f64,
}

impl DecodedAudio {
    pub fn resampled_16k(&self) -> Vec<f32> {
        if self.sample_rate == dsp::SAMPLE_RATE {
            self.mono.clone()
        } else {
            dsp::resample_linear(
                &self.mono,
                self.sample_rate as f64 / dsp::SAMPLE_RATE as f64,
            )
        }
    }
}

/// Decode any Symphonia-supported file (MP3/FLAC/OGG/WAV/AAC/...) to mono f32.
pub fn decode_audio_file(path: &Path) -> Result<DecodedAudio> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .with_context(|| format!("probing {}", path.display()))?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| anyhow!("no default audio track in {}", path.display()))?;
    let track_id = track.id;
    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("creating decoder")?;

    let mut mono = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(SymphoniaError::ResetRequired) => break,
            Err(err) => return Err(err).context("reading audio packet"),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(err) => return Err(err).context("decoding audio packet"),
        };
        let spec = *decoded.spec();
        sample_rate = spec.rate.max(1);
        let channels = spec.channels.count().max(1);
        let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        let samples = sbuf.samples();
        for frame in samples.chunks(channels) {
            let sum: f32 = frame.iter().sum();
            mono.push(sum / channels as f32);
        }
    }

    let duration_secs = if sample_rate > 0 {
        mono.len() as f64 / sample_rate as f64
    } else {
        0.0
    };
    Ok(DecodedAudio {
        mono,
        sample_rate,
        duration_secs,
    })
}

struct CaptureHandle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl CaptureHandle {
    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Simultaneous desktop + microphone capture engine.
pub struct AudioEngine {
    desktop_ring: AudioRing,
    mic_ring: AudioRing,
    desktop_capture: Option<CaptureHandle>,
    mic_capture: Option<CaptureHandle>,
    desktop_device: Option<String>,
    mic_device: Option<String>,
    error: Arc<Mutex<Option<String>>>,
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            desktop_ring: AudioRing::new(RING_CAPACITY),
            mic_ring: AudioRing::new(RING_CAPACITY),
            desktop_capture: None,
            mic_capture: None,
            desktop_device: None,
            mic_device: None,
            error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn snapshot(&self, lane: Lane, secs: f64) -> Vec<f32> {
        let n = (secs.max(0.0) * dsp::SAMPLE_RATE as f64) as usize;
        self.ring(lane).snapshot(n)
    }

    /// Shared, lock-free handles for the UI and background analyzers.
    pub fn bus(&self) -> AudioBus {
        AudioBus {
            desktop_ring: self.desktop_ring.clone(),
            mic_ring: self.mic_ring.clone(),
            meter: Arc::new(MeterSnapshot::new()),
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut e| e.take())
    }

    /// Resolved PipeWire/PulseAudio node name currently used by a lane.
    pub fn device_name(&self, lane: Lane) -> Option<&str> {
        match lane {
            Lane::Desktop => self.desktop_device.as_deref(),
            Lane::Mic => self.mic_device.as_deref(),
        }
    }

    pub fn is_lane_running(&self, lane: Lane) -> bool {
        match lane {
            Lane::Desktop => self.desktop_capture.is_some(),
            Lane::Mic => self.mic_capture.is_some(),
        }
    }

    /// Begin capturing the lanes requested by `mode`, stopping the others.
    pub fn start(&mut self, mode: InputMode) -> Result<()> {
        self.stop_all();
        self.set_mode(mode)
    }

    /// Apply an input mode without disturbing lanes that should keep running.
    pub fn set_mode(&mut self, mode: InputMode) -> Result<()> {
        let want_desktop = mode.desktop_enabled();
        let want_mic = mode.mic_enabled();
        let mut failures = Vec::new();

        let mut desktop_ok = self.desktop_capture.is_some();
        if want_desktop && !desktop_ok {
            match self.start_lane(Lane::Desktop) {
                Ok(()) => desktop_ok = true,
                Err(err) => failures.push(err.to_string()),
            }
        }
        let mut mic_ok = self.mic_capture.is_some();
        if want_mic && !mic_ok {
            match self.start_lane(Lane::Mic) {
                Ok(()) => mic_ok = true,
                Err(err) => failures.push(err.to_string()),
            }
        }

        let any_enabled = (want_desktop && desktop_ok) || (want_mic && mic_ok);
        if !any_enabled {
            bail!(
                "no audio source available{}",
                if failures.is_empty() {
                    String::new()
                } else {
                    format!(": {}", failures.join("; "))
                }
            );
        }

        if !want_desktop {
            self.stop_lane(Lane::Desktop);
        }
        if !want_mic {
            self.stop_lane(Lane::Mic);
        }
        if !failures.is_empty() {
            set_error(
                &self.error,
                format!("{} (using available inputs)", failures.join("; ")),
            );
        }
        Ok(())
    }

    pub fn stop_all(&mut self) {
        self.stop_lane(Lane::Desktop);
        self.stop_lane(Lane::Mic);
    }

    fn ring(&self, lane: Lane) -> &AudioRing {
        match lane {
            Lane::Desktop => &self.desktop_ring,
            Lane::Mic => &self.mic_ring,
        }
    }

    fn stop_lane(&mut self, lane: Lane) {
        let capture = match lane {
            Lane::Desktop => self.desktop_capture.take(),
            Lane::Mic => self.mic_capture.take(),
        };
        if let Some(capture) = capture {
            capture.stop();
        }
        match lane {
            Lane::Desktop => self.desktop_device = None,
            Lane::Mic => self.mic_device = None,
        }
        self.ring(lane).clear();
    }

    fn start_lane(&mut self, lane: Lane) -> Result<()> {
        let ring = self.ring(lane).clone();
        let error = self.error.clone();
        self.ring(lane).clear();

        match lane {
            Lane::Desktop => {
                // 1) Resolve the default sink and record its monitor source.
                if let Some(monitor) = default_sink_monitor() {
                    if let Some(capture) =
                        spawn_parec_device(&monitor, lane, ring.clone(), error.clone())
                    {
                        self.store_capture(lane, capture, monitor);
                        return Ok(());
                    }
                    if let Some(capture) = spawn_pw_cat(
                        Some(&monitor),
                        lane,
                        ring.clone(),
                        error.clone(),
                    ) {
                        self.store_capture(lane, capture, monitor);
                        return Ok(());
                    }
                }

                // 2) Ask pw-record to capture from the sink side. A WAV header is
                // stripped by the reader when pw-record chooses to emit one.
                if let Some(capture) = spawn_pw_record_sink(lane, ring.clone(), error.clone()) {
                    self.store_capture(
                        lane,
                        capture,
                        "default sink monitor (pw-record)".to_string(),
                    );
                    return Ok(());
                }

                match start_cpal_capture(lane, ring, error.clone()) {
                    Ok((capture, name)) => {
                        self.store_capture(lane, capture, name);
                        Ok(())
                    }
                    Err(err) => Err(anyhow!(
                        "desktop monitor unavailable (no PipeWire sink monitor): {err}"
                    )),
                }
            }
            Lane::Mic => {
                // A monitor source as the default source would duplicate Desktop.
                let source = default_microphone_source().ok_or_else(|| {
                    anyhow!(
                        "microphone unavailable: default source is a monitor or pactl is missing"
                    )
                })?;

                if let Some(capture) = spawn_parec_device(
                    "@DEFAULT_SOURCE@",
                    lane,
                    ring.clone(),
                    error.clone(),
                ) {
                    self.store_capture(lane, capture, source);
                    return Ok(());
                }
                if let Some(capture) =
                    spawn_pw_cat(None, lane, ring.clone(), error.clone())
                {
                    self.store_capture(lane, capture, source);
                    return Ok(());
                }
                if let Some(capture) = spawn_pw_record_default(lane, ring.clone(), error.clone())
                {
                    self.store_capture(lane, capture, source);
                    return Ok(());
                }

                match start_cpal_capture(lane, ring, error.clone()) {
                    Ok((capture, name)) => {
                        self.store_capture(lane, capture, name);
                        Ok(())
                    }
                    Err(err) => Err(anyhow!("microphone unavailable: {err}")),
                }
            }
        }
    }

    fn store_capture(&mut self, lane: Lane, capture: CaptureHandle, device: String) {
        match lane {
            Lane::Desktop => {
                self.desktop_capture = Some(capture);
                self.desktop_device = Some(device);
            }
            Lane::Mic => {
                self.mic_capture = Some(capture);
                self.mic_device = Some(device);
            }
        }
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop_all();
    }
}

enum AudioCommand {
    Start(InputMode),
    SetMode(InputMode),
    Stop,
    Shutdown,
}

/// Background audio controller. Start/stop/device resolution never runs on the
/// UI thread, and meters are produced by a dedicated 30 Hz analyzer thread.
pub struct AudioService {
    tx: std::sync::mpsc::Sender<AudioCommand>,
    bus: AudioBus,
    error: Arc<Mutex<Option<String>>>,
    control: Option<JoinHandle<()>>,
    meter_stop: Arc<AtomicBool>,
    meter_thread: Option<JoinHandle<()>>,
}

impl AudioService {
    pub fn spawn() -> Self {
        let engine = AudioEngine::new();
        let bus = engine.bus();
        let error = engine.error.clone();
        let meter_stop = Arc::new(AtomicBool::new(false));
        let meter_thread = spawn_meter_thread(bus.clone(), meter_stop.clone());
        let (tx, rx) = std::sync::mpsc::channel();

        let control = thread::spawn(move || {
            let mut engine = engine;
            while let Ok(command) = rx.recv() {
                match command {
                    AudioCommand::Start(mode) => {
                        let _ = engine.start(mode);
                    }
                    AudioCommand::SetMode(mode) => {
                        let _ = engine.set_mode(mode);
                    }
                    AudioCommand::Stop => engine.stop_all(),
                    AudioCommand::Shutdown => {
                        engine.stop_all();
                        break;
                    }
                }
            }
        });

        Self {
            tx,
            bus,
            error,
            control: Some(control),
            meter_stop,
            meter_thread: Some(meter_thread),
        }
    }

    pub fn bus(&self) -> AudioBus {
        self.bus.clone()
    }

    pub fn meter(&self) -> MeterLevels {
        self.bus.meter()
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut e| e.take())
    }

    pub fn start(&self, mode: InputMode) {
        let _ = self.tx.send(AudioCommand::Start(mode));
    }

    pub fn set_mode(&self, mode: InputMode) {
        let _ = self.tx.send(AudioCommand::SetMode(mode));
    }

    pub fn stop(&self) {
        let _ = self.tx.send(AudioCommand::Stop);
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.control.take() {
            let _ = handle.join();
        }
        self.meter_stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.meter_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_meter_thread(bus: AudioBus, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let desktop = bus.desktop_ring.snapshot(1024);
            let mic = bus.mic_ring.snapshot(1024);
            let desktop_level = dsp::level_from_rms(&desktop);
            let mic_level = dsp::level_from_rms(&mic);
            let visual = if desktop_level >= mic_level {
                &desktop
            } else {
                &mic
            };
            let bars_vec = dsp::spectrum_bars(visual, METER_BANDS);
            let mut bars = [0.0f32; METER_BANDS];
            bars.copy_from_slice(&bars_vec);
            bus.meter.store(desktop_level, mic_level, &bars);
            thread::sleep(Duration::from_millis(33));
        }
    })
}

fn set_error(slot: &Arc<Mutex<Option<String>>>, message: String) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(message);
    }
}

fn pactl_output(args: &[&str]) -> Option<String> {
    let output = Command::new("pactl").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn pulse_source_exists(name: &str) -> bool {
    match pactl_output(&["list", "short", "sources"]) {
        Some(list) => list.lines().any(|line| {
            line.split_whitespace()
                .nth(1)
                .map(|candidate| candidate == name)
                .unwrap_or(false)
        }),
        // If the lookup itself is unavailable we still try the monitor node.
        None => true,
    }
}

/// Resolve the active default sink monitor, e.g. `alsa_output....monitor`.
fn default_sink_monitor() -> Option<String> {
    let sink = pactl_output(&["get-default-sink"])?;
    let monitor = if sink.ends_with(".monitor") {
        sink
    } else {
        format!("{sink}.monitor")
    };
    if pulse_source_exists(&monitor) {
        Some(monitor)
    } else {
        None
    }
}

/// Resolve a real microphone source. A monitor source is rejected so Desktop
/// and Mic can never open the same PipeWire node.
fn default_microphone_source() -> Option<String> {
    let source = pactl_output(&["get-default-source"])?;
    if source.ends_with(".monitor") {
        return None;
    }
    Some(source)
}

fn spawn_parec_device(
    device: &str,
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Option<CaptureHandle> {
    let args = vec![
        "--raw".to_string(),
        "--format=s16le".to_string(),
        "--rate=16000".to_string(),
        "--channels=1".to_string(),
        format!("--device={device}"),
    ];
    spawn_external("parec", &args, lane, ring, error)
}

fn spawn_pw_cat(
    target: Option<&str>,
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Option<CaptureHandle> {
    let mut args = vec![
        "--record".to_string(),
        "--raw".to_string(),
        "--format=s16".to_string(),
        "--rate=16000".to_string(),
        "--channels=1".to_string(),
    ];
    if let Some(target) = target {
        args.push(format!("--target={target}"));
    }
    args.push("-".to_string());
    spawn_external("pw-cat", &args, lane, ring, error)
}

fn spawn_pw_record_sink(
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Option<CaptureHandle> {
    let args = vec![
        "-P".to_string(),
        "{ stream.capture.sink=true }".to_string(),
        "--format=s16".to_string(),
        "--rate=16000".to_string(),
        "--channels=1".to_string(),
        "-".to_string(),
    ];
    spawn_external("pw-record", &args, lane, ring, error)
}

fn spawn_pw_record_default(
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Option<CaptureHandle> {
    let args = vec![
        "--format=s16".to_string(),
        "--rate=16000".to_string(),
        "--channels=1".to_string(),
        "-".to_string(),
    ];
    spawn_external("pw-record", &args, lane, ring, error)
}

fn spawn_external(
    program: &str,
    args: &[String],
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Option<CaptureHandle> {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return None,
    };

    // Give the recorder a moment to reject an unsupported target/device.
    thread::sleep(Duration::from_millis(120));
    if let Ok(Some(_status)) = child.try_wait() {
        return None;
    }

    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            return None;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let reader_stop = stop.clone();
    let reader_child = child_slot.clone();
    let reader_error = error.clone();
    let label = lane.label();
    let handle = thread::spawn(move || {
        let mut reader = stdout;
        let mut buf = [0u8; 8192];
        let mut carry: Option<u8> = None;
        let mut header_checked = false;
        let mut sniff = Vec::new();
        loop {
            if reader_stop.load(Ordering::Relaxed) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut chunk = buf[..n].to_vec();
                    if !header_checked {
                        sniff.extend_from_slice(&chunk);
                        chunk.clear();
                        if sniff.len() < 4 {
                            continue;
                        }
                        if sniff.starts_with(b"RIFF") {
                            // pw-record may emit a WAV header even on stdout.
                            if sniff.len() < 44 {
                                continue;
                            }
                            chunk.extend_from_slice(&sniff[44..]);
                            sniff.clear();
                        } else {
                            chunk.extend_from_slice(&sniff);
                            sniff.clear();
                        }
                        header_checked = true;
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let mut bytes: Vec<u8> = Vec::with_capacity(chunk.len() + 1);
                    if let Some(b) = carry.take() {
                        bytes.push(b);
                    }
                    bytes.extend_from_slice(&chunk);
                    let usable = bytes.len() & !1;
                    if usable < bytes.len() {
                        carry = Some(bytes[usable]);
                    }
                    let mut samples = Vec::with_capacity(usable / 2);
                    for pair in bytes[..usable].chunks_exact(2) {
                        let value = i16::from_le_bytes([pair[0], pair[1]]);
                        samples.push(value as f32 / 32768.0);
                    }
                    ring.push(&samples);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !reader_stop.load(Ordering::Relaxed) {
            set_error(
                &reader_error,
                format!("{label} capture stopped unexpectedly"),
            );
        }
        if let Ok(mut slot) = reader_child.lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    });

    Some(CaptureHandle {
        stop,
        thread: Some(handle),
        child: child_slot,
    })
}

fn start_cpal_capture(
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Result<(CaptureHandle, String)> {
    let device_name = {
        let host = cpal::default_host();
        let device = pick_device(lane, &host)
            .ok_or_else(|| anyhow!("no suitable {} device", lane.label()))?;
        device
            .name()
            .unwrap_or_else(|_| lane.label().to_string())
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<Result<()>>();
    let thread_stop = stop.clone();
    let handle = thread::spawn(move || {
        match build_cpal_stream(lane, ring, error) {
            Ok(stream) => {
                let _ = tx.send(Ok(()));
                while !thread_stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
                drop(stream);
            }
            Err(err) => {
                let _ = tx.send(Err(err));
            }
        }
    });

    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok((
            CaptureHandle {
                stop,
                thread: Some(handle),
                child: Arc::new(Mutex::new(None)),
            },
            device_name,
        )),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => Ok((
            CaptureHandle {
                stop,
                thread: Some(handle),
                child: Arc::new(Mutex::new(None)),
            },
            device_name,
        )),
    }
}

fn pick_device(lane: Lane, host: &cpal::Host) -> Option<Device> {
    match lane {
        Lane::Desktop => {
            // Only a monitor/stereo-mix input is valid for desktop capture.
            if let Ok(devices) = host.input_devices() {
                for device in devices {
                    if let Ok(name) = device.name() {
                        let lower = name.to_lowercase();
                        if lower.contains("monitor") || lower.contains("stereo mix") {
                            return Some(device);
                        }
                    }
                }
            }
            None
        }
        Lane::Mic => {
            let device = host.default_input_device()?;
            if let Ok(name) = device.name() {
                if name.to_lowercase().contains("monitor") {
                    return None;
                }
            }
            Some(device)
        }
    }
}

fn build_cpal_stream(
    lane: Lane,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
) -> Result<Stream> {
    let host = cpal::default_host();
    let device = pick_device(lane, &host).ok_or_else(|| anyhow!("no input audio device"))?;
    let supported = device.default_input_config().context("input config")?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0;
    let label = lane.label();

    let stream = match sample_format {
        SampleFormat::F32 => make_stream::<f32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            error.clone(),
            label,
            |v| v,
        )?,
        SampleFormat::I16 => make_stream::<i16, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            error.clone(),
            label,
            |v| v as f32 / 32768.0,
        )?,
        SampleFormat::U16 => make_stream::<u16, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            error.clone(),
            label,
            |v| (v as f32 - 32768.0) / 32768.0,
        )?,
        SampleFormat::I32 => make_stream::<i32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            error.clone(),
            label,
            |v| v as f32 / 2_147_483_648.0,
        )?,
        SampleFormat::U32 => make_stream::<u32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            error.clone(),
            label,
            |v| (v as f32 - 2_147_483_648.0) / 2_147_483_648.0,
        )?,
        other => bail!("unsupported sample format: {other:?}"),
    };
    stream.play().context("starting input stream")?;
    Ok(stream)
}

fn make_stream<T, F>(
    device: &Device,
    config: &StreamConfig,
    channels: usize,
    sample_rate: u32,
    ring: AudioRing,
    error: Arc<Mutex<Option<String>>>,
    label: &'static str,
    mut convert: F,
) -> Result<Stream>
where
    T: cpal::SizedSample,
    F: FnMut(T) -> f32 + Send + 'static,
{
    let channels = channels.max(1);
    let ratio = sample_rate as f64 / dsp::SAMPLE_RATE as f64;
    let callback_ring = ring;
    let data_callback = move |data: &[T], _: &cpal::InputCallbackInfo| {
        let mut mono = Vec::with_capacity(data.len() / channels + 1);
        for frame in data.chunks(channels) {
            let mut acc = 0.0f32;
            for &sample in frame {
                acc += convert(sample);
            }
            mono.push(acc / channels as f32);
        }
        if (ratio - 1.0).abs() > 1e-9 {
            let out = dsp::resample_linear(&mono, ratio);
            callback_ring.push(&out);
        } else {
            callback_ring.push(&mono);
        }
    };
    let error_callback = move |err: cpal::StreamError| {
        set_error(&error, format!("{label} stream error: {err}"));
    };
    device
        .build_input_stream(config, data_callback, error_callback, None)
        .map_err(|err| anyhow!("building input stream: {err}"))
}

/// Copy text to the Wayland/X11 clipboard. Returns true on success.
pub fn copy_to_clipboard(text: &str) -> bool {
    let candidates: [(&str, &[&str]); 3] = [
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (program, args) in candidates {
        let mut child = match Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => continue,
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(text.as_bytes()).is_err() {
                let _ = child.kill();
                continue;
            }
        }
        match child.wait() {
            Ok(status) if status.success() => return true,
            _ => continue,
        }
    }
    false
}
