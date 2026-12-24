use std::process::Stdio;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::{
    io::AsyncWriteExt,
    process::{ChildStdin, Command},
    sync::{broadcast, mpsc},
};

use crate::destinations::AudioMode;
use crate::state::{AppState, StreamSource};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ──────────────────────────────────────────────────────────────────────────────
// Tuning constants
// ──────────────────────────────────────────────────────────────────────────────

/// Hard cap on bytes that have been handed to FFmpeg stdin but not yet
/// drained.  Past this we *do not drop chunks* — dropping mid-GOP produces
/// corrupted H.264 which is exactly what shows up on Twitch as error #3000.
/// Instead we kill the FFmpeg process so the outer respawn loop re-sends
/// the FLV header + sequence headers before resuming.
const BACK_PRESSURE_BYTES: usize = 4 * 1024 * 1024; // 4 MB — ~10 s at 3 Mbps

/// Max time we'll wait for a single stdin write before concluding the pipe
/// is stuck.  Longer than typical RTMP ingest round-trip, short enough to
/// catch a genuinely wedged destination.
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(8);

/// Delay between respawns to let transient network blips settle.
const RESPAWN_BACKOFF: Duration = Duration::from_secs(3);

// ──────────────────────────────────────────────────────────────────────────────

#[allow(dead_code)] // url retained for diagnostics
pub struct ForwarderHandle {
    pub destination_id: String,
    pub name:            String,
    pub rtmp_url:        String,
    pub pending_bytes:   Arc<AtomicUsize>,
    pub health:          Arc<ForwarderHealth>,
    pub stop_tx:         mpsc::Sender<()>,
}

// ──────────────────────────────────────────────────────────────────────────────
// Per-forwarder health, surfaced via GET /forwarders/status so the UI can show
// a live status dot per destination instead of failures only appearing in logs.
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ForwarderState {
    Connecting   = 0,
    Connected    = 1,
    Reconnecting = 2,
    Failed       = 3, // terminal — bad URL, missing binary; no more retries
    Stopped      = 4, // graceful stop or stream ended
}

impl ForwarderState {
    pub fn as_str(self) -> &'static str {
        match self {
            ForwarderState::Connecting   => "connecting",
            ForwarderState::Connected    => "connected",
            ForwarderState::Reconnecting => "reconnecting",
            ForwarderState::Failed       => "failed",
            ForwarderState::Stopped      => "stopped",
        }
    }
}

pub struct ForwarderHealth {
    state:        AtomicU8,
    restarts:     AtomicUsize,
    bytes_sent:   AtomicU64,
    /// Epoch ms when the current FFmpeg process came up; 0 while down.
    connected_at: AtomicU64,
    last_error:   Mutex<Option<String>>,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ForwarderHealth {
    fn new() -> Self {
        Self {
            state:        AtomicU8::new(ForwarderState::Connecting as u8),
            restarts:     AtomicUsize::new(0),
            bytes_sent:   AtomicU64::new(0),
            connected_at: AtomicU64::new(0),
            last_error:   Mutex::new(None),
        }
    }

    fn set_connected(&self) {
        self.state.store(ForwarderState::Connected as u8, Ordering::Relaxed);
        self.connected_at.store(now_epoch_ms(), Ordering::Relaxed);
    }

    fn set_down(&self, state: ForwarderState, error: Option<String>) {
        self.state.store(state as u8, Ordering::Relaxed);
        self.connected_at.store(0, Ordering::Relaxed);
        if let Some(e) = error {
            *self.last_error.lock().unwrap() = Some(e);
        }
    }

    fn record_retry(&self, reason: String) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
        self.set_down(ForwarderState::Reconnecting, Some(reason));
    }

    fn add_bytes(&self, n: usize) {
        self.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
    }

    pub fn state(&self) -> ForwarderState {
        match self.state.load(Ordering::Relaxed) {
            0 => ForwarderState::Connecting,
            1 => ForwarderState::Connected,
            2 => ForwarderState::Reconnecting,
            3 => ForwarderState::Failed,
            _ => ForwarderState::Stopped,
        }
    }

