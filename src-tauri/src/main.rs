// Prevents additional console window on Windows in release, uses window subsystem.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod buffer;
mod destinations;
mod ffmpeg;
mod http_api;
mod logging;
mod migrate;
mod rtmp;
mod state;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent,
};

use state::AppState;

// ─── Managed state wrapper ────────────────────────────────────────────────────

struct AppStateWrapper(Arc<AppState>);

// ─── Tauri Commands ───────────────────────────────────────────────────────────

#[tauri::command]
fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn show_window(app: AppHandle) {
    show_main_window(&app);
}

/// Close button → tray. Goes through CloseRequested, which saves geometry
/// and lets the window (and its WebView2 processes) be destroyed.
#[tauri::command]
fn hide_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.close();
    }
}

// ─── Main window lifecycle ────────────────────────────────────────────────────
//
// Hiding to the tray DESTROYS the window instead of hiding it: a hidden
// WebView2 still holds ~200 MB across its browser/GPU/renderer processes,
// while the Rust backend that actually carries the stream needs ~8 MB.
// Showing it again rebuilds the window from tauri.conf.json; the page
// re-hydrates from the HTTP API + localStorage like a normal boot.

/// Last on-screen geometry, so a rebuilt window opens where the user left it
/// instead of re-centering.
#[derive(Default)]
struct MainWindowGeometry(std::sync::Mutex<Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>>);

fn save_main_window_geometry(w: &tauri::Window) {
    if let (Ok(pos), Ok(size)) = (w.outer_position(), w.inner_size()) {
        if let Some(g) = w.app_handle().try_state::<MainWindowGeometry>() {
            *g.0.lock().unwrap() = Some((pos, size));
        }
    }
}

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    // Build off the main thread: creating a WebView2 from inside an
    // event-loop callback can deadlock on Windows. If two shows race, the
    // second build fails on the duplicate "main" label — harmless.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(cfg) = app.config().app.windows.iter().find(|c| c.label == "main").cloned() else { return };
        let built = tauri::WebviewWindowBuilder::from_config(&app, &cfg)
            .and_then(|b| b.visible(false).build());
        let w = match built {
            Ok(w) => w,
            Err(_) => return,
        };
        let saved = app.try_state::<MainWindowGeometry>().and_then(|g| *g.0.lock().unwrap());
        if let Some((pos, size)) = saved {
            let _ = w.set_size(size);
            let _ = w.set_position(pos);
        }
        apply_custom_window_icon(&app, &w);
        let _ = w.show();
        let _ = w.set_focus();
    });
}

fn apply_custom_window_icon(app: &AppHandle, w: &tauri::WebviewWindow) {
    let Ok(dir) = app.path().app_data_dir() else { return };
    if let Ok(bytes) = std::fs::read(dir.join("custom_icon.png")) {
        if let Ok(img) = tauri::image::Image::from_bytes(&bytes) {
            let _ = w.set_icon(img);
        }
    }
}

#[tauri::command]
fn minimize_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
}

/// Debug dump — save full HTML + computed styles to a file and open its folder.
/// Triggered by Ctrl+Shift+D in the UI.  Meant for diagnosing CSP/CSS issues
/// in production builds where DevTools is disabled.
#[tauri::command]
fn save_debug_dump(
    content: String,
    state:   State<'_, AppStateWrapper>,
) -> Result<String, String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = state.0.app_data_dir.join(format!("debug_dump_{}.txt", ts));
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    state.0.log.info(&format!("[Debug] Dump saved to {}", path.display()));

    // Open the containing folder in Explorer so the user can find + send it
    let path_str = path.to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path_str))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    Ok(path_str)
}

