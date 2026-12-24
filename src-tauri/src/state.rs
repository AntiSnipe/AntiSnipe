use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64},
    Arc, Mutex,
};

use bytes::{Bytes, BytesMut};
use tauri::AppHandle;
use tokio::sync::broadcast;

use crate::buffer::ShadowBuffer;
use crate::destinations::StreamDestination;
use crate::ffmpeg::ForwarderHandle;
use crate::logging::Logger;

// ──────────────────────────────────────────────────────────────────────────────

pub const CHUNK_TX_CAP: usize = 2048;
pub const SSE_TX_CAP:   usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSource {
    Primary,
    VodSafe,
}

/// SSE event forwarded to /overlay/events subscribers.
#[derive(Clone, Debug)]
pub struct SseEvent {
    pub name: String,
    pub data: String,
}

/// Optional cached sequence headers so respawned FFmpeg processes get a
/// complete FLV stream from the start.
///
/// `audio` is a vector to support Enhanced RTMP multi-track audio (Twitch
/// VOD Track), where each track has its own SequenceStart packet. Classic
/// single-track AAC streams put a single tag here; multi-track streams may
/// hold one Multitrack init packet that carries init data for every track.
pub struct SequenceHeaders {
    pub script: Option<Bytes>,
    pub video:  Option<Bytes>,
    pub audio:  Vec<Bytes>,
}