    pub fn restarts(&self) -> usize { self.restarts.load(Ordering::Relaxed) }
    pub fn bytes_sent(&self) -> u64 { self.bytes_sent.load(Ordering::Relaxed) }
    pub fn connected_at_ms(&self) -> u64 { self.connected_at.load(Ordering::Relaxed) }
    pub fn last_error(&self) -> Option<String> { self.last_error.lock().unwrap().clone() }
}

// Reason the inner forwarder loop returned.
enum Exit {
    Graceful,        // user stopped us — close stdin cleanly so Twitch FIN is sent
    Respawn(String), // unhealthy; log reason + re-spawn with replayed headers
    StreamEnded,     // broadcast closed; OBS disconnected — don't respawn
}

// ──────────────────────────────────────────────────────────────────────────────
// URL validation — refuse anything FFmpeg might interpret as a flag.
// ──────────────────────────────────────────────────────────────────────────────

fn source_for_audio_mode(audio_mode: AudioMode) -> StreamSource {
    match audio_mode {
        AudioMode::Track2 => StreamSource::VodSafe,
        AudioMode::Preserve | AudioMode::Track1 => StreamSource::Primary,
    }
}

fn ffmpeg_audio_mode_for_source(audio_mode: AudioMode, source: StreamSource) -> AudioMode {
    match source {
        StreamSource::Primary => audio_mode,
        StreamSource::VodSafe => AudioMode::Track1,
    }
}

fn is_valid_rtmp_url(url: &str) -> bool {
    let t = url.trim();
    // Must be a well-formed rtmp(s):// URL so FFmpeg can't mis-parse a
    // leading `-` as a flag.  Rejects pathological destinations early.
    (t.starts_with("rtmp://") || t.starts_with("rtmps://"))
        && !t.contains('\n')
        && !t.contains('\r')
}

// ──────────────────────────────────────────────────────────────────────────────
// Build the FFmpeg argument list for one destination
// ──────────────────────────────────────────────────────────────────────────────

fn build_ffmpeg_args(
    rtmp_url: &str,
    max_bitrate_k: Option<u32>,
    audio_mode: AudioMode,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(), "warning".into(),
        // Input: FLV coming from the in-process RTMP ingest over a pipe.
        //   +genpts          generate PTS only when the source lacks them
        // (Dropped +igndts — in -c copy mode it makes the FLV muxer
        //  fabricate DTS from PTS, which de-interleaves audio packets
        //  and produces decoder errors / artifacts on Twitch ingest.
        //  The TsRebaser already keeps DTS monotonic across apply.)
        "-fflags".into(), "+genpts".into(),
        "-f".into(), "live_flv".into(),
        "-i".into(), "pipe:0".into(),
        // Explicit stream mapping — first video plus destination-specific audio.
        "-map".into(), "0:v:0".into(),
    ];

    match audio_mode {
        AudioMode::Preserve => {
            args.extend(["-map".into(), "0:a?".into()]);
        }
        AudioMode::Track1 => {
            args.extend(["-map".into(), "0:a:0".into()]);
        }
        AudioMode::Track2 => {
            args.extend(["-map".into(), "0:a:1?".into()]);
        }
    }

    if let Some(kbps) = max_bitrate_k {
        // Transcode only when the user has explicitly capped bitrate.
        // 2 s keyframe interval matches Twitch/YouTube/Kick requirements
        // and minimizes decoder recovery spikes on the ingest side
        // (one of the recurring triggers for Twitch #3000).
        args.extend([
            "-c:v".into(), "libx264".into(),
            "-preset".into(), "veryfast".into(),
            "-profile:v".into(), "high".into(),
            "-pix_fmt".into(), "yuv420p".into(),
            "-b:v".into(),     format!("{}k", kbps),
            "-maxrate".into(), format!("{}k", kbps),
            "-bufsize".into(), format!("{}k", kbps * 2),
            "-g".into(),       "120".into(),   // ~2 s @ 60 fps
            "-keyint_min".into(), "120".into(),
            "-sc_threshold".into(), "0".into(),
            "-c:a".into(), "aac".into(),
            "-b:a".into(), "160k".into(),
            "-ar".into(), "48000".into(),
            "-ac".into(), "2".into(),
        ]);
    } else {
        match audio_mode {
            AudioMode::Preserve => {
                // Pass-through — zero-CPU stream copy is the Twitch/default split-audio path.
                args.extend(["-c".into(), "copy".into()]);
            }
            AudioMode::Track1 | AudioMode::Track2 => {
                args.extend([
                    "-c:v".into(), "copy".into(),
                    "-c:a".into(), "aac".into(),
                    "-b:a".into(), "160k".into(),
                    "-ar".into(), "48000".into(),
                    "-ac".into(), "2".into(),
                ]);
            }
        }
    }

    args.extend([
        // Clamp any residual negative PTS without rebasing mid-stream.
        // `make_non_negative` preserves relative spacing; `make_zero`
        // would shift every timestamp to start at 0 which breaks ingest
        // reconnects and is a recurring cause of Twitch #3000.
        "-avoid_negative_ts".into(), "make_non_negative".into(),
        // No file footer, no duration probing — keeps long streams sane.
        "-flvflags".into(), "no_duration_filesize".into(),
        "-f".into(), "flv".into(),
        rtmp_url.to_string(),
    ]);

    args
}

