/// RTMP ingest server — listens on TCP, accepts OBS publish streams,
/// extracts FLV tags and feeds them into the ShadowBuffer / forwarders.
use std::sync::Arc;

use bytes::Bytes;
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ServerSession, ServerSessionConfig, ServerSessionEvent, ServerSessionResult,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use tauri::{Emitter, Manager};

use crate::ffmpeg::{build_flv_tag, start_forwarders};
use crate::state::{is_audio_init_packet, AppState, SequenceHeaders};

// ──────────────────────────────────────────────────────────────────────────────

const FLV_TAG_AUDIO:  u8 = 0x08;
const FLV_TAG_VIDEO:  u8 = 0x09;
const FLV_TAG_SCRIPT: u8 = 0x12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishKind {
    Unknown,
    Primary,
    VodSafe,
}

impl PublishKind {
    fn from_publish(app_name: &str, stream_key: &str) -> Self {
        let app_name = app_name.trim().to_ascii_lowercase();
        let stream_key = stream_key.trim().to_ascii_lowercase();
        if is_vodsafe_publish_name(&app_name) || is_vodsafe_publish_name(&stream_key) {
            Self::VodSafe
        } else {
            Self::Primary
        }
    }
}

fn is_vodsafe_publish_name(value: &str) -> bool {
    value
        .split(|c| c == '/' || c == '?' || c == '&' || c == '=')
        .any(|part| part == "vodsafe" || part == "vod-safe" || part == "vod_safe")
}

fn source_for_publish(kind: PublishKind) -> crate::state::StreamSource {
    match kind {
        PublishKind::VodSafe => crate::state::StreamSource::VodSafe,
        PublishKind::Primary | PublishKind::Unknown => crate::state::StreamSource::Primary,
    }
}

fn emit_streaming_active(state: &AppState, active: bool) {
    if let Some(w) = state.app_handle.get_webview_window("main") {
        let _ = w.emit("streaming-active", active as bool);
    }
}

// ──────────────────────────────────────────────────────────────────────────────

