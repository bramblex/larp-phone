use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use larp_phone_protocol::shm::{ShmHeartbeat, ShmWriter};
use larp_phone_protocol::{
    DEFAULT_HEIGHT, DEFAULT_WIDTH, FLAG_HIJACK_INPUT, FLAG_HUB_READY, LPF1_FLAG_FLIP_Y,
    LPF1_FORMAT_RGBA8, LPF1_HEADER_SIZE, LPH1_HEADER_SIZE, Lpf1FrameHeader, Lph1Handshake,
    convert_rgba_to_bgra_in_place, flip_y_in_place,
};
use larp_webview::capture::composite_overlay_bgra;
use tokio::io::AsyncReadExt;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{Mutex as AsyncMutex, watch};

const PIPE_IN_BUFFER_BYTES: u32 = 4 * 1024 * 1024;
const BLUR_GRACE_WINDOW: Duration = Duration::from_millis(500);
const DISCARD_BUCKET_BYTES: usize = 64 * 1024;
const ACTIVE_FRAME_READ_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
struct FrameGateState {
    generation: u64,
    active_app_id: Option<String>,
    overlay_active: bool,
    deactivated_at: HashMap<String, Instant>,
    shutdown: bool,
}

impl Default for FrameGateState {
    fn default() -> Self {
        Self {
            generation: 0,
            active_app_id: None,
            overlay_active: false,
            deactivated_at: HashMap::new(),
            shutdown: false,
        }
    }
}

#[derive(Default)]
struct OverlayState {
    clean_base_bgra: Option<Vec<u8>>,
    overlay_bgra: Option<Vec<u8>>,
}

/// Shared coordinator between `run_phone_loop` (sync thread) and `FramePipeServer` (Tokio runtime).
pub struct FramePipeCoordinator {
    pipe_name: String,
    stream_fb: Arc<AsyncMutex<ShmWriter>>,
    heartbeat: ShmHeartbeat,
    start_instant: Instant,
    gate_tx: watch::Sender<FrameGateState>,
    active_app_has_frame: Arc<AtomicBool>,
    overlay_state: Arc<StdMutex<OverlayState>>,
}