// ──────────────────────────────────────────────────────────────────────────────
// Inner read/write loop — runs while the FFmpeg child is alive.
// Returns an Exit variant describing why it left.
// ──────────────────────────────────────────────────────────────────────────────

async fn run_forward_loop(
    stdin:          &mut ChildStdin,
    chunk_rx:       &mut broadcast::Receiver<Bytes>,
    stop_rx:        &mut mpsc::Receiver<()>,
    pending:        &Arc<AtomicUsize>,
    health:         &Arc<ForwarderHealth>,
    state:          &Arc<AppState>,
    destination_id: &str,
) -> Exit {
    loop {
        tokio::select! {
            _ = stop_rx.recv() => return Exit::Graceful,

            result = chunk_rx.recv() => {
                match result {
                    Ok(chunk) => {
                        let len = chunk.len();

                        // Hard back-pressure: past this, kill the process
                        // instead of dropping bytes mid-frame.  Silent
                        // drops produce corrupted H.264 which is exactly
                        // what triggers Twitch #3000.
                        if pending.load(Ordering::Relaxed) + len > BACK_PRESSURE_BYTES {
                            return Exit::Respawn(format!(
                                "pipe backed up >{} MB — likely upload saturation",
                                BACK_PRESSURE_BYTES / (1024 * 1024)
                            ));
                        }

                        pending.fetch_add(len, Ordering::Relaxed);

                        match tokio::time::timeout(
                            STDIN_WRITE_TIMEOUT,
                            stdin.write_all(&chunk),
                        ).await {
                            Ok(Ok(())) => {
                                pending.fetch_sub(len, Ordering::Relaxed);
                                health.add_bytes(len);
                            }
                            Ok(Err(e)) => {
                                pending.fetch_sub(len, Ordering::Relaxed);
                                return Exit::Respawn(format!("stdin write failed: {}", e));
                            }
                            Err(_) => {
                                pending.fetch_sub(len, Ordering::Relaxed);
                                return Exit::Respawn(format!(
                                    "stdin write stalled >{}s",
                                    STDIN_WRITE_TIMEOUT.as_secs()
                                ));
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Exit::StreamEnded;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // Resubscribing while FFmpeg keeps running would
                        // feed it bytes with no codec context, producing
                        // garbled H.264.  Safer to respawn — the outer
                        // loop replays sequence headers first.
                        state.log.warn(&format!(
                            "[FFmpeg:{}] Broadcast lagged by {} chunks",
                            destination_id, n
                        ));
                        return Exit::Respawn("broadcast lag".into());
                    }
                }
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Spawn / manage one FFmpeg process for one destination
// ──────────────────────────────────────────────────────────────────────────────

pub fn spawn_forwarder(
    destination_id: String,
    name:           String,
    rtmp_url:       String,
    state:          Arc<AppState>,
    max_bitrate_k:  Option<u32>,
    audio_mode:     AudioMode,
    source:         StreamSource,
) -> ForwarderHandle {
    let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
    let pending_bytes = Arc::new(AtomicUsize::new(0));
    let health        = Arc::new(ForwarderHealth::new());

    // Subscribe SYNCHRONOUSLY — the tokio::spawn below may not be
    // scheduled for a few ms, and we don't want to miss the
    // script/video/audio sequence headers broadcast immediately after
    // spawn_forwarder returns.
    let mut chunk_rx = match source {
        StreamSource::Primary => state.chunk_tx.subscribe(),
        StreamSource::VodSafe => state.vodsafe_chunk_tx.subscribe(),
    };

    let handle = ForwarderHandle {
        destination_id: destination_id.clone(),
        name,
        rtmp_url: rtmp_url.clone(),
        pending_bytes: Arc::clone(&pending_bytes),
        health: Arc::clone(&health),
        stop_tx,
    };

    let state   = Arc::clone(&state);
    let pending = Arc::clone(&pending_bytes);

    tokio::spawn(async move {
        // Refuse URLs that FFmpeg could mis-parse as flags.
        if !is_valid_rtmp_url(&rtmp_url) {
            state.log.error(&format!(
                "[FFmpeg:{}] Refusing to forward — invalid RTMP URL",
                destination_id
            ));
            health.set_down(ForwarderState::Failed, Some("Invalid RTMP URL".into()));
            return;
        }

        loop {
            let ffmpeg_audio_mode = ffmpeg_audio_mode_for_source(audio_mode, source);
            let args = build_ffmpeg_args(&rtmp_url, max_bitrate_k, ffmpeg_audio_mode);

            state.log.info(&format!(
                "[FFmpeg] Spawning for {} → {}",
                destination_id, rtmp_url
            ));

            let mut cmd = Command::new(&state.ffmpeg_path);
            cmd.args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            { cmd.creation_flags(CREATE_NO_WINDOW); }

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let is_not_found = e.kind() == std::io::ErrorKind::NotFound;
                    state.log.error(&format!(
                        "[FFmpeg] Failed to spawn for {}: {}", destination_id, e
                    ));
                    if is_not_found {
                        state.log.error(
                            "[FFmpeg] ffmpeg binary not found — reinstall AntiSnipe. Giving up.",
                        );
                        health.set_down(
                            ForwarderState::Failed,
                            Some("FFmpeg binary not found — reinstall AntiSnipe".into()),
                        );
                        return;
                    }
                    health.record_retry(format!("FFmpeg spawn failed: {}", e));
                    tokio::time::sleep(RESPAWN_BACKOFF).await;
                    continue;
                }
            };

            let mut stdin = match child.stdin.take() {
                Some(s) => s,
                None => {
                    state.log.error("[FFmpeg] stdin not captured");
                    health.set_down(ForwarderState::Failed, Some("FFmpeg stdin not captured".into()));
                    let _ = child.kill().await;
                    return;
                }
            };

            // Always start the FLV stream with the 13-byte file header so
            // FFmpeg's `-f live_flv` demuxer accepts the rest of the pipe.
            if write_with_timeout(&mut stdin, &flv_header()).await.is_err() {
                state.log.warn(&format!(
                    "[FFmpeg:{}] Failed to write FLV header — respawning",
                    destination_id
                ));
                health.record_retry("FLV header write failed".into());
                let _ = child.kill().await;
                tokio::time::sleep(RESPAWN_BACKOFF).await;
                continue;
            }

            // Replay cached sequence headers ONLY if the broadcast
            // channel has nothing to deliver them with (i.e. the
            // ingest already passed them and we're respawning mid-
            // stream).  Writing them every spawn produces duplicate
            // AVCDecoderConfigurationRecord / AAC AudioSpecificConfig
            // tags downstream — Twitch reads the second one as a mid-
            // GOP codec reset and emits #3000 + decoded macroblocks.
            //
            // Use the rebaser's first-tag-seen flag as the proxy: if
            // last_output_ts is None we haven't forwarded any media
            // yet, so the broadcast will deliver fresh headers and we
            // skip replay.  Otherwise this is a respawn and we need
            // the cached headers before the next media tag.
            let needs_header_replay = state
                .source_rebaser(source)
                .lock()
                .unwrap()
                .has_emitted_media();
            if needs_header_replay {
                let snapshot = {
                    let g = state.source_sequence_headers(source).lock().unwrap();
                    g.as_ref().map(|sh| {
                        (sh.script.clone(), sh.video.clone(), sh.audio.clone())
                    })
                };
                if let Some((script, video, audio_inits)) = snapshot {
                    // Order: script (onMetaData) → video init → audio init(s).
                    // For multi-track audio every cached init packet is replayed
                    // so each track's codec context is re-established.
                    let mut tags: Vec<Bytes> = Vec::with_capacity(2 + audio_inits.len());
                    if let Some(s) = script { tags.push(s); }
                    if let Some(v) = video  { tags.push(v); }
                    tags.extend(audio_inits);

                    let mut ok = true;
                    for tag in tags {
                        if write_with_timeout(&mut stdin, &tag).await.is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        state.log.warn(&format!(
                            "[FFmpeg:{}] Sequence header replay stalled — respawning",
                            destination_id
                        ));
                        health.record_retry("Sequence header replay stalled".into());
                        let _ = child.kill().await;
                        tokio::time::sleep(RESPAWN_BACKOFF).await;
                        continue;
                    }
                }
            }

            // Drain stderr in the background so the pipe never backs up
            // and so genuine errors (not per-frame stats) show up in logs.
            let dest_id_log = destination_id.clone();
            let log_clone   = Arc::clone(&state.log);
            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, BufReader};
                    let mut reader = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = reader.next_line().await {
                        let trimmed = line.trim();
                        if trimmed.starts_with("frame=")
                            || trimmed.starts_with("size=")
                            || trimmed.starts_with("time=")
                        {
                            continue;
                        }
                        if trimmed.contains("bitrate=") && !trimmed.contains("error") {
                            continue;
                        }
                        log_clone.net(&format!("[FFmpeg:{}] {}", dest_id_log, trimmed));
                    }
                });
            }

            // FFmpeg is up and accepting pipe input. Its own RTMP connect is
            // async — if the destination is unreachable the process exits and
            // the next stdin write flips us to Reconnecting within seconds.
            health.set_connected();

            let exit_reason = run_forward_loop(
                &mut stdin,
                &mut chunk_rx,
                &mut stop_rx,
                &pending,
                &health,
                &state,
                &destination_id,
            ).await;

            // Respawn starts with an empty in-flight window.
            pending.store(0, Ordering::Relaxed);

            match exit_reason {
                Exit::Graceful => {
                    health.set_down(ForwarderState::Stopped, None);
                    // Close stdin cleanly so FFmpeg flushes + sends a
                    // proper RTMP teardown.  Hard kills trigger Twitch's
                    // 90-second Disconnect Protection.
                    drop(stdin);
                    state.log.info(&format!(
                        "[FFmpeg:{}] Closing cleanly (EOF sent)…", destination_id
                    ));
                    tokio::select! {
                        _ = child.wait() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {
                            state.log.warn(&format!(
                                "[FFmpeg:{}] Clean exit timed out — killing", destination_id
                            ));
                            let _ = child.kill().await;
                        }
                    }
                    return;
                }
                Exit::StreamEnded => {
                    health.set_down(ForwarderState::Stopped, None);
                    drop(stdin);
                    let _ = child.wait().await;
                    return;
                }
                Exit::Respawn(reason) => {
                    state.log.warn(&format!(
                        "[FFmpeg:{}] {} — respawning in {}s",
                        destination_id, reason, RESPAWN_BACKOFF.as_secs()
                    ));
                    health.record_retry(reason);
                    drop(stdin);
                    let _ = child.kill().await;
                    let _ = child.wait().await;

                    if !state.streaming_active.load(Ordering::Relaxed) {
                        // Stream ended while we were unhealthy — stop retrying.
                        health.set_down(ForwarderState::Stopped, None);
                        return;
                    }

                    // Fresh subscription so we start from the current
                    // chunk. The outer loop replays cached sequence
                    // headers before the next chunk is written to stdin.
                    chunk_rx = match source {
                        StreamSource::Primary => state.chunk_tx.subscribe(),
                        StreamSource::VodSafe => state.vodsafe_chunk_tx.subscribe(),
                    };
                    tokio::time::sleep(RESPAWN_BACKOFF).await;
                }
            }
        }
    });

    handle
}

