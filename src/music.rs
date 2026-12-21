use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::Rng;
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use serde::Serialize;

use crate::config::MusicConfig;

const AUDIO_EXTS: &[&str] = &["mp3", "flac", "wav", "m4a", "ogg", "aac", "opus"];
const VOL_STEPS: &[u8] = &[10, 25, 40, 60, 80, 100];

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
    pub fn start(cfg: &MusicConfig) -> Self {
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

        std::thread::Builder::new()
            .name("phone-hub-music".into())
            .spawn(move || {
                music_worker_loop(rx, worker_shared, init_folder, init_last);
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

/// Checks whether the Windows default output device changed; if so, rebuilds the output stream
/// on the new device and seamlessly resumes the current track from its previous playback position.
fn sync_default_output_device(
    audio_out: &mut Option<AudioOutput>,
    sink: &mut Option<Sink>,
    shared: &Arc<Mutex<SharedMusicState>>,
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
        s.set_volume(vol as f32 / 100.0);
        if let Ok(file) = File::open(path) {
            if let Ok(decoder) = Decoder::new(BufReader::new(file)) {
                s.append(decoder);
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
        }
    } else if let Some(s) = new_sink.as_ref() {
        s.set_volume(vol as f32 / 100.0);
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
) {
    let mut audio_out: Option<AudioOutput> = open_default_audio_output();
    let mut sink: Option<Sink> = audio_out
        .as_ref()
        .and_then(|out| Sink::try_new(&out.handle).ok());
    let mut last_device_check = Instant::now();

    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        scan_and_apply(&mut g, &init_folder, &init_last);
        if let Some(s) = sink.as_ref() {
            s.set_volume(g.volume as f32 / 100.0);
        }
    }

    let play_track = |idx: usize,
                      audio_out: &mut Option<AudioOutput>,
                      sink: &mut Option<Sink>,
                      shared: &Arc<Mutex<SharedMusicState>>| {
        // Ensure we always play on the current Windows default output device.
        sync_default_output_device(audio_out, sink, shared);

        let (path, lrc_path, vol) = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = g.tracks.get(idx) else { return };
            let lp = g.lrc_paths.get(idx).cloned();
            (PathBuf::from(&t.full_path), lp, g.volume)
        };

        let Ok(file) = File::open(&path) else { return };
        let Ok(decoder) = Decoder::new(BufReader::new(file)) else { return };
        let duration = decoder.total_duration().map(|d| d.as_secs_f64());

        if let Some(s) = sink.as_mut() {
            s.stop();
        }
        if let Some(out) = audio_out.as_ref() {
            if let Ok(new_sink) = Sink::try_new(&out.handle) {
                new_sink.set_volume(vol as f32 / 100.0);
                new_sink.append(decoder);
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
                        sync_default_output_device(&mut audio_out, &mut sink, &shared);
                        toggle_playback(&mut sink, &shared);
                    } else {
                        play_track(idx, &mut audio_out, &mut sink, &shared);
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
                        play_track(idx, &mut audio_out, &mut sink, &shared);
                    } else {
                        sync_default_output_device(&mut audio_out, &mut sink, &shared);
                        toggle_playback(&mut sink, &shared);
                    }
                }
                MusicCmd::Next => {
                    if let Some(next_idx) = pick_next_index(&shared, true) {
                        play_track(next_idx, &mut audio_out, &mut sink, &shared);
                    }
                }
                MusicCmd::Prev => {
                    if let Some(prev_idx) = pick_next_index(&shared, false) {
                        play_track(prev_idx, &mut audio_out, &mut sink, &shared);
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
                        s.set_volume(next as f32 / 100.0);
                    }
                }
                MusicCmd::SetVolume(vol) => {
                    let v = vol.min(100);
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.volume = v;
                    g.config_dirty = true;
                    if let Some(s) = sink.as_ref() {
                        s.set_volume(v as f32 / 100.0);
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
                        sync_default_output_device(&mut audio_out, &mut sink, &shared);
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
                    sync_default_output_device(&mut audio_out, &mut sink, &shared);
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
                        play_track(next_idx, &mut audio_out, &mut sink, &shared);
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
}
