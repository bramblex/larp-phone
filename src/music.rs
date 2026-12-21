use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rand::Rng;
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::source::SeekError;
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use serde::{Deserialize, Serialize};

use crate::config::MusicConfig;

const AUDIO_EXTS: &[&str] = &["mp3", "flac", "wav", "m4a", "ogg", "aac", "opus"];
const VOL_STEPS: &[u8] = &[10, 20, 35, 50, 75, 100];
/// Maximum linear output amplitude when user volume is at 100% (capped at 50% of raw full scale).
const MAX_OUTPUT_GAIN: f32 = 0.50;
/// Perceptual loudness normalization target RMS (~ -14 dBFS active level).
const TARGET_RMS: f32 = 0.20;
/// Silence gate floor (~ -38 dBFS) so quiet intros/pauses are neither measured nor boosted.
const NOISE_GATE_RMS: f32 = 0.012;
const MIN_TRACK_GAIN: f32 = 0.35;
const MAX_TRACK_GAIN: f32 = 2.80;
const PEAK_CEILING: f32 = 0.95;

/// Maps 0..=100 UI volume to linear rodio Sink gain, capped at 0.50 with a perceptual curve.
pub fn volume_percent_to_gain(vol: u8) -> f32 {
    if vol == 0 {
        return 0.0;
    }
    let t = (vol.min(100) as f32) / 100.0;
    t.powf(1.5) * MAX_OUTPUT_GAIN
}

