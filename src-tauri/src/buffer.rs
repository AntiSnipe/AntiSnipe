use bytes::Bytes;
use std::time::Instant;

// ──────────────────────────────────────────────────────────────────────────────
// Types
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum DelayState {
    Live,
    Armed,
    Delayed,
}

impl DelayState {
    pub fn as_str(&self) -> &'static str {
        match self {
            DelayState::Live    => "LIVE",
            DelayState::Armed   => "ARMED",
            DelayState::Delayed => "DELAYED",
        }
    }
}

pub struct BufferChunk {
    pub data: Bytes,
    pub timestamp: Instant,
}

// ──────────────────────────────────────────────────────────────────────────────
// ShadowBuffer
// ──────────────────────────────────────────────────────────────────────────────

pub struct ShadowBuffer {
    /// All stored chunks.  start_index is the first valid one.
    pub chunks: Vec<BufferChunk>,
    /// Index into `chunks` of the oldest valid chunk (absolute).
    pub start_index: usize,
    /// Absolute index of the next chunk to forward.
    pub read_index: usize,
    pub state: DelayState,
    pub current_delay_ms: u64,
    pub armed_delay_ms: u64,
    pub max_duration_ms: u64,
    pub max_size_bytes: usize,
    pub total_bytes: usize,
    pub last_write_time: Option<Instant>,
    /// Set when a new stream arrives so consumers can re-send sequence headers.
    pub sequence_reset: bool,
}

impl ShadowBuffer {
    pub fn new(max_duration_sec: u64) -> Self {
        let clamped = max_duration_sec.clamp(30, 300);
        let max_size = std::cmp::max(100 * 1024 * 1024, clamped as usize * 2 * 1024 * 1024);
        let max_size = max_size.min(2 * 1024 * 1024 * 1024);
        Self {
            chunks: Vec::new(),
            start_index: 0,
            read_index: 0,
            state: DelayState::Live,
            current_delay_ms: 0,
            armed_delay_ms: 0,
            max_duration_ms: clamped * 1000,
            max_size_bytes: max_size,
            total_bytes: 0,
            last_write_time: None,
            sequence_reset: false,
        }
    }

    // ──────────────────────────────────────────────────
    // Write a chunk.  Returns Some(data) if it should be
    // forwarded immediately (LIVE / ARMED state).
    // ──────────────────────────────────────────────────
    pub fn write(&mut self, data: Bytes) -> Option<Bytes> {
        let now = Instant::now();

        // Stale-stream detection: clear if last write > 10 s ago
        if let Some(lw) = self.last_write_time {
            if now.duration_since(lw).as_secs() > 10 {
                self.clear();
                self.sequence_reset = true;
            }
        }
        self.last_write_time = Some(now);

        let size = data.len();
        self.chunks.push(BufferChunk { data: data.clone(), timestamp: now });
        self.total_bytes += size;

        self.trim_buffer();

        match self.state {
            DelayState::Live | DelayState::Armed => {
                self.read_index = self.chunks.len();
                Some(data)
            }
            DelayState::Delayed => None,
        }
    }

    // ──────────────────────────────────────────────────
    // tick() — call every 10 ms.  Returns chunks that
    // are now old enough to forward (DELAYED state only).
    // ──────────────────────────────────────────────────
    pub fn tick(&mut self) -> Vec<Bytes> {
        if self.state != DelayState::Delayed {
            return vec![];
        }
        // Clamp read_index into valid range
        if self.read_index < self.start_index {
            self.read_index = self.start_index;
        }
        if self.read_index > self.chunks.len() {
            self.read_index = self.chunks.len();
        }

        let now = Instant::now();
        let cutoff = now
            .checked_sub(std::time::Duration::from_millis(self.current_delay_ms))
            .unwrap_or(now);

        let mut out = Vec::new();
        while self.read_index < self.chunks.len() {
            if self.chunks[self.read_index].timestamp <= cutoff {
                out.push(self.chunks[self.read_index].data.clone());
                self.read_index += 1;
            } else {
                break;
            }
        }
        out
    }