impl SequenceHeaders {
    pub fn empty() -> Self {
        Self { script: None, video: None, audio: Vec::new() }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// TsRebaser — keeps the outbound FLV tag timestamps monotonic across delay
// transitions so Restream's transcoder (and any downstream it feeds) never
// sees a backward PTS and therefore never needs a reconnect.
//
// It sits between `ShadowBuffer` output and the broadcast channel, rewriting
// the 32-bit timestamp field of every FLV tag by a running offset.  Sequence
// headers (AVC / AAC config, onMetaData) are left untouched — their TS=0 is
// required by the FLV spec and those tags are codec metadata, not media.
// ──────────────────────────────────────────────────────────────────────────────

pub struct TsRebaser {
    /// Milliseconds added to every incoming tag's timestamp to produce
    /// the outbound timestamp.  Starts at 0; updated on every re-anchor.
    offset:          i64,
    /// Highest outbound timestamp emitted so far, for continuity after
    /// a re-anchor.
    last_output_ts:  Option<u32>,
    /// When true, the next media tag anchors a new offset so the
    /// outbound stream continues from `last_output_ts`.
    pending_anchor:  bool,
}

impl TsRebaser {
    pub fn new() -> Self {
        Self { offset: 0, last_output_ts: None, pending_anchor: false }
    }

    /// OBS disconnected or stream restarted — drop all state so the next
    /// session starts from a fresh timeline.
    pub fn reset(&mut self) {
        self.offset = 0;
        self.last_output_ts = None;
        self.pending_anchor = false;
    }

    /// Called on a delay transition.  The next media tag seen will
    /// establish a new offset so the outbound timestamp stream stays
    /// monotonic with whatever we last emitted.
    pub fn request_rebase(&mut self) {
        self.pending_anchor = true;
    }

    /// True if at least one media tag has gone out since the last
    /// `reset()`.  The FFmpeg forwarder uses this to decide whether
    /// a fresh spawn is mid-stream (replay cached sequence headers)
    /// or the very first spawn of the session (the broadcast will
    /// deliver them, so replaying produces duplicates → Twitch #3000).
    pub fn has_emitted_media(&self) -> bool {
        self.last_output_ts.is_some()
    }

    /// Rewrite the FLV tag's timestamp so outbound TS stays monotonic.
    /// Returns a new `Bytes` — the input is left untouched.  Sequence
    /// headers pass through unchanged (their TS must stay 0).
    pub fn rewrite(&mut self, tag: &Bytes) -> Bytes {
        if tag.len() < 12 {
            return tag.clone();
        }
        let tag_type = tag[0];

        // Leave codec metadata / onMetaData alone — those tags carry
        // TS=0 by convention and don't move the timeline forward.
        if is_sequence_header(tag_type, &tag[11..]) {
            return tag.clone();
        }

        let orig_ts = read_flv_ts(tag);

        if self.pending_anchor {
            // Only consume the anchor when the timestamp would actually jump
            // by more than one second in either direction.  In-flight live
            // chunks that arrived at write_to_buffer just before the state
            // transition have a delta of ~16–33 ms (one frame), so they pass
            // through cleanly without stealing the anchor.  The first real
            // post-transition chunk (delayed = big backward jump; skip-to-live
            // = big forward jump) has a delta of delay_ms and will trigger the
            // anchor correctly.
            let would_be = (orig_ts as i64).saturating_add(self.offset);
            let last     = self.last_output_ts.map_or(0i64, |t| t as i64);
            if (would_be - last).abs() > 1_000 {
                let target = self.last_output_ts.map(|t| t.wrapping_add(1)).unwrap_or(orig_ts);
                self.offset = (target as i64) - (orig_ts as i64);
                self.pending_anchor = false;
            }
        }

        let new_ts_i64 = (orig_ts as i64).saturating_add(self.offset);
        let new_ts = if new_ts_i64 < 0 { 0 } else { (new_ts_i64 as u64 & 0xFFFF_FFFF) as u32 };

        // Track the highest outbound TS so future re-anchors continue
        // from here.  Because audio and video interleave with slightly
        // different timestamps, we keep the max across streams.
        match self.last_output_ts {
            Some(prev) if new_ts > prev => self.last_output_ts = Some(new_ts),
            None                        => self.last_output_ts = Some(new_ts),
            _ => {}
        }

        write_flv_ts(tag, new_ts)
    }
}

fn is_sequence_header(tag_type: u8, data: &[u8]) -> bool {
    if data.len() < 2 { return false; }
    match tag_type {
        // onMetaData script tag — always leave at TS=0
        0x12 => true,
        // Video: FrameType<<4 | CodecID, then AVC packet type (0x00 = seq header)
        0x09 => (data[0] == 0x17 || data[0] == 0x27) && data[1] == 0x00,
        // Audio: classic AAC seq header OR Enhanced-RTMP audio init packet.
        0x08 => is_audio_init_packet(data),
        _    => false,
    }
}

/// Detect FLV audio tags that carry codec init / configuration (vs media).
/// Recognises classic AAC sequence headers AND Enhanced-RTMP audio init
/// (SequenceStart, MultichannelConfig, ModEx, and Multitrack-with-init-inner).
/// These tags must keep their original TS=0 through the rebaser, and they
/// must be cached + replayed when an FFmpeg forwarder respawns mid-stream.
pub fn is_audio_init_packet(data: &[u8]) -> bool {
    if data.len() < 2 { return false; }
    let fmt = (data[0] & 0xF0) >> 4;
    if fmt == 0xA {
        // Classic AAC: AACPacketType (data[1]) == 0 → AudioSpecificConfig
        return data[1] == 0x00;
    }
    if fmt == 0x9 {
        // Enhanced RTMP audio. Low nibble is AudioPacketType:
        //   0=SequenceStart, 4=MultichannelConfig, 7=ModEx → init.
        //   5=Multitrack → inspect inner packet type at data[1] low nibble.
        let pt = data[0] & 0x0F;
        match pt {
            0 | 4 | 7 => return true,
            5 => {
                // Multitrack frame: data[1] = AvMultitrackType<<4 | innerPacketType
                let inner = data[1] & 0x0F;
                return matches!(inner, 0 | 4 | 7);
            }
            _ => return false,
        }
    }
    false
}

fn read_flv_ts(tag: &[u8]) -> u32 {
    let lo = ((tag[4] as u32) << 16) | ((tag[5] as u32) << 8) | (tag[6] as u32);
    let hi = (tag[7] as u32) << 24;
    hi | lo
}

fn write_flv_ts(tag: &Bytes, new_ts: u32) -> Bytes {
    let mut buf = BytesMut::from(tag.as_ref());
    buf[4] = ((new_ts >> 16) & 0xFF) as u8;
    buf[5] = ((new_ts >>  8) & 0xFF) as u8;
    buf[6] = ( new_ts        & 0xFF) as u8;
    buf[7] = ((new_ts >> 24) & 0xFF) as u8;
    buf.freeze()
}

// ──────────────────────────────────────────────────────────────────────────────

pub struct AppState {
    pub buffer:           Arc<Mutex<ShadowBuffer>>,
    pub vodsafe_buffer:   Arc<Mutex<ShadowBuffer>>,
    pub destinations:     Arc<Mutex<Vec<StreamDestination>>>,
    pub forwarders:       Arc<Mutex<Vec<ForwarderHandle>>>,
    pub log:              Arc<Logger>,
    /// Every chunk that should be forwarded is sent here.
    /// FFmpeg tasks each hold a broadcast::Receiver.
    pub chunk_tx:         broadcast::Sender<Bytes>,
    pub vodsafe_chunk_tx: broadcast::Sender<Bytes>,
    pub sse_tx:           broadcast::Sender<SseEvent>,
    pub rtmp_port:        u16,
    pub app_data_dir:     PathBuf,
    pub streaming_active: Arc<AtomicBool>,
    pub vodsafe_ingest_active: Arc<AtomicBool>,
    /// Wall-clock ms of last ingest write (for health monitoring).
    pub last_ingest_ms:   Arc<AtomicU64>,
    /// Rewrites FLV tag timestamps so the outbound stream stays monotonic
    /// across delay transitions — no reconnect, no transcoder reset.
    pub ts_rebaser:       Arc<Mutex<TsRebaser>>,
    pub vodsafe_ts_rebaser: Arc<Mutex<TsRebaser>>,
    pub sequence_headers: Arc<Mutex<Option<SequenceHeaders>>>,
    pub vodsafe_sequence_headers: Arc<Mutex<Option<SequenceHeaders>>>,
    /// The stream key OBS sent in its last `publish` command.
    /// Used as the Twitch stream key when no destinations are explicitly configured.
    pub obs_stream_key: Arc<Mutex<Option<String>>>,
    /// Resolved path to the FFmpeg binary (bundled or system).
    pub ffmpeg_path: String,
    /// Handle used to emit Tauri events (e.g. streaming-active) to the frontend.
    pub app_handle: AppHandle,
}

impl AppState {
    pub fn new(
        app_data_dir: PathBuf,
        rtmp_port:    u16,
        buffer_sec:   u64,
        log:          Arc<Logger>,
        destinations: Vec<StreamDestination>,
        ffmpeg_path:  String,
        app_handle:   AppHandle,
    ) -> Arc<Self> {
        let (chunk_tx, _) = broadcast::channel(CHUNK_TX_CAP);
        let (vodsafe_chunk_tx, _) = broadcast::channel(CHUNK_TX_CAP);
        let (sse_tx, _)   = broadcast::channel(SSE_TX_CAP);

        Arc::new(Self {
            buffer:           Arc::new(Mutex::new(ShadowBuffer::new(buffer_sec))),
            vodsafe_buffer:   Arc::new(Mutex::new(ShadowBuffer::new(buffer_sec))),
            destinations:     Arc::new(Mutex::new(destinations)),
            forwarders:       Arc::new(Mutex::new(Vec::new())),
            log,
            chunk_tx,
            vodsafe_chunk_tx,
            sse_tx,
            rtmp_port,
            app_data_dir,
            streaming_active: Arc::new(AtomicBool::new(false)),
            vodsafe_ingest_active: Arc::new(AtomicBool::new(false)),
            last_ingest_ms:   Arc::new(AtomicU64::new(0)),
            ts_rebaser:       Arc::new(Mutex::new(TsRebaser::new())),
            vodsafe_ts_rebaser: Arc::new(Mutex::new(TsRebaser::new())),
            sequence_headers: Arc::new(Mutex::new(None)),
            vodsafe_sequence_headers: Arc::new(Mutex::new(None)),
            obs_stream_key:   Arc::new(Mutex::new(None)),
            ffmpeg_path,
            app_handle,
        })
    }

    /// Rewrite timestamps + broadcast a chunk to all subscribed FFmpeg
    /// forwarder tasks.  Every outbound tag passes through the rebaser,
    /// so the outbound FLV timestamp stream stays monotonic regardless
    /// of what the source buffer is doing (delay apply/skip/set).
    pub fn forward_chunk(&self, chunk: Bytes) {
        self.forward_source_chunk(StreamSource::Primary, chunk);
    }

    pub fn forward_vodsafe_chunk(&self, chunk: Bytes) {
        self.forward_source_chunk(StreamSource::VodSafe, chunk);
    }

    pub fn source_rebaser(&self, source: StreamSource) -> &Arc<Mutex<TsRebaser>> {
        match source {
            StreamSource::Primary => &self.ts_rebaser,
            StreamSource::VodSafe => &self.vodsafe_ts_rebaser,
        }
    }

    pub fn source_sequence_headers(
        &self,
        source: StreamSource,
    ) -> &Arc<Mutex<Option<SequenceHeaders>>> {
        match source {
            StreamSource::Primary => &self.sequence_headers,
            StreamSource::VodSafe => &self.vodsafe_sequence_headers,
        }
    }

    fn forward_source_chunk(&self, source: StreamSource, chunk: Bytes) {
        let (rebaser, tx) = match source {
            StreamSource::Primary => (&self.ts_rebaser, &self.chunk_tx),
            StreamSource::VodSafe => (&self.vodsafe_ts_rebaser, &self.vodsafe_chunk_tx),
        };
        let rewritten = {
            let mut r = rebaser.lock().unwrap();
            r.rewrite(&chunk)
        };
        let _ = tx.send(rewritten);
    }
}