impl FramePipeCoordinator {
    pub fn new(pipe_name: String, writer: ShmWriter, start_instant: Instant) -> Arc<Self> {
        let heartbeat = writer.heartbeat_handle();
        let (gate_tx, _) = watch::channel(FrameGateState::default());
        Arc::new(Self {
            pipe_name,
            stream_fb: Arc::new(AsyncMutex::new(writer)),
            heartbeat,
            start_instant,
            gate_tx,
            active_app_has_frame: Arc::new(AtomicBool::new(false)),
            overlay_state: Arc::new(StdMutex::new(OverlayState::default())),
        })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn now_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    /// Lock-free heartbeat refresh during active streaming (zero mutex contention with `FramePipeServer`).
    pub fn refresh_heartbeat_lockfree(&self, flags: u32) {
        self.heartbeat.refresh(self.now_ms(), flags);
    }

    /// Returns whether the currently active foreground app has published at least 1 frame.
    pub fn active_app_has_frame(&self) -> bool {
        self.active_app_has_frame.load(Ordering::Acquire)
    }

    /// Updates which `app_id` is currently allowed to write directly to `Local\LarpPhoneStreamFB`.
    pub fn set_active_app(&self, next_app_id: Option<String>) {
        let now = Instant::now();
        let mut changed = false;
        self.gate_tx.send_modify(|g| {
            if g.active_app_id != next_app_id {
                if let Some(prev) = g.active_app_id.take() {
                    g.deactivated_at.insert(prev, now);
                }
                if let Some(ref next) = next_app_id {
                    g.deactivated_at.remove(next);
                }
                g.generation = g.generation.wrapping_add(1);
                self.active_app_has_frame.store(false, Ordering::Release);
                g.active_app_id = next_app_id.clone();
                g.overlay_active = false;
                changed = true;
            }
        });
        if changed {
            let mut ov = self.overlay_state.lock().unwrap_or_else(|e| e.into_inner());
            ov.clean_base_bgra = None;
            ov.overlay_bgra = None;
        }
    }

    /// Publishes an idle marker to `Local\LarpPhoneStreamFB` (e.g. `Closed` / `Native`).
    pub fn publish_idle(&self, flags: u32) {
        let mut w = self.stream_fb.blocking_lock();
        w.publish_idle(self.now_ms(), flags);
    }

    /// Publishes an OS UI `512×1024` BGRA8 frame (`PhoneHome` / `Loading`).
    pub fn publish_os_bgra(&self, pixels: &[u8], flags: u32) {
        let mut w = self.stream_fb.blocking_lock();
        w.publish_bgra(pixels, self.now_ms(), flags);
    }

    pub fn input_acknowledged(&self) -> bool {
        self.heartbeat.input_acknowledged(self.now_ms())
    }

    pub fn refresh_os_heartbeat(&self, extra_flags: u32) {
        // An old WebView capture sequence is not evidence of a current stream frame.
        let flags = if self.heartbeat.has_published_frame() {
            FLAG_HUB_READY | FLAG_HIJACK_INPUT | extra_flags
        } else {
            FLAG_HUB_READY
        };
        self.heartbeat.refresh(self.now_ms(), flags);
    }

    /// Activates/updates the transient OS overlay (Toast / Hold-Exit progress bar) on top of the active app frame.
    pub fn set_overlay_frame(&self, overlay_bgra: Option<&[u8]>) {
        match overlay_bgra {
            Some(ov_pixels) => {
                self.gate_tx.send_modify(|g| g.overlay_active = true);
                let mut writer = self.stream_fb.blocking_lock();
                let mut ov = self.overlay_state.lock().unwrap_or_else(|e| e.into_inner());
                let payload_len = writer.payload_bytes();
                if ov.clean_base_bgra.is_none() {
                    let mut base = vec![0u8; payload_len];
                    if writer.copy_latest_slot_to(&mut base) {
                        ov.clean_base_bgra = Some(base);
                    }
                }
                match ov.overlay_bgra.as_mut() {
                    Some(buf) if buf.len() == ov_pixels.len() => buf.copy_from_slice(ov_pixels),
                    _ => ov.overlay_bgra = Some(ov_pixels.to_vec()),
                }
                if let Some(ref base) = ov.clean_base_bgra {
                    let (slot_idx, slot_slice) = writer.begin_write_slot();
                    slot_slice.copy_from_slice(base);
                    composite_overlay_bgra(slot_slice, ov_pixels);
                    writer.commit_write_slot(
                        slot_idx,
                        self.now_ms(),
                        FLAG_HUB_READY | FLAG_HIJACK_INPUT,
                    );
                }
            }
            None => {
                let was_active = self.gate_tx.borrow().overlay_active;
                if !was_active {
                    return;
                }
                self.gate_tx.send_modify(|g| g.overlay_active = false);
                let clean_base = {
                    let mut ov = self.overlay_state.lock().unwrap_or_else(|e| e.into_inner());
                    ov.overlay_bgra = None;
                    ov.clean_base_bgra.take()
                };
                if let Some(base) = clean_base {
                    let mut writer = self.stream_fb.blocking_lock();
                    writer.publish_bgra(&base, self.now_ms(), FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                }
            }
        }
    }

    /// Signals all `FramePipeServer` tasks to exit cleanly.
    pub fn shutdown(&self) {
        self.gate_tx.send_modify(|g| {
            g.active_app_id = None;
            g.overlay_active = false;
            g.shutdown = true;
        });
    }
}

fn create_pipe_instance(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .access_inbound(true)
        .access_outbound(false)
        .in_buffer_size(PIPE_IN_BUFFER_BYTES)
        .out_buffer_size(0);
    opts.create(pipe_name)
}

/// Runs the single-endpoint multi-instance Windows Named Pipe server (`\\.\pipe\LarpPhoneFrame`).
/// Immediately creates the next waiting pipe instance upon each `connect().await` before spawning
/// the per-client reader task so concurrent app connections never hit a concurrency window.
pub async fn run_frame_pipe_server(coord: Arc<FramePipeCoordinator>) {
    let pipe_name = coord.pipe_name.clone();
    let mut server = match create_pipe_instance(&pipe_name, true) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!("failed to create frame pipe {}: {}", pipe_name, err);
            return;
        }
    };
    tracing::info!("FramePipeServer listening on {} (4 MiB inbound buffer)", pipe_name);

