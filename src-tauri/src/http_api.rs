/// Axum HTTP control API — runs on 127.0.0.1:3737.
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Response,
    },
    routing::{get, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio_stream::{wrappers::BroadcastStream, StreamExt};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

use crate::destinations::{is_retired_platform, save_destinations, AudioMode, StreamDestination};
use crate::state::{AppState, SseEvent};

type S = Arc<AppState>;

// ──────────────────────────────────────────────────────────────────────────────
// Origin allowlist
//
// The control API binds to 127.0.0.1, but any website the user's browser visits
// can still reach 127.0.0.1 from inside the browser. Two layers keep foreign
// origins out:
//   1. CORS restricted to these origins — stops a malicious page from *reading*
//      responses (e.g. GET /destinations, which contains stream keys) and blocks
//      preflighted cross-origin writes.
//   2. A server-side Origin check on every mutating endpoint — bodyless POSTs are
//      CORS "simple requests" whose side effect runs regardless of the CORS
//      response, so CORS alone can't stop them.
// ──────────────────────────────────────────────────────────────────────────────

/// Origins used by Tauri's Windows WebView. Packaged builds normally use
/// `tauri.localhost`; the runtime asset server used by the current Tauri/WebView2
/// stack uses loopback port 1430. Both forms are first-party app origins.
const WEBVIEW_ORIGINS: [&str; 4] = [
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://127.0.0.1:1430",
    "http://localhost:1430",
];

fn vodsafe_status(active: bool) -> (&'static str, &'static str) {
    if active {
        ("connected", "OBS helper connected")
    } else {
        ("waiting", "Waiting for OBS helper")
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Cross-origin CSRF guard
// ──────────────────────────────────────────────────────────────────────────────

/// Rejects state-changing requests that carry a foreign `Origin` header.
///
/// CORS alone does NOT stop CSRF here: bodyless POSTs (`/delay/skip`,
/// `/delay/apply`) are "simple requests" whose side effect runs regardless of the CORS response. Browsers always attach `Origin` on
/// POST/PUT/DELETE and page JS cannot forge it, so checking it server-side
/// closes those holes.
///
/// - A missing `Origin` (native tooling, curl, non-browser callers) is allowed;
///   only a present-and-foreign origin is rejected. A browser page cannot omit
///   `Origin` on these methods, so this doesn't reopen the CSRF vector.
async fn guard_mutating_origin(req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).map(|o| o.as_bytes());
    if !mutation_origin_allowed(req.method(), origin) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error":   "forbidden_origin",
                "message": "This endpoint is not reachable from external web origins.",
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Pure decision for [`guard_mutating_origin`] — kept separate so it can be
/// unit-tested without HTTP plumbing. Returns `true` if the request should be
/// allowed to proceed.
fn mutation_origin_allowed(method: &Method, origin: Option<&[u8]>) -> bool {
    let is_mutating = matches!(*method, Method::POST | Method::PUT | Method::DELETE);
    // Reads are protected by CORS response-gating, not this guard.
    if !is_mutating {
        return true;
    }
    match origin {
        // A present Origin must be one of the webview origins. Browsers can't
        // forge it, so a foreign site's fetch is rejected here.
        Some(o) => WEBVIEW_ORIGINS.iter().any(|w| o == w.as_bytes()),
        // No Origin = not a browser page (curl, native tooling). Browsers always
        // attach Origin on these methods, so allowing this can't be a CSRF path.
        None => true,
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Server entry
// ──────────────────────────────────────────────────────────────────────────────

pub async fn start_http_server(state: Arc<AppState>) -> anyhow::Result<()> {
    // Reflect only known-good origins. A foreign page can still *send* requests
    // (CORS is browser-enforced), but it can't read the responses — which is what
    // closes the stream-key/diagnostics-log leak.
    let allowed_origins: Vec<HeaderValue> = WEBVIEW_ORIGINS
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(allowed_origins))
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers(Any);

    let app = Router::new()
        // Delay
        .route("/delay",         get(get_delay).post(post_delay))
        .route("/delay/arm",     post(post_delay_arm))
        .route("/delay/apply",   post(post_delay_apply))
        .route("/delay/skip",    post(post_delay_skip))
        // Buffer
        .route("/buffer/status", get(get_buffer_status))
        // Server info
        .route("/server-info",   get(get_server_info))
        // Destinations
        .route("/destinations",            get(get_destinations).post(post_destination))
        .route("/destinations/:id",        put(put_destination).delete(delete_destination))
        // Forwarder health (per-destination status dots in the UI)
        .route("/forwarders/status",       get(get_forwarders_status))
        // Diagnostics
        .route("/diagnostics/logs",  get(get_logs))
        .route("/diagnostics/probe", post(post_probe))
        // Overlay
        .route("/overlay/events", get(get_sse))
        .route("/overlay",        get(get_overlay_html))
        // Order: guard runs after CORS in the stack (CORS is outermost, so it
        // still answers preflight OPTIONS), but the guard always executes for
        // real mutating requests and short-circuits foreign origins.
        .layer(axum::middleware::from_fn(guard_mutating_origin))
        .layer(cors)
        .with_state(Arc::clone(&state));

    let addr = SocketAddr::from(([127, 0, 0, 1], 3737));
    state.log.info(&format!("[HTTP] Listening on {}", addr));

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// Response helpers
// ──────────────────────────────────────────────────────────────────────────────

fn ok<T: Serialize>(v: T) -> Json<serde_json::Value> {
    Json(serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
}

fn delay_state_json(state: &AppState) -> serde_json::Value {
    let buf = state.buffer.lock().unwrap();
    serde_json::json!({
        "delayMs":       buf.current_delay_ms,
        "armedDelayMs":  buf.armed_delay_ms,
        "state":         buf.state.as_str(),
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /delay
// ──────────────────────────────────────────────────────────────────────────────

async fn get_delay(State(s): State<S>) -> impl IntoResponse {
    ok(delay_state_json(&s))
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /delay
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PostDelayBody {
    #[serde(rename = "delayMs")]
    delay_ms: u64,
    #[serde(rename = "armOnly", default)]
    arm_only: bool,
}

async fn post_delay(State(s): State<S>, Json(body): Json<PostDelayBody>) -> impl IntoResponse {
    let (applied, can_apply, delay_ms, armed_ms, st) = {
        let mut buf = s.buffer.lock().unwrap();
        let was_delayed = buf.state == crate::buffer::DelayState::Delayed;
        if body.arm_only {
            buf.arm_delay(body.delay_ms);
            s.vodsafe_buffer.lock().unwrap().arm_delay(body.delay_ms);
            (false, buf.can_apply_delay(), buf.current_delay_ms, buf.armed_delay_ms, buf.state.as_str().to_string())
        } else {
            buf.set_delay(body.delay_ms);
            s.vodsafe_buffer.lock().unwrap().set_delay(body.delay_ms);
            let is_delayed = buf.state == crate::buffer::DelayState::Delayed;
            if is_delayed || was_delayed {
                // Rebase inside the lock so no tick-loop chunks escape
                // with backward timestamps before the anchor is set.
                s.ts_rebaser.lock().unwrap().request_rebase();
                s.vodsafe_ts_rebaser.lock().unwrap().request_rebase();
            }
            (is_delayed, buf.can_apply_delay(), buf.current_delay_ms, buf.armed_delay_ms, buf.state.as_str().to_string())
        }
    };

    if applied {
        let _ = s.sse_tx.send(SseEvent {
            name: "delay-applied".into(),
            data: serde_json::json!({ "delayMs": delay_ms }).to_string(),
        });
    }

    ok(serde_json::json!({
        "ok": true,
        "applied": applied,
        "delayMs": delay_ms,
        "armedDelayMs": armed_ms,
        "state": st,
        "canApply": can_apply,
    }))
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /delay/arm
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ArmBody {
    #[serde(rename = "delayMs")]
    delay_ms: u64,
}

async fn post_delay_arm(State(s): State<S>, Json(body): Json<ArmBody>) -> impl IntoResponse {
    let (armed_ms, can_apply, buf_dur) = {
        let mut buf = s.buffer.lock().unwrap();
        buf.arm_delay(body.delay_ms);
        s.vodsafe_buffer.lock().unwrap().arm_delay(body.delay_ms);
        (buf.armed_delay_ms, buf.can_apply_delay(), buf.buffered_duration_ms())
    };
    ok(serde_json::json!({
        "ok": true,
        "armedDelayMs": armed_ms,
        "canApply": can_apply,
        "bufferDurationMs": buf_dur,
    }))
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /delay/apply
// ──────────────────────────────────────────────────────────────────────────────

async fn post_delay_apply(State(s): State<S>) -> impl IntoResponse {
    let (ok_flag, delay_ms, st) = {
        {
            let vodsafe = s.vodsafe_buffer.lock().unwrap();
            if vodsafe.buffered_duration_ms() > 0 && !vodsafe.can_apply_delay() {
                return ok(serde_json::json!({
                    "ok": false,
                    "delayMs": 0,
                    "state": "ARMED",
                    "reason": "vodsafe-buffer-not-ready"
                }));
            }
        }
        let mut buf = s.buffer.lock().unwrap();
        let applied = buf.apply_armed_delay();
        if applied {
            // Rebase inside the lock so no tick-loop chunks escape
            // with backward timestamps before the anchor is set.
            s.ts_rebaser.lock().unwrap().request_rebase();
            let vodsafe_applied = s.vodsafe_buffer.lock().unwrap().apply_armed_delay();
            if vodsafe_applied {
                s.vodsafe_ts_rebaser.lock().unwrap().request_rebase();
            }
        }
        (applied, buf.current_delay_ms, buf.state.as_str().to_string())
    };

    if ok_flag {
        let _ = s.sse_tx.send(SseEvent {
            name: "delay-applied".into(),
            data: serde_json::json!({ "delayMs": delay_ms }).to_string(),
        });
    }

    ok(serde_json::json!({ "ok": ok_flag, "delayMs": delay_ms, "state": st }))
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /delay/skip
// ──────────────────────────────────────────────────────────────────────────────

async fn post_delay_skip(State(s): State<S>) -> impl IntoResponse {
    {
        let mut buf = s.buffer.lock().unwrap();
        let was_delayed = buf.state == crate::buffer::DelayState::Delayed;
        buf.skip_to_live();
        let mut vodsafe_buf = s.vodsafe_buffer.lock().unwrap();
        let vodsafe_was_delayed = vodsafe_buf.state == crate::buffer::DelayState::Delayed;
        vodsafe_buf.skip_to_live();
        if was_delayed {
            // Rebase inside the lock so no tick-loop chunks escape
            // with forward-jumped timestamps before the anchor is set.
            s.ts_rebaser.lock().unwrap().request_rebase();
        }
        if vodsafe_was_delayed {
            s.vodsafe_ts_rebaser.lock().unwrap().request_rebase();
        }
    }
    let _ = s.sse_tx.send(SseEvent {
        name: "skip-to-live".into(),
        data: "{}".into(),
    });

    ok(serde_json::json!({ "ok": true, "delayMs": 0, "state": "LIVE" }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /buffer/status
// ──────────────────────────────────────────────────────────────────────────────

async fn get_buffer_status(State(s): State<S>) -> impl IntoResponse {
    let (st, dur_ms, delay_ms, armed_ms, can_apply, pct, size_bytes, max_dur_ms) = {
        let buf = s.buffer.lock().unwrap();
        (
            buf.state.as_str().to_string(),
            buf.buffered_duration_ms(),
            buf.current_delay_ms,
            buf.armed_delay_ms,
            buf.can_apply_delay(),
            buf.percentage_filled(),
            buf.total_bytes,
            buf.max_duration_ms,
        )
    };

    let is_ready = dur_ms > 0 || s.streaming_active.load(std::sync::atomic::Ordering::Relaxed);

    ok(serde_json::json!({
        "state":              st,
        "bufferedDurationMs": dur_ms,
        "targetDelayMs":      delay_ms,
        "armedDelayMs":       armed_ms,
        "isReady":            is_ready,
        "percentageFilled":   pct,
        "bufferSizeBytes":    size_bytes,
        "maxBufferDurationMs": max_dur_ms,
        "canApplyDelay":      can_apply,
    }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /server-info
// ──────────────────────────────────────────────────────────────────────────────

async fn get_server_info(State(s): State<S>) -> impl IntoResponse {
    let max_dur_s = {
        let buf = s.buffer.lock().unwrap();
        buf.max_duration_ms / 1000
    };
    let vodsafe_active = s.vodsafe_ingest_active.load(std::sync::atomic::Ordering::Relaxed);
    let (vodsafe_state, vodsafe_label) = vodsafe_status(vodsafe_active);
    ok(serde_json::json!({
        "rtmpPort":        s.rtmp_port,
        "vodSafeUrl":      format!("rtmp://127.0.0.1:{}/vodsafe", s.rtmp_port),
        "vodSafeActive":   vodsafe_active,
        "vodSafeState":    vodsafe_state,
        "vodSafeLabel":    vodsafe_label,
        "bufferSizeSeconds": max_dur_s,
    }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /forwarders/status
//
// Live health of every active FFmpeg forwarder. Empty while not streaming —
// forwarder handles only exist between OBS publish start and stream end.
// The UI polls this to render a status dot per destination and computes
// outbound bitrate from bytesSent deltas between polls.
// ──────────────────────────────────────────────────────────────────────────────

async fn get_forwarders_status(State(s): State<S>) -> impl IntoResponse {
    let streaming = s.streaming_active.load(std::sync::atomic::Ordering::Relaxed);
    let forwarders: Vec<serde_json::Value> = {
        let handles = s.forwarders.lock().unwrap();
        handles.iter().map(|h| {
            serde_json::json!({
                "destinationId": h.destination_id,
                "name":          h.name,
                "state":         h.health.state().as_str(),
                "restarts":      h.health.restarts(),
                "bytesSent":     h.health.bytes_sent(),
                "connectedAtMs": h.health.connected_at_ms(),
                "lastError":     h.health.last_error(),
                "pendingBytes":  h.pending_bytes.load(std::sync::atomic::Ordering::Relaxed),
            })
        }).collect()
    };
    ok(serde_json::json!({
        "streamingActive": streaming,
        "forwarders":      forwarders,
    }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /destinations
// ──────────────────────────────────────────────────────────────────────────────

async fn get_destinations(State(s): State<S>) -> impl IntoResponse {
    let dests = s.destinations.lock().unwrap().clone();
    ok(dests)
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /destinations
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct NewDestBody {
    platform:    String,
    name:        String,
    #[serde(rename = "rtmpServer")]
    rtmp_server: String,
    #[serde(rename = "streamKey")]
    stream_key:  String,
    #[serde(default = "default_true")]
    enabled:     bool,
    #[serde(rename = "audioMode")]
    audio_mode:  Option<AudioMode>,
}
fn default_true() -> bool { true }

async fn post_destination(State(s): State<S>, Json(body): Json<NewDestBody>) -> impl IntoResponse {
    if is_retired_platform(&body.platform) {
        return ok(serde_json::json!({
            "ok": false,
            "error": "This streaming platform is no longer supported."
        }));
    }
    let dest = StreamDestination::new(
        body.platform,
        body.name,
        body.rtmp_server,
        body.stream_key,
        body.enabled,
        body.audio_mode,
    );
    let id = dest.id.clone();
    {
        let mut dests = s.destinations.lock().unwrap();
        dests.push(dest);
        save_destinations(&s.app_data_dir, &dests);
    }
    ok(serde_json::json!({ "ok": true, "id": id }))
}

// ──────────────────────────────────────────────────────────────────────────────
// PUT /destinations/:id
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct UpdateDestBody {
    platform:    Option<String>,
    name:        Option<String>,
    #[serde(rename = "rtmpServer")]
    rtmp_server: Option<String>,
    #[serde(rename = "streamKey")]
    stream_key:  Option<String>,
    enabled:     Option<bool>,
    #[serde(rename = "audioMode")]
    audio_mode:  Option<AudioMode>,
}

async fn put_destination(
    State(s): State<S>,
    Path(id): Path<String>,
    Json(body): Json<UpdateDestBody>,
) -> impl IntoResponse {
    if body
        .platform
        .as_deref()
        .is_some_and(is_retired_platform)
    {
        return ok(serde_json::json!({
            "ok": false,
            "error": "This streaming platform is no longer supported."
        }));
    }
    let mut found = false;
    {
        let mut dests = s.destinations.lock().unwrap();
        for d in dests.iter_mut() {
            if d.id == id {
                if let Some(p) = body.platform { d.platform = p; }
                if let Some(n) = body.name { d.name = n; }
                if let Some(r) = body.rtmp_server { d.rtmp_server = r; }
                if let Some(k) = body.stream_key { d.stream_key = k; }
                if let Some(e) = body.enabled { d.enabled = e; }
                if let Some(a) = body.audio_mode { d.audio_mode = a; }
                found = true;
                break;
            }
        }
        if found {
            save_destinations(&s.app_data_dir, &dests);
        }
    }
    ok(serde_json::json!({ "ok": found }))
}

// ──────────────────────────────────────────────────────────────────────────────
// DELETE /destinations/:id
// ──────────────────────────────────────────────────────────────────────────────

async fn delete_destination(
    State(s): State<S>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let found = {
        let mut dests = s.destinations.lock().unwrap();
        let before = dests.len();
        dests.retain(|d| d.id != id);
        let removed = dests.len() < before;
        if removed {
            save_destinations(&s.app_data_dir, &dests);
        }
        removed
    };
    ok(serde_json::json!({ "ok": found }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /diagnostics/logs
// ──────────────────────────────────────────────────────────────────────────────

async fn get_logs(State(s): State<S>) -> impl IntoResponse {
    let lines = s.log.last_n(200);
    let log_path = s.app_data_dir.join("antisnipe.log")
        .to_string_lossy()
        .to_string();
    ok(serde_json::json!({ "logs": lines, "logPath": log_path }))
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /diagnostics/probe
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ProbeResult {
    destination_id: String,
    host:           String,
    port:           u16,
    reachable:      bool,
    latency_ms:     Option<u64>,
    error:          Option<String>,
}

async fn post_probe(State(s): State<S>) -> impl IntoResponse {
    let dests = s.destinations.lock().unwrap().clone();
    let mut results = Vec::new();

    for dest in &dests {
        // Parse host:port from rtmp_server
        let url = dest.rtmp_server.trim_start_matches("rtmp://");
        let (host, port) = if let Some(idx) = url.find(':') {
            let (h, p) = url.split_at(idx);
            let p_str = p.trim_start_matches(':').split('/').next().unwrap_or("1935");
            (h.to_string(), p_str.parse::<u16>().unwrap_or(1935))
        } else {
            (url.split('/').next().unwrap_or(url).to_string(), 1935u16)
        };

        let start = std::time::Instant::now();
        let addr  = format!("{}:{}", host, port);
        match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(&addr),
        ).await {
            Ok(Ok(_)) => {
                results.push(ProbeResult {
                    destination_id: dest.id.clone(),
                    host: host.clone(),
                    port,
                    reachable: true,
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    error: None,
                });
            }
            Ok(Err(e)) => {
                results.push(ProbeResult {
                    destination_id: dest.id.clone(),
                    host,
                    port,
                    reachable: false,
                    latency_ms: None,
                    error: Some(e.to_string()),
                });
            }
            Err(_) => {
                results.push(ProbeResult {
                    destination_id: dest.id.clone(),
                    host,
                    port,
                    reachable: false,
                    latency_ms: None,
                    error: Some("timeout".into()),
                });
            }
        }
    }

    ok(serde_json::json!({ "results": results }))
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /overlay/events  (SSE)
// ──────────────────────────────────────────────────────────────────────────────

async fn get_sse(
    State(s): State<S>,
) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
    let rx = s.sse_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(evt) => Some(Ok(Event::default().event(evt.name).data(evt.data))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /overlay  (self-contained HTML for OBS browser source)
// ──────────────────────────────────────────────────────────────────────────────

async fn get_overlay_html() -> Html<&'static str> {
    Html(OVERLAY_HTML)
}

const OVERLAY_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: transparent;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    overflow: hidden;
  }
  #toast {
    position: fixed;
    bottom: 24px;
    right: 24px;
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 13px 20px;
    background: rgba(15, 17, 23, 0.88);
    backdrop-filter: blur(14px) saturate(1.4);
    -webkit-backdrop-filter: blur(14px) saturate(1.4);
    color: #F8FAFC;
    border-radius: 12px;
    box-shadow:
      0 1px 0 rgba(255, 255, 255, 0.08) inset,
      0 8px 24px rgba(0, 0, 0, 0.32);
    /* hidden by default; animated in/out via .show */
    opacity: 0;
    transform: translateY(10px);
    transition:
      opacity 280ms cubic-bezier(0.22, 1, 0.36, 1),
      transform 280ms cubic-bezier(0.22, 1, 0.36, 1);
    pointer-events: none;
  }
  #toast.show {
    opacity: 1;
    transform: translateY(0);
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex-shrink: 0;
  }
  .dot.delay {
    background: #FB923C;
    box-shadow: 0 0 10px rgba(251, 146, 60, 0.7);
    animation: pulse 1.4s ease-in-out infinite;
  }
  .dot.live {
    background: #22C55E;
    box-shadow: 0 0 10px rgba(34, 197, 94, 0.6);
  }
  @keyframes pulse {
    0%, 100% { opacity: 1; transform: scale(1); }
    50%      { opacity: 0.45; transform: scale(0.82); }
  }
  #label {
    font-size: 13.5px;
    font-weight: 600;
    letter-spacing: 0.01em;
    white-space: nowrap;
  }
  #value {
    font-size: 13.5px;
    font-weight: 700;
    color: #FB923C;
    font-variant-numeric: tabular-nums;
    letter-spacing: 0.01em;
  }
  #toast.live #value { color: #22C55E; }
</style>
</head>
<body>
<div id="toast">
  <span class="dot" id="dot"></span>
  <span id="label"></span>
  <span id="value"></span>
</div>
<script>
(function () {
  const toast = document.getElementById('toast');
  const dot   = document.getElementById('dot');
  const label = document.getElementById('label');
  const value = document.getElementById('value');

  // Show duration: 6 seconds. Sits inside the user's requested 5-10s range.
  // Long enough to register, short enough to disappear quickly.
  const SHOW_MS = 6000;
  let hideTimer = null;

  function show(opts) {
    clearTimeout(hideTimer);
    dot.className = 'dot ' + opts.kind;
    label.textContent = opts.label;
    value.textContent = opts.value || '';
    toast.classList.toggle('live', opts.kind === 'live');

    // If already visible, restart the entry animation so re-fires feel fresh.
    toast.classList.remove('show');
    requestAnimationFrame(() => requestAnimationFrame(() => {
      toast.classList.add('show');
    }));

    hideTimer = setTimeout(() => {
      toast.classList.remove('show');
    }, SHOW_MS);
  }

  const es = new EventSource('/overlay/events');
  es.addEventListener('delay-applied', e => {
    try {
      const { delayMs } = JSON.parse(e.data);
      show({
        kind: 'delay',
        label: 'Delay Active',
        value: '· ' + Math.round(delayMs / 1000) + 's'
      });
    } catch (_) {}
  });
  es.addEventListener('skip-to-live', () => {
    show({ kind: 'live', label: 'Back to Live' });
  });
  es.onerror = () => { setTimeout(() => es.close(), 3000); };
})();
</script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::{mutation_origin_allowed, vodsafe_status};
    use axum::http::Method;

    #[test]
    fn vodsafe_status_uses_plain_helper_language() {
        assert_eq!(vodsafe_status(false), ("waiting", "Waiting for OBS helper"));
        assert_eq!(vodsafe_status(true), ("connected", "OBS helper connected"));
    }

    // Regression tests for cross-origin requests to the control API.

    #[test]
    fn foreign_origin_cannot_hijack_destinations() {
        // A malicious page POSTs a forwarding destination.
        let attacker = Some(b"http://localhost:8000".as_slice());
        assert!(!mutation_origin_allowed(&Method::POST, attacker));
        assert!(!mutation_origin_allowed(&Method::PUT, attacker));
        assert!(!mutation_origin_allowed(&Method::DELETE, attacker));
    }

    #[test]
    fn foreign_origin_cannot_defeat_delay() {
        // Bodyless CSRF POSTs that would drop the delay.
        let attacker = Some(b"https://evil.example".as_slice());
        assert!(!mutation_origin_allowed(&Method::POST, attacker));
    }

    #[test]
    fn null_origin_from_file_url_is_rejected() {
        // Opening a page via file:// sends `Origin: null`.
        let null_origin = Some(b"null".as_slice());
        assert!(!mutation_origin_allowed(&Method::POST, null_origin));
    }

    #[test]
    fn webview_origin_is_allowed() {
        for o in super::WEBVIEW_ORIGINS {
            let origin = Some(o.as_bytes());
            assert!(mutation_origin_allowed(&Method::POST, origin));
        }
    }

    #[test]
    fn reads_and_missing_origin_pass_through() {
        // GETs are gated by CORS response-reading, not this guard.
        assert!(mutation_origin_allowed(&Method::GET, Some(b"https://evil.example")));
        // Native tooling (no Origin header) is allowed.
        assert!(mutation_origin_allowed(&Method::POST, None));
    }
}