    // ──────────────────────────────────────────────────
    // Trim old / oversized chunks from the front.
    // ──────────────────────────────────────────────────
    fn trim_buffer(&mut self) {
        let now = Instant::now();
        let cutoff = now
            .checked_sub(std::time::Duration::from_millis(self.max_duration_ms))
            .unwrap_or(now);

        // Trim by age
        while self.start_index < self.chunks.len() {
            if self.chunks[self.start_index].timestamp < cutoff {
                self.total_bytes = self.total_bytes.saturating_sub(self.chunks[self.start_index].data.len());
                // Release memory immediately — replace with empty slice
                self.chunks[self.start_index].data = Bytes::new();
                self.start_index += 1;
            } else {
                break;
            }
        }

        // Trim by size
        while self.total_bytes > self.max_size_bytes && self.start_index < self.chunks.len() {
            self.total_bytes = self.total_bytes.saturating_sub(self.chunks[self.start_index].data.len());
            self.chunks[self.start_index].data = Bytes::new();
            self.start_index += 1;
        }

        // Compact: remove dead prefix entries when there are enough
        if self.start_index > 100 {
            let old_start = self.start_index;
            self.chunks.drain(0..old_start);
            // Adjust absolute indices
            self.read_index = self.read_index.saturating_sub(old_start);
            self.start_index = 0;
        }

        // Clamp read_index
        if self.read_index < self.start_index {
            self.read_index = self.start_index;
        }
        if self.read_index > self.chunks.len() {
            self.read_index = self.chunks.len();
        }
    }

    // ──────────────────────────────────────────────────
    // Buffer duration in ms (from oldest valid chunk to newest)
    // ──────────────────────────────────────────────────
    pub fn buffered_duration_ms(&self) -> u64 {
        if self.start_index >= self.chunks.len() {
            return 0;
        }
        let oldest = self.chunks[self.start_index].timestamp;
        let newest = self.chunks[self.chunks.len() - 1].timestamp;
        newest.duration_since(oldest).as_millis() as u64
    }

    // ──────────────────────────────────────────────────
    // Arm a delay value.  Stays LIVE until apply_armed_delay().
    // ──────────────────────────────────────────────────
    pub fn arm_delay(&mut self, delay_ms: u64) {
        // The tick reader needs at least one second of headroom over the
        // requested delay — otherwise trim evicts chunks before tick can
        // forward them (the "60s on a 60s buffer" deadlock).  Grow the
        // buffer ceiling on demand instead of silently clamping the delay,
        // so the user gets the delay they actually asked for.
        let needed = delay_ms.saturating_add(1000);
        let hard_cap = 300_000; // matches the clamp in ShadowBuffer::new
        if needed > self.max_duration_ms {
            self.max_duration_ms = needed.min(hard_cap);
            self.max_size_bytes = std::cmp::max(
                100 * 1024 * 1024,
                (self.max_duration_ms / 1000) as usize * 2 * 1024 * 1024,
            )
            .min(2 * 1024 * 1024 * 1024);
        }
        // Final safety: never let the armed delay exceed what the buffer
        // can actually hold (only relevant if delay_ms > 300 s).
        let safe_cap = self.max_duration_ms.saturating_sub(1000);
        self.armed_delay_ms = delay_ms.min(safe_cap);
        if self.state == DelayState::Live {
            self.state = DelayState::Armed;
        }
    }