/// Transparent soft-knee limiter: untouched below 0.85, smoothly saturates below 0.98.
#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.85;
    const HEADROOM: f32 = 0.13;
    let abs = x.abs();
    if abs <= KNEE {
        x
    } else {
        x.signum() * (KNEE + HEADROOM * ((abs - KNEE) / HEADROOM).tanh())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct LyricLine {
    pub time: f64,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct TrackInfo {
    pub id: usize,
    pub title: String,
    pub artist: String,
    pub full_path: String,
    pub has_lrc: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct MusicSnapshot {
    pub folder: String,
    pub mode: String,
    pub volume: u8,
    pub playing: bool,
    pub paused_by_plugin: Option<String>,
    pub track_count: usize,
    pub playing_idx: Option<usize>,
    pub focus_idx: usize,
    pub title: String,
    pub artist: String,
    pub elapsed_secs: f64,
    pub duration_secs: Option<f64>,
    pub lyrics: Vec<LyricLine>,
    pub current_lyric_idx: Option<usize>,
    pub tracks: Vec<TrackInfo>,
}

enum MusicCmd {
    LoadFolder { folder: String, last_track: String },
    PlayIndex(usize),
    Toggle,
    Next,
    Prev,
    CycleMode,
    StepVolume,
    SetVolume(u8),
    SetMode(String),
    MoveFocus(isize),
    AcquireAudioFocus(String),
    ReleaseAudioFocus(String),
}

struct SharedMusicState {
    folder: String,
    mode: String,
    volume: u8,
    tracks: Vec<TrackInfo>,
    lrc_paths: Vec<PathBuf>,
    playing_idx: Option<usize>,
    focus_idx: usize,
    is_playing: bool,
    paused_by_plugin: Option<String>,
    elapsed_base: Duration,
    play_started_at: Option<Instant>,
    duration_secs: Option<f64>,
    lyrics: Vec<LyricLine>,
    config_dirty: bool,
}

#[derive(Clone)]
pub struct MusicEngine {
    tx: std::sync::mpsc::Sender<MusicCmd>,
    shared: Arc<Mutex<SharedMusicState>>,
}

impl MusicEngine {
    pub fn start(cfg: &MusicConfig, cache_dir: Option<PathBuf>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<MusicCmd>();
        let shared = Arc::new(Mutex::new(SharedMusicState {
            folder: cfg.folder.clone(),
            mode: normalize_mode(&cfg.mode),
            volume: cfg.volume.min(100),
            tracks: Vec::new(),
            lrc_paths: Vec::new(),
            playing_idx: None,
            focus_idx: 0,
            is_playing: false,
            paused_by_plugin: None,
            elapsed_base: Duration::ZERO,
            play_started_at: None,
            duration_secs: None,
            lyrics: Vec::new(),
            config_dirty: false,
        }));

        let worker_shared = Arc::clone(&shared);
        let init_folder = cfg.folder.clone();
        let init_last = cfg.last_track.clone();
        let cache_file = cache_dir.map(|d| d.join("music-loudness.json"));

        std::thread::Builder::new()
            .name("phone-hub-music".into())
            .spawn(move || {
                music_worker_loop(rx, worker_shared, init_folder, init_last, cache_file);
            })
            .expect("spawn music worker");

        Self { tx, shared }
    }

    pub fn reload_config(&self, cfg: &MusicConfig) {
        let _ = self.tx.send(MusicCmd::SetMode(cfg.mode.clone()));
        let _ = self.tx.send(MusicCmd::SetVolume(cfg.volume));
        let _ = self.tx.send(MusicCmd::LoadFolder {
            folder: cfg.folder.clone(),
            last_track: cfg.last_track.clone(),
        });
    }

    pub fn rescan(&self) {
        let (folder, last) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let last = g
                .playing_idx
                .and_then(|i| g.tracks.get(i))
                .map(|t| t.full_path.clone())
                .unwrap_or_default();
            (g.folder.clone(), last)
        };
        let _ = self.tx.send(MusicCmd::LoadFolder { folder, last_track: last });
    }

    pub fn toggle(&self) {
        let _ = self.tx.send(MusicCmd::Toggle);
    }

    pub fn play_focused(&self) {
        let idx = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.focus_idx
        };
        let _ = self.tx.send(MusicCmd::PlayIndex(idx));
    }

    pub fn play_index(&self, idx: usize) {
        let _ = self.tx.send(MusicCmd::PlayIndex(idx));
    }

    pub fn next(&self) {
        let _ = self.tx.send(MusicCmd::Next);
    }

    pub fn prev(&self) {
        let _ = self.tx.send(MusicCmd::Prev);
    }

    pub fn move_focus(&self, delta: isize) {
        let _ = self.tx.send(MusicCmd::MoveFocus(delta));
    }

    pub fn cycle_mode(&self) {
        let _ = self.tx.send(MusicCmd::CycleMode);
    }

    pub fn step_volume(&self) {
        let _ = self.tx.send(MusicCmd::StepVolume);
    }

    pub fn set_volume(&self, vol: u8) {
        let _ = self.tx.send(MusicCmd::SetVolume(vol));
    }

    pub fn acquire_audio_focus(&self, app_id: &str) {
        let _ = self.tx.send(MusicCmd::AcquireAudioFocus(app_id.to_string()));
    }

    pub fn release_audio_focus(&self, app_id: &str) {
        let _ = self.tx.send(MusicCmd::ReleaseAudioFocus(app_id.to_string()));
    }

    pub fn take_persistable_config(&self) -> Option<MusicConfig> {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !g.config_dirty {
            return None;
        }
        g.config_dirty = false;
        let last_track = g
            .playing_idx
            .and_then(|i| g.tracks.get(i))
            .map(|t| t.full_path.clone())
            .unwrap_or_default();
        Some(MusicConfig {
            folder: g.folder.clone(),
            mode: g.mode.clone(),
            volume: g.volume,
            last_track,
        })
    }

    pub fn snapshot(&self) -> MusicSnapshot {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = if g.is_playing {
            let live = g
                .play_started_at
                .map(|t| t.elapsed())
                .unwrap_or(Duration::ZERO);
            (g.elapsed_base + live).as_secs_f64()
        } else {
            g.elapsed_base.as_secs_f64()
        };
        let current_lyric_idx = if g.lyrics.is_empty() {
            None
        } else {
            let mut found = None;
            for (i, line) in g.lyrics.iter().enumerate() {
                if line.time <= elapsed + 0.15 {
                    found = Some(i);
                } else {
                    break;
                }
            }
            found
        };
        let (title, artist) = g
            .playing_idx
            .and_then(|i| g.tracks.get(i))
            .or_else(|| g.tracks.get(g.focus_idx))
            .map(|t| (t.title.clone(), t.artist.clone()))
            .unwrap_or_else(|| ("未选择曲目".to_string(), "本地音乐".to_string()));

        MusicSnapshot {
            folder: g.folder.clone(),
            mode: g.mode.clone(),
            volume: g.volume,
            playing: g.is_playing,
            paused_by_plugin: g.paused_by_plugin.clone(),
            track_count: g.tracks.len(),
            playing_idx: g.playing_idx,
            focus_idx: g.focus_idx,
            title,
            artist,
            elapsed_secs: elapsed,
            duration_secs: g.duration_secs,
            lyrics: g.lyrics.clone(),
            current_lyric_idx,
            tracks: g.tracks.clone(),
        }
    }
}

fn normalize_mode(m: &str) -> String {
    match m {
        "list" | "single" | "shuffle" => m.to_string(),
        _ => "shuffle".to_string(),
    }
}

const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
struct OutputDeviceKey {
    name: String,
    sample_rate: u32,
    channels: u16,
}

struct AudioOutput {
    _stream: OutputStream,
    handle: OutputStreamHandle,
    key: Option<OutputDeviceKey>,
}

fn probe_default_output_key() -> Option<OutputDeviceKey> {
    let host = rodio::cpal::default_host();
    let dev = host.default_output_device()?;
    let name = dev.name().ok()?;
    let (sample_rate, channels) = dev
        .default_output_config()
        .map(|c| (c.sample_rate().0, c.channels()))
        .unwrap_or((0, 0));
    Some(OutputDeviceKey {
        name,
        sample_rate,
        channels,
    })
}

fn open_stream_on_device(dev: &rodio::Device) -> Result<(OutputStream, OutputStreamHandle), rodio::StreamError> {
    match OutputStream::try_from_device(dev) {
        Ok(pair) => Ok(pair),
        Err(first_err) => {
            if let Ok(ranges) = dev.supported_output_configs() {
                let mut candidates: Vec<rodio::SupportedStreamConfig> = Vec::new();
                for r in ranges {
                    let rate = if r.min_sample_rate().0 <= 48_000 && r.max_sample_rate().0 >= 48_000 {
                        rodio::cpal::SampleRate(48_000)
                    } else if r.min_sample_rate().0 <= 44_100 && r.max_sample_rate().0 >= 44_100 {
                        rodio::cpal::SampleRate(44_100)
                    } else {
                        r.max_sample_rate()
                    };
                    candidates.push(r.with_sample_rate(rate));
                }
                // Prefer stereo F32/I16 configs on the same default device before giving up.
                candidates.sort_by_key(|c| {
                    let ch_rank = if c.channels() == 2 { 0 } else { 1 };
                    let fmt_rank = match c.sample_format() {
                        rodio::cpal::SampleFormat::F32 => 0,
                        rodio::cpal::SampleFormat::I16 => 1,
                        _ => 2,
                    };
                    (ch_rank, fmt_rank)
                });
                for cfg in candidates {
                    if let Ok(pair) = OutputStream::try_from_device_config(dev, cfg) {
                        return Ok(pair);
                    }
                }
            }
            Err(first_err)
        }
    }
}

fn open_default_audio_output() -> Option<AudioOutput> {
    let host = rodio::cpal::default_host();
    if let Some(dev) = host.default_output_device() {
        let name = dev.name().unwrap_or_else(|_| "unknown".to_string());
        let (sample_rate, channels) = dev
            .default_output_config()
            .map(|c| (c.sample_rate().0, c.channels()))
            .unwrap_or((0, 0));
        let key = OutputDeviceKey {
            name: name.clone(),
            sample_rate,
            channels,
        };
        match open_stream_on_device(&dev) {
            Ok((stream, handle)) => {
                tracing::info!(
                    "Music audio output bound to system default: '{}' ({} Hz, {} ch)",
                    name,
                    sample_rate,
                    channels
                );
                return Some(AudioOutput {
                    _stream: stream,
                    handle,
                    key: Some(key),
                });
            }
            Err(err) => {
                tracing::warn!(
                    "Failed to open system default audio device '{}' ({} Hz, {} ch): {}",
                    name,
                    sample_rate,
                    channels,
                    err
                );
            }
        }
    }

    match OutputStream::try_default() {
        Ok((stream, handle)) => {
            tracing::warn!("Falling back to rodio::OutputStream::try_default()");
            Some(AudioOutput {
                _stream: stream,
                handle,
                key: None,
            })
        }
        Err(err) => {
            tracing::warn!("No available audio output device: {}", err);
            None
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedLoudnessEntry {
    file_size: u64,
    mtime_secs: u64,
    gain: f32,
}

struct LoudnessManager {
    cache: Arc<Mutex<HashMap<String, CachedLoudnessEntry>>>,
    cache_file: Option<PathBuf>,
    analyze_tx: std::sync::mpsc::Sender<(PathBuf, Arc<AtomicU32>)>,
}

impl LoudnessManager {
    fn new(cache_file: Option<PathBuf>) -> Self {
        let loaded = cache_file
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<HashMap<String, CachedLoudnessEntry>>(&raw).ok())
            .unwrap_or_default();
        let cache = Arc::new(Mutex::new(loaded));
        let (analyze_tx, analyze_rx) = std::sync::mpsc::channel::<(PathBuf, Arc<AtomicU32>)>();

        let worker_cache = Arc::clone(&cache);
        let worker_file = cache_file.clone();
        let _ = std::thread::Builder::new()
            .name("phone-hub-loudness".into())
            .spawn(move || {
                while let Ok(mut job) = analyze_rx.recv() {
                    // Coalesce queued track switches so we only analyze the latest active track.
                    while let Ok(newer) = analyze_rx.try_recv() {
                        job = newer;
                    }
                    let (path, target_bits) = job;
                    if let Some(gain) = analyze_track_gain_from_file(&path) {
                        target_bits.store(gain.to_bits(), Ordering::Relaxed);
                        if let Some((key, file_size, mtime_secs)) = file_signature(&path) {
                            let snapshot = {
                                let mut map = worker_cache.lock().unwrap_or_else(|e| e.into_inner());
                                map.insert(
                                    key,
                                    CachedLoudnessEntry {
                                        file_size,
                                        mtime_secs,
                                        gain,
                                    },
                                );
                                worker_file.as_ref().map(|_| map.clone())
                            };
                            if let (Some(cf), Some(snap)) = (worker_file.as_ref(), snapshot) {
                                if let Ok(json) = serde_json::to_string(&snap) {
                                    let _ = fs::write(cf, json);
                                }
                            }
                        }
                        tracing::debug!("Loudness analyzed {:?} -> gain {:.3}", path.file_name(), gain);
                    }
                }
            });

        Self {
            cache,
            cache_file,
            analyze_tx,
        }
    }

    fn lookup_or_schedule(&self, path: &Path) -> (Option<f32>, Arc<AtomicU32>) {
        if let Some((key, file_size, mtime_secs)) = file_signature(path) {
            let map = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ent) = map.get(&key) {
                if ent.file_size == file_size && ent.mtime_secs == mtime_secs && ent.gain.is_finite() && ent.gain > 0.0 {
                    let gain = ent.gain.clamp(MIN_TRACK_GAIN, MAX_TRACK_GAIN);
                    return (Some(gain), Arc::new(AtomicU32::new(gain.to_bits())));
                }
            }
        }
        let target_bits = Arc::new(AtomicU32::new(0));
        let _ = self.analyze_tx.send((path.to_path_buf(), Arc::clone(&target_bits)));
        let _ = &self.cache_file;
        (None, target_bits)
    }
}

fn file_signature(path: &Path) -> Option<(String, u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((path.to_string_lossy().to_lowercase(), meta.len(), mtime_secs))
}

/// Computes two-stage gated integrated RMS (simplified EBU R128 / ReplayGain) and peak ceiling gain.
fn compute_track_gain_from_samples<I: Iterator<Item = f32>>(
    samples: I,
    sample_rate: u32,
    channels: u16,
) -> Option<f32> {
    let block_len = ((sample_rate.max(8_000) as usize) * (channels.max(1) as usize) * 4) / 10;
    let block_len = block_len.max(1024);

    let mut block_ms: Vec<f32> = Vec::new();
    let mut sum_sq: f64 = 0.0;
    let mut count: usize = 0;
    let mut peak: f32 = 0.0;

    for s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
        count += 1;
        if count >= block_len {
            let ms = (sum_sq / count as f64) as f32;
            if ms >= NOISE_GATE_RMS * NOISE_GATE_RMS {
                block_ms.push(ms);
            }
            sum_sq = 0.0;
            count = 0;
        }
    }
    if count > 0 {
        let ms = (sum_sq / count as f64) as f32;
        if ms >= NOISE_GATE_RMS * NOISE_GATE_RMS {
            block_ms.push(ms);
        }
    }
    if block_ms.is_empty() || peak < NOISE_GATE_RMS {
        return None;
    }

    // Stage 1 average across non-silent blocks, then Stage 2 relative gate (-10 dB = 0.1x power).
    let mean_all: f64 = block_ms.iter().map(|&v| v as f64).sum::<f64>() / block_ms.len() as f64;
    let rel_floor = (mean_all * 0.1) as f32;
    let mut gated_sum: f64 = 0.0;
    let mut gated_cnt: usize = 0;
    for &ms in &block_ms {
        if ms >= rel_floor {
            gated_sum += ms as f64;
            gated_cnt += 1;
        }
    }
    let integrated_ms = if gated_cnt > 0 {
        gated_sum / gated_cnt as f64
    } else {
        mean_all
    };
    let integrated_rms = integrated_ms.sqrt() as f32;
    if integrated_rms <= 1e-5 {
        return None;
    }

    let mut gain = (TARGET_RMS / integrated_rms).clamp(MIN_TRACK_GAIN, MAX_TRACK_GAIN);
    let peak_cap = PEAK_CEILING / peak.max(0.01);
    if gain > peak_cap {
        gain = peak_cap.max(MIN_TRACK_GAIN);
    }
    Some(gain)
}

fn analyze_track_gain_from_file(path: &Path) -> Option<f32> {
    let file = File::open(path).ok()?;
    let decoder = Decoder::new(BufReader::new(file)).ok()?;
    let sr = decoder.sample_rate();
    let ch = decoder.channels();
    compute_track_gain_from_samples(decoder.convert_samples::<f32>(), sr, ch)
}

/// Real-time loudness normalizer + soft limiter.
/// - When an exact whole-track ReplayGain value is available (cached or delivered asynchronously
///   via `target_static_gain`), smoothly locks to that constant gain so natural track dynamics stay intact.
/// - Before analysis arrives (first-ever play of an uncached track, ~20–80ms), applies gentle
///   real-time RMS leveling (fast attenuate on loud tracks, slow release on quiet tracks, gated above silence).
struct AdaptiveLoudnessSource<S> {
    inner: S,
    channels: u16,
    sample_rate: u32,
    current_gain: f32,
    target_static_gain: Arc<AtomicU32>,
    env_ms: f32,
    env_alpha: f32,
    attack_alpha: f32,
    release_alpha: f32,
    lock_alpha: f32,
}

impl<S: Source<Item = f32>> AdaptiveLoudnessSource<S> {
    fn new(inner: S, initial_static_gain: Option<f32>, target_static_gain: Arc<AtomicU32>) -> Self {
        let channels = inner.channels().max(1);
        let sample_rate = inner.sample_rate().max(8_000);
        let samples_per_sec = (sample_rate as f32) * (channels as f32);
        let tau = |secs: f32| 1.0 - (-1.0 / (samples_per_sec * secs)).exp();
        Self {
            inner,
            channels,
            sample_rate,
            current_gain: initial_static_gain.unwrap_or(1.0),
            target_static_gain,
            env_ms: TARGET_RMS * TARGET_RMS,
            env_alpha: tau(0.30),
            attack_alpha: tau(0.35),
            release_alpha: tau(2.20),
            lock_alpha: tau(1.00),
        }
    }
}

impl<S: Source<Item = f32>> Iterator for AdaptiveLoudnessSource<S> {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        let raw = self.inner.next()?;
        let static_bits = self.target_static_gain.load(Ordering::Relaxed);
        if static_bits != 0 {
            let target = f32::from_bits(static_bits).clamp(MIN_TRACK_GAIN, MAX_TRACK_GAIN);
            self.current_gain += self.lock_alpha * (target - self.current_gain);
        } else {
            // Fast fallback leveling before background track analysis completes.
            self.env_ms += self.env_alpha * (raw * raw - self.env_ms);
            let rms = self.env_ms.sqrt();
            if rms > NOISE_GATE_RMS {
                let desired = (TARGET_RMS / rms).clamp(MIN_TRACK_GAIN, 2.2);
                let alpha = if desired < self.current_gain {
                    self.attack_alpha
                } else {
                    self.release_alpha
                };
                self.current_gain += alpha * (desired - self.current_gain);
            }
        }
        Some(soft_limit(raw * self.current_gain))
    }
}