pub async fn start_rtmp_server(state: Arc<AppState>) -> anyhow::Result<()> {
    let addr = format!("0.0.0.0:{}", state.rtmp_port);
    let listener = TcpListener::bind(&addr).await?;
    state.log.info(&format!("[RTMP] Listening on {}", addr));

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                state.log.net(&format!("[RTMP] Connection from {}", peer));
                let state_clone = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, state_clone).await {
                        // Ignore clean disconnects
                        let msg = e.to_string();
                        if !msg.contains("connection reset")
                            && !msg.contains("broken pipe")
                            && !msg.contains("end of file")
                        {
                            // log silently — OBS will reconnect
                        }
                    }
                });
            }
            Err(e) => {
                state.log.error(&format!("[RTMP] Accept error: {}", e));
            }
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<AppState>,
) -> anyhow::Result<()> {
    // ── 1. RTMP Handshake (C0/C1/C2 ↔ S0/S1/S2) ──────────────────────────
    let mut handshake = Handshake::new(PeerType::Server);
    let mut buf = vec![0u8; 4096];
    let leftover_bytes: Vec<u8>;

    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(()); // client hung up during handshake
        }
        match handshake
            .process_bytes(&buf[..n])
            .map_err(|e| anyhow::anyhow!("handshake error: {:?}", e))?
        {
            HandshakeProcessResult::InProgress { response_bytes } => {
                if !response_bytes.is_empty() {
                    stream.write_all(&response_bytes).await?;
                }
            }
            HandshakeProcessResult::Completed { response_bytes, remaining_bytes } => {
                if !response_bytes.is_empty() {
                    stream.write_all(&response_bytes).await?;
                }
                leftover_bytes = remaining_bytes;
                break;
            }
        }
    }
    state.log.net("[RTMP] Handshake complete");

    // ── 2. Start ServerSession and feed any bytes that came after handshake
    let config = ServerSessionConfig::new();
    let (mut session, initial_results) = ServerSession::new(config)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    write_results(&mut stream, initial_results).await?;

    let mut publish_kind = PublishKind::Unknown;

    // Process any leftover bytes captured during handshake completion
    if !leftover_bytes.is_empty() {
        let results = session
            .handle_input(&leftover_bytes)
            .map_err(|e| anyhow::anyhow!("{:?}", e))?;
        let mut outbound = Vec::new();
        for result in results {
            match result {
                ServerSessionResult::OutboundResponse(packet) => outbound.push(packet.bytes),
                ServerSessionResult::RaisedEvent(event) => {
                    handle_event(event, &mut session, &state, &mut publish_kind, &mut outbound).await?;
                }
                ServerSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        for bytes in outbound {
            stream.write_all(&bytes).await?;
        }
    }

    // ── 3. Normal read loop ──────────────────────────────────────────────
    let mut read_buf = vec![0u8; 65536];
    loop {
        let n = stream.read(&mut read_buf).await?;
        if n == 0 {
            break;
        }
        let results = session
            .handle_input(&read_buf[..n])
            .map_err(|e| anyhow::anyhow!("{:?}", e))?;
        let mut outbound = Vec::new();
        for result in results {
            match result {
                ServerSessionResult::OutboundResponse(packet) => outbound.push(packet.bytes),
                ServerSessionResult::RaisedEvent(event) => {
                    handle_event(event, &mut session, &state, &mut publish_kind, &mut outbound).await?;
                }
                ServerSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        for bytes in outbound {
            stream.write_all(&bytes).await?;
        }
    }

    match publish_kind {
        PublishKind::Primary => {
        state.log.info("[RTMP] OBS disconnected — stopping forwarders");
        crate::ffmpeg::stop_forwarders(&state).await;
        *state.sequence_headers.lock().unwrap() = None;
        *state.obs_stream_key.lock().unwrap()   = None;
        // Fully wipe the buffer — the next OBS session starts from a
        // fresh timeline.  `skip_to_live()` no longer clears chunks
        // (it's now for user-initiated drop-to-live), so stream end
        // must call `clear()` explicitly.
        state.buffer.lock().unwrap().clear();
        state.vodsafe_buffer.lock().unwrap().clear();
        *state.vodsafe_sequence_headers.lock().unwrap() = None;
        // Wipe timestamp rebase state — the next session starts from a
        // fresh timeline and mustn't inherit any offset from this one.
        state.ts_rebaser.lock().unwrap().reset();
        state.vodsafe_ts_rebaser.lock().unwrap().reset();
        emit_streaming_active(&state, false);
        }
        PublishKind::VodSafe => {
            state.log.info("[RTMP] VOD-safe ingest disconnected");
            state.vodsafe_ingest_active.store(false, std::sync::atomic::Ordering::Relaxed);
            state.vodsafe_buffer.lock().unwrap().clear();
            *state.vodsafe_sequence_headers.lock().unwrap() = None;
            state.vodsafe_ts_rebaser.lock().unwrap().reset();
        }
        PublishKind::Unknown => {}
    }

    Ok(())
}

async fn handle_event(
    event:    ServerSessionEvent,
    session:  &mut ServerSession,
    state:    &Arc<AppState>,
    publish_kind: &mut PublishKind,
    outbound: &mut Vec<Vec<u8>>,
) -> anyhow::Result<()> {
    match event {
        ServerSessionEvent::ConnectionRequested { request_id, .. } => {
            let results = session
                .accept_request(request_id)
                .map_err(|e| anyhow::anyhow!("{:?}", e))?;
            collect_outbound(results, outbound);
        }

        ServerSessionEvent::ReleaseStreamRequested { request_id, .. } => {
            let results = session
                .accept_request(request_id)
                .map_err(|e| anyhow::anyhow!("{:?}", e))?;
            collect_outbound(results, outbound);
        }

        ServerSessionEvent::PublishStreamRequested {
            request_id,
            app_name,
            stream_key,
            ..
        } => {
            *publish_kind = PublishKind::from_publish(&app_name, &stream_key);

            let results = session
                .accept_request(request_id)
                .map_err(|e| anyhow::anyhow!("{:?}", e))?;
            collect_outbound(results, outbound);

            if *publish_kind == PublishKind::Primary {
                // Store the stream key OBS sent — used as the default Twitch key
                // when no destinations have been explicitly configured.
                if !stream_key.is_empty() {
                    *state.obs_stream_key.lock().unwrap() = Some(stream_key.clone());
                    state.log.info(&format!(
                        "[RTMP] OBS publish started (app={}, key={}…)",
                        app_name,
                        &stream_key[..stream_key.len().min(8)]
                    ));
                }
                emit_streaming_active(state, true);
                let state_clone = Arc::clone(state);
                tokio::spawn(async move {
                    start_forwarders(state_clone).await;
                });
            } else if *publish_kind == PublishKind::VodSafe {
                state.vodsafe_ingest_active.store(true, std::sync::atomic::Ordering::Relaxed);
                state.log.info(&format!(
                    "[RTMP] VOD-safe publish started (app={}, key={}...)",
                    app_name,
                    &stream_key[..stream_key.len().min(8)]
                ));
            }
        }

        ServerSessionEvent::PublishStreamFinished { .. } => {
            if *publish_kind == PublishKind::Primary {
                state.log.info("[RTMP] Publish stream finished");
                state.streaming_active.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }

        ServerSessionEvent::StreamMetadataChanged { metadata, .. } => {
            if *publish_kind == PublishKind::Unknown {
                return Ok(());
            }
            // Build AMF0 onMetaData script tag
            let script_data = encode_on_metadata(&metadata);
            let tag = build_flv_tag(FLV_TAG_SCRIPT, 0, &script_data);
            {
                let mut sh = state.source_sequence_headers(source_for_publish(*publish_kind)).lock().unwrap();
                let sh = sh.get_or_insert_with(SequenceHeaders::empty);
                sh.script = Some(tag.clone());
            }
            write_to_buffer(state, *publish_kind, tag);
        }

        ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
            if *publish_kind == PublishKind::Unknown {
                return Ok(());
            }
            update_ingest_time(state);

            let ts_ms = timestamp.value;
            let tag = build_flv_tag(FLV_TAG_VIDEO, ts_ms, &data);

            // Detect video sequence header (AVC/HEVC: first byte=0x17 or 0x27, second=0x00)
            if data.len() >= 2 && (data[0] == 0x17 || data[0] == 0x27) && data[1] == 0x00 {
                let mut sh = state.source_sequence_headers(source_for_publish(*publish_kind)).lock().unwrap();
                let sh = sh.get_or_insert_with(SequenceHeaders::empty);
                sh.video = Some(tag.clone());
            }

            write_to_buffer(state, *publish_kind, tag);
        }

        ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
            if *publish_kind == PublishKind::Unknown {
                return Ok(());
            }
            update_ingest_time(state);

            let ts_ms = timestamp.value;
            let tag = build_flv_tag(FLV_TAG_AUDIO, ts_ms, &data);

            // Cache audio init packets — classic AAC SequenceStart OR any
            // Enhanced-RTMP audio init (SequenceStart, MultichannelConfig,
            // ModEx, or Multitrack-with-init-inner). Multi-track streams
            // (Twitch VOD Track) need every track's init packet replayed
            // when an FFmpeg forwarder respawns mid-stream.
            if is_audio_init_packet(&data) {
                let mut sh = state.source_sequence_headers(source_for_publish(*publish_kind)).lock().unwrap();
                let sh = sh.get_or_insert_with(SequenceHeaders::empty);
                cache_audio_init(&mut sh.audio, &data, tag.clone());
                let fmt = (data[0] & 0xF0) >> 4;
                let pt  = data[0] & 0x0F;
                if fmt == 0x9 {
                    state.log.info(&format!(
                        "[RTMP] Cached enhanced-audio init (packetType={}, {} init packets total)",
                        pt, sh.audio.len(),
                    ));
                }
            }

            write_to_buffer(state, *publish_kind, tag);
        }

        _ => {} // PingRequest, AckWindowSize, etc. — handled by rml_rtmp internally
    }

    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

fn collect_outbound(results: Vec<ServerSessionResult>, outbound: &mut Vec<Vec<u8>>) {
    for r in results {
        if let ServerSessionResult::OutboundResponse(p) = r {
            outbound.push(p.bytes);
        }
    }
}

async fn write_results(
    stream:  &mut TcpStream,
    results: Vec<ServerSessionResult>,
) -> anyhow::Result<()> {
    for r in results {
        if let ServerSessionResult::OutboundResponse(p) = r {
            stream.write_all(&p.bytes).await?;
        }
    }
    Ok(())
}

/// Push an audio init packet into the cache, deduplicating by the first two
/// bytes of the FLV audio payload.
///
/// Two bytes is enough to disambiguate every init flavour we care about:
///   - Classic AAC seq header   → 0xAF 0x00
///   - Enhanced single-track    → 0x90/0x94/0x97 ... (fmt=9 + AudioPacketType in low nibble)
///   - Enhanced multitrack init → 0x95 + (AvMultitrackType<<4 | innerPacketType)
///
/// If OBS resends the same flavour (e.g. on stream restart) we replace the
/// stored entry instead of letting the cache grow unboundedly. Cap at 8 just
/// in case a misbehaving client invents new packet shapes.
fn cache_audio_init(cache: &mut Vec<Bytes>, payload: &[u8], full_tag: Bytes) {
    if payload.len() < 2 { return; }
    // The cached entry is the FULL FLV tag (header + payload + previous-tag-size).
    // The 12th byte of the FLV tag is payload[0]; the 13th is payload[1].
    let key = (payload[0], payload[1]);
    for slot in cache.iter_mut() {
        if slot.len() >= 13 && (slot[11], slot[12]) == key {
            *slot = full_tag;
            return;
        }
    }
    if cache.len() < 8 {
        cache.push(full_tag);
    }
}

fn write_to_buffer(state: &AppState, publish_kind: PublishKind, tag: Bytes) {
    let source = source_for_publish(publish_kind);
    let to_forward = match source {
        crate::state::StreamSource::Primary => {
            let mut buf = state.buffer.lock().unwrap();
            buf.write(tag)
        }
        crate::state::StreamSource::VodSafe => {
            let mut buf = state.vodsafe_buffer.lock().unwrap();
            buf.write(tag)
        }
    };
    if let Some(chunk) = to_forward {
        match source {
            crate::state::StreamSource::Primary => state.forward_chunk(chunk),
            crate::state::StreamSource::VodSafe => state.forward_vodsafe_chunk(chunk),
        }
    }
}

fn update_ingest_time(state: &AppState) {
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    state.last_ingest_ms.store(ms, Ordering::Relaxed);
}

// ──────────────────────────────────────────────────────────────────────────────
// AMF0 onMetaData encoder
// ──────────────────────────────────────────────────────────────────────────────

fn encode_on_metadata(meta: &rml_rtmp::sessions::StreamMetadata) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();

    // AMF0 string "onMetaData"
    amf0_write_string(&mut buf, "onMetaData");

    // ECMA Array marker + count placeholder
    buf.push(0x08); // ECMA Array type
    let count_pos = buf.len();
    buf.extend_from_slice(&0u32.to_be_bytes()); // count — fill in later

    let mut count = 0u32;

    if let Some(w) = meta.video_width {
        amf0_write_kv_number(&mut buf, "width", w as f64);
        count += 1;
    }
    if let Some(h) = meta.video_height {
        amf0_write_kv_number(&mut buf, "height", h as f64);
        count += 1;
    }
    if let Some(fps) = meta.video_frame_rate {
        amf0_write_kv_number(&mut buf, "framerate", fps as f64);
        count += 1;
    }
    if let Some(vbr) = meta.video_bitrate_kbps {
        amf0_write_kv_number(&mut buf, "videodatarate", vbr as f64);
        count += 1;
    }
    if let Some(vc) = meta.video_codec_id {
        amf0_write_kv_number(&mut buf, "videocodecid", vc as f64);
        count += 1;
    }
    if let Some(abr) = meta.audio_bitrate_kbps {
        amf0_write_kv_number(&mut buf, "audiodatarate", abr as f64);
        count += 1;
    }
    if let Some(asr) = meta.audio_sample_rate {
        amf0_write_kv_number(&mut buf, "audiosamplerate", asr as f64);
        count += 1;
    }
    if let Some(ac) = meta.audio_codec_id {
        amf0_write_kv_number(&mut buf, "audiocodecid", ac as f64);
        count += 1;
    }
    if let Some(stereo) = meta.audio_is_stereo {
        amf0_write_kv_bool(&mut buf, "stereo", stereo);
        count += 1;
    }
    if let Some(ref enc) = meta.encoder {
        amf0_write_kv_string(&mut buf, "encoder", enc);
        count += 1;
    }

    // Fill in count
    let count_bytes = count.to_be_bytes();
    buf[count_pos..count_pos + 4].copy_from_slice(&count_bytes);

    // Object end marker
    buf.extend_from_slice(&[0x00, 0x00, 0x09]);

    buf
}

fn amf0_write_string(buf: &mut Vec<u8>, s: &str) {
    buf.push(0x02);
    let len = s.len() as u16;
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn amf0_write_key(buf: &mut Vec<u8>, key: &str) {
    let len = key.len() as u16;
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(key.as_bytes());
}

fn amf0_write_kv_number(buf: &mut Vec<u8>, key: &str, val: f64) {
    amf0_write_key(buf, key);
    buf.push(0x00); // number type
    buf.extend_from_slice(&val.to_bits().to_be_bytes());
}

fn amf0_write_kv_bool(buf: &mut Vec<u8>, key: &str, val: bool) {
    amf0_write_key(buf, key);
    buf.push(0x01);
    buf.push(val as u8);
}

fn amf0_write_kv_string(buf: &mut Vec<u8>, key: &str, val: &str) {
    amf0_write_key(buf, key);
    amf0_write_string(buf, val);
}

#[cfg(test)]
mod tests {
    use super::PublishKind;

    #[test]
    fn vodsafe_publish_detection_accepts_aitum_key_or_path_variants() {
        assert_eq!(PublishKind::from_publish("live", "vodsafe"), PublishKind::VodSafe);
        assert_eq!(PublishKind::from_publish("vodsafe", "anything"), PublishKind::VodSafe);
        assert_eq!(PublishKind::from_publish("live/vodsafe", "anything"), PublishKind::VodSafe);
        assert_eq!(PublishKind::from_publish("VOD-SAFE", "anything"), PublishKind::VodSafe);
        assert_eq!(PublishKind::from_publish("live", "vod_safe"), PublishKind::VodSafe);
    }

    #[test]
    fn normal_live_publish_stays_primary() {
        assert_eq!(PublishKind::from_publish("live", "live_123"), PublishKind::Primary);
    }

    #[test]
    fn relay_publish_is_not_special() {
        assert_eq!(
            PublishKind::from_publish("relay", "antisnipe"),
            PublishKind::Primary
        );
    }
}