async fn write_with_timeout(stdin: &mut ChildStdin, data: &[u8]) -> std::io::Result<()> {
    match tokio::time::timeout(STDIN_WRITE_TIMEOUT, stdin.write_all(data)).await {
        Ok(res) => res,
        Err(_)  => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "stdin write timed out",
        )),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Start / stop all forwarders based on current destinations
// ──────────────────────────────────────────────────────────────────────────────

pub async fn start_forwarders(state: Arc<AppState>) {
    stop_forwarders(&state).await;

    let dests: Vec<_> = {
        let d = state.destinations.lock().unwrap();
        d.iter().filter(|d| d.enabled).cloned().collect()
    };

    let obs_key = state.obs_stream_key.lock().unwrap().clone();
    let mut handles = Vec::new();

    // Always auto-forward to Twitch using the OBS stream key, unless the
    // user has already added an explicit Twitch destination.
    let has_explicit_twitch = dests.iter().any(|d| d.platform == "twitch");
    if let Some(key) = obs_key.as_ref() {
        if !key.is_empty() && !has_explicit_twitch {
            let url = format!("rtmp://live.twitch.tv/app/{}", key);
            state.log.info(&format!(
                "[FFmpeg] Auto-forwarding to Twitch → {}…",
                &url[..url.len().min(48)]
            ));
            handles.push(spawn_forwarder(
                "auto_twitch".into(),
                "Twitch (auto-forward)".into(),
                url,
                Arc::clone(&state),
                None,
                AudioMode::Preserve,
                StreamSource::Primary,
            ));
        }
    }

    // Forward to all explicitly configured destinations (additive to Twitch).
    for dest in dests {
        let url = dest.full_url();
        let source = source_for_audio_mode(dest.audio_mode);
        if source == StreamSource::VodSafe
            && !state.vodsafe_ingest_active.load(Ordering::Relaxed)
        {
            state.log.warn(
                "[FFmpeg] YouTube/VOD-safe destination is waiting for second ingest. \
                 Start Aitum/custom RTMP to rtmp://127.0.0.1:1936/vodsafe \
                 with stream key vodsafe."
            );
        }
        state.log.info(&format!("[FFmpeg] Starting forwarder → {}", url));
        handles.push(spawn_forwarder(
            dest.id.clone(),
            dest.name.clone(),
            url,
            Arc::clone(&state),
            None,
            dest.audio_mode,
            source,
        ));
    }

    if handles.is_empty() {
        state.log.warn("[FFmpeg] No destinations and no OBS stream key — nothing to forward");
    }

    *state.forwarders.lock().unwrap() = handles;
    state.streaming_active.store(true, Ordering::Relaxed);
}