impl<S: Source<Item = f32>> Source for AdaptiveLoudnessSource<S> {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }

    #[inline]
    fn channels(&self) -> u16 {
        self.channels
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

fn open_normalized_track(
    path: &Path,
    loudness: &LoudnessManager,
) -> Option<(AdaptiveLoudnessSource<rodio::source::SamplesConverter<Decoder<BufReader<File>>, f32>>, Option<f64>)> {
    let file = File::open(path).ok()?;
    let decoder = Decoder::new(BufReader::new(file)).ok()?;
    let duration = decoder.total_duration().map(|d| d.as_secs_f64());
    let (cached_gain, target_bits) = loudness.lookup_or_schedule(path);
    let src = AdaptiveLoudnessSource::new(decoder.convert_samples::<f32>(), cached_gain, target_bits);
    Some((src, duration))
}

/// Checks whether the Windows default output device changed; if so, rebuilds the output stream
/// on the new device and seamlessly resumes the current track from its previous playback position.
fn sync_default_output_device(
    audio_out: &mut Option<AudioOutput>,
    sink: &mut Option<Sink>,
    shared: &Arc<Mutex<SharedMusicState>>,
    loudness: &LoudnessManager,
) {
    let latest_key = probe_default_output_key();
    let current_key = audio_out.as_ref().and_then(|o| o.key.clone());
    if audio_out.is_some() && latest_key.is_some() && latest_key == current_key {
        return;
    }
    if audio_out.is_none() && latest_key.is_none() {
        return;
    }

    // Snapshot playback state before dropping old stream
    let (track_path, vol, was_playing, resume_pos) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let path = g
            .playing_idx
            .and_then(|i| g.tracks.get(i))
            .map(|t| PathBuf::from(&t.full_path));
        let pos = if g.is_playing {
            g.elapsed_base + g.play_started_at.map(|t| t.elapsed()).unwrap_or(Duration::ZERO)
        } else {
            g.elapsed_base
        };
        (path, g.volume, g.is_playing, pos)
    };

    if let Some(old_sink) = sink.take() {
        old_sink.stop();
    }
    *audio_out = None;

    let Some(new_out) = open_default_audio_output() else {
        return;
    };

    let new_sink = Sink::try_new(&new_out.handle).ok();
    let mut seek_ok = true;
    if let (Some(s), Some(path)) = (new_sink.as_ref(), track_path.as_ref()) {
        s.set_volume(volume_percent_to_gain(vol));
        if let Some((src, _)) = open_normalized_track(path, loudness) {
            s.append(src);
            if resume_pos > Duration::from_millis(200) {
                if let Err(err) = s.try_seek(resume_pos) {
                    tracing::debug!("Audio route switch seek skipped ({:?}): {:?}", resume_pos, err);
                    seek_ok = false;
                }
            }
            if was_playing {
                s.play();
            } else {
                s.pause();
            }
        }
    } else if let Some(s) = new_sink.as_ref() {
        s.set_volume(volume_percent_to_gain(vol));
    }

    *audio_out = Some(new_out);
    *sink = new_sink;

    if track_path.is_some() {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.elapsed_base = if seek_ok { resume_pos } else { Duration::ZERO };
        g.play_started_at = if was_playing { Some(Instant::now()) } else { None };
    }
}

