//! Audio capture and decoding.
//!
//! A thread-safe 15 second ring buffer receives 16 kHz mono f32 samples from
//! one of three sources:
//!   * `DesktopMonitor` – PipeWire `pw-record --target=@DEFAULT_MONITOR@`
//!     (falls back to CPAL when PipeWire is unavailable).
//!   * `Microphone` – `pw-record` on the default source (CPAL fallback).
//!   * `FileInput` – decoded by Symphonia and resampled to 16 kHz.

use crate::dsp;
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    DesktopMonitor,
    Microphone,
    FileInput,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::DesktopMonitor => "Desktop monitor",
            Self::Microphone => "Microphone",
            Self::FileInput => "File input",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::DesktopMonitor => "MONITOR",
            Self::Microphone => "MIC",
            Self::FileInput => "FILE",
        }
    }

    /// Toggle between the two live input sources (file input is not toggled).
    pub fn toggled_input(self) -> Self {
        match self {
            Self::Microphone | Self::FileInput => Self::DesktopMonitor,
            Self::DesktopMonitor => Self::Microphone,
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

/// Live capture engine. Owns exactly one capture thread at a time.
pub struct AudioEngine {
    ring: AudioRing,
    source: Option<Source>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    child: Arc<Mutex<Option<Child>>>,
    error: Arc<Mutex<Option<String>>>,
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            ring: AudioRing::new(RING_CAPACITY),
            source: None,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            child: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn ring(&self) -> &AudioRing {
        &self.ring
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut e| e.take())
    }

    pub fn snapshot_secs(&self, secs: f64) -> Vec<f32> {
        let n = (secs.max(0.0) * dsp::SAMPLE_RATE as f64) as usize;
        self.ring.snapshot(n)
    }

    /// Start (or seamlessly switch to) a live source.
    pub fn start(&mut self, source: Source) -> Result<()> {
        if source == Source::FileInput {
            bail!("file input must be loaded with load_file()");
        }
        self.stop_capture();
        self.ring.clear();
        *self.error.lock().unwrap() = None;

        let started = match source {
            Source::DesktopMonitor => self.start_pw_record(Some("@DEFAULT_MONITOR@"))?,
            Source::Microphone => self.start_pw_record(None)?,
            Source::FileInput => false,
        };

        if !started {
            self.start_cpal(source)?;
        }
        self.source = Some(source);
        Ok(())
    }

    /// Decode a local file, fill the ring, and switch to file mode.
    /// This is the `FileInput` live-source path (also useful for tests/tools).
    #[allow(dead_code)]
    pub fn load_file(&mut self, path: &Path) -> Result<f64> {
        self.stop_capture();
        let decoded = decode_audio_file(path)?;
        let samples = decoded.resampled_16k();
        self.ring.clear();
        self.ring.push(&samples);
        self.source = Some(Source::FileInput);
        Ok(decoded.duration_secs)
    }

    pub fn stop(&mut self) {
        self.stop_capture();
        self.source = None;
    }

    fn stop_capture(&mut self) {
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
        self.stop = Arc::new(AtomicBool::new(false));
    }

    fn start_pw_record(&mut self, target: Option<&str>) -> Result<bool> {
        let mut cmd = Command::new("pw-record");
        if let Some(target) = target {
            cmd.arg(format!("--target={target}"));
        }
        cmd.args([
            "--format=s16",
            "--rate=16000",
            "--channels=1",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => return Ok(false),
        };

        // Give pw-record a moment to fail on a bad target before committing.
        thread::sleep(Duration::from_millis(120));
        if let Ok(Some(_status)) = child.try_wait() {
            return Ok(false);
        }

        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill();
                return Ok(false);
            }
        };
        *self.child.lock().unwrap() = Some(child);

        let ring = self.ring.clone();
        let stop = self.stop.clone();
        let error = self.error.clone();
        let child_slot = self.child.clone();
        self.thread = Some(thread::spawn(move || {
            let mut reader = stdout;
            let mut buf = [0u8; 8192];
            let mut carry: Option<u8> = None;
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut bytes: Vec<u8> = Vec::with_capacity(n + 1);
                        if let Some(b) = carry.take() {
                            bytes.push(b);
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        let usable = bytes.len() & !1;
                        if usable < bytes.len() {
                            carry = Some(bytes[usable]);
                        }
                        let mut samples = Vec::with_capacity(usable / 2);
                        for pair in bytes[..usable].chunks_exact(2) {
                            let v = i16::from_le_bytes([pair[0], pair[1]]);
                            samples.push(v as f32 / 32768.0);
                        }
                        ring.push(&samples);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if !stop.load(Ordering::Relaxed) {
                if let Ok(mut slot) = error.lock() {
                    *slot = Some("PipeWire capture stopped unexpectedly".to_string());
                }
            }
            if let Ok(mut slot) = child_slot.lock() {
                if let Some(mut child) = slot.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }));
        Ok(true)
    }

    fn start_cpal(&mut self, source: Source) -> Result<()> {
        let stop = self.stop.clone();
        let ring = self.ring.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<()>>();
        let handle = thread::spawn(move || {
            match build_cpal_stream(source, ring) {
                Ok(stream) => {
                    let _ = tx.send(Ok(()));
                    while !stop.load(Ordering::Relaxed) {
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
            Ok(Ok(())) => {
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                // Slow device initialization; keep the thread and assume success.
                self.thread = Some(handle);
                Ok(())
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
        self.stop_capture();
    }
}

fn pick_device(source: Source, host: &cpal::Host) -> Option<Device> {
    if source == Source::DesktopMonitor {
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
    }
    host.default_input_device()
}

fn build_cpal_stream(source: Source, ring: AudioRing) -> Result<Stream> {
    let host = cpal::default_host();
    let device = pick_device(source, &host).ok_or_else(|| anyhow!("no input audio device"))?;
    let supported = device.default_input_config().context("input config")?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0;

    let stream = match sample_format {
        SampleFormat::F32 => make_stream::<f32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            |v| v,
        )?,
        SampleFormat::I16 => make_stream::<i16, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            |v| v as f32 / 32768.0,
        )?,
        SampleFormat::U16 => make_stream::<u16, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            |v| (v as f32 - 32768.0) / 32768.0,
        )?,
        SampleFormat::I32 => make_stream::<i32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
            |v| v as f32 / 2_147_483_648.0,
        )?,
        SampleFormat::U32 => make_stream::<u32, _>(
            &device,
            &config,
            channels,
            sample_rate,
            ring,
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
    let error_callback = |_err: cpal::StreamError| {};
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