    // ──────────────────────────────────────────────────
    // Apply the armed delay if buffer has enough content.
    // Returns true on success.
    // ──────────────────────────────────────────────────
    pub fn apply_armed_delay(&mut self) -> bool {
        // arm_delay() has already grown max_duration_ms to delay + 1 s
        // (or capped at the 300 s hard limit), so the apply path no
        // longer needs to clamp.  Trim now evicts chunks at delay + 1 s,
        // leaving the tick reader a full second of headroom.
        let buffered = self.buffered_duration_ms();
        if self.armed_delay_ms > buffered + 1000 {
            return false;
        }

        let now = Instant::now();
        let target = now
            .checked_sub(std::time::Duration::from_millis(self.armed_delay_ms))
            .unwrap_or(now);

        // Find closest chunk to target timestamp
        let mut best = self.start_index;
        let mut best_diff = u128::MAX;
        for i in self.start_index..self.chunks.len() {
            let ts = self.chunks[i].timestamp;
            let diff = if ts > target {
                ts.duration_since(target).as_millis()
            } else {
                target.duration_since(ts).as_millis()
            };
            if diff < best_diff {
                best_diff = diff;
                best = i;
            }
        }

        // Walk back to the nearest video keyframe at or before the target
        // chunk.  Starting mid-GOP means the decoder receives P-frames without
        // their reference I-frame, producing heavy compression artifacts.
        let keyframe_start = (self.start_index..=best)
            .rev()
            .find(|&i| is_video_keyframe(&self.chunks[i].data))
            .unwrap_or(best);

        self.read_index = keyframe_start;
        self.state = DelayState::Delayed;
        self.current_delay_ms = self.armed_delay_ms;
        self.armed_delay_ms = 0;
        true
    }

    // ──────────────────────────────────────────────────
    // skip_to_live — transition the state machine back to
    // Live but *preserve the buffered chunks* so the user
    // can re-arm a large delay immediately without waiting
    // for the buffer to refill.
    //
    // New live chunks will pass through `write()` as normal
    // (it fast-forwards `read_index` to the end of the
    // chunks vec on every Live/Armed write), and old
    // chunks age out naturally via `trim_buffer()`.
    //
    // Callers that genuinely need a fresh buffer (stream
    // end, OBS disconnect) should call `clear()` instead.
    // ──────────────────────────────────────────────────
    pub fn skip_to_live(&mut self) {
        self.state = DelayState::Live;
        self.current_delay_ms = 0;
        self.armed_delay_ms   = 0;
        // `read_index` and `last_write_time` are intentionally left
        // as-is.  The next `write()` resets `read_index` to the end
        // of the chunks vec; `last_write_time` is needed for the
        // 10-second stale-stream auto-clear.
    }

    // ──────────────────────────────────────────────────
    // set_delay — convenience wrapper.
    // ──────────────────────────────────────────────────
    pub fn set_delay(&mut self, delay_ms: u64) {
        if delay_ms == 0 {
            self.skip_to_live();
            return;
        }
        self.arm_delay(delay_ms);
        // Apply immediately if buffer is ready
        if self.buffered_duration_ms() + 1000 >= delay_ms {
            self.apply_armed_delay();
        }
    }

    // ──────────────────────────────────────────────────
    // clear — reset everything.
    // ──────────────────────────────────────────────────
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.start_index = 0;
        self.read_index = 0;
        self.state = DelayState::Live;
        self.current_delay_ms = 0;
        self.armed_delay_ms = 0;
        self.total_bytes = 0;
        self.last_write_time = None;
    }

    pub fn can_apply_delay(&self) -> bool {
        self.armed_delay_ms > 0
            && self.buffered_duration_ms() + 1000 >= self.armed_delay_ms
    }

    pub fn percentage_filled(&self) -> f64 {
        if self.max_duration_ms == 0 {
            return 0.0;
        }
        let pct = (self.buffered_duration_ms() as f64 / self.max_duration_ms as f64) * 100.0;
        pct.min(100.0)
    }
}

// ──────────────────────────────────────────────────────────────────────────────

/// Returns true if `chunk` is a video IDR keyframe (not a sequence header).
/// FLV video tag layout: byte 0 = tag type (0x09), bytes 1–10 = header,
/// byte 11 = (FrameType<<4)|CodecID, byte 12 = AVC packet type.
/// FrameType=1 means keyframe; AVC packet type 1 means NALU data (not config).
fn is_video_keyframe(chunk: &Bytes) -> bool {
    chunk.len() >= 13
        && chunk[0] == 0x09              // video tag
        && (chunk[11] & 0xF0) == 0x10   // FrameType = 1 (keyframe)
        && chunk[12] != 0x00            // not an AVC/HEVC sequence header
}