fn music_worker_loop(
    rx: std::sync::mpsc::Receiver<MusicCmd>,
    shared: Arc<Mutex<SharedMusicState>>,
    init_folder: String,
    init_last: String,
    cache_file: Option<PathBuf>,
) {
    let loudness = LoudnessManager::new(cache_file);
    let mut audio_out: Option<AudioOutput> = open_default_audio_output();
    let mut sink: Option<Sink> = audio_out
        .as_ref()
        .and_then(|out| Sink::try_new(&out.handle).ok());
    let mut last_device_check = Instant::now();

    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        scan_and_apply(&mut g, &init_folder, &init_last);
        if let Some(s) = sink.as_ref() {
            s.set_volume(volume_percent_to_gain(g.volume));
        }
    }

    let play_track = |idx: usize,
                      audio_out: &mut Option<AudioOutput>,
                      sink: &mut Option<Sink>,
                      shared: &Arc<Mutex<SharedMusicState>>,
                      loudness: &LoudnessManager| {
        // Ensure we always play on the current Windows default output device.
        sync_default_output_device(audio_out, sink, shared, loudness);

        let (path, lrc_path, vol) = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = g.tracks.get(idx) else { return };
            let lp = g.lrc_paths.get(idx).cloned();
            (PathBuf::from(&t.full_path), lp, g.volume)
        };

        let Some((src, duration)) = open_normalized_track(&path, loudness) else { return };

        if let Some(s) = sink.as_mut() {
            s.stop();
        }
        if let Some(out) = audio_out.as_ref() {
            if let Ok(new_sink) = Sink::try_new(&out.handle) {
                new_sink.set_volume(volume_percent_to_gain(vol));
                new_sink.append(src);
                new_sink.play();
                *sink = Some(new_sink);
            }
        }

        let lyrics = lrc_path
            .filter(|p| p.exists())
            .map(|p| load_lrc_file(&p))
            .unwrap_or_default();

        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.playing_idx = Some(idx);
        g.focus_idx = idx;
        g.is_playing = true;
        g.paused_by_plugin = None;
        g.elapsed_base = Duration::ZERO;
        g.play_started_at = Some(Instant::now());
        g.duration_secs = duration;
        g.lyrics = lyrics;
        g.config_dirty = true;
    };

    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(cmd) => match cmd {
                MusicCmd::LoadFolder { folder, last_track } => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    scan_and_apply(&mut g, &folder, &last_track);
                }
                MusicCmd::PlayIndex(idx) => {
                    let same_playing = {
                        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.playing_idx == Some(idx)
                    };
                    if same_playing {
                        sync_default_output_device(&mut audio_out, &mut sink, &shared, &loudness);
                        toggle_playback(&mut sink, &shared);
                    } else {
                        play_track(idx, &mut audio_out, &mut sink, &shared, &loudness);
                    }
                }
                MusicCmd::Toggle => {
                    let need_start = {
                        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        if g.playing_idx.is_none() && !g.tracks.is_empty() {
                            Some(g.focus_idx.min(g.tracks.len() - 1))
                        } else {
                            None
                        }
                    };
                    if let Some(idx) = need_start {
                        play_track(idx, &mut audio_out, &mut sink, &shared, &loudness);
                    } else {
                        sync_default_output_device(&mut audio_out, &mut sink, &shared, &loudness);
                        toggle_playback(&mut sink, &shared);
                    }
                }
                MusicCmd::Next => {
                    if let Some(next_idx) = pick_next_index(&shared, true) {
                        play_track(next_idx, &mut audio_out, &mut sink, &shared, &loudness);
                    }
                }
                MusicCmd::Prev => {
                    if let Some(prev_idx) = pick_next_index(&shared, false) {
                        play_track(prev_idx, &mut audio_out, &mut sink, &shared, &loudness);
                    }
                }
                MusicCmd::MoveFocus(delta) => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if !g.tracks.is_empty() {
                        let n = g.tracks.len() as isize;
                        g.focus_idx = (g.focus_idx as isize + delta).rem_euclid(n) as usize;
                    }
                }
                MusicCmd::CycleMode => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.mode = match g.mode.as_str() {
                        "shuffle" => "list".into(),
                        "list" => "single".into(),
                        _ => "shuffle".into(),
                    };
                    g.config_dirty = true;
                }
                MusicCmd::StepVolume => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    let next = VOL_STEPS
                        .iter()
                        .copied()
                        .find(|&v| v > g.volume)
                        .unwrap_or(VOL_STEPS[0]);
                    g.volume = next;
                    g.config_dirty = true;
                    if let Some(s) = sink.as_ref() {
                        s.set_volume(volume_percent_to_gain(next));
                    }
                }
                MusicCmd::SetVolume(vol) => {
                    let v = vol.min(100);
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.volume = v;
                    g.config_dirty = true;
                    if let Some(s) = sink.as_ref() {
                        s.set_volume(volume_percent_to_gain(v));
                    }
                }
                MusicCmd::SetMode(mode) => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.mode = normalize_mode(&mode);
                }
                MusicCmd::AcquireAudioFocus(app_id) => {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.is_playing {
                        if let Some(started) = g.play_started_at.take() {
                            g.elapsed_base += started.elapsed();
                        }
                        g.is_playing = false;
                        g.paused_by_plugin = Some(app_id);
                        if let Some(s) = sink.as_ref() {
                            s.pause();
                        }
                    }
                }
                MusicCmd::ReleaseAudioFocus(app_id) => {
                    let should_resume = {
                        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.paused_by_plugin.as_deref() == Some(app_id.as_str())
                    };
                    if should_resume {
                        sync_default_output_device(&mut audio_out, &mut sink, &shared, &loudness);
                        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        if g.paused_by_plugin.as_deref() == Some(app_id.as_str()) {
                            g.paused_by_plugin = None;
                            if let Some(s) = sink.as_ref() {
                                if !s.empty() {
                                    s.play();
                                    g.is_playing = true;
                                    g.play_started_at = Some(Instant::now());
                                }
                            }
                        }
                    }
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if last_device_check.elapsed() >= DEVICE_POLL_INTERVAL {
                    last_device_check = Instant::now();
                    sync_default_output_device(&mut audio_out, &mut sink, &shared, &loudness);
                }
                // Auto-advance when current track finishes naturally
                let finished = {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.is_playing
                        && g.playing_idx.is_some()
                        && sink.as_ref().is_some_and(|s| s.empty())
                };
                if finished {
                    if let Some(next_idx) = pick_auto_next_index(&shared) {
                        play_track(next_idx, &mut audio_out, &mut sink, &shared, &loudness);
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn toggle_playback(sink: &mut Option<Sink>, shared: &Arc<Mutex<SharedMusicState>>) {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = sink.as_ref() else { return };
    if s.empty() {
        return;
    }
    if g.is_playing {
        s.pause();
        if let Some(started) = g.play_started_at.take() {
            g.elapsed_base += started.elapsed();
        }
        g.is_playing = false;
        g.paused_by_plugin = None;
    } else {
        s.play();
        g.is_playing = true;
        g.paused_by_plugin = None;
        g.play_started_at = Some(Instant::now());
    }
}

fn pick_next_index(shared: &Arc<Mutex<SharedMusicState>>, forward: bool) -> Option<usize> {
    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
    let n = g.tracks.len();
    if n == 0 {
        return None;
    }
    let cur = g.playing_idx.unwrap_or(g.focus_idx);
    if g.mode == "shuffle" && n > 1 {
        let mut rng = rand::rng();
        let mut next = rng.random_range(0..n);
        if next == cur {
            next = (cur + 1) % n;
        }
        Some(next)
    } else if forward {
        Some((cur + 1) % n)
    } else {
        Some((cur + n - 1) % n)
    }
}

fn pick_auto_next_index(shared: &Arc<Mutex<SharedMusicState>>) -> Option<usize> {
    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
    let n = g.tracks.len();
    if n == 0 {
        return None;
    }
    let cur = g.playing_idx.unwrap_or(0);
    if g.mode == "single" {
        return Some(cur);
    }
    drop(g);
    pick_next_index(shared, true)
}

fn scan_and_apply(g: &mut SharedMusicState, folder: &str, last_track: &str) {
    let mut list: Vec<(TrackInfo, PathBuf)> = Vec::new();
    let root = Path::new(folder);
    if !folder.is_empty() && root.exists() {
        walk_audio(root, 0, &mut list);
    }
    list.sort_by(|a, b| a.0.full_path.to_lowercase().cmp(&b.0.full_path.to_lowercase()));
    let mut tracks = Vec::with_capacity(list.len());
    let mut lrc_paths = Vec::with_capacity(list.len());
    for (idx, (mut info, lrc)) in list.into_iter().enumerate() {
        info.id = idx;
        tracks.push(info);
        lrc_paths.push(lrc);
    }

    let mut focus = 0usize;
    if !last_track.is_empty() {
        let target = last_track.to_lowercase();
        if let Some(pos) = tracks.iter().position(|t| t.full_path.to_lowercase() == target) {
            focus = pos;
        }
    }

    g.folder = folder.to_string();
    g.tracks = tracks;
    g.lrc_paths = lrc_paths;
    if g.playing_idx.is_none() {
        g.focus_idx = focus;
    } else if let Some(pi) = g.playing_idx {
        if pi >= g.tracks.len() {
            g.playing_idx = None;
            g.focus_idx = 0;
        }
    }
}

fn walk_audio(dir: &Path, depth: usize, out: &mut Vec<(TrackInfo, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for ent in entries.flatten() {
        let path = ent.path();
        if path.is_dir() {
            walk_audio(&path, depth + 1, out);
        } else if path.is_file() {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !AUDIO_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown")
                .to_string();
            let (title, artist) = parse_track_name(&file_name);
            let lrc_path = path.with_extension("lrc");
            let has_lrc = lrc_path.exists();
            out.push((
                TrackInfo {
                    id: 0,
                    title,
                    artist,
                    full_path: path.to_string_lossy().to_string(),
                    has_lrc,
                },
                lrc_path,
            ));
        }
    }
}

fn parse_track_name(file_name: &str) -> (String, String) {
    let base = match file_name.rfind('.') {
        Some(pos) => file_name[..pos].trim(),
        None => file_name.trim(),
    };
    if let Some(idx) = base.find(" - ") {
        let t = base[..idx].trim();
        let a = base[idx + 3..].trim();
        return (
            if t.is_empty() { base.to_string() } else { t.to_string() },
            if a.is_empty() { "本地音乐".to_string() } else { a.to_string() },
        );
    }
    (
        if base.is_empty() { "未知曲目".to_string() } else { base.to_string() },
        "本地音乐".to_string(),
    )
}

fn load_lrc_file(path: &Path) -> Vec<LyricLine> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    let text = match String::from_utf8(bytes.clone()) {
        Ok(s) => s,
        Err(_) => {
            let (cow, _, _) = encoding_rs::GBK.decode(&bytes);
            cow.into_owned()
        }
    };
    parse_lrc(&text)
}

pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            if let Some(sec) = parse_lrc_timestamp(tag) {
                times.push(sec);
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        let lyric = rest.trim();
        if lyric.is_empty() || times.is_empty() {
            continue;
        }
        for t in times {
            lines.push(LyricLine {
                time: t,
                text: lyric.to_string(),
            });
        }
    }
    lines.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    lines
}

fn parse_lrc_timestamp(tag: &str) -> Option<f64> {
    let (m_str, s_str) = tag.split_once(':')?;
    let min: f64 = m_str.parse().ok()?;
    let sec: f64 = s_str.parse().ok()?;
    Some(min * 60.0 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lrc_timestamps() {
        let raw = "[00:12.50][01:02.00] Hello World\n[00:05.10] First Line\n[ti:Title]\n";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "First Line");
        assert!((lines[0].time - 5.10).abs() < 0.01);
        assert!((lines[2].time - 62.00).abs() < 0.01);
    }

    #[test]
    fn default_output_probe_matches_opened_device() {
        if let Some(expected) = probe_default_output_key() {
            let opened = open_default_audio_output().expect("should open system default audio device");
            assert_eq!(
                opened.key.as_ref().map(|k| k.name.as_str()),
                Some(expected.name.as_str()),
                "opened device must stay on system default instead of silently falling back"
            );
        }
    }

    #[test]
    fn volume_curve_caps_at_half_scale_and_is_monotonic() {
        assert_eq!(volume_percent_to_gain(0), 0.0);
        assert!((volume_percent_to_gain(100) - 0.50).abs() < 1e-6);
        assert!((volume_percent_to_gain(255) - 0.50).abs() < 1e-6);
        let mut prev = 0.0;
        for v in 1..=100 {
            let g = volume_percent_to_gain(v);
            assert!(g > prev && g <= 0.50);
            prev = g;
        }
    }

    #[test]
    fn loudness_normalization_balances_quiet_and_loud_tracks() {
        let make_sine = |amp: f32| {
            (0..96_000).map(move |i| amp * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin())
        };
        let quiet_gain = compute_track_gain_from_samples(make_sine(0.12), 48_000, 2).unwrap();
        let loud_gain = compute_track_gain_from_samples(make_sine(0.85), 48_000, 2).unwrap();
        assert!(quiet_gain > 1.5, "quiet track should be boosted, got {quiet_gain}");
        assert!(loud_gain < 0.5, "loud track should be attenuated, got {loud_gain}");
        let quiet_out_rms = (0.12 / std::f32::consts::SQRT_2) * quiet_gain;
        let loud_out_rms = (0.85 / std::f32::consts::SQRT_2) * loud_gain;
        assert!(
            (quiet_out_rms - loud_out_rms).abs() < 0.02,
            "normalized RMS should match: quiet={quiet_out_rms}, loud={loud_out_rms}"
        );
    }

    #[test]
    fn soft_limiter_preserves_normal_range_and_prevents_clipping() {
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(-0.84), -0.84);
        assert!(soft_limit(3.0) < 0.99 && soft_limit(3.0) > 0.95);
        assert!(soft_limit(-5.0) > -0.99 && soft_limit(-5.0) < -0.95);
    }

    struct VecSource {
        samples: std::vec::IntoIter<f32>,
    }
    impl Iterator for VecSource {
        type Item = f32;
        fn next(&mut self) -> Option<f32> {
            self.samples.next()
        }
    }
    impl Source for VecSource {
        fn current_frame_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> u16 {
            2
        }
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn adaptive_source_converges_to_injected_static_gain() {
        let target = Arc::new(AtomicU32::new(0.5_f32.to_bits()));
        let raw = vec![0.4_f32; 48_000 * 2 * 4]; // 4 seconds stereo
        let src = AdaptiveLoudnessSource::new(VecSource { samples: raw.into_iter() }, None, target);
        let last = src.last().unwrap();
        assert!((last - 0.2).abs() < 0.01, "expected smooth convergence to 0.4 * 0.5 = 0.2, got {last}");
    }
}