#[tauri::command]
fn open_log_file(state: State<'_, AppStateWrapper>) -> Result<(), String> {
    let log_path = state.0.app_data_dir.join("antisnipe.log");
    #[cfg(target_os = "windows")]
    {
        // If the log file exists, open Explorer with it selected.
        // Otherwise just open the app data folder.
        if log_path.exists() {
            std::process::Command::new("explorer")
                .arg(format!("/select,{}", log_path.to_string_lossy()))
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| e.to_string())?;
        } else {
            std::process::Command::new("explorer")
                .arg(state.0.app_data_dir.to_string_lossy().to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if log_path.exists() {
            std::process::Command::new("open")
                .args(["-R", &log_path.to_string_lossy()])
                .spawn()
                .map_err(|e| e.to_string())?;
        } else {
            std::process::Command::new("open")
                .arg(state.0.app_data_dir.to_string_lossy().to_string())
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(state.0.app_data_dir.to_string_lossy().to_string())
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ─── Buffer capacity ─────────────────────────────────────────────────────────
// Persists the user's chosen buffer capacity AND applies it immediately
// (only when not actively streaming — the UI chips are already disabled
// during streaming, this is a backend safety net).

#[tauri::command]
fn set_buffer_capacity(seconds: u64, state: State<'_, AppStateWrapper>) -> Result<(), String> {
    let clamped = seconds.clamp(30, 300);

    // Always persist to disk so the value survives restarts
    let path = state.0.app_data_dir.join("buffer_capacity.txt");
    let _ = std::fs::write(&path, clamped.to_string());

    let mut buf = state.0.buffer.lock().unwrap();

    // Already at the requested size — nothing to do
    if buf.max_duration_ms == clamped * 1000 {
        return Ok(());
    }

    // Safety: refuse if OBS is actively sending data
    if state.0.streaming_active.load(std::sync::atomic::Ordering::Relaxed) {
        state.0.log.info(&format!("[Buffer] Saved {}s — will apply on next restart (stream active)", clamped));
        return Ok(());
    }

    // Safe to replace — no active stream
    *buf = crate::buffer::ShadowBuffer::new(clamped);
    *state.0.vodsafe_buffer.lock().unwrap() = crate::buffer::ShadowBuffer::new(clamped);
    state.0.log.info(&format!("[Buffer] Capacity set to {}s", clamped));
    Ok(())
}

// ─── Clipboard helper (for theme paste UX) ───────────────────────────────────

#[tauri::command]
async fn read_clipboard_text(app: AppHandle) -> Result<String, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().read_text().map_err(|e| e.to_string())
}

// ─── Custom icon commands ─────────────────────────────────────────────────────

#[tauri::command]
async fn pick_and_set_custom_icon(
    app: AppHandle,
    state: State<'_, AppStateWrapper>,
) -> Result<String, String> {
    use base64::Engine as _;
    use tauri_plugin_dialog::DialogExt;

    let app2 = app.clone();
    let file_path_opt = tokio::task::spawn_blocking(move || {
        app2.dialog()
            .file()
            .add_filter("Image Files", &["png", "jpg", "jpeg"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(file_path) = file_path_opt else {
        return Err("cancelled".into());
    };

    let path_buf = file_path
        .into_path()
        .map_err(|u| format!("URL paths not supported: {u}"))?;
    let bytes = std::fs::read(&path_buf).map_err(|e| e.to_string())?;

    let icon_path = state.0.app_data_dir.join("custom_icon.png");
    std::fs::write(&icon_path, &bytes).map_err(|e| e.to_string())?;

    let img = tauri::image::Image::from_bytes(&bytes).map_err(|e| e.to_string())?;
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_icon(Some(img.clone()));
    }
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_icon(img);
    }

    let ext = path_buf
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_lowercase();
    let mime = if ext == "jpg" || ext == "jpeg" { "image/jpeg" } else { "image/png" };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{};base64,{}", mime, b64))
}

#[tauri::command]
async fn clear_custom_icon(
    app: AppHandle,
    state: State<'_, AppStateWrapper>,
) -> Result<(), String> {
    let icon_path = state.0.app_data_dir.join("custom_icon.png");
    if icon_path.exists() {
        std::fs::remove_file(&icon_path).map_err(|e| e.to_string())?;
    }

    let default_icon = app
        .default_window_icon()
        .ok_or_else(|| "No default icon available".to_string())?
        .clone();

    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_icon(Some(default_icon.clone()));
    }
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_icon(default_icon);
    }

    Ok(())
}

fn load_buffer_capacity(app_data_dir: &std::path::Path) -> u64 {
    let path = app_data_dir.join("buffer_capacity.txt");
    match std::fs::read_to_string(&path) {
        Ok(s) => s.trim().parse::<u64>().unwrap_or(60).clamp(30, 300),
        Err(_) => 60,
    }
}

// ─── Orphaned FFmpeg cleanup ──────────────────────────────────────────────────

/// Clear stale WebView2 HTTP + code cache when the binary has been rebuilt.
///
/// WebView2 persists its cache in %LOCALAPPDATA%\{bundle-id}\EBWebView\ which
/// survives uninstall+reinstall.  If the cached copy of api.js / renderer.js
/// is from a previous build, the new binary runs with old JS against new HTML,
/// producing a broken UI.  We detect this by storing a build-time timestamp
/// and comparing on each launch; when it differs we wipe the cache folders
/// but preserve Local Storage / IndexedDB / Cookies so user prefs survive.
fn bust_webview_cache_on_upgrade() {
    #[cfg(target_os = "windows")]
    {
        use std::path::Path;

        let Ok(local_appdata) = std::env::var("LOCALAPPDATA") else { return; };
        let app_root  = Path::new(&local_appdata).join("com.antisnipe.app");
        let stamp     = app_root.join(".build_id");

        let current_id = env!("APP_BUILD_ID");
        let stored_id  = std::fs::read_to_string(&stamp)
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if stored_id == current_id {
            return; // Same build, nothing to do
        }

        // Build ID differs (or first launch) — purge cache subfolders only.
        // Leave Local Storage, IndexedDB, and Cookies alone.
        let wv_default = app_root.join("EBWebView").join("Default");
        let purge: [std::path::PathBuf; 4] = [
            wv_default.join("Cache"),
            wv_default.join("Code Cache"),
            wv_default.join("Service Worker"),
            app_root.join("EBWebView").join("GrShaderCache"),
        ];
        for p in &purge {
            if p.exists() {
                let _ = std::fs::remove_dir_all(p);
            }
        }

        // Record the new build ID
        let _ = std::fs::create_dir_all(&app_root);
        let _ = std::fs::write(&stamp, current_id);
    }
}

/// Kill FFmpeg processes left over from a previous crash — but only ones
/// running OUR bundled binary. A blanket `taskkill /IM ffmpeg.exe` would also
/// kill unrelated apps' encodes. Must only be called from `.setup()`: a second
/// launch exits inside the single-instance plugin before setup runs, so it can
/// never kill the live forwarders of the instance that's already streaming.
/// Returns how many processes were killed.
#[cfg(target_os = "windows")]
fn kill_orphaned_ffmpeg(ffmpeg_path: &str) -> usize {
    // resource_dir() yields a verbatim `\\?\C:\...` path; Win32_Process
    // reports plain `C:\...`, so compare without the prefix.
    let path = ffmpeg_path.strip_prefix(r"\\?\").unwrap_or(ffmpeg_path);

    // Fast path: tasklist is ~50 ms, PowerShell + CIM is ~500 ms. Skip the
    // expensive query when no ffmpeg.exe is running at all (the usual case).
    let running = Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq ffmpeg.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("ffmpeg.exe"))
        .unwrap_or(false);
    if !running {
        return 0;
    }

    // Path goes in via env var, never interpolated into the script. Single
    // quotes only — no double quotes to survive command-line escaping.
    const SCRIPT: &str = "$p = $env:ANTISNIPE_FFMPEG_PATH; \
        $procs = @(Get-CimInstance Win32_Process -Filter 'Name=''ffmpeg.exe''' | \
            Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -ieq $p) }); \
        $procs | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }; \
        $procs.Count";
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("ANTISNIPE_FFMPEG_PATH", path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

// ─── Wait for HTTP server readiness ──────────────────────────────────────────

async fn wait_for_server(timeout_secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    while std::time::Instant::now() <= deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", 3737)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
}

// ─── Tray ─────────────────────────────────────────────────────────────────────

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_i = MenuItem::with_id(app, "show", "Show AntiSnipe", true, None::<&str>)?;
    let sep    = PredefinedMenuItem::separator(app)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu   = Menu::with_items(app, &[&show_i, &sep, &quit_i])?;

    TrayIconBuilder::with_id("main-tray")
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("AntiSnipe")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up, ..
            } = event {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

// ─── Buffer tick task ─────────────────────────────────────────────────────────

fn start_buffer_tick(app_state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        loop {
            interval.tick().await;
            let chunks = {
                let mut buf = app_state.buffer.lock().unwrap();
                buf.tick()
            };
            for chunk in chunks {
                app_state.forward_chunk(chunk);
            }
            let vodsafe_chunks = {
                let mut buf = app_state.vodsafe_buffer.lock().unwrap();
                buf.tick()
            };
            for chunk in vodsafe_chunks {
                app_state.forward_vodsafe_chunk(chunk);
            }
        }
    });
}

// ─── Health monitoring task ───────────────────────────────────────────────────

fn start_health_monitor(app_state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        use std::sync::atomic::Ordering;
        use std::time::{SystemTime, UNIX_EPOCH};

        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;

            if !app_state.streaming_active.load(Ordering::Relaxed) {
                continue;
            }

            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;

            let last = app_state.last_ingest_ms.load(Ordering::Relaxed);
            if last > 0 && now_ms.saturating_sub(last) > 10_000 {
                app_state.log.warn("[Health] No ingest data for >10s — OBS may have disconnected");
            }
        }
    });
}

