fn main() {
    // Emit a unique build ID (seconds since epoch) so the app can detect
    // when it's been rebuilt and invalidate stale WebView2 cache.
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=APP_BUILD_ID={}", ts);

    tauri_build::build()
}