pub async fn stop_forwarders(state: &AppState) {
    let handles: Vec<ForwarderHandle> = std::mem::take(&mut *state.forwarders.lock().unwrap());
    for h in handles {
        let _ = h.stop_tx.send(()).await;
    }
    state.streaming_active.store(false, Ordering::Relaxed);
}

// ──────────────────────────────────────────────────────────────────────────────
// FLV helpers (used here and in rtmp.rs)
// ──────────────────────────────────────────────────────────────────────────────

pub fn flv_header() -> [u8; 13] {
    [
        b'F', b'L', b'V', // signature
        0x01,             // version
        0x05,             // flags: audio(0x04) | video(0x01)
        0x00, 0x00, 0x00, 0x09, // data offset = 9
        0x00, 0x00, 0x00, 0x00, // previous tag size 0
    ]
}

pub fn build_flv_tag(tag_type: u8, timestamp_ms: u32, data: &[u8]) -> Bytes {
    use bytes::BufMut;

    let data_len    = data.len() as u32;
    let prev_tag_sz = 11 + data_len;

    let mut buf = bytes::BytesMut::with_capacity(11 + data.len() + 4);

    buf.put_u8(tag_type);
    // data size: 3 bytes BE
    buf.put_u8(((data_len >> 16) & 0xFF) as u8);
    buf.put_u8(((data_len >>  8) & 0xFF) as u8);
    buf.put_u8(( data_len        & 0xFF) as u8);
    // timestamp lower 24 bits, then extended upper 8
    buf.put_u8(((timestamp_ms >> 16) & 0xFF) as u8);
    buf.put_u8(((timestamp_ms >>  8) & 0xFF) as u8);
    buf.put_u8(( timestamp_ms        & 0xFF) as u8);
    buf.put_u8(((timestamp_ms >> 24) & 0xFF) as u8);
    // stream ID always 0
    buf.put_u8(0); buf.put_u8(0); buf.put_u8(0);
    buf.put_slice(data);
    buf.put_u32(prev_tag_sz);

    buf.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_pair(args: &[String], left: &str, right: &str) -> bool {
        args.windows(2).any(|w| w[0] == left && w[1] == right)
    }

    #[test]
    fn preserve_mode_maps_all_optional_audio() {
        let args = build_ffmpeg_args("rtmp://example/app/key", None, AudioMode::Preserve);

        assert!(has_pair(&args, "-map", "0:v:0"));
        assert!(has_pair(&args, "-map", "0:a?"));
        assert!(has_pair(&args, "-c", "copy"));
    }

    #[test]
    fn track1_mode_maps_first_audio_as_aac() {
        let args = build_ffmpeg_args("rtmp://example/app/key", None, AudioMode::Track1);

        assert!(has_pair(&args, "-map", "0:v:0"));
        assert!(has_pair(&args, "-map", "0:a:0"));
        assert!(has_pair(&args, "-c:v", "copy"));
        assert!(has_pair(&args, "-c:a", "aac"));
        assert!(has_pair(&args, "-ac", "2"));
    }

    #[test]
    fn track2_mode_maps_second_audio_as_aac() {
        let args = build_ffmpeg_args("rtmp://example/app/key", None, AudioMode::Track2);

        assert!(has_pair(&args, "-map", "0:v:0"));
        assert!(has_pair(&args, "-map", "0:a:1?"));
        assert!(has_pair(&args, "-c:v", "copy"));
        assert!(has_pair(&args, "-c:a", "aac"));
    }

    #[test]
    fn track2_destinations_use_vodsafe_source_as_first_audio() {
        let source = source_for_audio_mode(AudioMode::Track2);
        let ffmpeg_mode = ffmpeg_audio_mode_for_source(AudioMode::Track2, source);
        let args = build_ffmpeg_args("rtmp://example/app/key", None, ffmpeg_mode);

        assert_eq!(source, StreamSource::VodSafe);
        assert!(has_pair(&args, "-map", "0:a:0"));
        assert!(!has_pair(&args, "-map", "0:a:1?"));
    }
}