// ─── FFmpeg version probe (Enhanced-RTMP multi-track audio) ─────────────────
//
// FFmpeg <7.0 cannot demux Enhanced-RTMP multi-track audio. Streams using
// Twitch VOD Track will reach our process intact (the RTMP layer + our cache
// preserve all init packets), but the FFmpeg forward step will silently drop
// the second audio track. Surface a clear warning at startup so users know
// to upgrade the bundled binary if they want VOD-Track support.
fn check_ffmpeg_multitrack_support(ffmpeg_path: &str, log: Arc<crate::logging::Logger>) {
    let ffmpeg_path = ffmpeg_path.to_string();
    std::thread::spawn(move || {
        let mut cmd = std::process::Command::new(&ffmpeg_path);
        cmd.arg("-hide_banner").arg("-version");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let Ok(output) = cmd.output() else { return };
        let banner = String::from_utf8_lossy(&output.stdout);
        // First line: "ffmpeg version 6.1.1-essentials_build-..." or similar.
        let first_line = banner.lines().next().unwrap_or("");
        let major = first_line
            .split_whitespace()
            .nth(2)
            .and_then(|v| v.split('.').next())
            .and_then(|n| n.parse::<u32>().ok());
        match major {
            Some(m) if m >= 7 => {
                log.info(&format!(
                    "[FFmpeg] {} — Enhanced-RTMP multi-track audio supported",
                    first_line.trim(),
                ));
            }
            Some(m) => {
                log.warn(&format!(
                    "[FFmpeg] {} (major={}) — cannot demux Enhanced-RTMP multi-track audio. \
                     Twitch VOD Track will not work end-to-end until ffmpeg.exe is upgraded to >=7.0.",
                    first_line.trim(), m,
                ));
            }
            None => {
                log.warn(&format!(
                    "[FFmpeg] Could not parse version from banner: {:?}",
                    first_line.trim(),
                ));
            }
        }
    });
}