    let mut gate_rx = coord.gate_tx.subscribe();
    loop {
        let connected = tokio::select! {
            res = server.connect() => match res {
                Ok(()) => server,
                Err(err) => {
                    tracing::warn!("frame pipe connect error on {}: {}", pipe_name, err);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = gate_rx.changed() => {
                if gate_rx.borrow().shutdown {
                    break;
                }
                continue;
            }
        };

        // Immediately replenish the next listening instance BEFORE spawning the reader task!
        server = match create_pipe_instance(&pipe_name, false) {
            Ok(next) => next,
            Err(err) => {
                tracing::error!("failed to create next pipe instance on {}: {}", pipe_name, err);
                break;
            }
        };

        let coord_client = Arc::clone(&coord);
        tokio::spawn(async move {
            handle_pipe_client(connected, coord_client).await;
        });
    }
}

async fn handle_pipe_client(mut pipe: NamedPipeServer, coord: Arc<FramePipeCoordinator>) {
    let mut gate_rx = coord.gate_tx.subscribe();

    // 1. Read `LPH1` handshake once per connection
    let mut hs_hdr = [0u8; LPH1_HEADER_SIZE];
    if !read_exact_or_shutdown(&mut pipe, &mut hs_hdr, &mut gate_rx).await {
        return;
    }
    let Some((_ver, _flags, id_len)) = Lph1Handshake::decode_header(&hs_hdr) else {
        tracing::warn!("frame pipe client sent invalid LPH1 header; closing");
        return;
    };
    let mut id_bytes = vec![0u8; id_len];
    if !read_exact_or_shutdown(&mut pipe, &mut id_bytes, &mut gate_rx).await {
        return;
    }
    let Ok(app_id) = String::from_utf8(id_bytes) else {
        tracing::warn!("frame pipe client sent non-UTF8 app_id; closing");
        return;
    };
    tracing::debug!("frame pipe connected for app '{}'", app_id);

    // Reusable 64 KiB discard bucket (zero per-frame heap allocation for blur-grace draining)
    let mut discard_bucket = vec![0u8; DISCARD_BUCKET_BYTES];
    let conn_started = Instant::now();

    // 2. Main `LPF1` frame loop with 3-tier multi-app performance gating
    let mut frame_hdr_raw = [0u8; LPF1_HEADER_SIZE];
    'frame_loop: loop {
        if !read_exact_or_shutdown(&mut pipe, &mut frame_hdr_raw, &mut gate_rx).await {
            break;
        }
        let Some(hdr) = Lpf1FrameHeader::decode(&frame_hdr_raw) else {
            tracing::warn!("app '{}' sent invalid LPF1 frame header; closing pipe", app_id);
            break;
        };

        // Determine foreground eligibility & non-foreground grace/freeze
        loop {
            let (is_active, shutdown, blur_since) = {
                let g = gate_rx.borrow();
                (
                    g.active_app_id.as_deref() == Some(app_id.as_str()),
                    g.shutdown,
                    g.deactivated_at.get(&app_id).copied().unwrap_or(conn_started),
                )
            };
            if shutdown {
                return;
            }
            if is_active {
                break;
            }

            // Tier 3a: Within 500 ms blur grace -> zero-alloc 64 KiB discard bucket
            if blur_since.elapsed() <= BLUR_GRACE_WINDOW {
                if !discard_exact(&mut pipe, hdr.len as usize, &mut discard_bucket, &mut gate_rx).await {
                    return;
                }
                continue 'frame_loop;
            }

            // Tier 3b: Past 500 ms grace (rogue background streaming) -> pause reading to backpressure-freeze!
            // Wakes up instantaneously when `app_id` returns to foreground (zero reconnect).
            if gate_rx.changed().await.is_err() {
                return;
            }
        }

        // Only `512×1024` matches `StreamFB`; drain mismatched frames safely without crashing.
        if hdr.width as u32 != DEFAULT_WIDTH || hdr.height as u32 != DEFAULT_HEIGHT {
            if !discard_exact(&mut pipe, hdr.len as usize, &mut discard_bucket, &mut gate_rx).await {
                break;
            }
            continue;
        }

        // Tier 2: Exclusive foreground direct `ReadFile` into `Local\LarpPhoneStreamFB` next free slot
        let mut writer = coord.stream_fb.lock().await;
        let generation = gate_rx.borrow().generation;
        // Re-verify active after acquiring mutex
        if gate_rx.borrow().active_app_id.as_deref() != Some(app_id.as_str()) {
            drop(writer);
            if !discard_exact(&mut pipe, hdr.len as usize, &mut discard_bucket, &mut gate_rx).await {
                break;
            }
            continue;
        }

        let (slot_idx, slot_slice) = writer.begin_write_slot();
        let read_ok = read_active_payload(&mut pipe, slot_slice, &mut gate_rx, &app_id).await;
        if !read_ok {
            // Stream framing broken or aborted on exit -> close connection cleanly without committing slot
            drop(writer);
            break;
        }

        if hdr.format == LPF1_FORMAT_RGBA8 {
            convert_rgba_to_bgra_in_place(slot_slice);
        }
        if (hdr.flags & LPF1_FLAG_FLIP_Y) != 0 {
            flip_y_in_place(slot_slice, DEFAULT_WIDTH as usize, DEFAULT_HEIGHT as usize);
        }

        // Keep the watch read guard through commit, including the first-frame flag.
        let gate = gate_rx.borrow();
        if gate.shutdown || gate.generation != generation || gate.active_app_id.as_deref() != Some(&app_id) {
            continue;
        }
        if gate.overlay_active {
            let mut ov = coord.overlay_state.lock().unwrap_or_else(|e| e.into_inner());
            match ov.clean_base_bgra.as_mut() {
                Some(buf) if buf.len() == slot_slice.len() => buf.copy_from_slice(slot_slice),
                _ => ov.clean_base_bgra = Some(slot_slice.to_vec()),
            }
            if let Some(ref ov_pixels) = ov.overlay_bgra {
                composite_overlay_bgra(slot_slice, ov_pixels);
            }
        }

        writer.commit_write_slot(
            slot_idx,
            coord.now_ms(),
            FLAG_HUB_READY | FLAG_HIJACK_INPUT,
        );
        coord.active_app_has_frame.store(true, Ordering::Release);
    }

    tracing::debug!("frame pipe disconnected for app '{}'", app_id);
}

async fn read_exact_or_shutdown(
    pipe: &mut NamedPipeServer,
    buf: &mut [u8],
    gate_rx: &mut watch::Receiver<FrameGateState>,
) -> bool {
    let mut offset = 0;
    while offset < buf.len() {
        tokio::select! {
            res = pipe.read(&mut buf[offset..]) => match res {
                Ok(0) | Err(_) => return false,
                Ok(n) => offset += n,
            },
            changed = gate_rx.changed() => {
                if changed.is_err() || gate_rx.borrow().shutdown {
                    return false;
                }
            }
        }
    }
    true
}

async fn discard_exact(
    pipe: &mut NamedPipeServer,
    mut remaining: usize,
    bucket: &mut [u8],
    gate_rx: &mut watch::Receiver<FrameGateState>,
) -> bool {
    while remaining > 0 {
        let chunk = remaining.min(bucket.len());
        if !read_exact_or_shutdown(pipe, &mut bucket[..chunk], gate_rx).await {
            return false;
        }
        remaining -= chunk;
    }
    true
}

async fn read_active_payload(
    pipe: &mut NamedPipeServer,
    dst: &mut [u8],
    gate_rx: &mut watch::Receiver<FrameGateState>,
    app_id: &str,
) -> bool {
    let deadline = tokio::time::Instant::now() + ACTIVE_FRAME_READ_TIMEOUT;
    let mut offset = 0;
    while offset < dst.len() {
        tokio::select! {
            res = pipe.read(&mut dst[offset..]) => match res {
                Ok(0) | Err(_) => return false,
                Ok(n) => offset += n,
            },
            changed = gate_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                let g = gate_rx.borrow();
                if g.shutdown || g.active_app_id.as_deref() != Some(app_id) {
                    return false;
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_phone_protocol::FramePipeClient;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn foreground_streams_directly_and_background_grace_then_backpressure_freezes() {
        let nonce = unique_nonce();
        let shm_name = format!(r"Local\LarpPhonePipeTestFB_{nonce}");
        let pipe_name = format!(r"\\.\pipe\LarpPhoneFrameTest_{nonce}");
        let writer = ShmWriter::create(&shm_name, DEFAULT_WIDTH, DEFAULT_HEIGHT).expect("create fb");
        let coord = FramePipeCoordinator::new(pipe_name.clone(), writer, Instant::now());

        let srv_coord = Arc::clone(&coord);
        let srv_task = tokio::spawn(async move {
            run_frame_pipe_server(srv_coord).await;
        });
        tokio::time::sleep(Duration::from_millis(60)).await;

        let frame_len = (DEFAULT_WIDTH as usize) * (DEFAULT_HEIGHT as usize) * 4;

        // 1. Foreground app `app-a` sends RGBA8 frame (10, 20, 30, 255) -> converted to BGRA8 (30, 20, 10, 255)
        coord.set_active_app(Some("app-a".into()));
        let pipe_a = pipe_name.clone();
        let handle_a = tokio::task::spawn_blocking(move || {
            let mut client = FramePipeClient::new(pipe_a, "app-a");
            let mut rgba = vec![0u8; frame_len];
            for px in rgba.chunks_exact_mut(4) {
                px.copy_from_slice(&[10, 20, 30, 255]);
            }
            client.send_rgba(DEFAULT_WIDTH as u16, DEFAULT_HEIGHT as u16, &rgba).expect("send app-a");
            client
        })
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(coord.active_app_has_frame());
        {
            let w = coord.stream_fb.lock().await;
            let mut check = vec![0u8; frame_len];
            assert!(w.copy_latest_slot_to(&mut check));
            assert_eq!(&check[0..4], &[30, 20, 10, 255]);
        }

        // 2. Concurrent background app `app-b` connects and pushes within 500ms grace -> drained, must NOT touch StreamFB
        let pipe_b = pipe_name.clone();
        let mut client_b = tokio::task::spawn_blocking(move || {
            let mut client = FramePipeClient::new(pipe_b, "app-b");
            let bgra = vec![0x99u8; frame_len];
            client.send_bgra(DEFAULT_WIDTH as u16, DEFAULT_HEIGHT as u16, &bgra).expect("grace send");
            client
        })
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let w = coord.stream_fb.lock().await;
            let mut check = vec![0u8; frame_len];
            assert!(w.copy_latest_slot_to(&mut check));
            assert_eq!(&check[0..4], &[30, 20, 10, 255], "background frame must not overwrite StreamFB");
        }

        // 3. Past 500ms grace, `app-b` keeps pushing -> pipe pauses reading & backpressures until switched to foreground!
        tokio::time::sleep(Duration::from_millis(550)).await;
        let bg_done = Arc::new(AtomicBool::new(false));
        let bg_done_w = Arc::clone(&bg_done);
        let bg_writer_task = tokio::task::spawn_blocking(move || {
            let mut bgra = vec![0u8; frame_len];
            for px in bgra.chunks_exact_mut(4) {
                px.copy_from_slice(&[77, 88, 99, 255]);
            }
            // Write 4 frames (8 MiB > 4 MiB kernel pipe buffer) -> must block on backpressure while inactive
            for _ in 0..4 {
                client_b.send_bgra(DEFAULT_WIDTH as u16, DEFAULT_HEIGHT as u16, &bgra).expect("bg send");
            }
            bg_done_w.store(true, Ordering::Release);
            client_b
        });

        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(
            !bg_done.load(Ordering::Acquire),
            "rogue background app past 500ms grace must be backpressure-frozen"
        );

        // Switch foreground to `app-b` -> paused pipe wakes up with ZERO reconnect and delivers frame!
        coord.set_active_app(Some("app-b".into()));
        let _client_b = tokio::time::timeout(Duration::from_secs(2), bg_writer_task)
            .await
            .expect("app-b unblocked on foreground switch")
            .unwrap();
        assert!(bg_done.load(Ordering::Acquire));

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(coord.active_app_has_frame());
        {
            let w = coord.stream_fb.lock().await;
            let mut check = vec![0u8; frame_len];
            assert!(w.copy_latest_slot_to(&mut check));
            assert_eq!(&check[0..4], &[77, 88, 99, 255]);
        }

        drop(handle_a);
        coord.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_task).await;
    }
}