// ─── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    // Must run before tauri::Builder — it creates the WebView2 instance
    // which locks the cache folders we want to delete.
    bust_webview_cache_on_upgrade();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .manage(MainWindowGeometry::default())
        .setup(move |app| {
            let handle = app.handle().clone();

            // ── Paths ─────────────────────────────────────────────────────
            let app_data_dir = app.path().app_data_dir().unwrap_or_default();
            let _ = std::fs::create_dir_all(&app_data_dir);

            let log_path = app_data_dir.join("antisnipe.log");
            let log = logging::Logger::new(Some(log_path));

            // ── One-time migration from the old Electron app ──────────────
            // Must run before destinations are loaded below.
            let migration = migrate::run(&app_data_dir);
            if let Some(ref m) = migration {
                if m.destinations_count > 0 {
                    log.info(&format!(
                        "[Migrate] Completed — destinations={}",
                        m.destinations_count
                    ));
                }
            }

            // ── Load destinations ─────────────────────────────────────────
            let dests = destinations::load_destinations(&app_data_dir);

            // ── Resolve FFmpeg path ──────────────────────────────────────
            // Prefer the bundled copy in the resources dir; fall back to
            // system PATH so dev builds work without a local copy.
            let ffmpeg_path = {
                let bundled = app.path().resource_dir()
                    .map(|d| d.join("resources").join("ffmpeg.exe"))
                    .unwrap_or_default();
                if bundled.exists() {
                    let p = bundled.to_string_lossy().to_string();
                    log.info(&format!("[FFmpeg] Using bundled binary: {}", p));
                    // Runs before the RTMP server starts, so it can't race a
                    // forwarder we're about to spawn. Dev builds on system
                    // FFmpeg skip this — there's no path to scope it to.
                    #[cfg(target_os = "windows")]
                    {
                        let killed = kill_orphaned_ffmpeg(&p);
                        if killed > 0 {
                            log.info(&format!("[FFmpeg] Killed {} orphaned process(es) from a previous run", killed));
                        }
                    }
                    p
                } else {
                    log.info("[FFmpeg] Bundled binary not found — falling back to system PATH");
                    "ffmpeg".to_string()
                }
            };

            // Warn if the bundled FFmpeg can't demux Enhanced-RTMP multi-track
            // audio. Twitch VOD Track support landed in FFmpeg 7.0 (April 2024);
            // 6.x silently drops the second audio track during the forward step.
            check_ffmpeg_multitrack_support(&ffmpeg_path, Arc::clone(&log));

            // ── Create AppState ───────────────────────────────────────────
            let buffer_sec = load_buffer_capacity(&app_data_dir);
            log.info(&format!("[Buffer] Starting with {}s capacity", buffer_sec));
            let app_state = AppState::new(
                app_data_dir.clone(),
                1936,
                buffer_sec,
                Arc::clone(&log),
                dests,
                ffmpeg_path,
                handle.clone(),
            );

            // Wrap for Tauri managed state
            app.manage(AppStateWrapper(Arc::clone(&app_state)));

            // ── Start buffer tick ─────────────────────────────────────────
            start_buffer_tick(Arc::clone(&app_state));

            // ── Start health monitoring ───────────────────────────────────
            start_health_monitor(Arc::clone(&app_state));

            // ── Start RTMP server ─────────────────────────────────────────
            {
                let s = Arc::clone(&app_state);
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = rtmp::start_rtmp_server(s).await {
                        eprintln!("[RTMP] Fatal: {}", e);
                    }
                });
            }

            // ── Start HTTP control API ────────────────────────────────────
            {
                let s = Arc::clone(&app_state);
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = http_api::start_http_server(s).await {
                        eprintln!("[HTTP] Fatal: {}", e);
                    }
                });
            }

            // ── Wait for HTTP server ready, notify renderer ───────────────
            {
                let h = handle.clone();
                let migration_payload = migration.map(|m| serde_json::json!({
                    "destinationsCount": m.destinations_count,
                }));
                tauri::async_runtime::spawn(async move {
                    if wait_for_server(30).await {
                        log.info("[AntiSnipe] Server ready");
                        if let Some(w) = h.get_webview_window("main") {
                            let _ = w.emit("server-ready", ());
                            // Fire migration event so the renderer can
                            // update localStorage and show the toast.
                            if let Some(ref payload) = migration_payload {
                                let _ = w.emit("migration-complete", payload);
                            }
                        }
                    } else {
                        if let Some(w) = h.get_webview_window("main") {
                            let _ = w.emit("server-error", "Server failed to start within 30s");
                        }
                    }
                });
            }

            // ── System Tray ───────────────────────────────────────────────
            build_tray(app)?;

            // ── Restore custom icon if saved ──────────────────────────────
            {
                let icon_path = app_state.app_data_dir.join("custom_icon.png");
                if let Ok(bytes) = std::fs::read(&icon_path) {
                    if let Ok(img) = tauri::image::Image::from_bytes(&bytes) {
                        if let Some(tray) = app.tray_by_id("main-tray") {
                            let _ = tray.set_icon(Some(img.clone()));
                        }
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.set_icon(img);
                        }
                    }
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Don't prevent the close — let the window and its WebView be
            // destroyed. RunEvent::ExitRequested below keeps the app alive.
            if let WindowEvent::CloseRequested { .. } = event {
                if window.label() == "main" {
                    save_main_window_geometry(window);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_app_version,
            show_window,
            hide_window,
            minimize_window,
            open_log_file,
            save_debug_dump,
            set_buffer_capacity,
            pick_and_set_custom_icon,
            clear_custom_icon,
            read_clipboard_text,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| {
            // Closing the last window would normally exit. Only an explicit
            // app.exit() (tray → Quit) carries an exit code.
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                api.prevent_exit();
            }
        });
}
